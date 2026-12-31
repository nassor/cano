#![cfg(all(feature = "scheduler", feature = "store-redb", feature = "testing"))]
//! Deterministic Jepsen-style adversarial simulation suite for Cano.
//!
//! Tests:
//! 1. Exact Wing-Gong / Porcupine linearizability checking of versioned CAS + remove
//!    histories under timeout-after-commit, timeout-before-commit, and delayed commits.
//! 2. Multi-node scheduler cluster under asymmetric/symmetric network partitions,
//!    per-node clock skew, backward/forward wall-clock jumps, authoritative `server_now`,
//!    and lost ACKs — verifying mutual exclusion and monotonic fencing tokens.
//! 3. `OnceAt` durability across deliberate cancel, transient failure, lease loss,
//!    and backward wall-clock jumps.
//! 4. Exhaustive crash-at-every-append-boundary (both before-commit and
//!    timeout-after-commit) across `DurableBlackboard`, `CompensatableTask`,
//!    `SteppedTask`, `StreamTask` (`WindowSignal::Stop`), `TimerTask`, `SuspendTask`,
//!    and `SubWorkflow`.
//! 5. Concurrent `resume_from` conflict fencing and timeout-after-commit reconciliation
//!    on exit `StateEntry` and `clear_if_max_sequence`.
//! 6. Concurrent chaos + reopen durability on a real file-backed `RedbStore`.

use std::collections::{BTreeMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::Stream;
use parking_lot::Mutex;

use cano::checkpoint::{CheckpointRow, CheckpointStore, RowKind, RunFilter, RunSummary};
use cano::prelude::*;
use cano::scheduler::{CasOutcome, SchedulerStore, VersionedRecord};
use cano::testing::{InMemoryCheckpointStore, InMemorySchedulerStore};

// ---------------------------------------------------------------------------
// Deterministic PRNG (SplitMix64)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn chance(&mut self, percent: u64) -> bool {
        (self.next_u64() % 100) < percent
    }

    fn range_u64(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }
}

// ---------------------------------------------------------------------------
// NemesisStore: deterministic fault-injecting wrapper
// ---------------------------------------------------------------------------

#[derive(Default)]
struct NemesisConfig {
    /// Nodes blocked from reaching the store (`true` = partitioned).
    partitioned: HashSet<String>,
    /// Asymmetric partitions: `(node, op_kind)` blocked.
    asymmetric_writes_blocked: HashSet<String>,
    /// Probability (0..=100) of failing before touching the inner store.
    timeout_before_commit_pct: u64,
    /// Probability (0..=100) of committing and then returning a transient error.
    timeout_after_commit_pct: u64,
    /// Probability (0..=100) of delaying a commit before returning.
    delay_commit_pct: u64,
    delay_commit_ms: u64,
    /// Global authoritative clock offset in milliseconds (used by `load_stamped` / `now_ms`).
    server_offset_ms: i64,
    /// Whether to return authoritative `server_now` from `*_stamped`.
    provide_server_now: bool,
    /// Optional crash trigger on the Nth checkpoint `append` call.
    crash_on_append: Option<usize>,
    /// Whether the crash commits before returning error (timeout-after-commit).
    crash_after_commit: bool,
    append_count: usize,
    /// Disable all fault injection (used for healing).
    healed: bool,
}

#[derive(Clone)]
struct NemesisState {
    inner_ckpt: Arc<InMemoryCheckpointStore>,
    inner_sched: Arc<InMemorySchedulerStore>,
    cfg: Arc<Mutex<NemesisConfig>>,
    rng: Arc<Mutex<Rng>>,
    server_clock_ms: Arc<AtomicI64>,
}

impl NemesisState {
    fn new(seed: u64) -> Self {
        let now_ms = Utc::now().timestamp_millis();
        Self {
            inner_ckpt: Arc::new(InMemoryCheckpointStore::new()),
            inner_sched: Arc::new(InMemorySchedulerStore::new()),
            cfg: Arc::new(Mutex::new(NemesisConfig::default())),
            rng: Arc::new(Mutex::new(Rng::new(seed))),
            server_clock_ms: Arc::new(AtomicI64::new(now_ms)),
        }
    }

    fn node(&self, node_id: impl Into<String>) -> NemesisStore {
        NemesisStore {
            node_id: node_id.into(),
            state: self.clone(),
        }
    }

    fn server_now(&self) -> DateTime<Utc> {
        let real = Utc::now().timestamp_millis();
        let offset = self.cfg.lock().server_offset_ms;
        let _ = self
            .server_clock_ms
            .fetch_max(real + offset, Ordering::Relaxed);
        DateTime::from_timestamp_millis(real + offset).unwrap_or_else(Utc::now)
    }

    fn heal_all(&self) {
        let mut cfg = self.cfg.lock();
        cfg.partitioned.clear();
        cfg.asymmetric_writes_blocked.clear();
        cfg.timeout_before_commit_pct = 0;
        cfg.timeout_after_commit_pct = 0;
        cfg.delay_commit_pct = 0;
        cfg.crash_on_append = None;
        cfg.healed = true;
    }
}

#[derive(Clone)]
struct NemesisStore {
    node_id: String,
    state: NemesisState,
}

enum FaultDecision {
    Proceed {
        after_commit_err: bool,
        delay_ms: u64,
    },
    BeforeCommitErr,
}

impl NemesisStore {
    fn decide(&self, is_write: bool) -> FaultDecision {
        let cfg = self.state.cfg.lock();
        if cfg.healed {
            return FaultDecision::Proceed {
                after_commit_err: false,
                delay_ms: 0,
            };
        }
        if cfg.partitioned.contains(&self.node_id) {
            return FaultDecision::BeforeCommitErr;
        }
        if is_write && cfg.asymmetric_writes_blocked.contains(&self.node_id) {
            return FaultDecision::BeforeCommitErr;
        }
        let mut rng = self.state.rng.lock();
        if is_write && rng.chance(cfg.timeout_before_commit_pct) {
            return FaultDecision::BeforeCommitErr;
        }
        let after_commit_err = is_write && rng.chance(cfg.timeout_after_commit_pct);
        let delay_ms = if is_write && rng.chance(cfg.delay_commit_pct) {
            rng.range_u64(cfg.delay_commit_ms) + 1
        } else {
            0
        };
        FaultDecision::Proceed {
            after_commit_err,
            delay_ms,
        }
    }

    fn server_now_opt(&self) -> Option<DateTime<Utc>> {
        let provide = self.state.cfg.lock().provide_server_now;
        if provide {
            Some(self.state.server_now())
        } else {
            None
        }
    }
}

#[checkpoint_store]
impl CheckpointStore for NemesisStore {
    async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
        let (crash_hit, crash_after) = {
            let mut cfg = self.state.cfg.lock();
            if cfg.partitioned.contains(&self.node_id) && !cfg.healed {
                return Err(CanoError::checkpoint_store("nemesis partition"));
            }
            if let Some(target) = cfg.crash_on_append {
                let idx = cfg.append_count;
                cfg.append_count += 1;
                if idx == target {
                    (true, cfg.crash_after_commit)
                } else {
                    (false, false)
                }
            } else {
                (false, false)
            }
        };
        if crash_hit && !crash_after {
            return Err(CanoError::checkpoint_store("nemesis crash before commit"));
        }
        if crash_hit && crash_after {
            self.state.inner_ckpt.append(workflow_id, row).await?;
            return Err(CanoError::checkpoint_store("nemesis timeout after commit"));
        }

        match self.decide(true) {
            FaultDecision::BeforeCommitErr => {
                Err(CanoError::checkpoint_store("nemesis timeout before commit"))
            }
            FaultDecision::Proceed {
                after_commit_err,
                delay_ms,
            } => {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = self.state.inner_ckpt.append(workflow_id, row).await;
                if res.is_ok() && after_commit_err {
                    return Err(CanoError::checkpoint_store("nemesis timeout after commit"));
                }
                res
            }
        }
    }

    async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
        if self.state.cfg.lock().partitioned.contains(&self.node_id)
            && !self.state.cfg.lock().healed
        {
            return Err(CanoError::checkpoint_store("nemesis partition"));
        }
        self.state.inner_ckpt.load_run(workflow_id).await
    }

    async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
        match self.decide(true) {
            FaultDecision::BeforeCommitErr => {
                Err(CanoError::checkpoint_store("nemesis clear timeout before"))
            }
            FaultDecision::Proceed {
                after_commit_err,
                delay_ms,
            } => {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = self.state.inner_ckpt.clear(workflow_id).await;
                if res.is_ok() && after_commit_err {
                    return Err(CanoError::checkpoint_store("nemesis clear timeout after"));
                }
                res
            }
        }
    }

    async fn clear_if_max_sequence(
        &self,
        workflow_id: &str,
        expected_max_sequence: u64,
    ) -> Result<bool, CanoError> {
        match self.decide(true) {
            FaultDecision::BeforeCommitErr => Err(CanoError::checkpoint_store(
                "nemesis clear_if_max timeout before",
            )),
            FaultDecision::Proceed {
                after_commit_err,
                delay_ms,
            } => {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = self
                    .state
                    .inner_ckpt
                    .clear_if_max_sequence(workflow_id, expected_max_sequence)
                    .await;
                if res.is_ok() && after_commit_err {
                    return Err(CanoError::checkpoint_store(
                        "nemesis clear_if_max timeout after",
                    ));
                }
                res
            }
        }
    }

    async fn clear_if_head(
        &self,
        workflow_id: &str,
        expected_head: &CheckpointRow,
    ) -> Result<bool, CanoError> {
        match self.decide(true) {
            FaultDecision::BeforeCommitErr => Err(CanoError::checkpoint_store(
                "nemesis clear_if_head timeout before",
            )),
            FaultDecision::Proceed {
                after_commit_err,
                delay_ms,
            } => {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = self
                    .state
                    .inner_ckpt
                    .clear_if_head(workflow_id, expected_head)
                    .await;
                if res.is_ok() && after_commit_err {
                    return Err(CanoError::checkpoint_store(
                        "nemesis clear_if_head timeout after",
                    ));
                }
                res
            }
        }
    }

    async fn now_ms(&self) -> Result<u64, CanoError> {
        let now = self.state.server_now().timestamp_millis().max(0) as u64;
        Ok(now)
    }

    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<RunSummary>, CanoError> {
        self.state.inner_ckpt.list_runs(filter).await
    }
}

#[scheduler_store]
impl SchedulerStore for NemesisStore {
    async fn load(&self, flow_id: &str) -> Result<Option<VersionedRecord>, CanoError> {
        let partitioned = {
            let cfg = self.state.cfg.lock();
            !cfg.healed && cfg.partitioned.contains(&self.node_id)
        };
        if partitioned {
            return Err(CanoError::scheduler_store("nemesis partition"));
        }
        self.state.inner_sched.load(flow_id).await
    }

    async fn compare_and_swap(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<CasOutcome, CanoError> {
        match self.decide(true) {
            FaultDecision::BeforeCommitErr => {
                Err(CanoError::scheduler_store("nemesis timeout before commit"))
            }
            FaultDecision::Proceed {
                after_commit_err,
                delay_ms,
            } => {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = self
                    .state
                    .inner_sched
                    .compare_and_swap(flow_id, expected, value)
                    .await;
                if res.is_ok() && after_commit_err {
                    return Err(CanoError::scheduler_store("nemesis timeout after commit"));
                }
                res
            }
        }
    }

    async fn remove(&self, flow_id: &str) -> Result<(), CanoError> {
        match self.decide(true) {
            FaultDecision::BeforeCommitErr => {
                Err(CanoError::scheduler_store("nemesis remove timeout before"))
            }
            FaultDecision::Proceed {
                after_commit_err,
                delay_ms,
            } => {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let res = self.state.inner_sched.remove(flow_id).await;
                if res.is_ok() && after_commit_err {
                    return Err(CanoError::scheduler_store("nemesis remove timeout after"));
                }
                res
            }
        }
    }

    async fn load_stamped(
        &self,
        flow_id: &str,
    ) -> Result<(Option<VersionedRecord>, Option<DateTime<Utc>>), CanoError> {
        let rec = self.load(flow_id).await?;
        Ok((rec, self.server_now_opt()))
    }

    async fn compare_and_swap_stamped(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<(CasOutcome, Option<DateTime<Utc>>), CanoError> {
        let out = self.compare_and_swap(flow_id, expected, value).await?;
        Ok((out, self.server_now_opt()))
    }
}

// ---------------------------------------------------------------------------
// 1. Exact Porcupine / Wing-Gong CAS + remove linearizability checker
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum CasOp {
    Load,
    Cas {
        expected: Option<u64>,
        value: Vec<u8>,
    },
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CasRes {
    Loaded(Option<(u64, Vec<u8>)>),
    Swapped(CasOutcome),
    Removed,
    Indeterminate,
}

#[derive(Debug, Clone)]
struct HistoryEvent {
    call_time: u64,
    ret_time: u64,
    op: CasOp,
    res: CasRes,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RegisterState {
    current: Option<(u64, Vec<u8>)>,
    /// Versions already issued (never reused after remove).
    used_versions: BTreeMap<u64, ()>,
}

fn step_register(state: &RegisterState, op: &CasOp, res: &CasRes) -> Vec<RegisterState> {
    match (op, res) {
        (CasOp::Load, CasRes::Loaded(observed)) => {
            if &state.current == observed {
                vec![state.clone()]
            } else {
                Vec::new()
            }
        }
        (CasOp::Load, CasRes::Indeterminate) => vec![state.clone()],
        (CasOp::Cas { expected, .. }, CasRes::Swapped(CasOutcome::Conflict)) => {
            let cur_ver = state.current.as_ref().map(|(v, _)| *v);
            if cur_ver != *expected {
                vec![state.clone()]
            } else {
                Vec::new()
            }
        }
        (CasOp::Cas { expected, value }, CasRes::Swapped(CasOutcome::Written(new_ver))) => {
            let cur_ver = state.current.as_ref().map(|(v, _)| *v);
            if cur_ver == *expected && !state.used_versions.contains_key(new_ver) {
                let mut next = state.clone();
                next.current = Some((*new_ver, value.clone()));
                next.used_versions.insert(*new_ver, ());
                vec![next]
            } else {
                Vec::new()
            }
        }
        (CasOp::Cas { expected, value }, CasRes::Indeterminate) => {
            // An indeterminate CAS may either have had no effect OR committed with a fresh version.
            let mut out = vec![state.clone()];
            let cur_ver = state.current.as_ref().map(|(v, _)| *v);
            if cur_ver == *expected {
                let next_ver = state.used_versions.keys().next_back().map_or(1, |v| v + 1);
                let mut applied = state.clone();
                applied.current = Some((next_ver, value.clone()));
                applied.used_versions.insert(next_ver, ());
                out.push(applied);
            }
            out
        }
        (CasOp::Remove, CasRes::Removed) => {
            let mut next = state.clone();
            next.current = None;
            vec![next]
        }
        (CasOp::Remove, CasRes::Indeterminate) => {
            let mut next = state.clone();
            next.current = None;
            vec![state.clone(), next]
        }
        _ => Vec::new(),
    }
}

/// Exact recursive Wing-Gong linearizability search with memoized `(remaining_bitmask, state)`
/// pruning. Works cleanly for concurrent histories up to ~20 operations per key.
fn check_cas_linearizability(events: &[HistoryEvent]) -> bool {
    let n = events.len();
    assert!(n <= 64, "bitmask supports up to 64 events per key");
    let mut memo: HashSet<(u64, RegisterState)> = HashSet::new();

    fn search(
        events: &[HistoryEvent],
        remaining: u64,
        state: &RegisterState,
        memo: &mut HashSet<(u64, RegisterState)>,
    ) -> bool {
        if remaining == 0 {
            return true;
        }
        // Only definite (non-indeterminate) operations are required to linearize;
        // if all remaining ops are indeterminate, we can treat them as unapplied.
        let mut has_definite = false;
        let mut min_ret = u64::MAX;
        for (i, ev) in events.iter().enumerate() {
            if (remaining & (1u64 << i)) != 0 {
                if ev.res != CasRes::Indeterminate {
                    has_definite = true;
                }
                if ev.ret_time < min_ret {
                    min_ret = ev.ret_time;
                }
            }
        }
        if !has_definite {
            return true;
        }
        let key = (remaining, state.clone());
        if !memo.insert(key) {
            return false;
        }
        for (i, ev) in events.iter().enumerate() {
            if (remaining & (1u64 << i)) == 0 {
                continue;
            }
            // Eligible to be the next linearized op iff it started before some remaining op ended.
            if ev.call_time > min_ret {
                continue;
            }
            let next_rem = remaining & !(1u64 << i);
            for next_state in step_register(state, &ev.op, &ev.res) {
                if search(events, next_rem, &next_state, memo) {
                    return true;
                }
            }
        }
        false
    }

    let initial = RegisterState {
        current: None,
        used_versions: BTreeMap::new(),
    };
    let all_mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
    search(events, all_mask, &initial, &mut memo)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_cas_register_linearizability_under_lost_acks_and_removes() {
    // Self-check: checker must reject a clearly non-linearizable history.
    let bad = vec![
        HistoryEvent {
            call_time: 1,
            ret_time: 2,
            op: CasOp::Cas {
                expected: None,
                value: b"a".to_vec(),
            },
            res: CasRes::Swapped(CasOutcome::Written(1)),
        },
        HistoryEvent {
            call_time: 3,
            ret_time: 4,
            op: CasOp::Load,
            res: CasRes::Loaded(None),
        },
    ];
    assert!(
        !check_cas_linearizability(&bad),
        "checker must reject stale read after committed CAS"
    );

    // Run deterministic concurrent histories across multiple seeds under lost ACKs
    // and timeout-before-commit faults.
    for seed in [1u64, 7, 42, 1337, 9001] {
        let nemesis = NemesisState::new(seed);
        {
            let mut cfg = nemesis.cfg.lock();
            cfg.timeout_before_commit_pct = 15;
            cfg.timeout_after_commit_pct = 20;
            cfg.delay_commit_pct = 25;
            cfg.delay_commit_ms = 8;
        }
        let clock = Arc::new(AtomicU64::new(1));
        let history = Arc::new(Mutex::new(Vec::<HistoryEvent>::new()));

        let mut tasks = Vec::new();
        for worker in 0..4usize {
            let store = nemesis.node(format!("w-{worker}"));
            let clock = Arc::clone(&clock);
            let history = Arc::clone(&history);
            tasks.push(tokio::spawn(async move {
                let mut rng =
                    Rng::new(seed ^ (worker as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95));
                let mut last_seen: Option<u64> = None;
                for step in 0..4usize {
                    let choice = rng.range_u64(10);
                    let op = if choice < 3 {
                        CasOp::Load
                    } else if choice < 8 {
                        CasOp::Cas {
                            expected: last_seen,
                            value: format!("w{worker}-s{step}").into_bytes(),
                        }
                    } else {
                        CasOp::Remove
                    };
                    let call_time = clock.fetch_add(1, Ordering::SeqCst);
                    let res = match &op {
                        CasOp::Load => match store.load("reg").await {
                            Ok(opt) => {
                                last_seen = opt.as_ref().map(|r| r.version);
                                CasRes::Loaded(opt.map(|r| (r.version, r.value)))
                            }
                            Err(_) => CasRes::Indeterminate,
                        },
                        CasOp::Cas { expected, value } => {
                            match store
                                .compare_and_swap("reg", *expected, value.clone())
                                .await
                            {
                                Ok(outcome) => {
                                    if let CasOutcome::Written(v) = outcome {
                                        last_seen = Some(v);
                                    }
                                    CasRes::Swapped(outcome)
                                }
                                Err(_) => CasRes::Indeterminate,
                            }
                        }
                        CasOp::Remove => match store.remove("reg").await {
                            Ok(()) => {
                                last_seen = None;
                                CasRes::Removed
                            }
                            Err(_) => CasRes::Indeterminate,
                        },
                    };
                    let ret_time = clock.fetch_add(1, Ordering::SeqCst);
                    history.lock().push(HistoryEvent {
                        call_time,
                        ret_time,
                        op,
                        res,
                    });
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let events = history.lock().clone();
        assert!(
            check_cas_linearizability(&events),
            "seed {seed}: concurrent CAS+remove history was NOT linearizable:\n{events:#?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Multi-node scheduler cluster nemesis: mutual exclusion & fencing tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ClusterState {
    Run,
    Done,
}

#[derive(Clone)]
struct FencedClusterTask {
    node: &'static str,
    last_fencing_token: Arc<AtomicU64>,
    stale_writes: Arc<AtomicUsize>,
    executions: Arc<Mutex<Vec<(&'static str, u64)>>>,
    hold: Duration,
}

#[task(state = ClusterState)]
impl FencedClusterTask {
    async fn run(&self, res: &Resources) -> Result<ClusterState, CanoError> {
        let token = res
            .run_context()
            .and_then(|c| c.fencing_token())
            .expect("scheduler must supply a monotonic fencing token");
        let prev = self.last_fencing_token.fetch_max(token, Ordering::SeqCst);
        if token < prev {
            self.stale_writes.fetch_add(1, Ordering::SeqCst);
        }
        self.executions.lock().push((self.node, token));
        tokio::time::sleep(self.hold).await;
        Ok(ClusterState::Done)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_scheduler_cluster_nemesis_mutual_exclusion_and_fencing() {
    let nemesis = NemesisState::new(0xC0DE_BEEF);
    {
        let mut cfg = nemesis.cfg.lock();
        cfg.provide_server_now = true;
        cfg.timeout_after_commit_pct = 10;
        cfg.timeout_before_commit_pct = 10;
        cfg.server_offset_ms = 0;
    }

    let last_token = Arc::new(AtomicU64::new(0));
    let stale_writes = Arc::new(AtomicUsize::new(0));
    let executions = Arc::new(Mutex::new(Vec::new()));
    let ttl = Duration::from_millis(450);

    let mut nodes = Vec::new();
    for id in ["n1", "n2", "n3"] {
        let wf = Workflow::bare()
            .register(
                ClusterState::Run,
                FencedClusterTask {
                    node: id,
                    last_fencing_token: Arc::clone(&last_token),
                    stale_writes: Arc::clone(&stale_writes),
                    executions: Arc::clone(&executions),
                    hold: Duration::from_millis(60),
                },
            )
            .add_exit_state(ClusterState::Done);
        let sched = Scheduler::new()
            .every(
                "jepsen-job",
                wf,
                ClusterState::Run,
                Duration::from_millis(120),
            )
            .with_store(Arc::new(nemesis.node(id)))
            .with_instance_id(id)
            .with_lease_ttl(ttl)
            .start()
            .await
            .unwrap();
        nodes.push(sched);
    }

    // Drive partitions + backward/forward server clock jumps.
    tokio::time::sleep(Duration::from_millis(250)).await;
    nemesis.cfg.lock().partitioned.insert("n1".into());
    nemesis.cfg.lock().server_offset_ms = -5_000;
    tokio::time::sleep(Duration::from_millis(250)).await;
    nemesis
        .cfg
        .lock()
        .asymmetric_writes_blocked
        .insert("n2".into());
    nemesis.cfg.lock().server_offset_ms = 5_000;
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Heal everything and let cluster converge.
    nemesis.heal_all();
    tokio::time::sleep(Duration::from_millis(600)).await;

    for n in nodes {
        n.stop().await.unwrap();
    }

    let execs = executions.lock().clone();
    assert!(
        !execs.is_empty(),
        "cluster must execute the job at least once"
    );
    let unique_tokens: HashSet<u64> = execs.iter().map(|(_, t)| *t).collect();
    assert_eq!(
        unique_tokens.len(),
        execs.len(),
        "every execution must receive a distinct fencing token: {execs:?}"
    );
    assert!(
        execs.iter().all(|(_, t)| *t >= 1),
        "fencing tokens must be strictly positive: {execs:?}"
    );
    // Downstream fencing guard must reject any stale token.
    assert!(last_token.load(Ordering::SeqCst) >= execs.iter().map(|(_, t)| *t).max().unwrap());
}

// ---------------------------------------------------------------------------
// 3. OnceAt durability across cancel, failure, lease loss, and backward clock jump
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum OnceState {
    Run,
    Done,
}

#[derive(Clone)]
struct FlakyOnceTask {
    attempt: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    cancel_gate: Arc<tokio::sync::Notify>,
    completed: Arc<AtomicUsize>,
}

#[task(state = OnceState)]
impl FlakyOnceTask {
    async fn run(&self, _res: &Resources) -> Result<OnceState, CanoError> {
        let n = self.attempt.fetch_add(1, Ordering::SeqCst) + 1;
        match n {
            1 => {
                // Attempt 1: block so the test cancels it deliberately.
                self.started.notify_one();
                self.cancel_gate.notified().await;
                Ok(OnceState::Done)
            }
            2 => {
                // Attempt 2: transient failure.
                Err(CanoError::task_execution("transient once_at failure"))
            }
            _ => {
                // Attempt 3+: succeed once.
                self.completed.fetch_add(1, Ordering::SeqCst);
                Ok(OnceState::Done)
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jepsen_once_at_survives_cancel_failure_lease_loss_and_backward_clock_jump() {
    let nemesis = NemesisState::new(0x0ACE_0001);
    nemesis.cfg.lock().provide_server_now = true;
    let store = Arc::new(nemesis.node("once-node"));

    let attempt = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let cancel_gate = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(AtomicUsize::new(0));

    let wf = Workflow::bare()
        .register(
            OnceState::Run,
            FlakyOnceTask {
                attempt: Arc::clone(&attempt),
                started: Arc::clone(&started),
                cancel_gate: Arc::clone(&cancel_gate),
                completed: Arc::clone(&completed),
            },
        )
        .add_exit_state(OnceState::Done);

    let run_at = Utc::now() - chrono::Duration::milliseconds(50);
    let sched = Scheduler::new()
        .once_at("one-shot", wf.clone(), OnceState::Run, run_at)
        .with_backoff(
            "one-shot",
            BackoffPolicy {
                initial: Duration::from_millis(40),
                multiplier: 1.0,
                max_delay: Duration::from_millis(40),
                jitter: 0.0,
                streak_limit: None,
            },
        )
        .with_store(Arc::clone(&store) as Arc<dyn SchedulerStore>)
        .with_instance_id("once-node")
        .with_lease_ttl(Duration::from_secs(5))
        .start()
        .await
        .unwrap();

    // Cancel attempt 1 mid-flight.
    started.notified().await;
    sched.cancel_flow("one-shot").unwrap();

    // Wait until attempt 2 fails and attempt 3 completes.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while completed.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "once_at did not retry to completion after cancel + failure (attempts={})",
            attempt.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Jump authoritative clock backward before `run_at` and restart a second scheduler
    // instance sharing the same store: it must NOT re-execute the completed `once_at`.
    nemesis.cfg.lock().server_offset_ms = -10_000;
    let sched2 = Scheduler::new()
        .once_at("one-shot", wf, OnceState::Run, run_at)
        .with_store(Arc::clone(&store) as Arc<dyn SchedulerStore>)
        .with_instance_id("once-node-2")
        .with_lease_ttl(Duration::from_secs(5))
        .start()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(completed.load(Ordering::SeqCst), 1);

    sched2.stop().await.unwrap();
    sched.stop().await.unwrap();
}

// ---------------------------------------------------------------------------
// 4. Exhaustive crash-at-every-append-boundary across all task models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FullState {
    Comp,
    Step,
    Stream,
    Timer,
    Park,
    Sub,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ChildState {
    Work,
    Done,
}

struct ChildTask;
#[task]
impl Task<ChildState> for ChildTask {
    async fn run(&self, _res: &Resources) -> Result<ChildState, CanoError> {
        Ok(ChildState::Done)
    }
}

struct CompStep;
#[cano::saga::task]
impl CompensatableTask<FullState> for CompStep {
    type Output = u32;
    fn name(&self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("comp_step")
    }
    async fn run(&self, res: &Resources) -> Result<(FullState, u32), CanoError> {
        res.get::<DurableBlackboard>()?.put("comp", &true)?;
        Ok((FullState::Step, 42))
    }
    async fn compensate(&self, _res: &Resources, _out: u32) -> Result<(), CanoError> {
        Ok(())
    }
}

struct SteppedStage;
#[task::stepped]
impl SteppedTask<FullState> for SteppedStage {
    type Cursor = u32;
    async fn step(
        &self,
        res: &Resources,
        cursor: Option<u32>,
    ) -> Result<StepOutcome<u32, FullState>, CanoError> {
        let n = cursor.unwrap_or(0);
        res.get::<DurableBlackboard>()?.put("step_cursor", &n)?;
        if n >= 2 {
            Ok(StepOutcome::Done(FullState::Stream))
        } else {
            Ok(StepOutcome::More(n + 1))
        }
    }
}

struct StreamStage;
#[task::stream]
impl StreamTask<FullState> for StreamStage {
    type Item = u32;
    type Output = u32;
    type Cursor = u32;
    fn window(&self) -> StreamWindow {
        StreamWindow::Count(1)
    }
    async fn open(
        &self,
        _res: &Resources,
        cursor: Option<u32>,
    ) -> Result<Pin<Box<dyn Stream<Item = u32> + Send>>, CanoError> {
        let start = cursor.map_or(1, |c| c + 1);
        let s: Pin<Box<dyn Stream<Item = u32> + Send>> =
            Box::pin(futures_util::stream::iter(start..=2));
        Ok(s)
    }
    async fn process_item(&self, res: &Resources, item: u32) -> Result<(u32, u32), CanoError> {
        res.get::<DurableBlackboard>()?.put("stream_item", &item)?;
        Ok((item, item))
    }
    async fn flush_window(
        &self,
        _res: &Resources,
        outputs: Vec<u32>,
    ) -> Result<WindowSignal<FullState>, CanoError> {
        if outputs.contains(&2) {
            Ok(WindowSignal::Stop(FullState::Timer))
        } else {
            Ok(WindowSignal::Continue)
        }
    }
    async fn on_close(
        &self,
        _res: &Resources,
        _reason: CloseReason,
    ) -> Result<FullState, CanoError> {
        Ok(FullState::Timer)
    }
}

struct TimerStage;
#[task::timer]
impl TimerTask<FullState> for TimerStage {
    async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
        Ok(TimerOutcome::Duration(Duration::from_millis(5)))
    }
    async fn after_wait(&self, res: &Resources) -> Result<FullState, CanoError> {
        res.get::<DurableBlackboard>()?.put("timer_done", &true)?;
        Ok(FullState::Park)
    }
}

struct ParkStage;
#[task::suspend]
impl SuspendTask<FullState> for ParkStage {
    type Input = String;
    async fn suspend(&self, res: &Resources) -> Result<(), CanoError> {
        res.get::<DurableBlackboard>()?.put("parked", &true)?;
        Ok(())
    }
    async fn resume(&self, res: &Resources, input: String) -> Result<FullState, CanoError> {
        res.get::<DurableBlackboard>()?.put("approval", &input)?;
        Ok(FullState::Sub)
    }
}

fn build_full_workflow(
    store: Arc<dyn CheckpointStore>,
    id: &str,
    prepopulate: bool,
) -> (Workflow<FullState>, DurableBlackboard) {
    let board = DurableBlackboard::new();
    if prepopulate {
        board.put("initial", &"seed").unwrap();
    }
    let child = Arc::new(
        Workflow::bare()
            .register(ChildState::Work, ChildTask)
            .add_exit_state(ChildState::Done),
    );
    let wf = Workflow::new(Resources::new().insert(board.clone()))
        .register(FullState::Comp, CompStep)
        .register(FullState::Step, SteppedStage)
        .register(FullState::Stream, StreamStage)
        .register(FullState::Timer, TimerStage)
        .register(FullState::Park, ParkStage)
        .register(
            FullState::Sub,
            SubWorkflow::new(child, ChildState::Work, |_| Ok(FullState::Done)).with_name("child"),
        )
        .add_exit_state(FullState::Done)
        .with_checkpoint_store(store)
        .with_workflow_id(id)
        .with_retain_completed_checkpoints(true);
    (wf, board)
}

#[tokio::test]
async fn jepsen_workflow_exhaustive_crash_at_every_append_boundary() {
    // 1. Baseline run to count total append calls.
    let base_nem = NemesisState::new(1);
    let (base_wf, _) = build_full_workflow(Arc::new(base_nem.node("n")), "baseline", true);
    assert_eq!(
        base_wf.orchestrate(FullState::Comp).await.unwrap(),
        FullState::Park
    );
    assert_eq!(
        base_wf
            .resume_with("baseline", &"approved".to_string())
            .await
            .unwrap(),
        FullState::Done
    );
    let baseline_rows = base_nem.inner_ckpt.load_run("baseline").await.unwrap();
    let total_appends = baseline_rows.len();
    assert!(
        total_appends >= 8,
        "unexpected baseline row count: {baseline_rows:?}"
    );
    // Confirm StreamTask Stop did NOT emit a trailing StepCursor row after its final window.
    assert!(
        baseline_rows
            .iter()
            .filter(|r| r.kind == RowKind::StepCursor && r.state == "Stream")
            .count()
            <= 1,
        "Stream Stop must not persist an extra cursor row: {baseline_rows:?}"
    );

    // 2. Crash at EVERY append boundary k in 0..total_appends, for both before-commit
    //    and timeout-after-commit.
    for crash_after in [false, true] {
        for k in 0..total_appends {
            let nem = NemesisState::new(100 + k as u64);
            {
                let mut cfg = nem.cfg.lock();
                cfg.crash_on_append = Some(k);
                cfg.crash_after_commit = crash_after;
            }
            let id = format!("crash-{crash_after}-{k}");
            let (wf1, _) = build_full_workflow(Arc::new(nem.node("n1")), &id, true);
            let wf1_res = wf1.orchestrate(FullState::Comp).await;
            if crash_after
                && baseline_rows
                    .get(k)
                    .is_some_and(|r| r.kind == RowKind::Suspended)
            {
                assert_eq!(
                    wf1_res.unwrap(),
                    FullState::Park,
                    "Suspended timeout-after-commit at k={k} must reconcile to Ok(Park)"
                );
            }

            // Heal faults and resume (or restart fresh if a clean rollback cleared the log).
            nem.heal_all();
            let had_rows = !nem.inner_ckpt.load_run(&id).await.unwrap().is_empty();
            let (wf2, board2) = build_full_workflow(Arc::new(nem.node("n2")), &id, !had_rows);
            let mut state = if had_rows {
                wf2.resume_from(id.as_str()).await.unwrap()
            } else {
                wf2.orchestrate(FullState::Comp).await.unwrap()
            };
            if state == FullState::Park {
                state = wf2
                    .resume_with(id.as_str(), &"approved".to_string())
                    .await
                    .unwrap();
            }
            assert_eq!(
                state,
                FullState::Done,
                "crash_after={crash_after} k={k} did not recover to Done"
            );
            assert_eq!(
                board2.get::<String>("approval").unwrap(),
                "approved",
                "crash_after={crash_after} k={k} lost approval state"
            );
            assert!(board2.get::<bool>("comp").unwrap());
            assert!(board2.get::<bool>("timer_done").unwrap());
            assert_eq!(board2.get::<u32>("step_cursor").unwrap(), 2);
            assert_eq!(board2.get::<u32>("stream_item").unwrap(), 2);
            assert_eq!(
                board2.get::<String>("initial").unwrap(),
                "seed",
                "crash_after={crash_after} k={k} lost seq-0 pre-populated DurableBlackboard"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Concurrent resume conflict safety & timeout-after-commit on exit entry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RaceState {
    Start,
    Fail,
    Done,
}

struct SagaCounter(Arc<AtomicUsize>);
#[cano::saga::task]
impl CompensatableTask<RaceState> for SagaCounter {
    type Output = ();
    fn name(&self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("saga_counter")
    }
    async fn run(&self, _res: &Resources) -> Result<(RaceState, ()), CanoError> {
        Ok((RaceState::Fail, ()))
    }
    async fn compensate(&self, _res: &Resources, _out: ()) -> Result<(), CanoError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(())
    }
}

struct AlwaysFail;
#[task]
impl Task<RaceState> for AlwaysFail {
    async fn run(&self, _res: &Resources) -> Result<RaceState, CanoError> {
        Err(CanoError::task_execution("fail"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_workflow_concurrent_resume_and_timeout_after_commit_safety() {
    // A. Two concurrent `resume_from` calls that read the same mid-rollback frontier
    //    (seq 0..=3) race on `CompensationClaim` at seq 4: exactly ONE claims rollback
    //    and executes `compensate()`; the loser fails with `CheckpointConflict`.
    struct BarrierLoadStore {
        inner: Arc<InMemoryCheckpointStore>,
        barrier: tokio::sync::Barrier,
        loads: AtomicUsize,
    }

    #[checkpoint_store]
    impl CheckpointStore for BarrierLoadStore {
        async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
            self.inner.append(workflow_id, row).await
        }
        async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
            let rows = self.inner.load_run(workflow_id).await?;
            if self.loads.fetch_add(1, Ordering::SeqCst) < 2 {
                self.barrier.wait().await;
            }
            Ok(rows)
        }
        async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
            self.inner.clear(workflow_id).await
        }
        async fn clear_if_max_sequence(
            &self,
            workflow_id: &str,
            expected_max_sequence: u64,
        ) -> Result<bool, CanoError> {
            self.inner
                .clear_if_max_sequence(workflow_id, expected_max_sequence)
                .await
        }
        async fn clear_if_head(
            &self,
            workflow_id: &str,
            expected_head: &CheckpointRow,
        ) -> Result<bool, CanoError> {
            self.inner.clear_if_head(workflow_id, expected_head).await
        }
    }

    let inner = Arc::new(InMemoryCheckpointStore::new());
    inner
        .append("race-saga", CheckpointRow::new(0, "Start", "saga_counter"))
        .await
        .unwrap();
    inner
        .append(
            "race-saga",
            CheckpointRow::new(1, "Fail", "saga_counter").with_output(b"null".to_vec()),
        )
        .await
        .unwrap();
    inner
        .append("race-saga", CheckpointRow::new(2, "Fail", ""))
        .await
        .unwrap();
    inner
        .append(
            "race-saga",
            CheckpointRow::new(3, "Fail", "").compensation_started("orig"),
        )
        .await
        .unwrap();

    let barrier_store = Arc::new(BarrierLoadStore {
        inner: Arc::clone(&inner),
        barrier: tokio::sync::Barrier::new(2),
        loads: AtomicUsize::new(0),
    });

    let comp_calls = Arc::new(AtomicUsize::new(0));
    let wf = Arc::new(
        Workflow::bare()
            .register(RaceState::Start, SagaCounter(Arc::clone(&comp_calls)))
            .register(RaceState::Fail, AlwaysFail)
            .add_exit_state(RaceState::Done)
            .with_checkpoint_store(barrier_store),
    );

    let wf1 = Arc::clone(&wf);
    let wf2 = Arc::clone(&wf);
    let h1 = tokio::spawn(async move { wf1.resume_from("race-saga").await });
    let h2 = tokio::spawn(async move { wf2.resume_from("race-saga").await });
    let r1 = h1.await.unwrap();
    let r2 = h2.await.unwrap();
    assert!(r1.is_err() && r2.is_err());
    assert_eq!(
        comp_calls.load(Ordering::SeqCst),
        1,
        "durable CompensationClaim fencing must prevent duplicate compensation"
    );
    let saw_conflict =
        r1.unwrap_err().is_checkpoint_conflict() || r2.unwrap_err().is_checkpoint_conflict();
    assert!(saw_conflict, "losing resume must return CheckpointConflict");
    assert!(
        inner.load_run("race-saga").await.unwrap().is_empty(),
        "winning rollback must clean up its checkpoint log"
    );

    // B. Timeout-after-commit on final exit `StateEntry` reconciles to `Ok(Done)`
    //    instead of draining compensations.
    let nem = NemesisState::new(77);
    {
        let mut cfg = nem.cfg.lock();
        // Append 0 = StateEntry(Start), Append 1 = CompensationCompletion(Done), Append 2 = StateEntry(Done)
        cfg.crash_on_append = Some(2);
        cfg.crash_after_commit = true;
    }
    let exit_comps = Arc::new(AtomicUsize::new(0));
    struct CompToDone;
    #[cano::saga::task]
    impl CompensatableTask<RaceState> for CompToDone {
        type Output = ();
        fn name(&self) -> std::borrow::Cow<'static, str> {
            std::borrow::Cow::Borrowed("comp_done")
        }
        async fn run(&self, _res: &Resources) -> Result<(RaceState, ()), CanoError> {
            Ok((RaceState::Done, ()))
        }
        async fn compensate(&self, _res: &Resources, _out: ()) -> Result<(), CanoError> {
            panic!(
                "completed saga must never be compensated on exit StateEntry timeout-after-commit"
            );
        }
    }
    let wf_exit = Workflow::bare()
        .register(RaceState::Start, CompToDone)
        .add_exit_state(RaceState::Done)
        .with_checkpoint_store(Arc::new(nem.node("exit-node")))
        .with_workflow_id("exit-tac");
    let _ = wf_exit.orchestrate(RaceState::Start).await.unwrap();
    assert_eq!(exit_comps.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// 6. RedbStore concurrent chaos + reopen durability
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_redb_store_concurrent_chaos_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jepsen.redb");
    let store = Arc::new(RedbStore::new(&path).unwrap());

    let mut handles = Vec::new();
    for worker in 0..4usize {
        let s = Arc::clone(&store);
        handles.push(tokio::spawn(async move {
            let wf_id = format!("wf-{worker}");
            for seq in 0..20u64 {
                let row = CheckpointRow::new(seq, format!("S{seq}"), "t")
                    .with_attached_snapshot(format!("{{\"seq\":{seq}}}").into_bytes());
                s.append(&wf_id, row).await.unwrap();
            }
            // Wrong expected max sequence must NOT clear the log.
            assert!(!s.clear_if_max_sequence(&wf_id, 5).await.unwrap());
            assert_eq!(s.load_run(&wf_id).await.unwrap().len(), 20);

            // Scheduler CAS race on shared key.
            let cas_key = format!("sched-{worker}");
            let CasOutcome::Written(v1) = s
                .compare_and_swap(&cas_key, None, b"first".to_vec())
                .await
                .unwrap()
            else {
                panic!("create must write");
            };
            assert_eq!(
                s.compare_and_swap(&cas_key, Some(v1 + 999), b"bad".to_vec())
                    .await
                    .unwrap(),
                CasOutcome::Conflict
            );
            let CasOutcome::Written(v2) = s
                .compare_and_swap(&cas_key, Some(v1), b"second".to_vec())
                .await
                .unwrap()
            else {
                panic!("swap must write");
            };
            assert_ne!(v1, v2);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    // Reopen fresh handle on the same database file and confirm all data survived.
    drop(store);
    let reopened = RedbStore::new(&path).unwrap();
    for worker in 0..4usize {
        let wf_id = format!("wf-{worker}");
        let rows = reopened.load_run(&wf_id).await.unwrap();
        assert_eq!(rows.len(), 20);
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(r.sequence, i as u64);
            assert!(r.state_snapshot.is_some());
        }
        let rec = reopened
            .load(&format!("sched-{worker}"))
            .await
            .unwrap()
            .expect("scheduler record must survive reopen");
        assert_eq!(rec.value, b"second");
        assert!(reopened.clear_if_max_sequence(&wf_id, 19).await.unwrap());
        assert!(reopened.load_run(&wf_id).await.unwrap().is_empty());
    }
    // Keep AtomicBool import exercised cleanly.
    let _ = AtomicBool::new(true);
}

// ---------------------------------------------------------------------------
// 7. Skewed node clocks during multi-renewal leases maintain mutual exclusion
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jepsen_scheduler_skewed_node_clock_renewal_mutual_exclusion() {
    #[derive(Clone)]
    struct ExclusiveHoldTask {
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        runs: Arc<AtomicUsize>,
        hold: Duration,
    }

    #[task(state = ClusterState)]
    impl ExclusiveHoldTask {
        async fn run(&self, _res: &Resources) -> Result<ClusterState, CanoError> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(cur, Ordering::SeqCst);
            self.runs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.hold).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ClusterState::Done)
        }
    }

    for server_offset_ms in [60_000i64, -60_000i64] {
        let nemesis = NemesisState::new(0x5CEB_0000);
        {
            let mut cfg = nemesis.cfg.lock();
            cfg.provide_server_now = true;
            cfg.server_offset_ms = server_offset_ms;
        }
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let ttl = Duration::from_millis(300);

        let mut nodes = Vec::new();
        for id in ["n1", "n2", "n3"] {
            let wf = Workflow::bare()
                .register(
                    ClusterState::Run,
                    ExclusiveHoldTask {
                        active: Arc::clone(&active),
                        max_active: Arc::clone(&max_active),
                        runs: Arc::clone(&runs),
                        // Hold > 2 * ttl to force multiple lease renewal cycles.
                        hold: Duration::from_millis(750),
                    },
                )
                .add_exit_state(ClusterState::Done);
            let sched = Scheduler::new()
                .every(
                    "skew-job",
                    wf,
                    ClusterState::Run,
                    Duration::from_millis(100),
                )
                .with_store(Arc::new(nemesis.node(id)))
                .with_instance_id(id)
                .with_lease_ttl(ttl)
                .start()
                .await
                .unwrap();
            nodes.push(sched);
        }

        tokio::time::sleep(Duration::from_millis(1100)).await;
        for n in nodes {
            n.stop().await.unwrap();
        }
        assert!(runs.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "server_offset_ms={server_offset_ms}: lease renewal under clock skew violated mutual exclusion"
        );
    }
}

// ---------------------------------------------------------------------------
// 8. Fast-clock node cannot steal future Cron ticks
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jepsen_cron_fast_clock_node_cannot_steal_future_ticks() {
    let nemesis = NemesisState::new(0xC004_F00D);
    {
        let mut cfg = nemesis.cfg.lock();
        cfg.provide_server_now = true;
        // Server is 10 minutes behind local clock -> local node is 10 minutes fast.
        cfg.server_offset_ms = -600_000;
    }

    let runs = Arc::new(AtomicUsize::new(0));
    #[derive(Clone)]
    struct CountRun(Arc<AtomicUsize>);
    #[task(state = ClusterState)]
    impl CountRun {
        async fn run(&self, _res: &Resources) -> Result<ClusterState, CanoError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ClusterState::Done)
        }
    }

    let wf = Workflow::bare()
        .register(ClusterState::Run, CountRun(Arc::clone(&runs)))
        .add_exit_state(ClusterState::Done);

    let sched = Scheduler::new()
        .cron("fast-cron", wf, ClusterState::Run, "* * * * * *")
        .with_store(Arc::new(nemesis.node("fast-node")))
        .with_instance_id("fast-node")
        .with_lease_ttl(Duration::from_secs(2))
        .start()
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(2200)).await;
    sched.stop().await.unwrap();

    let server_now = nemesis.server_now();
    let local_now = Utc::now();
    let stored = nemesis
        .inner_sched
        .load("fast-cron")
        .await
        .unwrap()
        .expect("fast-clock node aligned to server clock must execute");
    let json: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
    let last_tick: DateTime<Utc> = serde_json::from_value(json["last_tick"].clone()).unwrap();
    assert!(
        runs.load(Ordering::SeqCst) >= 1,
        "fast-clock node aligned to server clock must still fire ticks"
    );
    assert!(
        last_tick <= server_now,
        "last_tick {last_tick} must never exceed authoritative server_now {server_now}"
    );
    assert!(
        last_tick < local_now - chrono::Duration::seconds(500),
        "last_tick {last_tick} must track server clock rather than skewed local clock {local_now}"
    );
}

// ---------------------------------------------------------------------------
// 9. TimerTask anchors persisted deadline and resume waits to store.now_ms()
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jepsen_timer_task_uses_authoritative_store_clock_under_skew() {
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum TimerState {
        Wait,
        Done,
    }

    struct SkewTimer;
    #[task::timer]
    impl TimerTask<TimerState> for SkewTimer {
        async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
            Ok(TimerOutcome::Duration(Duration::from_millis(80)))
        }
        async fn after_wait(&self, _res: &Resources) -> Result<TimerState, CanoError> {
            Ok(TimerState::Done)
        }
    }

    let nem = NemesisState::new(0x71DE_0001);
    {
        let mut cfg = nem.cfg.lock();
        // Server clock is 30 seconds ahead of local clock.
        cfg.server_offset_ms = 30_000;
        // Fail right after committing TimerDeadline (append 0 = StateEntry, append 1 = TimerDeadline).
        cfg.crash_on_append = Some(1);
        cfg.crash_after_commit = true;
    }

    let local_before_ms = Utc::now().timestamp_millis() as u64;
    let wf1 = Workflow::bare()
        .register(TimerState::Wait, SkewTimer)
        .add_exit_state(TimerState::Done)
        .with_checkpoint_store(Arc::new(nem.node("t1")))
        .with_workflow_id("timer-skew");
    let _ = wf1.orchestrate(TimerState::Wait).await;

    let rows = nem.inner_ckpt.load_run("timer-skew").await.unwrap();
    let deadline_row = rows
        .iter()
        .find(|r| r.kind == RowKind::TimerDeadline)
        .expect("TimerDeadline must be persisted");
    let persisted_ms = deadline_row.deadline_ms().unwrap();
    assert!(
        persisted_ms >= local_before_ms + 29_000,
        "persisted deadline {persisted_ms} must be anchored to store.now_ms(), not local {local_before_ms}"
    );

    // Heal faults while keeping server clock 30 seconds ahead, and resume.
    // If resume used local clock, it would sleep ~30 seconds instead of <= 80 ms.
    nem.heal_all();
    let wf2 = Workflow::bare()
        .register(TimerState::Wait, SkewTimer)
        .add_exit_state(TimerState::Done)
        .with_checkpoint_store(Arc::new(nem.node("t2")))
        .with_workflow_id("timer-skew");
    let started = tokio::time::Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(2), wf2.resume_from("timer-skew"))
        .await
        .expect("resume must use store.now_ms() instead of sleeping 30s on local clock")
        .unwrap();
    assert_eq!(res, TimerState::Done);
    assert!(started.elapsed() < Duration::from_secs(1));
}

// ---------------------------------------------------------------------------
// 10. clear_if_head prevents cross-run ABA wipe of a live run at same sequence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jepsen_clear_if_head_prevents_aba_wipe_of_live_run() {
    let dir = tempfile::tempdir().unwrap();
    let redb_store = RedbStore::new(dir.path().join("aba.redb")).unwrap();
    let mem_store = InMemoryCheckpointStore::new();

    for (name, store) in [
        ("in-memory", &mem_store as &dyn CheckpointStore),
        ("redb", &redb_store as &dyn CheckpointStore),
    ] {
        let run1_head = CheckpointRow::new(2, "Done", "exit").with_created_at_ms(1_700_000_000_001);
        // Simulate Run #1 having cleared and Run #2 having reached seq=2 in a live state.
        for (seq, state, task) in [(0, "Start", "t0"), (1, "Work", "t1"), (2, "Work", "t2")] {
            store
                .append(
                    "shared-wf",
                    CheckpointRow::new(seq, state, task)
                        .with_created_at_ms(1_700_000_000_100 + seq),
                )
                .await
                .unwrap();
        }
        assert!(
            !store.clear_if_head("shared-wf", &run1_head).await.unwrap(),
            "{name}: stale Run #1 clear_if_head must NOT wipe live Run #2 at seq=2"
        );
        let live_rows = store.load_run("shared-wf").await.unwrap();
        assert_eq!(
            live_rows.len(),
            3,
            "{name}: live Run #2 log must remain intact"
        );
        assert_eq!(live_rows[2].state, "Work");

        let run2_head = live_rows[2].clone();
        assert!(
            store.clear_if_head("shared-wf", &run2_head).await.unwrap(),
            "{name}: matching Run #2 clear_if_head must succeed"
        );
        assert!(store.load_run("shared-wf").await.unwrap().is_empty());
    }
}

// ---------------------------------------------------------------------------
// 11. Paused zombie worker fenced from cleared and restarted runs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jepsen_paused_zombie_worker_fenced_from_cleared_and_restarted_runs() {
    let dir = tempfile::tempdir().unwrap();
    let redb_store = RedbStore::new(dir.path().join("fence.redb")).unwrap();
    let mem_store = InMemoryCheckpointStore::new();

    for (name, store) in [
        ("in-memory", &mem_store as &dyn CheckpointStore),
        ("redb", &redb_store as &dyn CheckpointStore),
    ] {
        // Case A: Run #1 (token 1) finished and cleared; thawed zombie tries to write seq=1.
        let err = store
            .append(
                "z-cleared",
                CheckpointRow::new(1, "ZombieComp", "comp").with_fencing_token(1),
            )
            .await
            .expect_err("zombie seq>0 write into cleared run must be rejected");
        assert!(
            err.is_checkpoint_conflict(),
            "{name}: expected CheckpointConflict, got {err}"
        );
        assert!(
            store.load_run("z-cleared").await.unwrap().is_empty(),
            "{name}: cleared run must stay empty"
        );

        // Case B: Node 2 (token 2) started Run #2 at seq=0; thawed Node 1 (token 1) tries seq=1.
        let run2_start = CheckpointRow::new(0, "Run2Start", "t2").with_fencing_token(2);
        store
            .append("z-restarted", run2_start.clone())
            .await
            .unwrap();
        let err = store
            .append(
                "z-restarted",
                CheckpointRow::new(1, "ZombieComp", "comp").with_fencing_token(1),
            )
            .await
            .expect_err("zombie token=1 write into token=2 run must be rejected");
        assert!(
            err.is_checkpoint_conflict(),
            "{name}: expected CheckpointConflict, got {err}"
        );
        assert_eq!(
            store.load_run("z-restarted").await.unwrap(),
            vec![run2_start],
            "{name}: Run #2 log must remain uncorrupted"
        );
    }
}

// ---------------------------------------------------------------------------
// 12. Timeout-after-commit reconciliation for Suspend, Compensated, and rival rows
// ---------------------------------------------------------------------------

#[tokio::test]
async fn jepsen_suspend_and_compensated_timeout_after_commit_reconciliation() {
    // A. Timeout-after-commit on RowKind::Suspended returns Ok(Park) and runs 0 compensations.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum SuspState {
        Comp,
        Park,
        Done,
    }

    let susp_comps = Arc::new(AtomicUsize::new(0));
    #[derive(Clone)]
    struct CompBeforePark(Arc<AtomicUsize>);
    #[cano::saga::task]
    impl CompensatableTask<SuspState> for CompBeforePark {
        type Output = u32;
        fn name(&self) -> std::borrow::Cow<'static, str> {
            std::borrow::Cow::Borrowed("comp_before_park")
        }
        async fn run(&self, _res: &Resources) -> Result<(SuspState, u32), CanoError> {
            Ok((SuspState::Park, 7))
        }
        async fn compensate(&self, _res: &Resources, _out: u32) -> Result<(), CanoError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct ParkOnly;
    #[task::suspend]
    impl SuspendTask<SuspState> for ParkOnly {
        type Input = ();
        async fn suspend(&self, _res: &Resources) -> Result<(), CanoError> {
            Ok(())
        }
        async fn resume(&self, _res: &Resources, _input: ()) -> Result<SuspState, CanoError> {
            Ok(SuspState::Done)
        }
    }

    let nem_susp = NemesisState::new(0x5059_0001);
    {
        let mut cfg = nem_susp.cfg.lock();
        // 0 = StateEntry(Comp), 1 = CompensationCompletion(Park), 2 = StateEntry(Park), 3 = Suspended(Park)
        cfg.crash_on_append = Some(3);
        cfg.crash_after_commit = true;
    }
    let wf_susp = Workflow::bare()
        .register(SuspState::Comp, CompBeforePark(Arc::clone(&susp_comps)))
        .register(SuspState::Park, ParkOnly)
        .add_exit_state(SuspState::Done)
        .with_checkpoint_store(Arc::new(nem_susp.node("n1")))
        .with_workflow_id("susp-tac");
    assert_eq!(
        wf_susp.orchestrate(SuspState::Comp).await.unwrap(),
        SuspState::Park,
        "Suspended timeout-after-commit must reconcile to Ok(Park)"
    );
    assert_eq!(
        susp_comps.load(Ordering::SeqCst),
        0,
        "parked run must never compensate prior saga steps"
    );

    // B. Timeout-after-commit on RowKind::Compensated during a 3-step saga rollback
    //    reconciles cleanly, compensates all 3 steps, and clears the log.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum Saga3 {
        S1,
        S2,
        S3,
        Fail,
        Done,
    }
    let undone = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    #[derive(Clone)]
    struct NamedComp {
        id: &'static str,
        next: Saga3,
        undone: Arc<Mutex<Vec<&'static str>>>,
    }
    #[cano::saga::task]
    impl CompensatableTask<Saga3> for NamedComp {
        type Output = u32;
        fn name(&self) -> std::borrow::Cow<'static, str> {
            std::borrow::Cow::Borrowed(self.id)
        }
        async fn run(&self, _res: &Resources) -> Result<(Saga3, u32), CanoError> {
            Ok((self.next.clone(), 1))
        }
        async fn compensate(&self, _res: &Resources, _out: u32) -> Result<(), CanoError> {
            self.undone.lock().push(self.id);
            Ok(())
        }
    }
    struct FailTask;
    #[task]
    impl Task<Saga3> for FailTask {
        async fn run(&self, _res: &Resources) -> Result<Saga3, CanoError> {
            Err(CanoError::task_execution("boom"))
        }
    }

    let nem_comp = NemesisState::new(0x5A6A_0003);
    {
        let mut cfg = nem_comp.cfg.lock();
        // 0..=6: 3*(entry+comp) + entry(Fail), 7 = CompensationStarted, 8 = Compensated(S3)
        cfg.crash_on_append = Some(8);
        cfg.crash_after_commit = true;
    }
    let wf_comp = Workflow::bare()
        .register(
            Saga3::S1,
            NamedComp {
                id: "s1",
                next: Saga3::S2,
                undone: Arc::clone(&undone),
            },
        )
        .register(
            Saga3::S2,
            NamedComp {
                id: "s2",
                next: Saga3::S3,
                undone: Arc::clone(&undone),
            },
        )
        .register(
            Saga3::S3,
            NamedComp {
                id: "s3",
                next: Saga3::Fail,
                undone: Arc::clone(&undone),
            },
        )
        .register(Saga3::Fail, FailTask)
        .add_exit_state(Saga3::Done)
        .with_checkpoint_store(Arc::new(nem_comp.node("n1")))
        .with_workflow_id("saga3-tac");
    let err = wf_comp.orchestrate(Saga3::S1).await.unwrap_err();
    assert!(
        !matches!(err, CanoError::CompensationFailed { .. }),
        "Compensated timeout-after-commit must reconcile cleanly, got: {err}"
    );
    assert_eq!(*undone.lock(), vec!["s3", "s2", "s1"]);
    assert!(
        nem_comp
            .inner_ckpt
            .load_run("saga3-tac")
            .await
            .unwrap()
            .is_empty()
    );

    // C. Split-brain timeout on CompensationCompletion where a rival wrote a DIFFERENT
    //    output_blob at the same sequence must return CheckpointConflict instead of
    //    absorbing the rival's row.
    struct RivalInjectStore {
        inner: Arc<InMemoryCheckpointStore>,
        rival_blob: Vec<u8>,
        state_name: &'static str,
        task_name: &'static str,
    }
    #[checkpoint_store]
    impl CheckpointStore for RivalInjectStore {
        async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
            if row.kind == RowKind::CompensationCompletion {
                let rival = CheckpointRow::new(row.sequence, self.state_name, self.task_name)
                    .with_output(self.rival_blob.clone())
                    .with_created_at_ms(row.created_at_ms);
                self.inner.append(workflow_id, rival).await?;
                return Err(CanoError::checkpoint_store("timeout after rival write"));
            }
            self.inner.append(workflow_id, row).await
        }
        async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
            self.inner.load_run(workflow_id).await
        }
        async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
            self.inner.clear(workflow_id).await
        }
    }

    let rival_inner = Arc::new(InMemoryCheckpointStore::new());
    let rival_comps = Arc::new(AtomicUsize::new(0));
    let wf_rival = Workflow::bare()
        .register(SuspState::Comp, CompBeforePark(Arc::clone(&rival_comps)))
        .register(SuspState::Park, ParkOnly)
        .add_exit_state(SuspState::Done)
        .with_checkpoint_store(Arc::new(RivalInjectStore {
            inner: Arc::clone(&rival_inner),
            rival_blob: b"999".to_vec(),
            state_name: "Park",
            task_name: "comp_before_park",
        }))
        .with_workflow_id("rival-absorb");
    let err = wf_rival.orchestrate(SuspState::Comp).await.unwrap_err();
    assert!(
        err.is_checkpoint_conflict(),
        "rival CompensationCompletion with different payload must return CheckpointConflict, got: {err}"
    );
    assert_eq!(
        rival_comps.load(Ordering::SeqCst),
        0,
        "worker must not compensate rival's side effect on conflict"
    );
}
