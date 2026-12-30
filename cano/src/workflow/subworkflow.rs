//! Hierarchical workflow composition via [`SubWorkflow`].

use std::borrow::Cow;
use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::error::CanoError;
use crate::resource::Resources;
use crate::task::{Task, TaskConfig};
use crate::workflow::{Registrable, RunOptions, StateEntry, Workflow};
use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;

/// Wraps a child [`Workflow`] as a [`Task`] inside a parent workflow.
///
/// Propagates the parent's:
/// - `workflow_id` as `"{parent_id}/{name}"` (when present)
/// - `CancellationToken` as a child token via `child_token()`
/// - tightest remaining `with_total_timeout` budget
/// - visible [`Resources`] without re-running parent `setup`/`teardown` hooks
///
/// When the child workflow has a checkpoint store and rows already exist for the
/// namespaced `child_id`, execution automatically resumes via
/// [`Workflow::resume_from_with`] instead of restarting from `start`.
///
/// Register with [`Workflow::register`] (or use inside [`SplitTasks`](crate::SplitTasks)
/// / [`Workflow::register_split`]).
pub struct SubWorkflow<TState, TChildState, F>
where
    TState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    TChildState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    F: Fn(TChildState) -> Result<TState, CanoError> + Send + Sync + 'static,
{
    child: Arc<Workflow<TChildState>>,
    child_start: TChildState,
    map_exit: Arc<F>,
    name: Cow<'static, str>,
    config: TaskConfig,
    base_lifecycle: bool,
    _parent: PhantomData<fn() -> TState>,
}

impl<TState, TChildState, F> Clone for SubWorkflow<TState, TChildState, F>
where
    TState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    TChildState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    F: Fn(TChildState) -> Result<TState, CanoError> + Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            child: Arc::clone(&self.child),
            child_start: self.child_start.clone(),
            map_exit: Arc::clone(&self.map_exit),
            name: self.name.clone(),
            config: self.config.clone(),
            base_lifecycle: self.base_lifecycle,
            _parent: PhantomData,
        }
    }
}

impl<TState, TChildState, F> SubWorkflow<TState, TChildState, F>
where
    TState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    TChildState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    F: Fn(TChildState) -> Result<TState, CanoError> + Send + Sync + 'static,
{
    /// Create a new [`SubWorkflow`] task running `child` from `child_start` and
    /// mapping its exit state into the parent's `TState` via `map_exit`.
    pub fn new(child: Arc<Workflow<TChildState>>, child_start: TChildState, map_exit: F) -> Self {
        Self {
            child,
            child_start,
            map_exit: Arc::new(map_exit),
            name: Cow::Borrowed("subworkflow"),
            config: TaskConfig::new(),
            base_lifecycle: true,
            _parent: PhantomData,
        }
    }

    /// Set a stable name for this sub-workflow task. Also used as the suffix of
    /// the namespaced child `workflow_id` (`"{parent_id}/{name}"`).
    #[must_use]
    pub fn with_name(mut self, name: impl Into<Cow<'static, str>>) -> Self {
        self.name = name.into();
        self
    }

    /// Override the task retry / timeout configuration for the sub-workflow task.
    #[must_use]
    pub fn with_config(mut self, config: TaskConfig) -> Self {
        self.config = config;
        self
    }

    /// Control whether the child workflow runs `setup` / `teardown` on its own base
    /// resources. Defaults to `true`. Set to `false` when multiple concurrent parent
    /// runs share one child `Arc<Workflow>` whose lifecycle is managed externally via
    /// [`Workflow::setup_resources`] / [`Workflow::teardown_resources`].
    #[must_use]
    pub fn with_base_lifecycle(mut self, run: bool) -> Self {
        self.base_lifecycle = run;
        self
    }

    async fn execute(
        &self,
        res: &Resources,
        parent_token: Option<&CancellationToken>,
        parent_budget: Option<(std::time::Instant, std::time::Duration)>,
    ) -> Result<TState, CanoError> {
        let mut opts = RunOptions::new().with_base_lifecycle(self.base_lifecycle);
        opts.fallback_resources = Some(res.view_without_lifecycle());
        if let Some(parent_meta) = res.metadata() {
            for (k, v) in parent_meta {
                opts = opts.with_metadata(k.clone(), v.clone());
            }
        }

        if let Some(pid) = res.workflow_id() {
            opts = opts.with_workflow_id(format!("{pid}/{}", self.name));
        }
        if let Some(token) = parent_token.or_else(|| res.cancellation_token()) {
            opts = opts.with_token(token.child_token());
        }
        let parent_remaining = parent_budget
            .map(|(start, limit)| {
                start.checked_add(limit).map_or(limit, |d| {
                    d.saturating_duration_since(std::time::Instant::now())
                })
            })
            .or_else(|| res.run_context().and_then(|c| c.remaining_budget()));
        let effective_budget = [
            parent_remaining,
            self.child.total_timeout,
            self.config.attempt_timeout,
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(budget) = effective_budget {
            opts = opts.with_total_timeout(budget);
        }

        let child_exit = Box::pin(
            self.child
                .orchestrate_or_resume_with(self.child_start.clone(), opts),
        )
        .await?;

        if !self.child.exit_states.contains(&child_exit) {
            return Err(CanoError::workflow(format!(
                "subworkflow {:?} parked at suspend state {:?}; nested SuspendTask is not supported inside SubWorkflow",
                self.name, child_exit
            )));
        }
        (self.map_exit)(child_exit)
    }
}

/// Object-safe view of a [`SubWorkflow`] used by the engine's `Entry::SubWorkflow`
/// dispatch arm so parent cancellation and total-timeout propagate cooperatively
/// without dropping an in-flight child saga, stream flush, or resource teardown.
pub(crate) trait ErasedSubWorkflow<TState>: Send + Sync
where
    TState: Clone + fmt::Debug + Send + Sync + 'static,
{
    fn has_checkpoint_store(&self) -> bool;

    fn has_suspend_states(&self) -> bool;

    fn run_with_budget<'a>(
        &'a self,
        res: &'a Resources,
        token: Option<&'a CancellationToken>,
        budget: Option<(std::time::Instant, std::time::Duration)>,
    ) -> BoxFuture<'a, Result<TState, CanoError>>;
}

impl<TState, TChildState, F> ErasedSubWorkflow<TState> for SubWorkflow<TState, TChildState, F>
where
    TState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    TChildState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    F: Fn(TChildState) -> Result<TState, CanoError> + Send + Sync + 'static,
{
    fn has_checkpoint_store(&self) -> bool {
        self.child.checkpoint_store.is_some()
    }

    fn has_suspend_states(&self) -> bool {
        self.child.has_suspend_states()
    }

    fn run_with_budget<'a>(
        &'a self,
        res: &'a Resources,
        token: Option<&'a CancellationToken>,
        budget: Option<(std::time::Instant, std::time::Duration)>,
    ) -> BoxFuture<'a, Result<TState, CanoError>> {
        Box::pin(self.execute(res, token, budget))
    }
}

impl<TState, TChildState, F> Task<TState> for SubWorkflow<TState, TChildState, F>
where
    TState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    TChildState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    F: Fn(TChildState) -> Result<TState, CanoError> + Send + Sync + 'static,
{
    fn config(&self) -> TaskConfig {
        // Strip outer `attempt_timeout` so neither `Entry::SubWorkflow` nor
        // `Entry::Split` can drop a child saga, stream flush, or teardown mid-run.
        // `SubWorkflow::execute` folds it into the child's cooperative budget instead.
        TaskConfig {
            attempt_timeout: None,
            ..self.config.clone()
        }
    }

    fn name(&self) -> Cow<'static, str> {
        self.name.clone()
    }

    fn __cano_checkpointed_subworkflow(&self) -> bool {
        self.child.checkpoint_store.is_some()
    }

    fn __cano_subworkflow_has_suspend(&self) -> bool {
        self.child.has_suspend_states()
    }

    fn run<'life0, 'life1, 'async_trait>(
        &'life0 self,
        res: &'life1 Resources,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TState, CanoError>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: Sync + 'async_trait,
    {
        Box::pin(self.execute(res, None, None))
    }
}

impl<TState, TChildState, F> Registrable<TState> for SubWorkflow<TState, TChildState, F>
where
    TState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    TChildState: Clone + fmt::Debug + Hash + Eq + Send + Sync + 'static,
    F: Fn(TChildState) -> Result<TState, CanoError> + Send + Sync + 'static,
{
    fn into_entry(self) -> StateEntry<TState> {
        StateEntry::subworkflow(self)
    }
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::*;
    use crate::checkpoint::{CheckpointRow, CheckpointStore};
    use crate::resource::Resource;
    use crate::testing::InMemoryCheckpointStore;
    use crate::workflow::{JoinConfig, JoinStrategy, SplitTasks};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum Parent {
        Start,
        Sub,
        Done,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum Child {
        Init,
        Step,
        Finished,
    }

    struct LifecycleCount {
        setups: AtomicUsize,
        teardowns: AtomicUsize,
        tag: &'static str,
    }

    #[crate::resource]
    impl Resource for LifecycleCount {
        async fn setup(&self) -> Result<(), CanoError> {
            self.setups.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn teardown(&self) -> Result<(), CanoError> {
            self.teardowns.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct ReadTag(Arc<std::sync::Mutex<Vec<&'static str>>>);

    #[crate::task]
    impl Task<Child> for ReadTag {
        async fn run(&self, res: &Resources) -> Result<Child, CanoError> {
            let lc = res.get::<LifecycleCount>()?;
            self.0.lock().unwrap().push(lc.tag);
            Ok(Child::Finished)
        }
    }

    struct SleepChild(Duration);

    #[crate::task]
    impl Task<Child> for SleepChild {
        async fn run(&self, _res: &Resources) -> Result<Child, CanoError> {
            tokio::time::sleep(self.0).await;
            Ok(Child::Finished)
        }
    }

    struct NextParent(Parent);

    #[crate::task]
    impl Task<Parent> for NextParent {
        async fn run(&self, _res: &Resources) -> Result<Parent, CanoError> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn subworkflow_runs_and_shares_parent_resources_without_double_lifecycle() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let child = Arc::new(
            Workflow::bare()
                .register(Child::Init, ReadTag(Arc::clone(&seen)))
                .add_exit_state(Child::Finished),
        );
        let parent_lc = LifecycleCount {
            setups: AtomicUsize::new(0),
            teardowns: AtomicUsize::new(0),
            tag: "from-parent",
        };
        let parent_res = Resources::new().insert(parent_lc);
        let parent = Workflow::new(parent_res)
            .register(Parent::Start, NextParent(Parent::Sub))
            .register(
                Parent::Sub,
                SubWorkflow::new(child, Child::Init, |_| Ok(Parent::Done)).with_name("child"),
            )
            .add_exit_state(Parent::Done);

        assert_eq!(
            parent.orchestrate(Parent::Start).await.unwrap(),
            Parent::Done
        );
        assert_eq!(*seen.lock().unwrap(), vec!["from-parent"]);
        let lc = parent.resources.get::<LifecycleCount>().unwrap();
        assert_eq!(lc.setups.load(Ordering::SeqCst), 1);
        assert_eq!(lc.teardowns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn subworkflow_works_inside_register_split() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let c1 = Arc::new(
            Workflow::bare()
                .register(Child::Init, ReadTag(Arc::clone(&seen)))
                .add_exit_state(Child::Finished),
        );
        let c2 = Arc::new(
            Workflow::bare()
                .register(Child::Init, ReadTag(Arc::clone(&seen)))
                .add_exit_state(Child::Finished),
        );
        let parent_res = Resources::new().insert(LifecycleCount {
            setups: AtomicUsize::new(0),
            teardowns: AtomicUsize::new(0),
            tag: "split",
        });
        let mut split = SplitTasks::new();
        split.push(SubWorkflow::new(c1, Child::Init, |_| Ok(Parent::Done)).with_name("c1"));
        split.push(SubWorkflow::new(c2, Child::Init, |_| Ok(Parent::Done)).with_name("c2"));
        let parent = Workflow::new(parent_res)
            .register_split(
                Parent::Start,
                split,
                JoinConfig::new(JoinStrategy::All, Parent::Done),
            )
            .add_exit_state(Parent::Done);

        assert_eq!(
            parent.orchestrate(Parent::Start).await.unwrap(),
            Parent::Done
        );
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn subworkflow_propagates_cancellation_and_timeout() {
        let slow_child = Arc::new(
            Workflow::bare()
                .register(Child::Init, SleepChild(Duration::from_secs(5)))
                .add_exit_state(Child::Finished),
        );
        let parent = Workflow::bare()
            .register(
                Parent::Start,
                SubWorkflow::new(Arc::clone(&slow_child), Child::Init, |_| Ok(Parent::Done)),
            )
            .add_exit_state(Parent::Done);

        let token = crate::CancellationToken::new();
        let t2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            t2.cancel();
        });
        let err = parent
            .orchestrate_with_token(Parent::Start, &token)
            .await
            .unwrap_err();
        assert_eq!(err.inner().category(), "cancelled");

        let timed_parent = Workflow::bare()
            .register(
                Parent::Start,
                SubWorkflow::new(slow_child, Child::Init, |_| Ok(Parent::Done)),
            )
            .add_exit_state(Parent::Done)
            .with_total_timeout(Duration::from_millis(40));
        let err = timed_parent.orchestrate(Parent::Start).await.unwrap_err();
        assert!(
            matches!(
                err.inner(),
                CanoError::WorkflowTimeout { .. } | CanoError::Timeout(_)
            ),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn subworkflow_auto_resumes_crashed_child_by_namespaced_id() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Simulate child crashed after entering Step (Init already ran).
        store
            .append("order-1/billing", CheckpointRow::new(0, "Init", "init"))
            .await
            .unwrap();
        store
            .append("order-1/billing", CheckpointRow::new(1, "Step", "step"))
            .await
            .unwrap();

        let init_runs = Arc::new(AtomicUsize::new(0));
        let step_runs = Arc::new(AtomicUsize::new(0));

        struct CountingChild {
            count: Arc<AtomicUsize>,
            next: Child,
        }
        #[crate::task]
        impl Task<Child> for CountingChild {
            async fn run(&self, _res: &Resources) -> Result<Child, CanoError> {
                self.count.fetch_add(1, Ordering::SeqCst);
                Ok(self.next.clone())
            }
        }

        let child = Arc::new(
            Workflow::bare()
                .register(
                    Child::Init,
                    CountingChild {
                        count: Arc::clone(&init_runs),
                        next: Child::Step,
                    },
                )
                .register(
                    Child::Step,
                    CountingChild {
                        count: Arc::clone(&step_runs),
                        next: Child::Finished,
                    },
                )
                .add_exit_state(Child::Finished)
                .with_checkpoint_store(store.clone()),
        );

        let parent = Workflow::bare()
            .register(
                Parent::Start,
                SubWorkflow::new(child, Child::Init, |_| Ok(Parent::Done)).with_name("billing"),
            )
            .add_exit_state(Parent::Done)
            .with_workflow_id("order-1");

        assert_eq!(
            parent.orchestrate(Parent::Start).await.unwrap(),
            Parent::Done
        );
        assert_eq!(init_runs.load(Ordering::SeqCst), 0, "Init must not re-run");
        assert_eq!(step_runs.load(Ordering::SeqCst), 1, "Step must resume");
        assert!(store.load_run("order-1/billing").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn subworkflow_child_resources_take_precedence_and_inherit_metadata() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let parent_board = crate::blackboard::Blackboard::new();
        parent_board.put("owner", "parent".to_string());
        let child_board = crate::blackboard::Blackboard::new();
        child_board.put("owner", "child".to_string());

        let seen_owner = Arc::new(std::sync::Mutex::new(String::new()));
        let seen_tag = Arc::new(std::sync::Mutex::new(String::new()));

        struct CheckChild {
            seen_owner: Arc<std::sync::Mutex<String>>,
            seen_tag: Arc<std::sync::Mutex<String>>,
        }
        #[crate::task]
        impl Task<Child> for CheckChild {
            async fn run(&self, res: &Resources) -> Result<Child, CanoError> {
                let board = res.get::<crate::blackboard::Blackboard>()?;
                let owner: String = board.get("owner")?;
                *self.seen_owner.lock().unwrap() = owner;
                board.put("child_only", 1u32);
                let lc = res.get::<LifecycleCount>()?;
                *self.seen_tag.lock().unwrap() = lc.tag.to_string();
                Ok(Child::Finished)
            }
        }

        let child = Arc::new(
            Workflow::new(Resources::new().insert(child_board.clone()))
                .register(
                    Child::Init,
                    CheckChild {
                        seen_owner: Arc::clone(&seen_owner),
                        seen_tag: Arc::clone(&seen_tag),
                    },
                )
                .add_exit_state(Child::Finished)
                .with_checkpoint_store(store.clone())
                .with_retain_completed_checkpoints(true),
        );

        let parent = Workflow::new(Resources::new().insert(parent_board.clone()).insert(
            LifecycleCount {
                setups: AtomicUsize::new(0),
                teardowns: AtomicUsize::new(0),
                tag: "inherited-from-parent",
            },
        ))
        .register(
            Parent::Start,
            SubWorkflow::new(child, Child::Init, |_| Ok(Parent::Done)).with_name("iso"),
        )
        .add_exit_state(Parent::Done)
        .with_workflow_id("p-meta")
        .with_checkpoint_metadata("trace_id", "tr-999");

        assert_eq!(
            parent
                .orchestrate_with(
                    Parent::Start,
                    RunOptions::new().with_metadata("req_id", "req-7"),
                )
                .await
                .unwrap(),
            Parent::Done
        );
        assert_eq!(*seen_owner.lock().unwrap(), "child");
        assert_eq!(*seen_tag.lock().unwrap(), "inherited-from-parent");
        assert!(!parent_board.contains_key("child_only"));
        assert!(child_board.contains_key("child_only"));

        let child_rows = store.load_run("p-meta/iso").await.unwrap();
        assert!(!child_rows.is_empty());
        assert_eq!(
            child_rows[0].metadata.get("trace_id").map(String::as_str),
            Some("tr-999")
        );
        assert_eq!(
            child_rows[0].metadata.get("req_id").map(String::as_str),
            Some("req-7")
        );
    }

    #[tokio::test]
    async fn subworkflow_rejects_nested_suspend_task() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        struct Park;
        #[crate::task::suspend]
        impl crate::task::SuspendTask<Child> for Park {
            type Input = ();
            async fn suspend(&self, _res: &Resources) -> Result<(), CanoError> {
                Ok(())
            }
            async fn resume(&self, _res: &Resources, _in: ()) -> Result<Child, CanoError> {
                Ok(Child::Finished)
            }
        }
        let child = Arc::new(
            Workflow::bare()
                .register(Child::Init, Park)
                .add_exit_state(Child::Finished)
                .with_checkpoint_store(store),
        );
        let parent = Workflow::bare()
            .register(
                Parent::Start,
                SubWorkflow::new(child, Child::Init, |_| Ok(Parent::Done)).with_name("parker"),
            )
            .add_exit_state(Parent::Done)
            .with_workflow_id("p");
        let err = parent.orchestrate(Parent::Start).await.unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("suspend"),
            "expected nested suspend error, got: {err}"
        );
    }

    #[test]
    fn duplicate_checkpointed_subworkflow_names_fail_validate() {
        struct NoopChild;
        #[crate::task]
        impl Task<Child> for NoopChild {
            async fn run(&self) -> Result<Child, CanoError> {
                Ok(Child::Finished)
            }
        }
        let store = Arc::new(InMemoryCheckpointStore::new());
        let mk_child = || {
            Arc::new(
                Workflow::bare()
                    .register(Child::Init, NoopChild)
                    .add_exit_state(Child::Finished)
                    .with_checkpoint_store(store.clone()),
            )
        };
        let parent = Workflow::bare()
            .register(
                Parent::Start,
                SubWorkflow::new(mk_child(), Child::Init, |_| Ok(Parent::Done)).with_name("dup"),
            )
            .register(
                Parent::Sub,
                SubWorkflow::new(mk_child(), Child::Init, |_| Ok(Parent::Done)).with_name("dup"),
            )
            .add_exit_state(Parent::Done);
        let err = parent.validate().unwrap_err();
        assert!(
            err.to_string().contains("dup"),
            "expected duplicate subworkflow name error, got: {err}"
        );
    }
}
