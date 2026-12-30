//! The `Scheduler` builder — register workflows, then `start()` to obtain a
//! [`RunningScheduler`].

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use cron::Schedule as CronSchedule;
use tokio::time::Duration;

use crate::error::{CanoError, CanoResult};
use crate::workflow::Workflow;

use super::lease::Coordinator;
use super::{
    BackoffPolicy, FlowCell, FlowInfo, FlowRuntime, ParsedSchedule, RunningScheduler,
    SchedulerStore, Status, WorkflowFlow,
};

const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(30);

/// Scheduler builder: register workflows, then [`start`](Self::start).
///
/// **Availability:** since `0.2.0` (`scheduler` feature since `0.6.0`) · **not wasm-supported** (native only)
///
/// Every method consumes and returns the builder, so registration is one chain.
/// One scheduler can host workflows with different state (and resource) types.
/// Registration problems (a zero interval, a bad cron expression, a duplicate id,
/// a backoff override for an unknown id) are remembered and returned by `start`
/// before anything is validated or set up; the first one wins.
///
/// Without [`with_store`](Self::with_store) the scheduler keeps every flow's state in
/// memory and runs alone. With a shared [`SchedulerStore`], several processes can run
/// the same configuration and each tick of each flow runs on exactly one of them; see
/// the [module docs](crate::scheduler) and [`with_lease_ttl`](Self::with_lease_ttl).
///
/// ```rust
/// # use cano::prelude::*;
/// # use std::time::Duration;
/// # #[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// # enum Step { Start, Done }
/// # struct Noop;
/// # #[task]
/// # impl Task<Step> for Noop {
/// #     async fn run(&self) -> Result<Step, CanoError> {
/// #         Ok(Step::Done)
/// #     }
/// # }
/// # #[tokio::main]
/// # async fn main() -> CanoResult<()> {
/// let workflow = Workflow::bare().register(Step::Start, Noop).add_exit_state(Step::Done);
/// let running = Scheduler::new()
///     .every("tick", workflow.clone(), Step::Start, Duration::from_secs(60))
///     .manual("on_demand", workflow, Step::Start)
///     .with_drain_timeout(Duration::from_secs(20))
///     .start()
///     .await?;
/// running.trigger("on_demand").await?;
/// running.stop().await?;
/// # Ok(())
/// # }
/// ```
///
/// Requires the `scheduler` feature.
#[must_use]
pub struct Scheduler {
    flows: Vec<(Arc<str>, FlowRuntime)>,
    error: Option<CanoError>,
    drain_timeout: Duration,
    cancel_timeout: Duration,
    store: Option<Arc<dyn SchedulerStore>>,
    lease_ttl: Duration,
    instance_id: Arc<str>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scheduler {
    /// An empty scheduler with a 20 s drain timeout and a 5 s cancel timeout
    /// (see [`RunningScheduler::stop`]).
    pub fn new() -> Self {
        Self {
            flows: Vec::new(),
            error: None,
            drain_timeout: Duration::from_secs(20),
            cancel_timeout: Duration::from_secs(5),
            store: None,
            lease_ttl: DEFAULT_LEASE_TTL,
            instance_id: Arc::from(format!("cano-{:016x}", rand::random::<u64>())),
        }
    }

    /// Run `workflow` from `initial_state` immediately after `start`, then every
    /// `interval` (stretched by a pending backoff window). A zero interval is a
    /// configuration error.
    pub fn every<TState>(
        self,
        id: &str,
        workflow: Workflow<TState>,
        initial_state: TState,
        interval: Duration,
    ) -> Self
    where
        TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
    {
        if interval.is_zero() {
            return self.fail(CanoError::configuration(format!(
                "Flow '{id}': every() interval must be non-zero"
            )));
        }
        self.add(id, workflow, initial_state, ParsedSchedule::Every(interval))
    }

    /// Run `workflow` from `initial_state` on a cron schedule (seconds-resolution
    /// expression, as parsed by the `cron` crate).
    pub fn cron<TState>(
        self,
        id: &str,
        workflow: Workflow<TState>,
        initial_state: TState,
        expr: &str,
    ) -> Self
    where
        TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
    {
        match CronSchedule::from_str(expr) {
            Ok(parsed) => self.add(
                id,
                workflow,
                initial_state,
                ParsedSchedule::Cron(Box::new(parsed)),
            ),
            Err(e) => self.fail(CanoError::configuration(format!(
                "Invalid cron expression: {e}"
            ))),
        }
    }

    /// Run `workflow` from `initial_state` on a cron schedule evaluated in timezone `tz`.
    pub fn cron_tz<TState, Tz>(
        self,
        id: &str,
        workflow: Workflow<TState>,
        initial_state: TState,
        expr: &str,
        tz: Tz,
    ) -> Self
    where
        TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
        Tz: TimeZone + Send + Sync + 'static,
    {
        match parse_cron_tz(expr, tz) {
            Ok(schedule) => self.add(id, workflow, initial_state, schedule),
            Err(e) => self.fail(e),
        }
    }

    /// Run `workflow` from `initial_state` once at or after `run_at` (UTC).
    pub fn once_at<TState>(
        self,
        id: &str,
        workflow: Workflow<TState>,
        initial_state: TState,
        run_at: DateTime<Utc>,
    ) -> Self
    where
        TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
    {
        self.add(id, workflow, initial_state, ParsedSchedule::OnceAt(run_at))
    }

    /// Register `workflow` to run only on [`RunningScheduler::trigger`].
    pub fn manual<TState>(self, id: &str, workflow: Workflow<TState>, initial_state: TState) -> Self
    where
        TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
    {
        self.add(id, workflow, initial_state, ParsedSchedule::Manual)
    }

    /// Replace the [`BackoffPolicy`] of the already-registered flow `id`
    /// (every flow starts with [`BackoffPolicy::default`]).
    pub fn with_backoff(mut self, id: &str, policy: BackoffPolicy) -> Self {
        match self.flows.iter_mut().find(|(flow_id, _)| &**flow_id == id) {
            Some((_, flow)) => {
                *flow.policy.write() = policy;
                self
            }
            None => self.fail(CanoError::configuration(format!(
                "Flow '{id}' not found — cannot set backoff"
            ))),
        }
    }

    /// How long [`RunningScheduler::stop`] waits for in-flight runs to finish on
    /// their own before cancelling them. Default 20 s.
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// How long [`RunningScheduler::stop`] waits for cancelled runs to finish before
    /// aborting them. Default 5 s.
    pub fn with_cancel_timeout(mut self, timeout: Duration) -> Self {
        self.cancel_timeout = timeout;
        self
    }

    /// Share the flows with other scheduler instances through `store`.
    ///
    /// Run the same configuration (the same flow ids, schedules and backoff policies) in
    /// every process against one store, and each tick runs on exactly one instance:
    ///
    /// - An instance claims a flow with a compare-and-swap on its stored record before
    ///   each run, and holds a lease on the record while the run is in flight. The
    ///   record also carries the run count, last run, failure streak, backoff window and
    ///   trip state, so `every` intervals, `cron` firings, backoff and
    ///   [`Status::Tripped`](super::Status::Tripped) survive restarts and apply to the
    ///   cluster as a whole.
    /// - `every` and `cron` flows start dispatching as soon as the scheduler starts; the
    ///   record decides whether a run is due.
    /// - A run that loses its lease (this instance could not renew it for a whole TTL, or
    ///   another instance took it over) is cancelled and its outcome is not written.
    /// - If the store fails while claiming, the tick is skipped and the scheduler keeps
    ///   running; the error is logged with the `tracing` feature.
    ///
    /// Instances that share a store form one cluster, so give unrelated clusters their own
    /// table, bucket or file. Instance clocks must agree to well within the lease TTL, and
    /// instance ids must be unique (see [`with_instance_id`](Self::with_instance_id)).
    pub fn with_store(mut self, store: Arc<dyn SchedulerStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// How long a run's lease lasts without renewal. Default 30 s; a zero TTL is a
    /// configuration error returned by [`start`](Self::start).
    ///
    /// The running instance renews every third of the TTL. When an instance crashes, the
    /// flow is blocked for at most one TTL before another instance counts the lost run as
    /// a failure and takes over. Pick a TTL several times longer than the worst store
    /// latency; an instance that cannot reach the store for a whole TTL cancels the run.
    /// It only matters with [`with_store`](Self::with_store).
    pub fn with_lease_ttl(mut self, ttl: Duration) -> Self {
        self.lease_ttl = ttl;
        self
    }

    /// The name this instance writes into leases and shows to the others in
    /// [`Status::RunningElsewhere`](super::Status::RunningElsewhere). Default
    /// `cano-` plus 16 random hex digits. An empty id is a configuration error returned
    /// by [`start`](Self::start).
    ///
    /// Each [`start`](Self::start) draws a random `session` token for its leases, so a
    /// restart or a second scheduler sharing an id does not treat the other's lease as its
    /// own. Give every instance a distinct id (such as a pod or host name) to keep
    /// `RunningElsewhere { owner, .. }` statuses and logs unambiguous. It only matters with
    /// [`with_store`](Self::with_store).
    pub fn with_instance_id(mut self, id: &str) -> Self {
        self.instance_id = Arc::from(id);
        self
    }

    /// Validate every workflow and its initial state, set up every workflow's
    /// resources in registration order, and spawn the scheduling loops.
    ///
    /// With a store, every flow's shared record is read once before the loops start, so
    /// [`status`](RunningScheduler::status) shows the cluster's state (a store failure
    /// there is logged and skipped, not an error).
    ///
    /// Must be called inside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// - The first registration error (see the type docs).
    /// - [`CanoError::Configuration`]: the lease TTL is zero or the instance id is
    ///   empty.
    /// - [`CanoError::Configuration`] — a workflow failed `validate()` or
    ///   `validate_initial_state()`; nothing has been set up.
    /// - A resource setup error; the flows set up before it are torn down in
    ///   reverse order first.
    pub async fn start(self) -> CanoResult<RunningScheduler> {
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.lease_ttl.is_zero() {
            return Err(CanoError::configuration(
                "Scheduler lease TTL must be non-zero",
            ));
        }
        if self.instance_id.is_empty() {
            return Err(CanoError::configuration(
                "Scheduler instance id must not be empty",
            ));
        }
        for (_, rt) in &self.flows {
            rt.flow.validate()?;
        }
        for (idx, (_, rt)) in self.flows.iter().enumerate() {
            if let Err(e) = rt.flow.setup().await {
                for (_, prior) in self.flows[..idx].iter().rev() {
                    prior.flow.teardown().await;
                }
                return Err(e);
            }
        }
        let coordinator = self.store.map(|store| {
            Arc::new(Coordinator::new(
                store,
                Arc::clone(&self.instance_id),
                self.lease_ttl,
            ))
        });
        if let Some(coord) = &coordinator {
            coord.preload(&self.flows).await;
        }
        Ok(RunningScheduler::launch(
            self.flows,
            self.instance_id,
            coordinator,
            self.drain_timeout,
            self.cancel_timeout,
        ))
    }

    fn fail(mut self, error: CanoError) -> Self {
        self.error.get_or_insert(error);
        self
    }

    fn add<TState>(
        mut self,
        id: &str,
        workflow: Workflow<TState>,
        initial_state: TState,
        schedule: ParsedSchedule,
    ) -> Self
    where
        TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
    {
        if self.flows.iter().any(|(flow_id, _)| &**flow_id == id) {
            return self.fail(CanoError::configuration(format!(
                "Flow '{id}' already exists"
            )));
        }
        let id: Arc<str> = Arc::from(id);
        let runtime = build_flow_runtime(&id, workflow, initial_state, schedule);
        self.flows.push((id, runtime));
        self
    }
}

pub(super) fn parse_cron_tz<Tz>(expr: &str, tz: Tz) -> CanoResult<ParsedSchedule>
where
    Tz: TimeZone + Send + Sync + 'static,
{
    let parsed = CronSchedule::from_str(expr)
        .map_err(|e| CanoError::configuration(format!("Invalid cron expression: {e}")))?;
    Ok(ParsedSchedule::CronTz(Arc::new(
        move |after_utc: DateTime<Utc>| {
            let after_tz = after_utc.with_timezone(&tz);
            // `cron` returns `LocalResult::Ambiguous`'s *earlier* instant during DST
            // fall-back even when that instant is already in the past relative to
            // `after_utc`; skip any non-future instant to prevent a zero-delay hot loop.
            parsed
                .after(&after_tz)
                .map(|dt| dt.with_timezone(&Utc))
                .find(|&utc| utc > after_utc)
        },
    )))
}

pub(super) fn build_flow_runtime<TState>(
    id: &Arc<str>,
    workflow: Workflow<TState>,
    initial_state: TState,
    schedule: ParsedSchedule,
) -> FlowRuntime
where
    TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
{
    let cell = FlowCell {
        info: FlowInfo {
            id: Arc::clone(id),
            status: Status::Idle,
            run_count: 0,
            last_run: None,
            failure_streak: 0,
            next_eligible: None,
        },
        run_token: None,
        last_error: None,
        mirrored: None,
        claiming: false,
        aborted: false,
        paused: false,
        removed: false,
    };
    FlowRuntime {
        flow: Arc::new(WorkflowFlow {
            workflow,
            initial_state,
        }),
        schedule,
        policy: parking_lot::RwLock::new(BackoffPolicy::default()),
        cell: tokio::sync::watch::Sender::new(cell),
        stop: tokio_util::sync::CancellationToken::new(),
        coordinator: None,
        torn_down: std::sync::atomic::AtomicBool::new(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::test_support::*;

    async fn start_err(scheduler: Scheduler) -> CanoError {
        scheduler
            .start()
            .await
            .expect_err("start must report the registration error")
    }

    #[tokio::test]
    async fn invalid_cron_is_reported_by_start() {
        let err = start_err(Scheduler::new().cron(
            "f",
            create_test_workflow(),
            TestState::Start,
            "invalid cron",
        ))
        .await;
        assert!(matches!(err, CanoError::Configuration(_)));
        assert!(err.to_string().contains("Invalid cron expression"), "{err}");
    }

    #[tokio::test]
    async fn zero_interval_is_reported_by_start() {
        let err = start_err(Scheduler::new().every(
            "f",
            create_test_workflow(),
            TestState::Start,
            Duration::ZERO,
        ))
        .await;
        assert!(
            err.to_string().contains("interval must be non-zero"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn duplicate_id_is_reported_by_start() {
        let err = start_err(
            Scheduler::new()
                .manual("f", create_test_workflow(), TestState::Start)
                .manual("f", create_test_workflow(), TestState::Start),
        )
        .await;
        assert!(err.to_string().contains("Flow 'f' already exists"), "{err}");
    }

    #[tokio::test]
    async fn backoff_for_unknown_id_is_reported_by_start() {
        let err = start_err(Scheduler::new().with_backoff("ghost", BackoffPolicy::default())).await;
        assert!(err.to_string().contains("Flow 'ghost' not found"), "{err}");
    }

    #[tokio::test]
    async fn first_registration_error_wins() {
        let err = start_err(
            Scheduler::new()
                .cron("a", create_test_workflow(), TestState::Start, "nope")
                .manual("b", create_test_workflow(), TestState::Start)
                .manual("b", create_test_workflow(), TestState::Start),
        )
        .await;
        assert!(err.to_string().contains("Invalid cron expression"), "{err}");
    }

    #[test]
    fn parse_cron_tz_dst_fallback_advances_past_repeated_hour() {
        use chrono::{FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};

        // Custom TimeZone with a fall-back transition at 2026-11-01 06:00:00Z:
        // local 01:00..02:00 is ambiguous between -04:00 (earliest) and -05:00 (latest).
        #[derive(Clone, Debug)]
        struct FallBackTz;
        impl TimeZone for FallBackTz {
            type Offset = FixedOffset;
            fn from_offset(offset: &Self::Offset) -> Self {
                let _ = offset;
                Self
            }
            fn offset_from_local_date(&self, _local: &NaiveDate) -> LocalResult<Self::Offset> {
                LocalResult::Single(FixedOffset::west_opt(5 * 3600).unwrap())
            }
            fn offset_from_local_datetime(
                &self,
                local: &NaiveDateTime,
            ) -> LocalResult<Self::Offset> {
                let start = NaiveDate::from_ymd_opt(2026, 11, 1)
                    .unwrap()
                    .and_hms_opt(1, 0, 0)
                    .unwrap();
                let end = NaiveDate::from_ymd_opt(2026, 11, 1)
                    .unwrap()
                    .and_hms_opt(2, 0, 0)
                    .unwrap();
                if *local >= start && *local < end {
                    LocalResult::Ambiguous(
                        FixedOffset::west_opt(4 * 3600).unwrap(),
                        FixedOffset::west_opt(5 * 3600).unwrap(),
                    )
                } else if *local < start {
                    LocalResult::Single(FixedOffset::west_opt(4 * 3600).unwrap())
                } else {
                    LocalResult::Single(FixedOffset::west_opt(5 * 3600).unwrap())
                }
            }
            fn offset_from_utc_date(&self, _utc: &NaiveDate) -> Self::Offset {
                FixedOffset::west_opt(5 * 3600).unwrap()
            }
            fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
                let cut = NaiveDate::from_ymd_opt(2026, 11, 1)
                    .unwrap()
                    .and_hms_opt(6, 0, 0)
                    .unwrap();
                if *utc < cut {
                    FixedOffset::west_opt(4 * 3600).unwrap()
                } else {
                    FixedOffset::west_opt(5 * 3600).unwrap()
                }
            }
        }

        let ParsedSchedule::CronTz(next_fn) = parse_cron_tz("0 30 1 * * *", FallBackTz).unwrap()
        else {
            panic!("expected CronTz");
        };
        // 06:15Z is 01:15 (-05:00) during the repeated hour; `parse_cron_tz` must skip
        // any non-future instant and return the strictly future firing (2026-11-01 06:30Z).
        let after = Utc.with_ymd_and_hms(2026, 11, 1, 6, 15, 0).unwrap();
        let next = next_fn(after).expect("must find strictly future occurrence");
        assert!(next > after, "next {next} must be strictly after {after}");
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 11, 1, 6, 30, 0).unwrap());
    }
}
