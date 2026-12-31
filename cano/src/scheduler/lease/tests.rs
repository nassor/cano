//! Several scheduler instances over one store: exactly-once ticks, leases, restarts.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use tokio::time::sleep;

use super::{Due, FlowRecord, FlowState, Lease};
use crate::error::CanoError;
use crate::scheduler::test_support::TestState;
use crate::scheduler::{
    BackoffPolicy, CasOutcome, RunningScheduler, Scheduler, SchedulerStore, Status, VersionedRecord,
};
use crate::task;
use crate::task::Task;
use crate::testing::InMemorySchedulerStore;
use crate::workflow::Workflow;

/// A task that counts its runs, flags overlapping runs, and sleeps (so it is also a
/// cancellation point) before it succeeds or fails. Clones share the counters.
#[derive(Clone)]
struct Probe {
    runs: Arc<AtomicU32>,
    active: Arc<AtomicBool>,
    overlapped: Arc<AtomicBool>,
    duration: Duration,
    fail: bool,
}

impl Probe {
    fn new(duration: Duration) -> Self {
        Self {
            runs: Arc::new(AtomicU32::new(0)),
            active: Arc::new(AtomicBool::new(false)),
            overlapped: Arc::new(AtomicBool::new(false)),
            duration,
            fail: false,
        }
    }

    fn failing(duration: Duration) -> Self {
        Self {
            fail: true,
            ..Self::new(duration)
        }
    }

    fn runs(&self) -> u32 {
        self.runs.load(Ordering::SeqCst)
    }

    fn workflow(&self) -> Workflow<TestState> {
        Workflow::bare()
            .register(TestState::Start, self.clone())
            .add_exit_state(TestState::Complete)
            .add_exit_state(TestState::Error)
    }
}

#[task]
impl Task<TestState> for Probe {
    // One attempt per dispatch: the scheduler's policy is the only retry layer.
    fn config(&self) -> crate::task::TaskConfig {
        crate::task::TaskConfig::new()
    }

    async fn run(&self) -> Result<TestState, CanoError> {
        if self.active.swap(true, Ordering::SeqCst) {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        self.runs.fetch_add(1, Ordering::SeqCst);
        sleep(self.duration).await;
        self.active.store(false, Ordering::SeqCst);
        if self.fail {
            Err(CanoError::task_execution("boom"))
        } else {
            Ok(TestState::Complete)
        }
    }
}

/// An [`InMemorySchedulerStore`] with faults a test switches on and off while the
/// scheduler runs. Every check happens before the inner call, so a faulted call
/// never reaches the records.
#[derive(Default)]
struct FaultyStore {
    inner: InMemorySchedulerStore,
    /// Total store calls attempted.
    calls: AtomicU32,
    /// Calls currently parked inside `stall` or `swap_delay_ms`.
    in_flight: AtomicU32,
    /// Every call fails.
    down: AtomicBool,
    /// The next `n` calls fail.
    fail_next: AtomicU32,
    /// Every call hangs forever.
    stall: AtomicBool,
    /// Every call panics.
    panic: AtomicBool,
    /// Every swap reports a conflict without writing.
    conflict: AtomicBool,
    /// Every swap waits this many milliseconds first.
    swap_delay_ms: AtomicU64,
}

struct InFlight<'a>(&'a AtomicU32);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FaultyStore {
    async fn gate(&self) -> Result<(), CanoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(!self.panic.load(Ordering::SeqCst), "store bug");
        if self.stall.load(Ordering::SeqCst) {
            let _held = InFlight(&self.in_flight);
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        let consumed = self
            .fail_next
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if consumed || self.down.load(Ordering::SeqCst) {
            return Err(CanoError::scheduler_store("store is down"));
        }
        Ok(())
    }
}

#[crate::scheduler_store]
impl SchedulerStore for FaultyStore {
    async fn load(&self, flow_id: &str) -> Result<Option<VersionedRecord>, CanoError> {
        self.gate().await?;
        self.inner.load(flow_id).await
    }

    async fn compare_and_swap(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<CasOutcome, CanoError> {
        self.gate().await?;
        let delay = self.swap_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            let _held = InFlight(&self.in_flight);
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            sleep(Duration::from_millis(delay)).await;
        }
        if self.conflict.load(Ordering::SeqCst) {
            return Ok(CasOutcome::Conflict);
        }
        self.inner.compare_and_swap(flow_id, expected, value).await
    }

    async fn remove(&self, flow_id: &str) -> Result<(), CanoError> {
        self.gate().await?;
        self.inner.remove(flow_id).await
    }
}

fn faulty() -> Arc<FaultyStore> {
    Arc::new(FaultyStore::default())
}

fn store() -> Arc<InMemorySchedulerStore> {
    Arc::new(InMemorySchedulerStore::new())
}

/// An instance of `Scheduler` named `id` on `store`, to be given flows.
fn instance(store: &Arc<InMemorySchedulerStore>, id: &str) -> Scheduler {
    on(Arc::clone(store) as Arc<dyn SchedulerStore>, id)
}

fn on(store: Arc<dyn SchedulerStore>, id: &str) -> Scheduler {
    Scheduler::new().with_store(store).with_instance_id(id)
}

fn record(store: &InMemorySchedulerStore, flow_id: &str) -> FlowRecord {
    let stored = store.record(flow_id).expect("record must exist");
    FlowRecord::decode(flow_id, &stored.value).unwrap()
}

/// Write `record` as the first record of `flow_id`.
async fn seed(store: &InMemorySchedulerStore, flow_id: &str, record: &FlowRecord) {
    let bytes = serde_json::to_vec(record).unwrap();
    let outcome = store.compare_and_swap(flow_id, None, bytes).await.unwrap();
    assert!(matches!(outcome, CasOutcome::Written(_)));
}

/// Poll `cond` every 10 ms; `true` as soon as it holds, `false` after `budget`.
async fn wait_until(budget: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + budget;
    while !cond() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(10)).await;
    }
    true
}

async fn wait_for_status(
    running: &RunningScheduler,
    id: &str,
    budget: Duration,
    pred: impl Fn(&Status) -> bool,
) -> bool {
    wait_until(budget, || pred(&running.status(id).unwrap().status)).await
}

#[tokio::test(flavor = "multi_thread")]
async fn two_instances_share_an_every_flow() {
    let store = store();
    let probe = Probe::new(Duration::from_millis(20));
    let interval = Duration::from_millis(100);
    let a = instance(&store, "a")
        .every("f", probe.workflow(), TestState::Start, interval)
        .start()
        .await
        .unwrap();
    let b = instance(&store, "b")
        .every("f", probe.workflow(), TestState::Start, interval)
        .start()
        .await
        .unwrap();

    sleep(Duration::from_secs(1)).await;
    a.stop().await.unwrap();
    b.stop().await.unwrap();

    let runs = probe.runs();
    assert!(
        !probe.overlapped.load(Ordering::SeqCst),
        "two instances ran the flow at once"
    );
    assert_eq!(
        u64::from(runs),
        record(&store, "f").run_count,
        "every claimed run executed exactly once"
    );
    // One run per interval across both instances (two per interval would be ~20).
    assert!((6..=12).contains(&runs), "runs: {runs}");
    assert!(
        record(&store, "f").lease.is_none(),
        "lease released on stop"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_longer_than_the_interval_is_never_joined_by_another_instance() {
    let store = store();
    // Always due again by the time it ends, so the idle instance keeps trying.
    let probe = Probe::new(Duration::from_millis(150));
    let interval = Duration::from_millis(100);
    let a = instance(&store, "a")
        .every("f", probe.workflow(), TestState::Start, interval)
        .start()
        .await
        .unwrap();
    let b = instance(&store, "b")
        .every("f", probe.workflow(), TestState::Start, interval)
        .start()
        .await
        .unwrap();

    sleep(Duration::from_millis(1200)).await;
    a.stop().await.unwrap();
    b.stop().await.unwrap();

    assert!(
        !probe.overlapped.load(Ordering::SeqCst),
        "the lease must keep the second instance out while a run is in flight"
    );
    let runs = probe.runs();
    assert_eq!(u64::from(runs), record(&store, "f").run_count);
    assert!((4..=9).contains(&runs), "runs: {runs}");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_instances_run_each_cron_firing_once() {
    let store = store();
    let probe = Probe::new(Duration::from_millis(20));
    let started = Utc::now();
    let a = instance(&store, "a")
        .cron("f", probe.workflow(), TestState::Start, "*/1 * * * * *")
        .start()
        .await
        .unwrap();
    let b = instance(&store, "b")
        .cron("f", probe.workflow(), TestState::Start, "*/1 * * * * *")
        .start()
        .await
        .unwrap();

    sleep(Duration::from_millis(3100)).await;
    a.stop().await.unwrap();
    b.stop().await.unwrap();

    let runs = probe.runs();
    let rec = record(&store, "f");
    assert!(!probe.overlapped.load(Ordering::SeqCst));
    assert_eq!(u64::from(runs), rec.run_count);
    // Three firings fit in the window; one run per firing, not one per instance.
    assert!((2..=4).contains(&runs), "runs: {runs}");
    assert!(
        rec.last_tick.is_some_and(|tick| tick > started),
        "the claimed firing is recorded: {:?}",
        rec.last_tick
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn trigger_is_refused_while_another_instance_runs_the_flow() {
    let store = store();
    let probe = Probe::new(Duration::from_secs(3));
    let ttl = Duration::from_millis(300);
    let a = instance(&store, "inst-a")
        .manual("f", probe.workflow(), TestState::Start)
        .with_lease_ttl(ttl)
        .start()
        .await
        .unwrap();
    let b = instance(&store, "inst-b")
        .manual("f", probe.workflow(), TestState::Start)
        .with_lease_ttl(ttl)
        .start()
        .await
        .unwrap();
    assert_eq!(a.instance_id(), "inst-a");

    a.trigger("f").await.unwrap();
    // Past two TTLs: only a renewed lease still blocks b.
    sleep(ttl * 2 + Duration::from_millis(100)).await;

    let err = b.trigger("f").await.expect_err("a holds the lease");
    assert_eq!(err.category(), "workflow");
    assert!(err.to_string().contains("inst-a"), "{err}");
    let info = b.status("f").unwrap();
    assert!(
        matches!(&info.status, Status::RunningElsewhere { owner, .. } if &**owner == "inst-a"),
        "{:?}",
        info.status
    );
    assert_eq!(probe.runs(), 1);

    a.cancel_flow("f").unwrap();
    let done = a.wait_idle("f").await.unwrap();
    assert_eq!(done.status, Status::Idle);
    assert!(record(&store, "f").lease.is_none());
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_lease_cancels_the_run_and_keeps_the_new_owners_record() {
    let store = store();
    let probe = Probe::new(Duration::from_secs(5));
    let a = instance(&store, "a")
        .manual("f", probe.workflow(), TestState::Start)
        .with_lease_ttl(Duration::from_millis(300))
        .start()
        .await
        .unwrap();
    a.trigger("f").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || probe.runs() == 1).await);

    // Another instance takes the record over (e.g. after a long stall of `a`).
    let mut stolen = None;
    for _ in 0..5 {
        let current = store.record("f").unwrap();
        let mut rec = FlowRecord::decode("f", &current.value).unwrap();
        assert_eq!(rec.lease.as_ref().unwrap().owner, "a");
        rec.lease = Some(Lease {
            owner: "thief".into(),
            session: 99,
            id: 1,
            expires_at: Utc::now() + chrono::Duration::seconds(60),
            prev_run_count: None,
            prev_last_run: None,
            prev_last_tick: None,
            claimed_once_at: None,
        });
        rec.written_by = "thief".into();
        let bytes = serde_json::to_vec(&rec).unwrap();
        // `a` renews every 100 ms and may win the race for this version; retry.
        if let CasOutcome::Written(_) = store
            .compare_and_swap("f", Some(current.version), bytes.clone())
            .await
            .unwrap()
        {
            stolen = Some(bytes);
            break;
        }
    }
    let stolen = stolen.expect("the swap must land within a few tries");

    let info = tokio::time::timeout(Duration::from_secs(3), a.wait_idle("f"))
        .await
        .expect("the run must end once its lease is lost")
        .unwrap();
    assert_ne!(info.status, Status::Running);
    assert!(
        matches!(&info.status, Status::RunningElsewhere { owner, .. } if &**owner == "thief"),
        "{:?}",
        info.status
    );
    assert_eq!(
        store.record("f").unwrap().value,
        stolen,
        "the run that lost its lease must not write its outcome"
    );
    a.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_foreign_lease_counts_as_a_failure() {
    let store = store();
    let now = Utc::now();
    seed(
        &store,
        "f",
        &FlowRecord {
            run_count: 1,
            last_run: Some(now - chrono::Duration::seconds(60)),
            lease: Some(Lease {
                owner: "ghost".into(),
                session: 99,
                id: 1,
                expires_at: now - chrono::Duration::seconds(10),
                prev_run_count: None,
                prev_last_run: None,
                prev_last_tick: None,
                claimed_once_at: None,
            }),
            written_by: "ghost".into(),
            written_at: now - chrono::Duration::seconds(60),
            ..FlowRecord::default()
        },
    )
    .await;

    let probe = Probe::new(Duration::from_millis(10));
    let running = instance(&store, "a")
        .every(
            "f",
            probe.workflow(),
            TestState::Start,
            Duration::from_millis(50),
        )
        .with_backoff("f", BackoffPolicy::with_trip(1))
        .start()
        .await
        .unwrap();

    assert!(
        wait_for_status(&running, "f", Duration::from_secs(2), |s| matches!(
            s,
            Status::Tripped { .. }
        ))
        .await,
        "{:?}",
        running.status("f")
    );
    sleep(Duration::from_millis(200)).await;
    assert_eq!(probe.runs(), 0, "a tripped flow must not run");
    let rec = record(&store, "f");
    assert_eq!(rec.state, FlowState::Tripped);
    assert_eq!(rec.failure_streak, 1);
    assert!(rec.lease.is_none());
    assert!(
        rec.last_error
            .as_deref()
            .is_some_and(|e| e.contains("lease expired") && e.contains("ghost")),
        "{:?}",
        rec.last_error
    );
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tripped_flow_stays_tripped_across_restarts_until_reset() {
    let store = store();
    let failing = Probe::failing(Duration::from_millis(10));
    let first = instance(&store, "one")
        .every(
            "f",
            failing.workflow(),
            TestState::Start,
            Duration::from_millis(50),
        )
        .with_backoff("f", BackoffPolicy::with_trip(1))
        .start()
        .await
        .unwrap();
    assert!(
        wait_for_status(&first, "f", Duration::from_secs(3), |s| matches!(
            s,
            Status::Tripped { .. }
        ))
        .await
    );
    first.stop().await.unwrap();
    assert_eq!(record(&store, "f").state, FlowState::Tripped);
    assert_eq!(failing.runs(), 1);

    let probe = Probe::new(Duration::from_millis(10));
    let second = instance(&store, "two")
        .every(
            "f",
            probe.workflow(),
            TestState::Start,
            Duration::from_millis(50),
        )
        .with_backoff("f", BackoffPolicy::with_trip(1))
        .start()
        .await
        .unwrap();
    assert!(
        matches!(second.status("f").unwrap().status, Status::Tripped { .. }),
        "a restarted instance starts from the shared state"
    );
    sleep(Duration::from_millis(300)).await;
    assert_eq!(probe.runs(), 0, "a tripped flow must not dispatch");

    second.reset_flow("f").await.unwrap();
    let rec = record(&store, "f");
    assert_eq!(rec.failure_streak, 0);
    assert_eq!(rec.state, FlowState::Idle);
    assert!(rec.next_eligible.is_none());
    assert!(
        wait_until(Duration::from_secs(3), || probe.runs() >= 1).await,
        "the flow runs again after the reset"
    );
    second.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_does_not_rerun_an_every_flow_within_its_interval() {
    let store = store();
    let probe = Probe::new(Duration::from_millis(10));
    let interval = Duration::from_secs(1);
    let first = instance(&store, "one")
        .every("f", probe.workflow(), TestState::Start, interval)
        .start()
        .await
        .unwrap();
    assert!(wait_until(Duration::from_secs(2), || probe.runs() == 1).await);
    first.stop().await.unwrap();

    let second = instance(&store, "two")
        .every("f", probe.workflow(), TestState::Start, interval)
        .start()
        .await
        .unwrap();
    sleep(Duration::from_millis(400)).await;
    assert_eq!(probe.runs(), 1, "the interval has not elapsed");

    assert!(
        wait_until(Duration::from_secs(3), || probe.runs() == 2).await,
        "the flow is due again once the interval elapsed"
    );
    second.stop().await.unwrap();
    assert_eq!(record(&store, "f").run_count, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_store_skips_ticks_without_stopping_the_scheduler() {
    let probe = Probe::new(Duration::from_millis(10));
    let store = faulty();
    store.down.store(true, Ordering::SeqCst);
    let running = Scheduler::new()
        .every(
            "f",
            probe.workflow(),
            TestState::Start,
            Duration::from_millis(50),
        )
        .manual("m", probe.workflow(), TestState::Start)
        .with_store(store)
        .start()
        .await
        .expect("an unreachable store must not fail start");

    sleep(Duration::from_millis(300)).await;
    assert_eq!(probe.runs(), 0, "no claim, no run");
    assert_eq!(running.status("f").unwrap().status, Status::Idle);

    let err = running.trigger("m").await.expect_err("the claim fails");
    assert_eq!(err.category(), "scheduler_store");
    assert_eq!(
        running.wait_idle("m").await.unwrap().status,
        Status::Idle,
        "a failed claim must not strand the flow in Running"
    );
    let err = running.reset_flow("m").await.expect_err("the reset fails");
    assert_eq!(err.category(), "scheduler_store");

    running.stop().await.unwrap();
}

#[tokio::test]
async fn zero_ttl_and_empty_instance_id_are_configuration_errors() {
    let probe = Probe::new(Duration::from_millis(1));
    let err = instance(&store(), "a")
        .manual("f", probe.workflow(), TestState::Start)
        .with_lease_ttl(Duration::ZERO)
        .start()
        .await
        .expect_err("a zero TTL must be rejected");
    assert!(matches!(err, CanoError::Configuration(_)), "{err}");

    let err = instance(&store(), "a")
        .manual("f", probe.workflow(), TestState::Start)
        .with_instance_id("")
        .start()
        .await
        .expect_err("an empty instance id must be rejected");
    assert!(matches!(err, CanoError::Configuration(_)), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_is_recorded_in_the_shared_record() {
    let store = store();
    let probe = Probe::failing(Duration::from_millis(5));
    let running = instance(&store, "a")
        .manual("f", probe.workflow(), TestState::Start)
        .start()
        .await
        .unwrap();

    running.trigger("f").await.unwrap();
    let info = running.wait_idle("f").await.unwrap();
    assert!(
        matches!(&info.status, Status::Backoff { streak: 1, .. }),
        "{:?}",
        info.status
    );
    let rec = record(&store, "f");
    assert_eq!(rec.state, FlowState::Backoff);
    assert_eq!(rec.failure_streak, 1);
    assert_eq!(rec.run_count, 1);
    assert!(rec.next_eligible.is_some());
    assert!(rec.lease.is_none());
    assert!(rec.last_error.is_some());
    running.stop().await.unwrap();
}

/// A manual flow `f` on instance `id` of `store`, with lease `ttl`.
async fn manual_on(
    store: &Arc<FaultyStore>,
    id: &str,
    probe: &Probe,
    ttl: Duration,
) -> RunningScheduler {
    on(Arc::clone(store) as Arc<dyn SchedulerStore>, id)
        .manual("f", probe.workflow(), TestState::Start)
        .with_lease_ttl(ttl)
        .start()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_outage_longer_than_the_ttl_cancels_the_run_and_the_next_owner_counts_it() {
    let store = faulty();
    let ttl = Duration::from_millis(300);
    let probe = Probe::new(Duration::from_secs(5));
    let a = manual_on(&store, "a", &probe, ttl).await;
    a.trigger("f").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || probe.runs() == 1).await);

    store.down.store(true, Ordering::SeqCst);
    let info = tokio::time::timeout(Duration::from_secs(3), a.wait_idle("f"))
        .await
        .expect("renewals failing for a whole TTL must cancel the run")
        .unwrap();
    assert_eq!(info.status, Status::Idle);
    let rec = record(&store.inner, "f");
    assert_eq!(rec.lease.as_ref().map(|l| l.owner.as_str()), Some("a"));
    assert_eq!(
        rec.failure_streak, 0,
        "nothing is written while the store is down"
    );

    store.down.store(false, Ordering::SeqCst);
    let next = Probe::new(Duration::from_millis(500));
    let b = manual_on(&store, "b", &next, ttl).await;
    b.trigger("f").await.expect("the expired lease is free");
    let rec = record(&store.inner, "f");
    assert_eq!(rec.lease.as_ref().map(|l| l.owner.as_str()), Some("b"));
    assert_eq!(rec.failure_streak, 1, "the lost run counts as a failure");
    assert!(
        rec.last_error
            .as_deref()
            .is_some_and(|e| e.contains("lease expired") && e.contains("'a'")),
        "{:?}",
        rec.last_error
    );
    assert_eq!(b.wait_idle("f").await.unwrap().status, Status::Completed);
    assert_eq!(probe.runs(), 1);
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_store_cannot_keep_a_flow_running_or_a_trigger_waiting() {
    let store = faulty();
    let ttl = Duration::from_millis(300);
    let probe = Probe::new(Duration::from_secs(5));
    let a = manual_on(&store, "a", &probe, ttl).await;
    a.trigger("f").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || probe.runs() == 1).await);

    store.stall.store(true, Ordering::SeqCst);
    let info = tokio::time::timeout(Duration::from_secs(3), a.wait_idle("f"))
        .await
        .expect("a store that never answers must not hold the run past its lease")
        .unwrap();
    assert_eq!(info.status, Status::Idle);

    let err = tokio::time::timeout(Duration::from_secs(3), a.trigger("f"))
        .await
        .expect("a claim against a hung store must end")
        .expect_err("the claim cannot succeed");
    assert_eq!(err.category(), "scheduler_store", "{err}");
    assert_ne!(a.status("f").unwrap().status, Status::Running);

    store.stall.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(3), a.stop())
        .await
        .expect("stop must not wait on the hung calls")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_retries_store_errors_and_writes_the_outcome() {
    let store = faulty();
    // Long enough that no renewal runs during the 100 ms run.
    let ttl = Duration::from_secs(10);
    let probe = Probe::new(Duration::from_millis(100));
    let a = manual_on(&store, "a", &probe, ttl).await;
    a.trigger("f").await.unwrap();
    store.fail_next.store(2, Ordering::SeqCst);

    let info = tokio::time::timeout(Duration::from_secs(3), a.wait_idle("f"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.status, Status::Completed);
    assert_eq!(store.fail_next.load(Ordering::SeqCst), 0);
    let rec = record(&store.inner, "f");
    assert_eq!(rec.state, FlowState::Completed);
    assert!(rec.lease.is_none());
    assert_eq!(rec.run_count, 1);
    a.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_gives_up_keeps_others_out_until_its_owner_claims_again() {
    let store = faulty();
    let ttl = Duration::from_secs(10);
    let probe = Probe::new(Duration::from_millis(50));
    let a = manual_on(&store, "a", &probe, ttl).await;
    let b = manual_on(&store, "b", &probe, ttl).await;
    a.trigger("f").await.unwrap();
    // The first attempt and every retry of the release fail.
    store.fail_next.store(4, Ordering::SeqCst);

    let info = tokio::time::timeout(Duration::from_secs(3), a.wait_idle("f"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.status, Status::Idle);
    assert_eq!(store.fail_next.load(Ordering::SeqCst), 0);
    let rec = record(&store.inner, "f");
    assert_eq!(
        rec.lease.as_ref().map(|l| l.owner.as_str()),
        Some("a"),
        "an unreleased lease stays until it expires"
    );

    let err = b.trigger("f").await.expect_err("a still holds the lease");
    assert!(err.to_string().contains("'a'"), "{err}");

    a.trigger("f")
        .await
        .expect("the owner takes its own stale lease back");
    let rec = record(&store.inner, "f");
    assert_eq!(rec.run_count, 2);
    assert_eq!(
        rec.failure_streak, 1,
        "an unreleased abandoned lease counts as a failure when re-claimed"
    );
    assert_eq!(a.wait_idle("f").await.unwrap().status, Status::Completed);
    assert_eq!(probe.runs(), 2);
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_on_another_instance_does_not_cost_the_running_instance_its_lease() {
    let store = faulty();
    let now = Utc::now();
    let backoff = FlowRecord {
        failure_streak: 2,
        state: FlowState::Backoff,
        next_eligible: Some(now + chrono::Duration::seconds(60)),
        last_error: Some("earlier".into()),
        written_by: "seed".into(),
        written_at: now,
        ..FlowRecord::default()
    };
    let bytes = serde_json::to_vec(&backoff).unwrap();
    store
        .inner
        .compare_and_swap("f", None, bytes)
        .await
        .unwrap();

    // Renewals every 100 ms, so several of them meet the reset's new version.
    let ttl = Duration::from_millis(300);
    let probe = Probe::new(Duration::from_millis(800));
    let a = manual_on(&store, "a", &probe, ttl).await;
    let b = manual_on(&store, "b", &probe, ttl).await;
    a.trigger("f").await.expect("a trigger bypasses backoff");
    sleep(Duration::from_millis(50)).await;
    b.reset_flow("f").await.unwrap();

    let rec = record(&store.inner, "f");
    assert_eq!(rec.failure_streak, 0);
    assert_eq!(rec.lease.as_ref().map(|l| l.owner.as_str()), Some("a"));

    let info = tokio::time::timeout(Duration::from_secs(3), a.wait_idle("f"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        info.status,
        Status::Completed,
        "the run must finish, not be cancelled as a lost lease"
    );
    let rec = record(&store.inner, "f");
    assert_eq!(rec.state, FlowState::Completed);
    assert!(rec.lease.is_none());
    assert_eq!(probe.runs(), 1);
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_triggers_on_several_instances_start_one_run() {
    let store = faulty();
    let probe = Probe::new(Duration::from_millis(300));
    let mut instances = Vec::new();
    for i in 0..5 {
        instances.push(manual_on(&store, &format!("i{i}"), &probe, Duration::from_secs(10)).await);
    }

    let results = futures_util::future::join_all(instances.iter().map(|s| s.trigger("f"))).await;
    let won: Vec<usize> = (0..results.len()).filter(|&i| results[i].is_ok()).collect();
    assert_eq!(won.len(), 1, "{results:?}");
    for error in results.iter().filter_map(|r| r.as_ref().err()) {
        assert!(
            error.to_string().contains("already running on instance"),
            "{error}"
        );
    }

    let winner = &instances[won[0]];
    assert_eq!(
        winner.wait_idle("f").await.unwrap().status,
        Status::Completed
    );
    assert_eq!(probe.runs(), 1);
    assert!(!probe.overlapped.load(Ordering::SeqCst));
    assert_eq!(record(&store.inner, "f").run_count, 1);
    for s in &instances {
        s.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_store_fails_the_trigger_without_stranding_the_flow() {
    let store = faulty();
    let probe = Probe::new(Duration::from_millis(10));
    let a = manual_on(&store, "a", &probe, Duration::from_secs(10)).await;

    store.panic.store(true, Ordering::SeqCst);
    let err = a.trigger("f").await.expect_err("the claim panicked");
    assert_eq!(err.category(), "scheduler_store");
    assert!(err.to_string().contains("panicked"), "{err}");
    assert_eq!(a.status("f").unwrap().status, Status::Idle);

    store.panic.store(false, Ordering::SeqCst);
    a.trigger("f").await.expect("the flow is still usable");
    assert_eq!(a.wait_idle("f").await.unwrap().status, Status::Completed);
    a.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_record_is_reported_and_never_overwritten() {
    let store = faulty();
    store
        .inner
        .compare_and_swap("f", None, b"not a record".to_vec())
        .await
        .unwrap();
    let probe = Probe::new(Duration::from_millis(10));
    let a = manual_on(&store, "a", &probe, Duration::from_secs(10)).await;

    let err = a.trigger("f").await.expect_err("the record is unreadable");
    assert_eq!(err.category(), "scheduler_store");
    assert!(err.to_string().contains("undecodable"), "{err}");
    let err = a
        .reset_flow("f")
        .await
        .expect_err("the record is unreadable");
    assert_eq!(err.category(), "scheduler_store");
    assert_eq!(probe.runs(), 0);
    assert_eq!(store.inner.record("f").unwrap().value, b"not a record");
    a.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_conflicts_end_the_claim_with_an_error() {
    let store = faulty();
    store.conflict.store(true, Ordering::SeqCst);
    let probe = Probe::new(Duration::from_millis(10));
    let a = manual_on(&store, "a", &probe, Duration::from_secs(10)).await;

    let err = a.trigger("f").await.expect_err("every swap conflicts");
    assert_eq!(err.category(), "scheduler_store");
    assert!(err.to_string().contains("compare-and-swap races"), "{err}");
    assert_eq!(a.status("f").unwrap().status, Status::Idle);
    assert_eq!(probe.runs(), 0);
    a.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_a_claim_hands_the_lease_back() {
    let store = faulty();
    store.swap_delay_ms.store(300, Ordering::SeqCst);
    let probe = Probe::new(Duration::from_millis(10));
    let a = manual_on(&store, "a", &probe, Duration::from_secs(10)).await;

    let trigger = tokio::spawn({
        let a = a.clone();
        async move { a.trigger("f").await }
    });
    sleep(Duration::from_millis(100)).await;
    a.stop().await.unwrap();

    let err = trigger
        .await
        .unwrap()
        .expect_err("the scheduler stopped mid-claim");
    assert!(err.to_string().contains("stopping or stopped"), "{err}");
    assert_eq!(probe.runs(), 0);
    let rec = record(&store.inner, "f");
    assert!(rec.lease.is_none(), "the claimed lease is released");
    assert_eq!(rec.state, FlowState::Idle);
    assert_eq!(rec.failure_streak, 0, "an abandoned claim is not a failure");
    assert_eq!(a.status("f").unwrap().status, Status::Idle);
}

#[test]
fn a_backoff_window_holds_scheduled_ticks_but_not_a_trigger() {
    let now = Utc::now();
    let hour_ago = now - chrono::Duration::hours(1);
    let rec = FlowRecord {
        last_run: Some(hour_ago),
        last_tick: Some(hour_ago),
        next_eligible: Some(now + chrono::Duration::seconds(60)),
        ..FlowRecord::default()
    };
    assert!(!Due::Every(Duration::from_secs(1)).is_due(&rec, now));
    assert!(!Due::Cron(now).is_due(&rec, now));
    assert!(Due::Trigger.is_due(&rec, now));

    let after = now + chrono::Duration::seconds(61);
    assert!(Due::Every(Duration::from_secs(1)).is_due(&rec, after));
    assert!(Due::Cron(after).is_due(&rec, after));
}

#[test]
fn a_cron_firing_is_due_once_and_never_after_a_later_one() {
    let tick = Utc::now();
    let rec = FlowRecord {
        last_tick: Some(tick),
        ..FlowRecord::default()
    };
    let second = chrono::Duration::seconds(1);
    assert!(!Due::Cron(tick).is_due(&rec, tick), "the same firing twice");
    assert!(
        !Due::Cron(tick - second).is_due(&rec, tick),
        "an instance with a lagging clock must not run an older firing"
    );
    assert!(Due::Cron(tick + second).is_due(&rec, tick + second));
    assert!(
        !Due::Cron(tick + second * 600).is_due(&rec, tick),
        "a fast-clock node must not claim a future cron firing before server now"
    );
}

#[test]
fn records_written_by_other_versions_decode() {
    let rec = FlowRecord::decode(
        "f",
        br#"{"run_count":3,"state":"tripped","failure_streak":4,"added_later":{"x":1}}"#,
    )
    .expect("missing fields default and unknown fields are ignored");
    assert_eq!(rec.run_count, 3);
    assert_eq!(rec.state, FlowState::Tripped);
    assert_eq!(rec.failure_streak, 4);
    assert!(rec.lease.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_outage_after_a_completed_run_waits_the_interval_instead_of_busy_polling() {
    let store = faulty();
    let probe = Probe::new(Duration::from_millis(5));
    let interval = Duration::from_millis(800);
    let running = on(Arc::clone(&store) as Arc<dyn SchedulerStore>, "a")
        .every("f", probe.workflow(), TestState::Start, interval)
        .start()
        .await
        .unwrap();

    // First run completes and stamps `last_run`, so `last_run + interval` will be in
    // the past when the next tick meets the outage.
    assert!(
        wait_for_status(&running, "f", Duration::from_secs(2), |s| {
            *s == Status::Completed
        })
        .await
    );
    store.calls.store(0, Ordering::SeqCst);
    store.down.store(true, Ordering::SeqCst);

    // Wait for the due tick at `t0 + interval` to hit the failing store once.
    assert!(
        wait_until(Duration::from_secs(3), || store
            .calls
            .load(Ordering::SeqCst)
            >= 1)
        .await
    );
    let after_failed_tick = store.calls.load(Ordering::SeqCst);

    // For the next 300 ms (30x `MIN_POLL`, well inside `interval`), the loop must stay
    // asleep instead of hammering the failing store every 10 ms.
    sleep(Duration::from_millis(300)).await;
    assert_eq!(
        store.calls.load(Ordering::SeqCst),
        after_failed_tick,
        "an outage after a completed run must back off for the full interval"
    );
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_outage_after_an_expired_foreign_lease_does_not_busy_poll() {
    let store = faulty();
    let now = Utc::now();
    let foreign = FlowRecord {
        run_count: 1,
        last_run: Some(now - chrono::Duration::seconds(10)),
        lease: Some(Lease {
            owner: "other".into(),
            session: 99,
            id: 1,
            expires_at: now + chrono::Duration::milliseconds(150),
            prev_run_count: None,
            prev_last_run: None,
            prev_last_tick: None,
            claimed_once_at: None,
        }),
        written_by: "other".into(),
        written_at: now,
        ..FlowRecord::default()
    };
    store
        .inner
        .compare_and_swap("f", None, serde_json::to_vec(&foreign).unwrap())
        .await
        .unwrap();

    let probe = Probe::new(Duration::from_millis(5));
    let running = on(Arc::clone(&store) as Arc<dyn SchedulerStore>, "b")
        .every(
            "f",
            probe.workflow(),
            TestState::Start,
            Duration::from_millis(800),
        )
        .start()
        .await
        .unwrap();

    // `b` mirrors `RunningElsewhere` and sleeps until `lease_expires` (~150 ms).
    assert!(
        wait_for_status(&running, "f", Duration::from_secs(1), |s| matches!(
            s,
            Status::RunningElsewhere { .. }
        ))
        .await
    );
    store.calls.store(0, Ordering::SeqCst);
    store.down.store(true, Ordering::SeqCst);

    // At `lease_expires`, `b` wakes to reap the lease and hits the down store.
    assert!(
        wait_until(Duration::from_secs(2), || store
            .calls
            .load(Ordering::SeqCst)
            >= 1)
        .await
    );
    let after_failed_reap = store.calls.load(Ordering::SeqCst);

    // Even with a stale `RunningElsewhere` whose `lease_expires` is now in the past,
    // `shared_wait` must sleep the full interval rather than clamping to `MIN_POLL`.
    sleep(Duration::from_millis(300)).await;
    assert_eq!(store.calls.load(Ordering::SeqCst), after_failed_reap);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_scheduled_loops_during_a_hung_claim_returns_ok_at_once() {
    let store = faulty();
    let probe = Probe::new(Duration::from_millis(5));
    let running = on(Arc::clone(&store) as Arc<dyn SchedulerStore>, "a")
        .every(
            "every_f",
            probe.workflow(),
            TestState::Start,
            Duration::from_millis(60),
        )
        .cron("cron_f", probe.workflow(), TestState::Start, "* * * * * *")
        .with_lease_ttl(Duration::from_secs(30))
        .with_drain_timeout(Duration::from_millis(100))
        .with_cancel_timeout(Duration::from_millis(100))
        .start()
        .await
        .unwrap();

    assert!(
        wait_for_status(&running, "every_f", Duration::from_secs(2), |s| {
            *s == Status::Completed
        })
        .await
    );
    store.stall.store(true, Ordering::SeqCst);
    assert!(
        wait_until(Duration::from_secs(2), || store
            .in_flight
            .load(Ordering::SeqCst)
            >= 1)
        .await,
        "at least one loop must be parked inside a hung claim"
    );

    let stop_started = tokio::time::Instant::now();
    running
        .stop()
        .await
        .expect("stopping an unstarted hung claim must succeed, not report 0 aborted flows");
    assert!(
        stop_started.elapsed() < Duration::from_secs(1),
        "stop must interrupt hung claims instead of waiting on the 30s TTL: {:?}",
        stop_started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_every_claim_hung_in_swap_is_cancelled_cleanly_on_stop() {
    let store = faulty();
    store.swap_delay_ms.store(30_000, Ordering::SeqCst);
    let probe = Probe::new(Duration::from_millis(10));
    let running = on(Arc::clone(&store) as Arc<dyn SchedulerStore>, "a")
        .every(
            "f",
            probe.workflow(),
            TestState::Start,
            Duration::from_secs(60),
        )
        .with_drain_timeout(Duration::from_millis(50))
        .with_cancel_timeout(Duration::from_millis(100))
        .start()
        .await
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || store
            .in_flight
            .load(Ordering::SeqCst)
            >= 1)
        .await
    );
    let stop_started = tokio::time::Instant::now();
    running
        .stop()
        .await
        .expect("a swap hung past drain_timeout must cancel without reporting an aborted run");
    assert!(stop_started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        probe.runs(),
        0,
        "stop must prevent the claimed tick from running"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_trigger_mid_claim_or_mid_abandon_never_strands_the_flow() {
    let store = faulty();
    store.swap_delay_ms.store(300, Ordering::SeqCst);
    let probe = Probe::new(Duration::from_millis(10));
    let a = manual_on(&store, "a", &probe, Duration::from_secs(10)).await;

    // 1. Caller drops `trigger` while `compare_and_swap` is in flight.
    let timed_out = tokio::time::timeout(Duration::from_millis(50), a.trigger("f")).await;
    assert!(
        timed_out.is_err(),
        "trigger must still be awaiting the slow swap"
    );
    assert_eq!(a.status("f").unwrap().status, Status::Idle);

    // Wait out any in-flight swap, then confirm a fresh trigger still works.
    store.swap_delay_ms.store(0, Ordering::SeqCst);
    sleep(Duration::from_millis(350)).await;
    a.trigger("f")
        .await
        .expect("flow must not stay reserved after a dropped trigger");
    assert_eq!(a.wait_idle("f").await.unwrap().status, Status::Completed);
    a.stop().await.unwrap();

    // 2. Caller drops `trigger` while `abandon` is releasing after `stop()`.
    let store2 = faulty();
    store2.swap_delay_ms.store(250, Ordering::SeqCst);
    let b = manual_on(&store2, "b", &probe, Duration::from_secs(10)).await;
    let trigger = tokio::spawn({
        let b = b.clone();
        async move {
            // Long enough to finish `claim` (250 ms) and enter `abandon` (another 250 ms),
            // short enough to drop `abandon` mid-flight.
            let _ = tokio::time::timeout(Duration::from_millis(350), b.trigger("f")).await;
        }
    });
    sleep(Duration::from_millis(80)).await;
    b.stop().await.unwrap();
    // Immediately after `stop`, and after the dropped `abandon`, status must never be `Running`.
    assert_ne!(b.status("f").unwrap().status, Status::Running);
    trigger.await.unwrap();
    assert_eq!(b.status("f").unwrap().status, Status::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_store_bounds_both_lost_lease_settle_and_release_to_one_ttl() {
    // 1. Lost lease on a hung store settles in ~1 TTL, not 2 TTLs (no extra snapshot hang).
    let store = faulty();
    let ttl = Duration::from_millis(360);
    let long = Probe::new(Duration::from_secs(5));
    let a = manual_on(&store, "a", &long, ttl).await;
    a.trigger("f").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || long.runs() == 1).await);

    let t0 = tokio::time::Instant::now();
    store.stall.store(true, Ordering::SeqCst);
    let info = a.wait_idle("f").await.unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(info.status, Status::Idle);
    assert!(
        elapsed < ttl * 2 - Duration::from_millis(40),
        "lost-lease settle took {elapsed:?} (>= 2 TTLs for ttl={ttl:?})"
    );
    store.stall.store(false, Ordering::SeqCst);
    a.stop().await.unwrap();

    // 2. Release hitting a hung store gives up in ~1 TTL, not 4 TTLs.
    let store2 = faulty();
    let short = Probe::new(Duration::from_millis(60));
    let b = manual_on(&store2, "b", &short, ttl).await;
    b.trigger("f").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || short.runs() == 1).await);
    let t1 = tokio::time::Instant::now();
    store2.stall.store(true, Ordering::SeqCst);
    let info = b.wait_idle("f").await.unwrap();
    let elapsed = t1.elapsed();
    assert_eq!(info.status, Status::Idle);
    assert!(
        elapsed < ttl * 2,
        "stuck release took {elapsed:?}, expected ~1 TTL ({ttl:?})"
    );
    store2.stall.store(false, Ordering::SeqCst);
    b.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn saga_cancel_and_dirty_rollback_update_the_shared_record_correctly() {
    use std::sync::Mutex;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum SagaState {
        Step1,
        Step2,
        Done,
    }

    #[derive(Clone)]
    struct SagaStep {
        log: Arc<Mutex<Vec<&'static str>>>,
        fail_comp: bool,
    }
    #[crate::saga::task(state = SagaState)]
    impl SagaStep {
        type Output = ();
        async fn run(&self) -> Result<(SagaState, ()), CanoError> {
            self.log.lock().unwrap().push("forward");
            Ok((SagaState::Step2, ()))
        }
        async fn compensate(&self, _o: ()) -> Result<(), CanoError> {
            self.log.lock().unwrap().push("compensate");
            if self.fail_comp {
                return Err(CanoError::task_execution("rollback failed"));
            }
            Ok(())
        }
    }

    #[derive(Clone)]
    struct Park(Arc<AtomicBool>);
    #[task(state = SagaState)]
    impl Park {
        async fn run(&self) -> Result<SagaState, CanoError> {
            self.0.store(true, Ordering::SeqCst);
            sleep(Duration::from_secs(30)).await;
            Ok(SagaState::Done)
        }
    }

    // 1. Clean cancel: rolls back, clears lease, leaves streak at 0 and state Idle.
    let store1 = store();
    let log = Arc::new(Mutex::new(Vec::new()));
    let parked = Arc::new(AtomicBool::new(false));
    let wf = Workflow::bare()
        .register(
            SagaState::Step1,
            SagaStep {
                log: Arc::clone(&log),
                fail_comp: false,
            },
        )
        .register(SagaState::Step2, Park(Arc::clone(&parked)))
        .add_exit_state(SagaState::Done);
    let a = instance(&store1, "a")
        .manual("saga", wf, SagaState::Step1)
        .start()
        .await
        .unwrap();
    a.trigger("saga").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || parked.load(Ordering::SeqCst)).await);
    a.cancel_flow("saga").unwrap();
    assert_eq!(a.wait_idle("saga").await.unwrap().status, Status::Idle);
    assert_eq!(*log.lock().unwrap(), ["forward", "compensate"]);
    let rec = record(&store1, "saga");
    assert!(rec.lease.is_none());
    assert_eq!(rec.failure_streak, 0);
    assert_eq!(rec.state, FlowState::Idle);
    a.stop().await.unwrap();

    // 2. Dirty rollback: `CompensationFailed` counts as a failure in the shared store.
    let store2 = store();
    let log2 = Arc::new(Mutex::new(Vec::new()));
    let parked2 = Arc::new(AtomicBool::new(false));
    let wf2 = Workflow::bare()
        .register(
            SagaState::Step1,
            SagaStep {
                log: Arc::clone(&log2),
                fail_comp: true,
            },
        )
        .register(SagaState::Step2, Park(Arc::clone(&parked2)))
        .add_exit_state(SagaState::Done);
    let b = instance(&store2, "b")
        .manual("saga", wf2, SagaState::Step1)
        .start()
        .await
        .unwrap();
    b.trigger("saga").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || parked2.load(Ordering::SeqCst)).await);
    b.cancel_flow("saga").unwrap();
    let info = b.wait_idle("saga").await.unwrap();
    assert!(matches!(info.status, Status::Backoff { streak: 1, .. }));
    let rec2 = record(&store2, "saga");
    assert!(rec2.lease.is_none());
    assert_eq!(rec2.failure_streak, 1);
    assert_eq!(rec2.state, FlowState::Backoff);
    b.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_run_leaves_its_lease_to_expire_and_is_counted_as_a_failure() {
    #[derive(Clone)]
    struct Uncancellable(Arc<AtomicBool>);
    #[crate::saga::task(state = TestState)]
    impl Uncancellable {
        type Output = ();
        async fn run(&self) -> Result<(TestState, ()), CanoError> {
            self.0.store(true, Ordering::SeqCst);
            sleep(Duration::from_secs(60)).await;
            Ok((TestState::Complete, ()))
        }
        async fn compensate(&self, _o: ()) -> Result<(), CanoError> {
            Ok(())
        }
    }

    let store = store();
    let started = Arc::new(AtomicBool::new(false));
    let wf = Workflow::bare()
        .register(TestState::Start, Uncancellable(Arc::clone(&started)))
        .add_exit_state(TestState::Complete);
    let ttl = Duration::from_millis(250);
    let a = instance(&store, "inst-a")
        .manual("f", wf, TestState::Start)
        .with_lease_ttl(ttl)
        .with_drain_timeout(Duration::from_millis(30))
        .with_cancel_timeout(Duration::from_millis(30))
        .start()
        .await
        .unwrap();

    a.trigger("f").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || started.load(Ordering::SeqCst)).await);
    let err = a
        .stop()
        .await
        .expect_err("uncancellable forward saga step must abort");
    assert_eq!(err.category(), "timeout");
    assert_eq!(
        record(&store, "f").lease.as_ref().map(|l| l.owner.as_str()),
        Some("inst-a"),
        "an aborted run cannot release its lease"
    );

    // Wait out the lease TTL; instance `b` then counts the aborted run as a failure.
    sleep(ttl + Duration::from_millis(60)).await;
    let probe = Probe::new(Duration::from_millis(5));
    let b = instance(&store, "inst-b")
        .manual("f", probe.workflow(), TestState::Start)
        .with_backoff("f", BackoffPolicy::with_trip(1))
        .with_lease_ttl(ttl)
        .start()
        .await
        .unwrap();
    let err = b
        .trigger("f")
        .await
        .expect_err("the expired lease trips the flow at streak 1");
    assert!(err.to_string().contains("tripped"), "{err}");
    let rec = record(&store, "f");
    assert!(rec.lease.is_none());
    assert_eq!(rec.failure_streak, 1);
    assert_eq!(rec.state, FlowState::Tripped);
    assert!(
        rec.last_error
            .as_deref()
            .is_some_and(|e| e.contains("inst-a")),
        "{:?}",
        rec.last_error
    );
    b.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_checkpoint_store_records_the_failure_and_clears_the_lease() {
    use crate::checkpoint::{CheckpointRow, CheckpointStore};

    struct BoomCheckpoints;
    #[crate::checkpoint_store]
    impl CheckpointStore for BoomCheckpoints {
        async fn append(&self, _id: &str, _row: CheckpointRow) -> Result<(), CanoError> {
            panic!("checkpoint store exploded");
        }
        async fn load_run(&self, _id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
            Ok(Vec::new())
        }
        async fn clear(&self, _id: &str) -> Result<(), CanoError> {
            Ok(())
        }
    }

    let store = store();
    let probe = Probe::new(Duration::from_millis(5));
    let wf = probe
        .workflow()
        .with_checkpoint_store(Arc::new(BoomCheckpoints))
        .with_workflow_id("boom-wf");
    let a = instance(&store, "a")
        .manual("f", wf, TestState::Start)
        .start()
        .await
        .unwrap();

    a.trigger("f").await.unwrap();
    let info = a.wait_idle("f").await.unwrap();
    assert!(matches!(info.status, Status::Backoff { streak: 1, .. }));
    let rec = record(&store, "f");
    assert!(rec.lease.is_none(), "panic must still release the lease");
    assert_eq!(rec.failure_streak, 1);
    assert!(
        rec.last_error
            .as_deref()
            .is_some_and(|e| e.contains("panicked")),
        "{:?}",
        rec.last_error
    );
    a.stop().await.unwrap();
}

#[tokio::test]
async fn consecutive_swaps_carry_distinct_write_sequences() {
    let store = store();
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_secs(30),
    );
    let policy = BackoffPolicy::default();
    let sent = std::sync::atomic::AtomicBool::new(false);
    let Some(super::Claim::Won(held)) = coord
        .claim(
            "f",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &sent,
        )
        .await
        .unwrap()
    else {
        panic!("first claim must win");
    };
    let claim_bytes = store.record("f").unwrap().value;
    assert_eq!(held.record().write_seq, 1);

    let reset_rec = coord.reset("f").await.unwrap();
    let reset_bytes = store.record("f").unwrap().value;
    assert_eq!(reset_rec.write_seq, 2);
    assert_ne!(claim_bytes, reset_bytes);

    let reset_again = coord.reset("f").await.unwrap();
    let reset_again_bytes = store.record("f").unwrap().value;
    assert_eq!(reset_again.write_seq, 3);
    assert_ne!(reset_bytes, reset_again_bytes);
}

#[tokio::test(flavor = "multi_thread")]
async fn restarted_instance_with_same_instance_id_does_not_steal_pre_crash_lease() {
    #[derive(Clone)]
    struct Uncancellable(Arc<AtomicBool>);
    #[crate::saga::task(state = TestState)]
    impl Uncancellable {
        type Output = ();
        async fn run(&self) -> Result<(TestState, ()), CanoError> {
            self.0.store(true, Ordering::SeqCst);
            sleep(Duration::from_secs(60)).await;
            Ok((TestState::Complete, ()))
        }
        async fn compensate(&self, _o: ()) -> Result<(), CanoError> {
            Ok(())
        }
    }

    let store = store();
    let ttl = Duration::from_millis(250);
    let started = Arc::new(AtomicBool::new(false));
    let crash_wf = Workflow::bare()
        .register(TestState::Start, Uncancellable(Arc::clone(&started)))
        .add_exit_state(TestState::Complete);

    let first_gen = instance(&store, "pod-0")
        .manual("f", crash_wf, TestState::Start)
        .with_lease_ttl(ttl)
        .start()
        .await
        .unwrap();
    first_gen.trigger("f").await.unwrap();
    assert!(wait_until(Duration::from_secs(2), || started.load(Ordering::SeqCst)).await);
    // Simulate sudden process crash: drop `first_gen` without `stop()`, leaving its
    // `pod-0` lease live in the store until `ttl` elapses.
    drop(first_gen);

    let fast = Probe::new(Duration::from_millis(5));
    let restarted = instance(&store, "pod-0")
        .manual("f", fast.workflow(), TestState::Start)
        .with_backoff("f", BackoffPolicy::with_trip(1))
        .with_lease_ttl(ttl)
        .start()
        .await
        .unwrap();

    // Even though `instance_id` is also `"pod-0"`, `session` differs, so the restarted
    // process sees the pre-crash lease as foreign (`RunningElsewhere`) and refuses to steal it.
    let initial = restarted.status("f").unwrap();
    assert!(
        matches!(initial.status, Status::RunningElsewhere { ref owner, .. } if &**owner == "pod-0"),
        "expected RunningElsewhere for pre-crash lease, got {:?}",
        initial.status
    );
    let err = restarted
        .trigger("f")
        .await
        .expect_err("must not steal pre-crash lease before expiry");
    assert!(err.to_string().contains("pod-0"), "{err}");

    // Once the pre-crash lease expires, the restarted `pod-0` counts the crashed run as
    // a failure (tripping at streak 1) instead of silently forgiving it!
    tokio::time::sleep(ttl + Duration::from_millis(60)).await;
    let err = restarted
        .trigger("f")
        .await
        .expect_err("expired pre-crash lease must count as failure and trip at streak 1");
    assert!(err.to_string().contains("tripped"), "{err}");
    assert_eq!(record(&store, "f").failure_streak, 1);
    restarted.stop().await.unwrap();
}

#[tokio::test]
async fn stale_lease_id_cannot_release_newer_run_on_same_instance() {
    let store = store();
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_millis(20),
    );
    let policy = BackoffPolicy::default();
    let sent = std::sync::atomic::AtomicBool::new(false);

    let id1 = coord.next_lease_id();
    let Some(super::Claim::Won(held1)) = coord
        .claim("f", id1, &policy, Due::Trigger, None, &sent)
        .await
        .unwrap()
    else {
        panic!("claim 1 must win");
    };

    tokio::time::sleep(Duration::from_millis(40)).await;

    let id2 = coord.next_lease_id();
    let Some(super::Claim::Won(held2)) = coord
        .claim("f", id2, &policy, Due::Trigger, None, &sent)
        .await
        .unwrap()
    else {
        panic!("claim 2 must win after expiry");
    };

    // Late zombie release for `id1` must return `NotHeld` and leave `id2` intact.
    let rel = coord.release("f", &held1, &policy, &Ok(())).await;
    assert!(matches!(rel, super::Release::NotHeld(Some(_))));
    let rec = record(&store, "f");
    assert_eq!(rec.lease.as_ref().map(|l| l.id), Some(id2));

    // Releasing `id2` succeeds and clears the lease.
    let rel2 = coord.release("f", &held2, &policy, &Ok(())).await;
    assert!(matches!(rel2, super::Release::Written(_)));
    assert!(record(&store, "f").lease.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_manual_trigger_during_store_backoff_preserves_backoff_state() {
    let store = store();
    let failing = Probe::failing(Duration::from_millis(1));
    let slow = Probe::new(Duration::from_secs(30));

    let a = instance(&store, "a")
        .manual("f", failing.workflow(), TestState::Start)
        .with_backoff(
            "f",
            BackoffPolicy {
                initial: Duration::from_secs(120),
                jitter: 0.0,
                ..BackoffPolicy::default()
            },
        )
        .start()
        .await
        .unwrap();
    a.trigger("f").await.unwrap();
    let s1 = a.wait_idle("f").await.unwrap();
    assert!(matches!(s1.status, Status::Backoff { streak: 1, .. }));
    a.stop().await.unwrap();

    let b = instance(&store, "b")
        .manual("f", slow.workflow(), TestState::Start)
        .start()
        .await
        .unwrap();
    b.trigger("f").await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    b.cancel_flow("f").unwrap();
    let after = b.wait_idle("f").await.unwrap();
    assert!(
        matches!(after.status, Status::Backoff { streak: 1, .. }),
        "expected Status::Backoff after cancelling manual trigger during backoff, got {:?}",
        after.status
    );
    assert_eq!(record(&store, "f").state, FlowState::Backoff);
    b.stop().await.unwrap();
}

#[tokio::test]
async fn inherent_scheduler_store_macro_implements_trait_and_passes_contract() {
    #[derive(Default)]
    struct InherentSchedStore(crate::testing::InMemorySchedulerStore);

    #[crate::scheduler_store]
    impl InherentSchedStore {
        async fn load(&self, flow_id: &str) -> Result<Option<crate::VersionedRecord>, CanoError> {
            self.0.load(flow_id).await
        }

        async fn compare_and_swap(
            &self,
            flow_id: &str,
            expected: Option<u64>,
            value: Vec<u8>,
        ) -> Result<crate::CasOutcome, CanoError> {
            self.0.compare_and_swap(flow_id, expected, value).await
        }

        async fn remove(&self, flow_id: &str) -> Result<(), CanoError> {
            self.0.remove(flow_id).await
        }
    }

    let store = InherentSchedStore::default();
    crate::testing::assert_scheduler_store_contract(&store, "inherent-macro").await;
}

#[cfg(feature = "metrics")]
#[test]
fn store_backed_failures_and_expired_leases_emit_scheduler_metrics() {
    use crate::metrics::test_support::*;

    let ((), rows) = run_with_recorder(|| async {
        let store = store();
        let now = Utc::now();
        seed(
            &store,
            "expired_trip",
            &FlowRecord {
                run_count: 1,
                last_run: Some(now - chrono::Duration::seconds(60)),
                lease: Some(Lease {
                    owner: "dead".into(),
                    session: 99,
                    id: 1,
                    expires_at: now - chrono::Duration::seconds(5),
                    prev_run_count: None,
                    prev_last_run: None,
                    prev_last_tick: None,
                    claimed_once_at: None,
                }),
                written_by: "dead".into(),
                written_at: now - chrono::Duration::seconds(60),
                ..FlowRecord::default()
            },
        )
        .await;

        let ok = Probe::new(Duration::from_millis(1));
        let failing = Probe::failing(Duration::from_millis(1));
        let running = instance(&store, "m")
            .manual("expired_trip", ok.workflow(), TestState::Start)
            .with_backoff("expired_trip", BackoffPolicy::with_trip(1))
            .manual("fail_once", failing.workflow(), TestState::Start)
            .start()
            .await
            .unwrap();

        let _ = running.trigger("expired_trip").await;
        running.trigger("fail_once").await.unwrap();
        running.wait_idle("fail_once").await.unwrap();
        running.stop().await.unwrap();
    });

    assert_eq!(
        counter(
            &rows,
            "cano_scheduler_flow_tripped_total",
            &[("flow", "expired_trip")]
        ),
        1
    );
    assert_eq!(
        counter(
            &rows,
            "cano_scheduler_flow_runs_total",
            &[("flow", "fail_once"), ("outcome", "failed")]
        ),
        1
    );
    assert_eq!(
        counter(
            &rows,
            "cano_scheduler_flow_backoff_total",
            &[("flow", "fail_once")]
        ),
        1
    );
    assert_eq!(gauge(&rows, "cano_scheduler_active_flows", &[]), 0.0);
}

/// Programmable store wrapper for injecting lost ACKs, concurrent resets, and
/// load/swap pauses at exact points in the lease protocol.
#[derive(Default)]
struct HookedStore {
    inner: InMemorySchedulerStore,
    calls: AtomicU32,
    down: AtomicBool,
    stall_next_load: AtomicBool,
    stall_next_swap: AtomicBool,
    fail_swap_after_next_load: AtomicBool,
    lost_ack_next_swap: AtomicBool,
    lost_ack_with_reset_next_swap: AtomicBool,
    delay_swap_ms: AtomicU64,
    pause_swap_then_notify:
        parking_lot::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    pause_next_load:
        parking_lot::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl HookedStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

#[crate::scheduler_store]
impl SchedulerStore for HookedStore {
    async fn load(&self, flow_id: &str) -> Result<Option<VersionedRecord>, CanoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let pause = self.pause_next_load.lock().take();
        if let Some((entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        if self.stall_next_load.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(CanoError::scheduler_store("store is down"));
        }
        let loaded = self.inner.load(flow_id).await;
        if self.fail_swap_after_next_load.swap(false, Ordering::SeqCst) {
            self.down.store(true, Ordering::SeqCst);
        }
        loaded
    }

    async fn compare_and_swap(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<CasOutcome, CanoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let delay = self.delay_swap_ms.load(Ordering::SeqCst);
        if delay > 0 {
            sleep(Duration::from_millis(delay)).await;
        }
        if self.stall_next_swap.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(CanoError::scheduler_store("store is down"));
        }
        let pause = self.pause_swap_then_notify.lock().take();
        if let Some((entered, release)) = pause {
            let _ = self
                .inner
                .compare_and_swap(flow_id, expected, value)
                .await?;
            entered.notify_one();
            release.notified().await;
            return Ok(CasOutcome::Conflict);
        }
        if self
            .lost_ack_with_reset_next_swap
            .swap(false, Ordering::SeqCst)
        {
            let outcome = self
                .inner
                .compare_and_swap(flow_id, expected, value)
                .await?;
            if let CasOutcome::Written(ver) = outcome {
                let mut rec = record(&self.inner, flow_id);
                rec.failure_streak = 0;
                rec.next_eligible = None;
                rec.last_error = None;
                rec.state = FlowState::Idle;
                let reset_bytes = serde_json::to_vec(&rec).unwrap();
                let _ = self
                    .inner
                    .compare_and_swap(flow_id, Some(ver), reset_bytes)
                    .await?;
            }
            return Ok(CasOutcome::Conflict);
        }
        if self.lost_ack_next_swap.swap(false, Ordering::SeqCst) {
            let _ = self
                .inner
                .compare_and_swap(flow_id, expected, value)
                .await?;
            return Err(CanoError::scheduler_store("lost ACK after commit"));
        }
        self.inner.compare_and_swap(flow_id, expected, value).await
    }

    async fn remove(&self, flow_id: &str) -> Result<(), CanoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return Err(CanoError::scheduler_store("store is down"));
        }
        self.inner.remove(flow_id).await
    }
}

#[tokio::test]
async fn claim_lost_ack_aborts_claim_and_restores_pre_claim_counters() {
    let store = HookedStore::new();
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_secs(10),
    );
    let policy = BackoffPolicy::with_trip(1);
    let tick1 = Utc::now();

    // 1. Fresh record with Due::Cron: lost ACK commits lease, abort_claim restores
    // run_count=0, last_run=None, last_tick=None and clears lease.
    store.lost_ack_next_swap.store(true, Ordering::SeqCst);
    let sent = AtomicBool::new(false);
    let id1 = coord.next_lease_id();
    let err = coord
        .claim("f", id1, &policy, Due::Cron(tick1), None, &sent)
        .await
        .err()
        .expect("lost ACK must surface error");
    assert_eq!(err.category(), "scheduler_store");
    assert!(sent.load(Ordering::SeqCst));
    // Lease was actually committed in the store with run_count=1 and last_tick=Some(tick1).
    let committed = record(&store.inner, "f");
    assert_eq!(committed.run_count, 1);
    assert_eq!(committed.last_tick, Some(tick1));
    assert!(committed.lease.is_some());

    let restored = coord
        .abort_claim("f", id1)
        .await
        .expect("abort_claim resolves");
    assert_eq!(restored.run_count, 0);
    assert_eq!(restored.last_run, None);
    assert_eq!(restored.last_tick, None);
    assert_eq!(restored.state, FlowState::Idle);
    assert!(restored.lease.is_none());

    // Same cron tick is still due and wins cleanly with run_count=1.
    let sent2 = AtomicBool::new(false);
    let id2 = coord.next_lease_id();
    let Some(super::Claim::Won(held)) = coord
        .claim("f", id2, &policy, Due::Cron(tick1), None, &sent2)
        .await
        .unwrap()
    else {
        panic!("same cron tick must be claimable after abort_claim");
    };
    assert_eq!(held.record().run_count, 1);
    assert_eq!(held.record().last_tick, Some(tick1));

    // 2. Existing record with active backoff on Due::Trigger: abort_claim restores
    // prior run_count, last_run, last_tick AND FlowState::Backoff.
    let t0 = tick1 - chrono::Duration::seconds(30);
    let active_backoff = FlowRecord {
        run_count: 2,
        last_run: Some(t0),
        last_tick: Some(t0),
        failure_streak: 1,
        next_eligible: Some(Utc::now() + chrono::Duration::seconds(60)),
        last_error: Some("earlier".into()),
        state: FlowState::Backoff,
        written_by: "seed".into(),
        written_at: t0,
        ..FlowRecord::default()
    };
    store
        .inner
        .compare_and_swap("g", None, serde_json::to_vec(&active_backoff).unwrap())
        .await
        .unwrap();

    store.lost_ack_next_swap.store(true, Ordering::SeqCst);
    let sent3 = AtomicBool::new(false);
    let id3 = coord.next_lease_id();
    assert!(
        coord
            .claim("g", id3, &policy, Due::Trigger, None, &sent3)
            .await
            .is_err()
    );
    let restored_g = coord.abort_claim("g", id3).await.unwrap();
    assert_eq!(restored_g.run_count, 2);
    assert_eq!(restored_g.last_run, Some(t0));
    assert_eq!(restored_g.last_tick, Some(t0));
    assert_eq!(restored_g.state, FlowState::Backoff);
    assert_eq!(restored_g.failure_streak, 1);
    assert!(restored_g.lease.is_none());
}

#[tokio::test]
async fn claim_lost_ack_with_concurrent_reset_flow_wins_without_not_due() {
    let store = HookedStore::new();
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_secs(10),
    );
    let policy = BackoffPolicy::default();

    for (flow_id, due) in [
        ("every-f", Due::Every(Duration::from_secs(60))),
        ("cron-f", Due::Cron(Utc::now())),
    ] {
        store
            .lost_ack_with_reset_next_swap
            .store(true, Ordering::SeqCst);
        let sent = AtomicBool::new(false);
        let id = coord.next_lease_id();
        let outcome = coord
            .claim(flow_id, id, &policy, due, None, &sent)
            .await
            .expect("claim must recover on iteration 2 after lost-ACK + reset conflict");
        let Some(super::Claim::Won(held)) = outcome else {
            panic!("{flow_id}: expected Claim::Won instead of NotDue");
        };
        assert_eq!(held.id(), id);
        assert_eq!(held.record().run_count, 1);
        assert!(held.remaining() > Duration::ZERO);
    }
}

#[tokio::test]
async fn claim_lost_ack_delayed_recovery_restores_unstarted_lease_and_bounds_set() {
    let store = HookedStore::new();
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_millis(250),
    );

    // Bounded capacity check on unstarted_leases.
    for i in 0..(super::MAX_UNSTARTED_LEASES + 25) {
        coord.record_unstarted("cap-flow", i as u64 + 1);
    }
    assert_eq!(
        coord.unstarted_leases.lock().len(),
        super::MAX_UNSTARTED_LEASES
    );

    let policy = BackoffPolicy::with_trip(1);
    let tick1 = Utc::now();

    // 1. Live unstarted same-session lease on Due::Cron: abort_claim fails during
    // outage, then store recovers while lease is still live.
    store.lost_ack_next_swap.store(true, Ordering::SeqCst);
    let sent = AtomicBool::new(false);
    let id1 = coord.next_lease_id();
    assert!(
        coord
            .claim("cron-delayed", id1, &policy, Due::Cron(tick1), None, &sent)
            .await
            .is_err()
    );
    store.down.store(true, Ordering::SeqCst);
    assert!(coord.abort_claim("cron-delayed", id1).await.is_none());
    assert!(coord.is_unstarted("cron-delayed", id1));

    store.down.store(false, Ordering::SeqCst);
    let sent2 = AtomicBool::new(false);
    let id2 = coord.next_lease_id();
    let Some(super::Claim::Won(held)) = coord
        .claim("cron-delayed", id2, &policy, Due::Cron(tick1), None, &sent2)
        .await
        .unwrap()
    else {
        panic!("cron claim after delayed recovery must win without skipping tick");
    };
    assert_eq!(held.record().run_count, 1, "must not double-bump run_count");
    assert_eq!(held.record().failure_streak, 0);
    assert!(!coord.is_unstarted("cron-delayed", id1));

    // 2. Live unstarted same-session lease on Due::Every where prev_last_run is NOT
    // due yet: claim restores prev_* and writes cleaned-up record before returning NotDue.
    let recent = Utc::now() - chrono::Duration::seconds(5);
    let existing = FlowRecord {
        run_count: 4,
        last_run: Some(recent),
        state: FlowState::Completed,
        written_by: "node-1".into(),
        written_at: recent,
        ..FlowRecord::default()
    };
    store
        .inner
        .compare_and_swap(
            "every-not-due",
            None,
            serde_json::to_vec(&existing).unwrap(),
        )
        .await
        .unwrap();
    store.lost_ack_next_swap.store(true, Ordering::SeqCst);
    let sent3 = AtomicBool::new(false);
    let id3 = coord.next_lease_id();
    assert!(
        coord
            .claim("every-not-due", id3, &policy, Due::Trigger, None, &sent3)
            .await
            .is_err()
    );
    store.down.store(true, Ordering::SeqCst);
    assert!(coord.abort_claim("every-not-due", id3).await.is_none());
    store.down.store(false, Ordering::SeqCst);

    let sent4 = AtomicBool::new(false);
    let id4 = coord.next_lease_id();
    let Some(super::Claim::Refused {
        reason: super::Refusal::NotDue,
        record: rec,
    }) = coord
        .claim(
            "every-not-due",
            id4,
            &policy,
            Due::Every(Duration::from_secs(60)),
            None,
            &sent4,
        )
        .await
        .unwrap()
    else {
        panic!("restored prev_last_run is not due yet");
    };
    assert_eq!(rec.run_count, 4);
    assert_eq!(rec.last_run, Some(recent));
    assert!(rec.lease.is_none(), "unstarted lease must be cleared");
    assert!(!coord.is_unstarted("every-not-due", id3));

    // 3. Outage lasting past TTL on same session unstarted lease: still restores
    // prev_* rather than counting a false failure.
    store.lost_ack_next_swap.store(true, Ordering::SeqCst);
    let sent5 = AtomicBool::new(false);
    let id5 = coord.next_lease_id();
    assert!(
        coord
            .claim(
                "expired-unstarted",
                id5,
                &policy,
                Due::Trigger,
                None,
                &sent5
            )
            .await
            .is_err()
    );
    store.down.store(true, Ordering::SeqCst);
    assert!(coord.abort_claim("expired-unstarted", id5).await.is_none());
    sleep(Duration::from_millis(300)).await;
    store.down.store(false, Ordering::SeqCst);

    let sent6 = AtomicBool::new(false);
    let id6 = coord.next_lease_id();
    let Some(super::Claim::Won(held6)) = coord
        .claim(
            "expired-unstarted",
            id6,
            &policy,
            Due::Trigger,
            None,
            &sent6,
        )
        .await
        .unwrap()
    else {
        panic!("same-session expired unstarted lease must not trip flow");
    };
    assert_eq!(held6.record().run_count, 1);
    assert_eq!(held6.record().failure_streak, 0);
    assert!(!coord.is_unstarted("expired-unstarted", id5));
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_trigger_mid_claim_holds_claiming_until_abort_claim_finishes() {
    let store = HookedStore::new();
    let probe = Probe::new(Duration::from_millis(10));
    let running = on(Arc::clone(&store) as Arc<dyn SchedulerStore>, "a")
        .manual("f", probe.workflow(), TestState::Start)
        .with_lease_ttl(Duration::from_secs(5))
        .start()
        .await
        .unwrap();

    // Pause trigger #1 right AFTER its claim swap commits to the store, then pause
    // abort_claim's load so we can test a racing trigger #2.
    let swap_entered = Arc::new(tokio::sync::Notify::new());
    let swap_release = Arc::new(tokio::sync::Notify::new());
    *store.pause_swap_then_notify.lock() =
        Some((Arc::clone(&swap_entered), Arc::clone(&swap_release)));

    let t1 = tokio::spawn({
        let running = running.clone();
        async move { running.trigger("f").await }
    });
    swap_entered.notified().await;

    let abort_entered = Arc::new(tokio::sync::Notify::new());
    let abort_release = Arc::new(tokio::sync::Notify::new());
    *store.pause_next_load.lock() = Some((Arc::clone(&abort_entered), Arc::clone(&abort_release)));

    // Drop trigger #1 mid-swap after its lease committed in the store.
    t1.abort();
    let _ = t1.await;

    // Wait for Unreserve::drop's spawned abort_claim task to enter its load.
    abort_entered.notified().await;

    // A second trigger while abort_claim is in flight must be rejected cleanly instead of
    // racing cleanup and double-bumping run_count.
    let err = running
        .trigger("f")
        .await
        .expect_err("claiming must remain true until abort_claim finishes");
    assert!(err.to_string().contains("already running"), "{err}");

    // Let abort_claim finish rolling back the unstarted lease.
    abort_release.notify_one();
    assert!(
        wait_until(Duration::from_secs(2), || {
            store
                .inner
                .record("f")
                .is_some_and(|r| FlowRecord::decode("f", &r.value).unwrap().lease.is_none())
        })
        .await
    );
    let rec = record(&store.inner, "f");
    assert_eq!(rec.run_count, 0);
    assert!(rec.last_run.is_none());

    // Trigger #3 now succeeds and runs once.
    assert!(
        wait_until(Duration::from_secs(2), || running
            .status("f")
            .unwrap()
            .status
            == Status::Idle)
        .await
    );
    running.trigger("f").await.unwrap();
    assert_eq!(
        running.wait_idle("f").await.unwrap().status,
        Status::Completed
    );
    assert_eq!(probe.runs(), 1);
    assert_eq!(record(&store.inner, "f").run_count, 1);

    running.stop().await.unwrap();
}

#[tokio::test]
async fn held_lease_remaining_is_monotonic_and_slow_swap_bounded() {
    let store = HookedStore::new();
    let ttl = Duration::from_millis(200);
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        ttl,
    );
    let policy = BackoffPolicy::default();

    // 1. Slow swap in claim: expires_mono is anchored BEFORE self.swap.
    store.delay_swap_ms.store(120, Ordering::SeqCst);
    let sent = AtomicBool::new(false);
    let Some(super::Claim::Won(mut held)) = coord
        .claim(
            "f",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &sent,
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    let rem = held.remaining();
    assert!(
        rem < Duration::from_millis(120),
        "slow swap must eat into monotonic remaining time, got {rem:?}"
    );

    // 2. Wall-clock backward skew: even if expires_at is 10 hours ahead, remaining is
    // bounded by expires_mono.
    if let Some(lease) = held.record.lease.as_mut() {
        lease.expires_at = Utc::now() + chrono::Duration::hours(10);
    }
    assert!(held.remaining() < Duration::from_millis(120));

    // 3. Slow swap in renew: expires_mono is also anchored BEFORE self.swap.
    let fresh_store = HookedStore::new();
    let fresh_coord = super::Coordinator::new(
        Arc::clone(&fresh_store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        ttl,
    );
    let Some(super::Claim::Won(mut held2)) = fresh_coord
        .claim(
            "g",
            fresh_coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    fresh_store.delay_swap_ms.store(120, Ordering::SeqCst);
    assert!(matches!(
        fresh_coord.renew("g", &mut held2).await,
        super::Renew::Renewed
    ));
    let rem_after_renew = held2.remaining();
    assert!(
        rem_after_renew < Duration::from_millis(120),
        "slow renew swap must bound expires_mono from before swap, got {rem_after_renew:?}"
    );
}

#[tokio::test]
async fn renew_returns_lost_when_timeout_at_elapses_or_remaining_hits_zero() {
    let store = HookedStore::new();
    let ttl = Duration::from_millis(120);
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        ttl,
    );
    let policy = BackoffPolicy::default();

    let Some(super::Claim::Won(mut held)) = coord
        .claim(
            "f",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    // Make wall-clock expires_at artificially far in the future so only monotonic
    // timeout_at / expires_mono can fire.
    if let Some(lease) = held.record.lease.as_mut() {
        lease.expires_at = Utc::now() + chrono::Duration::hours(1);
    }

    // 1. Stall swap past deadline -> must return Renew::Lost(None), NOT Renew::Held.
    store.stall_next_swap.store(true, Ordering::SeqCst);
    assert!(matches!(
        coord.renew("f", &mut held).await,
        super::Renew::Lost(None)
    ));

    // 2. Conflict on swap, followed by stalled load past deadline -> Renew::Lost(None).
    let Some(super::Claim::Won(mut held2)) = coord
        .claim(
            "g",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    coord.reset("g").await.unwrap();
    store.stall_next_load.store(true, Ordering::SeqCst);
    assert!(matches!(
        coord.renew("g", &mut held2).await,
        super::Renew::Lost(None)
    ));

    // 3. Conflict reload preserves existing expires_mono without extending it.
    let Some(super::Claim::Won(mut held3)) = coord
        .claim(
            "h",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    let orig_mono = held3.expires_mono;
    let orig_version = held3.version;
    coord.reset("h").await.unwrap();
    sleep(Duration::from_millis(20)).await;
    // Iter 1 hits reset conflict and reloads (updating version without extending
    // expires_mono), then fail_swap_after_next_load triggers a transient error on iter 2
    // so renew exits Renew::Retry and we directly observe expires_mono stayed orig_mono.
    store
        .fail_swap_after_next_load
        .store(true, Ordering::SeqCst);
    assert!(matches!(
        coord.renew("h", &mut held3).await,
        super::Renew::Retry
    ));
    assert_ne!(held3.version, orig_version);
    assert_eq!(held3.expires_mono, orig_mono);
    store.down.store(false, Ordering::SeqCst);

    // 4. When remaining hits zero before a transient store error -> Renew::Lost(None).
    let Some(super::Claim::Won(mut held4)) = coord
        .claim(
            "h2",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    let orig_mono4 = held4.expires_mono;
    // Wait until remaining is ~0, then hit store error -> must return Renew::Lost(None).
    sleep(ttl + Duration::from_millis(20)).await;
    store.down.store(true, Ordering::SeqCst);
    assert_eq!(held4.expires_mono, orig_mono4);
    assert!(matches!(
        coord.renew("h2", &mut held4).await,
        super::Renew::Lost(None)
    ));
}

#[tokio::test]
async fn claim_and_reset_loops_are_bounded_by_ttl() {
    let store = faulty();
    store.conflict.store(true, Ordering::SeqCst);
    // Each call takes 60ms -> 5 CAS_ATTEMPTS * (load + swap) = 600ms without a loop
    // cap, vs 120ms TTL cap.
    store.swap_delay_ms.store(60, Ordering::SeqCst);
    let ttl = Duration::from_millis(120);
    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        ttl,
    );
    let policy = BackoffPolicy::default();

    let t0 = tokio::time::Instant::now();
    let err = coord
        .claim(
            "f",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .err()
        .expect("claim must time out");
    assert_eq!(err.category(), "scheduler_store");
    assert!(
        t0.elapsed() < Duration::from_millis(250),
        "claim exceeded ttl bound: {:?}",
        t0.elapsed()
    );

    store
        .inner
        .compare_and_swap(
            "f",
            None,
            serde_json::to_vec(&FlowRecord::default()).unwrap(),
        )
        .await
        .unwrap();
    let t1 = tokio::time::Instant::now();
    let err = coord.reset("f").await.expect_err("reset must time out");
    assert_eq!(err.category(), "scheduler_store");
    assert!(
        t1.elapsed() < Duration::from_millis(250),
        "reset exceeded ttl bound: {:?}",
        t1.elapsed()
    );
}

#[tokio::test]
async fn cron_reaping_expired_lease_anchors_backoff_at_expiry_and_does_not_skip_next_firing() {
    let store = store();
    let now = Utc::now();
    let day_ago = now - chrono::Duration::hours(24);
    let expired_at = day_ago + chrono::Duration::seconds(30);
    seed(
        &store,
        "daily",
        &FlowRecord {
            run_count: 1,
            last_run: Some(day_ago),
            last_tick: Some(day_ago),
            lease: Some(Lease {
                owner: "crashed-day1".into(),
                session: 42,
                id: 1,
                expires_at: expired_at,
                prev_run_count: None,
                prev_last_run: None,
                prev_last_tick: None,
                claimed_once_at: None,
            }),
            written_by: "crashed-day1".into(),
            written_at: day_ago,
            ..FlowRecord::default()
        },
    )
    .await;

    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("survivor"),
        Duration::from_secs(30),
    );
    let policy = BackoffPolicy {
        initial: Duration::from_secs(60),
        multiplier: 2.0,
        max_delay: Duration::from_secs(300),
        jitter: 0.0,
        streak_limit: None,
    };
    let Some(super::Claim::Won(held)) = coord
        .claim(
            "daily",
            coord.next_lease_id(),
            &policy,
            Due::Cron(now),
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("Day 2 healthy cron firing must not be skipped after Day 1 lease expiry");
    };
    assert_eq!(held.record().failure_streak, 1);
    assert_eq!(
        held.record().next_eligible,
        Some(super::plus(expired_at, Duration::from_secs(60)))
    );
    assert_eq!(held.record().last_tick, Some(now));
    assert_eq!(held.record().run_count, 2);
}

#[tokio::test]
async fn reset_clears_expired_lease_while_preserving_live_lease() {
    let store = store();
    let now = Utc::now();
    seed(
        &store,
        "expired",
        &FlowRecord {
            failure_streak: 1,
            state: FlowState::Tripped,
            lease: Some(Lease {
                owner: "dead".into(),
                session: 11,
                id: 1,
                expires_at: now - chrono::Duration::seconds(5),
                prev_run_count: None,
                prev_last_run: None,
                prev_last_tick: None,
                claimed_once_at: None,
            }),
            ..FlowRecord::default()
        },
    )
    .await;
    seed(
        &store,
        "live",
        &FlowRecord {
            failure_streak: 2,
            state: FlowState::Backoff,
            lease: Some(Lease {
                owner: "alive".into(),
                session: 22,
                id: 1,
                expires_at: now + chrono::Duration::seconds(30),
                prev_run_count: None,
                prev_last_run: None,
                prev_last_tick: None,
                claimed_once_at: None,
            }),
            ..FlowRecord::default()
        },
    )
    .await;

    let coord = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_secs(30),
    );
    let rec_expired = coord.reset("expired").await.unwrap();
    assert!(rec_expired.lease.is_none());
    assert_eq!(rec_expired.failure_streak, 0);
    assert_eq!(rec_expired.state, FlowState::Idle);

    // Subsequent claim with streak_limit=1 must win instead of reaping the old lease.
    let policy = BackoffPolicy::with_trip(1);
    let claimed = coord
        .claim(
            "expired",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
    assert!(matches!(claimed, Some(super::Claim::Won(_))));

    let rec_live = coord.reset("live").await.unwrap();
    assert_eq!(
        rec_live.lease.as_ref().map(|l| l.owner.as_str()),
        Some("alive"),
        "live lease must remain intact across reset"
    );
    assert_eq!(rec_live.failure_streak, 0);
    assert_eq!(rec_live.state, FlowState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn optimistic_release_uses_one_rtt_and_falls_back_on_conflict_or_lost_ack() {
    // 1. Happy path: claim (load + swap = 2 calls) + release (1 swap = 1 call) => 3 calls total.
    let store = HookedStore::new();
    let probe = Probe::new(Duration::from_millis(10));
    let running = on(Arc::clone(&store) as Arc<dyn SchedulerStore>, "a")
        .manual("f", probe.workflow(), TestState::Start)
        .with_lease_ttl(Duration::from_secs(10))
        .start()
        .await
        .unwrap();
    store.calls.store(0, Ordering::SeqCst);

    running.trigger("f").await.unwrap();
    assert_eq!(
        running.wait_idle("f").await.unwrap().status,
        Status::Completed
    );
    assert_eq!(
        store.calls.load(Ordering::SeqCst),
        3,
        "claim (2) + optimistic 1-RTT release (1) must take 3 store calls"
    );
    running.stop().await.unwrap();

    // 2. Conflict on optimistic release (e.g. reset_flow bumped version): falls back
    // to load + swap and writes Completed.
    let store2 = HookedStore::new();
    let coord = super::Coordinator::new(
        Arc::clone(&store2) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_secs(10),
    );
    let policy = BackoffPolicy::default();
    let Some(super::Claim::Won(held)) = coord
        .claim(
            "g",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    coord.reset("g").await.unwrap();
    let rel = coord.release("g", &held, &policy, &Ok(())).await;
    assert!(matches!(rel, super::Release::Written(_)));
    let rec = record(&store2.inner, "g");
    assert_eq!(rec.state, FlowState::Completed);
    assert!(rec.lease.is_none());

    // 3. Lost ACK on optimistic release swap: fallback load recognizes
    // (written_by, written_session, write_seq) and returns Written instead of NotHeld.
    let Some(super::Claim::Won(held2)) = coord
        .claim(
            "h",
            coord.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    store2.lost_ack_next_swap.store(true, Ordering::SeqCst);
    let rel2 = coord.release("h", &held2, &policy, &Ok(())).await;
    assert!(
        matches!(rel2, super::Release::Written(_)),
        "lost-ACK optimistic release must be recognized as Written"
    );
    assert!(record(&store2.inner, "h").lease.is_none());
}

#[tokio::test]
async fn written_session_differs_across_coordinators_sharing_instance_id() {
    let store = store();
    let c1 = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("shared-id"),
        Duration::from_secs(10),
    );
    let c2 = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("shared-id"),
        Duration::from_secs(10),
    );
    let policy = BackoffPolicy::default();
    let Some(super::Claim::Won(h1)) = c1
        .claim(
            "f1",
            c1.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("c1 claim must win");
    };
    let Some(super::Claim::Won(h2)) = c2
        .claim(
            "f2",
            c2.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("c2 claim must win");
    };
    assert_ne!(h1.record().written_session, 0);
    assert_ne!(h2.record().written_session, 0);
    assert_ne!(h1.record().written_session, h2.record().written_session);
}

#[test]
fn last_error_over_1mib_is_utf8_safely_truncated_to_4096() {
    // Place 4-byte UTF-8 emoji ('🦀') across the 4093-byte truncation boundary.
    let mut big = "a".repeat(4091);
    big.push('🦀');
    big.push_str(&"b".repeat(1_100_000));
    assert!(big.len() > 1_048_576);

    let mut rec = FlowRecord::default();
    rec.fail(&BackoffPolicy::default(), big, Utc::now());
    let stored = rec.last_error.as_deref().expect("error must be stored");
    assert!(stored.len() <= super::MAX_LAST_ERROR_BYTES);
    assert!(stored.ends_with("..."));
    assert_eq!(stored.len(), 4091 + 3);
    assert!(serde_json::to_vec(&rec).unwrap().len() <= 8192);
}

#[tokio::test]
async fn cancel_request_matches_session_and_clears_on_reset() {
    let store = faulty();
    let policy = BackoffPolicy::default();
    let c1 = super::Coordinator::new(
        Arc::clone(&store) as Arc<dyn SchedulerStore>,
        Arc::from("node-1"),
        Duration::from_secs(5),
    );
    let Some(super::Claim::Won(mut held)) = c1
        .claim(
            "cf",
            c1.next_lease_id(),
            &policy,
            Due::Trigger,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    else {
        panic!("claim must win");
    };
    assert!(c1.request_cancel("cf").await.unwrap());
    assert!(matches!(
        c1.renew("cf", &mut held).await,
        super::Renew::CancelRequested
    ));
    // Lease renewal after cancel request ignores cancel and keeps lease held.
    assert!(matches!(
        c1.renew_inner("cf", &mut held, true).await,
        super::Renew::Renewed
    ));
    // Releasing the lease clears the cancel request too.
    let _ = c1
        .release("cf", &held, &policy, &Err(CanoError::cancelled()))
        .await;
    let loaded = c1.snapshot("cf").await.unwrap();
    assert!(loaded.cancel_requested_session.is_none());
    assert!(loaded.cancel_requested_lease_id.is_none());
}

#[test]
fn once_at_is_due_skips_when_once_ran_at_covers_run_at() {
    let run_at = Utc::now();
    let mut rec = FlowRecord::default();
    assert!(Due::OnceAt(run_at).is_due(&rec, run_at));
    rec.once_ran_at = Some(run_at);
    assert!(!Due::OnceAt(run_at).is_due(&rec, run_at));
}

struct OffsetSchedulerStore {
    inner: InMemorySchedulerStore,
    offset_ms: std::sync::atomic::AtomicI64,
}

impl OffsetSchedulerStore {
    fn new(offset_ms: i64) -> Self {
        Self {
            inner: InMemorySchedulerStore::new(),
            offset_ms: std::sync::atomic::AtomicI64::new(offset_ms),
        }
    }

    fn server_now(&self) -> chrono::DateTime<Utc> {
        let ms = Utc::now()
            .timestamp_millis()
            .saturating_add(self.offset_ms.load(Ordering::Relaxed));
        chrono::DateTime::from_timestamp_millis(ms).unwrap_or_else(Utc::now)
    }
}

#[crate::scheduler_store]
impl SchedulerStore for OffsetSchedulerStore {
    async fn load(&self, flow_id: &str) -> Result<Option<VersionedRecord>, CanoError> {
        self.inner.load(flow_id).await
    }

    async fn compare_and_swap(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<CasOutcome, CanoError> {
        self.inner.compare_and_swap(flow_id, expected, value).await
    }

    async fn remove(&self, flow_id: &str) -> Result<(), CanoError> {
        self.inner.remove(flow_id).await
    }

    async fn load_stamped(
        &self,
        flow_id: &str,
    ) -> Result<(Option<VersionedRecord>, Option<chrono::DateTime<Utc>>), CanoError> {
        Ok((self.inner.load(flow_id).await?, Some(self.server_now())))
    }

    async fn compare_and_swap_stamped(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<(CasOutcome, Option<chrono::DateTime<Utc>>), CanoError> {
        let out = self
            .inner
            .compare_and_swap(flow_id, expected, value)
            .await?;
        Ok((out, Some(self.server_now())))
    }
}

#[tokio::test]
async fn renew_writes_server_anchored_expiry_under_local_clock_skew() {
    for offset_ms in [60_000i64, -60_000i64] {
        let store = Arc::new(OffsetSchedulerStore::new(offset_ms));
        let ttl = Duration::from_millis(600);
        let coord = super::Coordinator::new(
            Arc::clone(&store) as Arc<dyn SchedulerStore>,
            Arc::from("skewed-node"),
            ttl,
        );
        let policy = BackoffPolicy::default();
        let Some(super::Claim::Won(mut held)) = coord
            .claim(
                "skew",
                coord.next_lease_id(),
                &policy,
                Due::Trigger,
                None,
                &AtomicBool::new(false),
            )
            .await
            .unwrap()
        else {
            panic!("claim must win");
        };
        sleep(Duration::from_millis(120)).await;
        let before = store.server_now();
        let res = coord.renew("skew", &mut held).await;
        assert!(matches!(res, super::Renew::Renewed));
        let stored = record(&store.inner, "skew");
        let persisted_expiry = stored.lease.expect("lease persisted").expires_at;
        let expected_min = before + chrono::Duration::milliseconds(400);
        let expected_max = before + chrono::Duration::seconds(2);
        assert!(
            persisted_expiry >= expected_min && persisted_expiry <= expected_max,
            "offset={offset_ms}ms: persisted_expiry={persisted_expiry} outside [{expected_min}, {expected_max}]"
        );
        assert_eq!(
            held.record().lease.as_ref().unwrap().expires_at,
            persisted_expiry,
            "held record expiry must match what was persisted"
        );
    }
}

#[tokio::test]
async fn optimistic_release_anchors_backoff_to_server_clock_under_skew() {
    for offset_ms in [60_000i64, -60_000i64] {
        let store = Arc::new(OffsetSchedulerStore::new(offset_ms));
        let coord = super::Coordinator::new(
            Arc::clone(&store) as Arc<dyn SchedulerStore>,
            Arc::from("skewed-release"),
            Duration::from_secs(5),
        );
        let policy = BackoffPolicy {
            initial: Duration::from_secs(10),
            multiplier: 1.0,
            max_delay: Duration::from_secs(10),
            jitter: 0.0,
            streak_limit: None,
        };
        let Some(super::Claim::Won(held)) = coord
            .claim(
                "rel-skew",
                coord.next_lease_id(),
                &policy,
                Due::Trigger,
                None,
                &AtomicBool::new(false),
            )
            .await
            .unwrap()
        else {
            panic!("claim must win");
        };
        let before = store.server_now();
        let rel = coord
            .release(
                "rel-skew",
                &held,
                &policy,
                &Err(CanoError::task_execution("boom")),
            )
            .await;
        assert!(matches!(rel, super::Release::Written(_)));
        let stored = record(&store.inner, "rel-skew");
        let eligible = stored
            .next_eligible
            .expect("backoff must set next_eligible");
        let min = before + chrono::Duration::seconds(9);
        let max = before + chrono::Duration::seconds(12);
        assert!(
            eligible >= min && eligible <= max,
            "offset={offset_ms}ms: next_eligible={eligible} outside [{min}, {max}]"
        );
    }
}
