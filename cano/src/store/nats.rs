//! [`NatsStore`]: a [`CheckpointStore`] and, with the `scheduler` feature, a
//! `SchedulerStore`, both backed by NATS JetStream Key/Value buckets.
//!
//! **Availability:** since `0.17.0` (`store-nats` feature) · **not wasm-supported** (native only)
//!
//! Compiled with the `store-nats` feature. [`async_nats`] is re-exported here so you can
//! build [`ConnectOptions`](async_nats::ConnectOptions), a client or a JetStream context
//! without adding it as a dependency. `store-nats` does not enable `async-nats`'s `nkeys`
//! feature by default; applications using NKey or JWT credentials should add `async-nats`
//! with the `nkeys` feature in their own `Cargo.toml`.
//!
//! ## Bucket layout
//!
//! The checkpoint bucket, `cano_checkpoints` by default (its stream is `KV_cano_checkpoints`), holds
//! every run. Each row is one key, `{workflow_id}.{sequence}` with the sequence in decimal,
//! whose value is a two-byte `C8` tag (`ROW_TAG_V8`), a random 16-byte write id and the
//! [postcard](https://docs.rs/postcard) encoding of the row (earlier `V2`/`V4`/`V6` payloads remain
//! readable). Workflow id bytes outside `[A-Za-z0-9_-]` are written as
//! `=` and two uppercase hex digits, so `order-1` stays `order-1` and `order.2` becomes
//! `order=2E2`; the empty id is `=`. Keep ids to a few hundred bytes: a key is a NATS
//! subject, and the server limits subject length.
//!
//! - `append` writes with an expected last revision of `0`, so a second write at the same
//!   key fails; the store reports it as a conflict.
//! - `load_run` reads the latest message of every key of the run through an ordered
//!   consumer, skipping delete markers.
//! - `clear` purges the run's subjects from the stream in one request.
//!
//! By default the store creates each bucket on connect with `history: 1` and
//! `StorageType::File` (`num_replicas: 0`, single replica). JetStream file storage syncs
//! asynchronously on its default 2-minute interval unless the server enables
//! `sync_always: true` or the bucket uses `num_replicas >= 3` Raft replication. Use
//! [`with_checkpoint_bucket_config`](NatsStoreBuilder::with_checkpoint_bucket_config) (and
//! `with_scheduler_bucket_config`) to set storage, replicas, placement, compression or a
//! mirror, and [`with_create_bucket(false)`](NatsStoreBuilder::with_create_bucket) when an
//! operator provisions the buckets.
//!
//! ## Scheduler bucket
//!
//! With the `scheduler` feature the store also implements `SchedulerStore`. Its records
//! live in a second bucket, `cano_scheduler` by default (stream `KV_cano_scheduler`), one
//! key per flow, named by the flow id under the same encoding as above. Schedulers that
//! share one bucket form one cluster.
//!
//! - A record's version is its key's revision. JetStream numbers revisions from one
//!   stream-wide counter, so a version never repeats for one flow, even after `remove`.
//! - `compare_and_swap` with `None` writes with an expected revision of `0`, or over the
//!   delete or purge marker left by an earlier `remove`; with `Some(version)` it writes
//!   with that expected revision. A mismatch is a conflict.
//! - `remove` purges the key, so it can be created again.
//!
//! ## Failures
//!
//! The underlying [`async_nats::Client`] reconnects in the background according to its
//! [`ConnectOptions`](async_nats::ConnectOptions) without recreating the store. While the
//! client is disconnected, store attempts fail fast as transient errors (`client is not
//! connected`) rather than waiting out `operation_timeout`, and calls succeed again once it
//! reconnects.
//!
//! Every call is bounded by the operation timeout (10 s by default). With
//! [`with_retry`](NatsStoreBuilder::with_retry) a call that fails on a
//! transient error (a timeout, a lost connection) is retried; a conflict or a malformed row
//! is never retried.
//!
//! [`RetryMode`] is finite (`RetryMode::None` by default): when the connection stays
//! unreachable past [`RetryMode::max_attempts`], the call stops and returns
//! `Err(CanoError::CheckpointStore(..))` (or `Err(CanoError::SchedulerStore(..))` on
//! scheduler calls). Inside a workflow, a failed `append` stops execution before the
//! incoming state's task runs and drains in-memory saga compensations, leaving earlier rows
//! stored for [`Workflow::resume_from`](crate::Workflow::resume_from) once connectivity
//! returns (unless a saga rollback already undid those steps, in which case `clear` the
//! stranded log first). A failed exit-state or post-rollback `clear` keeps the run's
//! outcome and fires
//! [`WorkflowObserver::on_checkpoint_clear_failed`](crate::WorkflowObserver::on_checkpoint_clear_failed).
//!
//! An `Err` from `append` after a timeout does not prove the row is absent: the server may
//! have stored it after the client gave up, and `async-nats` sends a buffered publish once
//! it reconnects. Each `append` stamps a fresh 128-bit `write_id` (`ROW_TAG_V6`), so a
//! retried `append` treats a stored row at its key as its own earlier write only when its
//! full payload — `write_id` included — matches; a rival's identical row is a conflict.
//!
//! A retried `compare_and_swap` that meets a conflict reads the key; stored bytes equal to
//! the bytes it sent count as its own earlier write and return `Written` with the stored
//! revision.
//!
//! `remove` reads the key's current revision and purges with `purge_expect_revision`, so a
//! buffered timed-out purge cannot delete a newly created record after reconnect.
//!
//! ## Example
//!
//! ```rust,no_run
//! use cano::store::nats::NatsStore;
//! use cano::store::nats::async_nats::ConnectOptions;
//! use cano::{CanoError, RetryMode};
//! use std::time::Duration;
//!
//! # async fn demo() -> Result<(), CanoError> {
//! let store = NatsStore::builder()
//!     .with_checkpoint_bucket("orders_checkpoints")
//!     .with_retry(RetryMode::fixed(3, Duration::from_millis(200)))
//!     .connect_with_options(
//!         "nats://nats.internal:4222",
//!         ConnectOptions::with_user_and_password("cano".into(), "secret".into()).name("orders"),
//!     )
//!     .await?;
//! # let _ = store;
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_nats::connection::State as ConnectionState;
use async_nats::jetstream::consumer::push::{OrderedConfig, OrderedErrorKind};
use async_nats::jetstream::consumer::{Consumer, DeliverPolicy, ReplayPolicy};
use async_nats::jetstream::context::{
    ConsumerInfoErrorKind, CreateKeyValueErrorKind, KeyValueErrorKind,
    PublishError as JsPublishError, PublishErrorKind as JsPublishErrorKind,
    RequestError as JsRequestError, RequestErrorKind as JsRequestErrorKind,
};
use async_nats::jetstream::kv::{self, UpdateErrorKind};
use async_nats::jetstream::stream::{ConsumerErrorKind, PurgeErrorKind};
use bytes::Bytes;
use futures_util::StreamExt;

use super::retry::{self, Failure};
use super::{codec, conflict_error};
use crate::RetryMode;
use crate::checkpoint::{CheckpointRow, CheckpointStore, RunFilter, RunSummary};
use crate::error::CanoError;
#[cfg(feature = "scheduler")]
use crate::scheduler::{CasOutcome, SchedulerStore, VersionedRecord};
use cano_macros::checkpoint_store;
#[cfg(feature = "scheduler")]
use cano_macros::scheduler_store;

pub use async_nats;

/// The bucket name used unless [`with_checkpoint_bucket`](NatsStoreBuilder::with_checkpoint_bucket)
/// sets another.
pub const DEFAULT_CHECKPOINT_BUCKET: &str = "cano_checkpoints";

/// The scheduler bucket name used unless
/// [`with_scheduler_bucket`](NatsStoreBuilder::with_scheduler_bucket) sets another.
/// Instances that share a bucket form one scheduler cluster.
#[cfg(feature = "scheduler")]
pub const DEFAULT_SCHEDULER_BUCKET: &str = "cano_scheduler";

/// The client connection name set by [`NatsStoreBuilder::connect`].
pub const DEFAULT_CONNECTION_NAME: &str = "cano";

/// The bound on each store call unless
/// [`with_operation_timeout`](NatsStoreBuilder::with_operation_timeout) sets
/// another.
pub const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(10);

/// A [`CheckpointStore`], and with the `scheduler` feature a `SchedulerStore`, that keeps
/// its data in NATS JetStream Key/Value buckets.
///
/// **Availability:** since `0.17.0` (`store-nats` feature) · **not wasm-supported** (native only)
///
/// Cheap to clone: clones share the client. Build one with [`builder`](Self::builder), or
/// [`connect`](Self::connect) for the defaults. See the [module docs](self) for the key
/// layout and the failure semantics.
#[derive(Clone)]
pub struct NatsStore {
    client: async_nats::Client,
    jetstream: async_nats::jetstream::Context,
    kv: kv::Store,
    #[cfg(feature = "scheduler")]
    scheduler_kv: kv::Store,
    operation_timeout: Duration,
    retry: RetryMode,
}

impl fmt::Debug for NatsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("NatsStore");
        debug.field("bucket", &self.kv.name);
        #[cfg(feature = "scheduler")]
        debug.field("scheduler_bucket", &self.scheduler_kv.name);
        debug
            .field("operation_timeout", &self.operation_timeout)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

/// How long `load_once` waits on `messages.next()` before checking `consumer_info` to see
/// whether a concurrent `clear()` purged all pending messages.
const LOAD_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Best-effort deletes the ephemeral `load_run` consumer if the future is dropped early
/// (for instance on an `operation_timeout`), and supports inline deletion before return.
struct ConsumerCleanupGuard {
    stream: async_nats::jetstream::stream::Stream,
    client: async_nats::Client,
    name: Option<String>,
}

impl ConsumerCleanupGuard {
    async fn delete_now(&mut self, timeout: Duration) {
        if let Some(name) = self.name.take()
            && self.client.connection_state() == ConnectionState::Connected
        {
            let _ = tokio::time::timeout(timeout, self.stream.delete_consumer(&name)).await;
        }
    }
}

impl Drop for ConsumerCleanupGuard {
    fn drop(&mut self) {
        if let Some(name) = self.name.take()
            && self.client.connection_state() == ConnectionState::Connected
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let stream = self.stream.clone();
            handle.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(1), stream.delete_consumer(&name))
                    .await;
            });
        }
    }
}

impl NatsStore {
    /// A builder with every setting at its default.
    #[must_use]
    pub fn builder() -> NatsStoreBuilder {
        NatsStoreBuilder::default()
    }

    /// Connect with the default settings, creating `cano_checkpoints` if it is missing.
    pub async fn connect(addrs: impl async_nats::ToServerAddrs) -> Result<Self, CanoError> {
        Self::builder().connect(addrs).await
    }

    /// The bucket name.
    pub fn bucket(&self) -> &str {
        &self.kv.name
    }

    /// The Key/Value bucket handle.
    pub fn kv(&self) -> &kv::Store {
        &self.kv
    }

    /// The Key/Value bucket handle of the scheduler records.
    #[cfg(feature = "scheduler")]
    pub fn scheduler_kv(&self) -> &kv::Store {
        &self.scheduler_kv
    }

    /// The NATS client.
    pub fn client(&self) -> &async_nats::Client {
        &self.client
    }

    fn ensure_connected(
        &self,
        op: &str,
        make_error: fn(String) -> CanoError,
    ) -> Result<(), Failure> {
        if self.client.connection_state() != ConnectionState::Connected {
            return Err(Failure::transient(make_error(format!(
                "nats {op}: client is not connected"
            ))));
        }
        Ok(())
    }

    fn check_max_payload(
        &self,
        len: usize,
        op: &str,
        make_error: fn(String) -> CanoError,
    ) -> Result<(), Failure> {
        if let Some(info) = self.client.try_server_info()
            && info.max_payload > 0
            && len > info.max_payload
        {
            return Err(Failure::fatal(make_error(format!(
                "nats {op}: payload of {len} bytes exceeds server max_payload of {} bytes",
                info.max_payload
            ))));
        }
        Ok(())
    }

    /// Read the latest raw message for `key` directly from the JetStream stream leader
    /// (`$JS.API.STREAM.MSG.GET`), bypassing `$JS.DIRECT.GET` so Raft followers cannot
    /// serve stale reads during lost-ACK verification, CAS, or `remove`.
    async fn leader_entry(
        kv: &kv::Store,
        key: &str,
        op: &str,
        make_error: fn(String) -> CanoError,
    ) -> Result<Option<LeaderEntry>, Failure> {
        let subject = format!("{}{key}", kv.prefix);
        match kv.stream.get_last_raw_message_by_subject(&subject).await {
            Ok(msg) => {
                let operation = match msg.headers.get("KV-Operation").map(|v| v.as_str()) {
                    Some("DEL") => kv::Operation::Delete,
                    Some("PURGE") => kv::Operation::Purge,
                    _ => kv::Operation::Put,
                };
                let is_clear_fence = msg.headers.get(CANO_CLEAR_FENCE_HEADER).is_some();
                #[cfg(feature = "scheduler")]
                let write_id = msg
                    .headers
                    .get(CANO_WRITE_ID_HEADER)
                    .map(|v| v.as_str().to_owned());
                Ok(Some(LeaderEntry {
                    revision: msg.sequence,
                    operation,
                    is_clear_fence,
                    value: msg.payload,
                    #[cfg(feature = "scheduler")]
                    write_id,
                }))
            }
            Err(e) => match classify_last_raw_message_error(op, &e, make_error) {
                None => Ok(None),
                Some(failure) => Err(failure),
            },
        }
    }

    /// Fetch the authoritative server timestamp (Unix epoch milliseconds) from
    /// `STREAM.INFO.<stream>` on the JetStream stream leader.
    async fn server_now_ms_once(
        &self,
        stream_name: &str,
        op: &str,
        make_error: fn(String) -> CanoError,
    ) -> Result<u64, Failure> {
        #[derive(serde::Serialize)]
        struct Empty {}
        #[derive(serde::Deserialize)]
        struct StreamInfoTime {
            #[serde(default)]
            ts: Option<String>,
            #[serde(default)]
            error: Option<async_nats::jetstream::Error>,
        }
        self.ensure_connected(op, make_error)?;
        let subject = format!("STREAM.INFO.{stream_name}");
        let resp: StreamInfoTime =
            self.jetstream
                .request(subject, &Empty {})
                .await
                .map_err(|e| Failure {
                    error: make_error(format!("nats {op}: {e}")),
                    transient: !has_fatal_source(&e),
                })?;
        if let Some(js_err) = resp.error {
            return Err(Failure {
                error: make_error(format!("nats {op}: {js_err}")),
                transient: !is_fatal_jetstream_error(&js_err),
            });
        }
        let ts = resp
            .ts
            .ok_or_else(|| Failure::fatal(make_error(format!("nats {op}: missing ts field"))))?;
        parse_rfc3339_millis(&ts)
            .ok_or_else(|| Failure::fatal(make_error(format!("nats {op}: invalid ts {ts:?}"))))
    }

    #[allow(clippy::too_many_arguments)]
    async fn append_once(
        &self,
        workflow_id: &str,
        sequence: u64,
        key: &str,
        payload: &Bytes,
        fencing_token: Option<u64>,
        target_rev: &AtomicU64,
        sent: &AtomicBool,
    ) -> Result<(), Failure> {
        self.ensure_connected("append", CanoError::checkpoint_store)?;
        self.check_max_payload(payload.len(), "append", CanoError::checkpoint_store)?;
        if let Some(ft) = fencing_token
            && !sent.load(Ordering::Relaxed)
        {
            let existing = self.load_once(workflow_id).await?;
            if (sequence > 0 && existing.is_empty())
                || existing
                    .iter()
                    .any(|r| r.fencing_token.is_some_and(|e| e > ft))
            {
                return Err(Failure::fatal(conflict_error(workflow_id, sequence)));
            }
        }
        // Revision 0 means "the subject has no message". `kv.create` is not used: it
        // re-reads the key after any failed publish and so reports its own lost-ack write
        // as `AlreadyExists`.
        let mut expected_rev = target_rev.load(Ordering::Relaxed);
        loop {
            let prior_sent = sent.swap(true, Ordering::Relaxed);
            let error = match self.kv.update(key, payload.clone(), expected_rev).await {
                Ok(_) => return Ok(()),
                Err(error) => error,
            };
            match error.kind() {
                UpdateErrorKind::WrongLastRevision => {
                    let stored =
                        Self::leader_entry(&self.kv, key, "append", CanoError::checkpoint_store)
                            .await?;
                    match stored {
                        Some(entry) if entry.is_clear_fence => {
                            // A concurrent `clear_if_max_sequence` won the Raft linearization
                            // point on this key; cooperatively finish purging up through the
                            // fence before rejecting this append.
                            let _ = self
                                .kv
                                .stream
                                .purge()
                                .filter(run_filter(&self.kv.prefix, &encode_id(workflow_id)))
                                .sequence(entry.revision.saturating_add(1))
                                .await;
                            return Err(Failure::fatal(conflict_error(workflow_id, sequence)));
                        }
                        Some(entry)
                            if !prior_sent
                                && entry.operation != kv::Operation::Put
                                && entry.revision > expected_rev =>
                        {
                            // A KV tombstone occupies this key even though `load_run` hides it.
                            // Advance past the tombstone once before any prior write was sent.
                            target_rev.store(entry.revision, Ordering::Relaxed);
                            sent.store(false, Ordering::Relaxed);
                            expected_rev = entry.revision;
                            continue;
                        }
                        Some(entry)
                            if prior_sent
                                && entry.operation == kv::Operation::Put
                                && entry.value == *payload =>
                        {
                            return Ok(());
                        }
                        None | Some(LeaderEntry { .. }) if prior_sent => {
                            // If the row disappeared or turned into a tombstone between our
                            // conflict and the leader verification read, surface transient.
                            if !stored
                                .as_ref()
                                .is_some_and(|e| e.operation == kv::Operation::Put)
                            {
                                return Err(Failure::transient(CanoError::checkpoint_store(
                                    format!(
                                        "nats append: row vanished during lost-ack verification for {workflow_id:?} seq {sequence}"
                                    ),
                                )));
                            }
                            return Err(Failure::fatal(conflict_error(workflow_id, sequence)));
                        }
                        _ => return Err(Failure::fatal(conflict_error(workflow_id, sequence))),
                    }
                }
                UpdateErrorKind::InvalidKey => {
                    return Err(Failure::fatal(CanoError::checkpoint_store(format!(
                        "nats append: {error}"
                    ))));
                }
                _ => {
                    return Err(classify_update_error(
                        "append",
                        &error,
                        CanoError::checkpoint_store,
                    ));
                }
            }
        }
    }

    async fn load_once(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, Failure> {
        const MAX_SNAPSHOT_RETRIES: usize = 4;
        self.ensure_connected("load_run", CanoError::checkpoint_store)?;
        for _ in 0..MAX_SNAPSHOT_RETRIES {
            let consumer = self
                .kv
                .stream
                .create_consumer(OrderedConfig {
                    deliver_subject: self.client.new_inbox(),
                    description: Some("cano checkpoint load".into()),
                    filter_subject: run_filter(&self.kv.prefix, &encode_id(workflow_id)),
                    replay_policy: ReplayPolicy::Instant,
                    deliver_policy: DeliverPolicy::LastPerSubject,
                    ..Default::default()
                })
                .await
                .map_err(|e| classify_consumer_error("load_run", &e))?;
            let consumer_name = consumer.cached_info().name.clone();
            let mut cleanup = ConsumerCleanupGuard {
                stream: self.kv.stream.clone(),
                client: self.client.clone(),
                name: Some(consumer_name.clone()),
            };
            let result = self
                .read_consumer_rows(workflow_id, &consumer_name, consumer, &mut cleanup)
                .await;
            let delete_limit = if result.is_ok() {
                self.operation_timeout.min(Duration::from_secs(1))
            } else {
                Duration::from_millis(200)
            };
            cleanup.delete_now(delete_limit).await;
            match result? {
                LoadReadResult::Rows(rows) => return Ok(rows),
                LoadReadResult::ConcurrentPurge => continue,
            }
        }
        Err(Failure::transient(CanoError::checkpoint_store(
            "nats load_run: concurrent purge during read",
        )))
    }

    async fn read_consumer_rows(
        &self,
        workflow_id: &str,
        _consumer_name: &str,
        mut consumer: Consumer<OrderedConfig>,
        cleanup: &mut ConsumerCleanupGuard,
    ) -> Result<LoadReadResult, Failure> {
        let initial_pending = consumer.cached_info().num_pending;
        if initial_pending == 0 {
            return Ok(LoadReadResult::Rows(Vec::new()));
        }
        let mut stream_handle = self.kv.stream.clone();
        let snapshot_last_seq = stream_handle
            .info()
            .await
            .map_err(|e| transient("load_run", e))?
            .state
            .last_sequence;
        let mut messages = consumer
            .clone()
            .messages()
            .await
            .map_err(|e| transient("load_run", e))?;
        let mut by_seq = std::collections::BTreeMap::<u64, (u64, CheckpointRow)>::new();
        let mut max_fence_stream_seq: u64 = 0;
        let mut delivered = 0u64;
        loop {
            let next = match tokio::time::timeout(LOAD_POLL_INTERVAL, messages.next()).await {
                Ok(next) => next,
                Err(_) => {
                    match consumer.info().await {
                        Ok(info) => {
                            cleanup.name = Some(info.name.clone());
                            if info.num_pending == 0 {
                                if delivered < initial_pending {
                                    // A concurrent `clear` purged rows mid-read; retry rather
                                    // than returning a fractured prefix.
                                    return Ok(LoadReadResult::ConcurrentPurge);
                                }
                                break;
                            }
                            continue;
                        }
                        Err(e) => return Err(classify_consumer_info_error("load_run", &e)),
                    }
                }
            };
            let message = match next {
                Some(message) => message.map_err(|e| classify_ordered_error("load_run", &e))?,
                None => {
                    return Err(Failure::transient(CanoError::checkpoint_store(
                        "nats load_run: the consumer ended before delivering every row",
                    )));
                }
            };
            let msg_info = message.info().map_err(|e| transient("load_run", e))?;
            delivered = delivered.saturating_add(1);
            let within_snapshot =
                msg_info.stream_sequence <= snapshot_last_seq || snapshot_last_seq == 0;
            if within_snapshot && is_clear_fence_message(&message.message) {
                max_fence_stream_seq = max_fence_stream_seq.max(msg_info.stream_sequence);
            } else if within_snapshot && !is_tombstone(&message.message) {
                let subject = message.subject.as_str();
                let sequence = sequence_from_subject(subject).ok_or_else(|| {
                    Failure::fatal(CanoError::checkpoint_store(format!(
                        "nats load_run: malformed key {subject:?} in bucket {:?}",
                        self.kv.name
                    )))
                })?;
                let row = codec::decode(workflow_id, sequence, &message.payload)
                    .map_err(Failure::fatal)?;
                by_seq.insert(sequence, (msg_info.stream_sequence, row));
            }
            if msg_info.pending == 0 {
                if delivered < initial_pending {
                    // A concurrent `clear` purged rows mid-read; retry rather than
                    // returning a fractured prefix.
                    return Ok(LoadReadResult::ConcurrentPurge);
                }
                break;
            }
        }
        cleanup.name = Some(consumer.cached_info().name.clone());
        if max_fence_stream_seq > 0 {
            let _ = self
                .kv
                .stream
                .purge()
                .filter(run_filter(&self.kv.prefix, &encode_id(workflow_id)))
                .sequence(max_fence_stream_seq.saturating_add(1))
                .await;
            return Ok(LoadReadResult::Rows(
                by_seq
                    .into_values()
                    .filter(|(sseq, _)| *sseq > max_fence_stream_seq)
                    .map(|(_, row)| row)
                    .collect(),
            ));
        }
        Ok(LoadReadResult::Rows(
            by_seq.into_values().map(|(_, row)| row).collect(),
        ))
    }

    async fn clear_once(&self, workflow_id: &str, watermark: &AtomicU64) -> Result<(), Failure> {
        self.ensure_connected("clear", CanoError::checkpoint_store)?;
        let mut seq = watermark.load(Ordering::Relaxed);
        if seq == 0 {
            let mut stream_handle = self.kv.stream.clone();
            let info = stream_handle
                .info()
                .await
                .map_err(|e| transient("clear", e))?;
            if info.state.last_sequence == 0 {
                return Ok(());
            }
            seq = info.state.last_sequence;
            watermark.store(seq, Ordering::Relaxed);
        }
        self.kv
            .stream
            .purge()
            .filter(run_filter(&self.kv.prefix, &encode_id(workflow_id)))
            .sequence(seq.saturating_add(1))
            .await
            .map(drop)
            .map_err(|e| classify_purge_error("clear", &e))
    }

    async fn clear_if_expected_once(
        &self,
        workflow_id: &str,
        expected_max_sequence: u64,
        expected_head: Option<&CheckpointRow>,
        pinned_fence_seq: &AtomicU64,
    ) -> Result<bool, Failure> {
        let op = if expected_head.is_some() {
            "clear_if_head"
        } else {
            "clear_if_max_sequence"
        };
        self.ensure_connected(op, CanoError::checkpoint_store)?;
        let encoded_id = encode_id(workflow_id);
        let filter = run_filter(&self.kv.prefix, &encoded_id);

        // On retry after the Raft clear-fence tombstone already committed, re-run the
        // idempotent purge bounded to `<= fence_seq` so any rows appended by a new run
        // after `fence_seq` remain untouched.
        let pinned = pinned_fence_seq.load(Ordering::Relaxed);
        if pinned > 0 {
            self.kv
                .stream
                .purge()
                .filter(filter)
                .sequence(pinned.saturating_add(1))
                .await
                .map_err(|e| classify_purge_error(op, &e))?;
            return Ok(true);
        }

        let rows = self.load_once(workflow_id).await?;
        let head_matches = match expected_head {
            Some(expected) => rows
                .iter()
                .max_by_key(|r| r.sequence)
                .is_some_and(|head| head.matches_head(expected)),
            None => rows.iter().map(|r| r.sequence).max() == Some(expected_max_sequence),
        };
        if !head_matches {
            return Ok(false);
        }
        let Some(next_seq) = expected_max_sequence.checked_add(1) else {
            return Ok(false);
        };

        // Atomically claim `{workflow_id}.{expected_max_sequence + 1}` with a clear-fence
        // tombstone via JetStream's Raft leader (`expected_last_subject_sequence = 0`).
        // Either this fence lands first (blocking any concurrent `append(N+1)`) or
        // `append(N+1)` wins first and this publish fails with `WrongLastSequence`.
        let next_key = format!("{encoded_id}.{next_seq}");
        let next_subject = format!("{}{next_key}", self.kv.prefix);
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("KV-Operation", "DEL");
        headers.insert(CANO_CLEAR_FENCE_HEADER, expected_max_sequence.to_string());
        let publish = async_nats::jetstream::message::PublishMessage::build()
            .payload(Bytes::new())
            .headers(headers)
            .expected_last_subject_sequence(0);
        let fence_seq = match self
            .jetstream
            .send_publish(next_subject.clone(), publish)
            .await
        {
            Ok(ack_fut) => match ack_fut.await {
                Ok(ack) => ack.sequence,
                Err(e) if is_wrong_last_sequence(&e) => return Ok(false),
                Err(e) => {
                    let fatal = matches!(
                        e.kind(),
                        JsPublishErrorKind::MaxPayloadExceeded | JsPublishErrorKind::StreamNotFound
                    ) || has_fatal_source(&e);
                    return Err(Failure {
                        error: CanoError::checkpoint_store(format!("nats {op} fence: {e}")),
                        transient: !fatal,
                    });
                }
            },
            Err(e) => {
                let fatal = matches!(
                    e.kind(),
                    JsPublishErrorKind::MaxPayloadExceeded | JsPublishErrorKind::StreamNotFound
                ) || has_fatal_source(&e);
                return Err(Failure {
                    error: CanoError::checkpoint_store(format!("nats {op} fence: {e}")),
                    transient: !fatal,
                });
            }
        };

        // Confirm row `expected_max_sequence` is still present before the fence (and still
        // matches `expected_head` when provided); if a concurrent clear/delete or new run
        // raced us before the fence landed, remove only the fence marker and return `Ok(false)`.
        let head_key = format!("{encoded_id}.{expected_max_sequence}");
        let head = Self::leader_entry(&self.kv, &head_key, op, CanoError::checkpoint_store).await?;
        let head_ok = match head.as_ref() {
            Some(e) if e.operation == kv::Operation::Put && e.revision < fence_seq => {
                match expected_head {
                    Some(expected) => codec::decode(workflow_id, expected_max_sequence, &e.value)
                        .map_err(Failure::fatal)?
                        .matches_head(expected),
                    None => true,
                }
            }
            _ => false,
        };
        if !head_ok {
            let _ = self
                .kv
                .stream
                .purge()
                .filter(next_subject)
                .sequence(fence_seq.saturating_add(1))
                .await;
            return Ok(false);
        }

        pinned_fence_seq.store(fence_seq, Ordering::Relaxed);
        self.kv
            .stream
            .purge()
            .filter(filter)
            .sequence(fence_seq.saturating_add(1))
            .await
            .map_err(|e| classify_purge_error(op, &e))?;
        Ok(true)
    }

    async fn list_runs_once(&self, filter: &RunFilter) -> Result<Vec<RunSummary>, Failure> {
        if filter.limit == Some(0) {
            return Ok(Vec::new());
        }
        self.ensure_connected("list_runs", CanoError::checkpoint_store)?;
        let consumer = self
            .kv
            .stream
            .create_consumer(OrderedConfig {
                deliver_subject: self.client.new_inbox(),
                description: Some("cano checkpoint list_runs".into()),
                filter_subject: format!("{}>", self.kv.prefix),
                replay_policy: ReplayPolicy::Instant,
                deliver_policy: DeliverPolicy::LastPerSubject,
                ..Default::default()
            })
            .await
            .map_err(|e| classify_consumer_error("list_runs", &e))?;
        let consumer_name = consumer.cached_info().name.clone();
        let mut cleanup = ConsumerCleanupGuard {
            stream: self.kv.stream.clone(),
            client: self.client.clone(),
            name: Some(consumer_name.clone()),
        };
        let result = self
            .read_all_run_summaries(&consumer_name, consumer, filter, &mut cleanup)
            .await;
        let delete_limit = if result.is_ok() {
            self.operation_timeout.min(Duration::from_secs(1))
        } else {
            Duration::from_millis(200)
        };
        cleanup.delete_now(delete_limit).await;
        result
    }

    async fn read_all_run_summaries(
        &self,
        _consumer_name: &str,
        mut consumer: Consumer<OrderedConfig>,
        filter: &RunFilter,
        cleanup: &mut ConsumerCleanupGuard,
    ) -> Result<Vec<RunSummary>, Failure> {
        if consumer.cached_info().num_pending == 0 {
            return Ok(Vec::new());
        }
        let mut messages = consumer
            .clone()
            .messages()
            .await
            .map_err(|e| transient("list_runs", e))?;
        let mut grouped: std::collections::BTreeMap<String, crate::checkpoint::RunSummaryBuilder> =
            std::collections::BTreeMap::new();
        let mut seen_keys = std::collections::HashSet::<(String, u64)>::new();
        loop {
            let next = match tokio::time::timeout(LOAD_POLL_INTERVAL, messages.next()).await {
                Ok(next) => next,
                Err(_) => match consumer.info().await {
                    Ok(info) => {
                        cleanup.name = Some(info.name.clone());
                        if info.num_pending == 0 {
                            break;
                        }
                        continue;
                    }
                    Err(e) => return Err(classify_consumer_info_error("list_runs", &e)),
                },
            };
            let message = match next {
                Some(message) => message.map_err(|e| classify_ordered_error("list_runs", &e))?,
                None => {
                    return Err(Failure::transient(CanoError::checkpoint_store(
                        "nats list_runs: the consumer ended before delivering every row",
                    )));
                }
            };
            let pending = message
                .info()
                .map_err(|e| transient("list_runs", e))?
                .pending;
            if !is_tombstone(&message.message) {
                let subject = message.subject.as_str();
                if let Some(rest) = subject.strip_prefix(&self.kv.prefix)
                    && let Some((enc_id, seq_str)) = rest.rsplit_once('.')
                    && let Some(wf_id) = decode_id(enc_id)
                    && let Ok(sequence) = seq_str.parse::<u64>()
                    && filter
                        .prefix
                        .as_deref()
                        .is_none_or(|p| wf_id.starts_with(p))
                    && seen_keys.insert((wf_id.clone(), sequence))
                {
                    let row = codec::decode(&wf_id, sequence, &message.payload)
                        .map_err(Failure::fatal)?;
                    grouped.entry(wf_id).or_default().push(&row);
                }
            }
            if pending == 0 {
                break;
            }
        }
        cleanup.name = Some(consumer.cached_info().name.clone());
        let mut results = Vec::new();
        for (wf_id, builder) in grouped {
            if filter.limit.is_some_and(|l| results.len() >= l) {
                break;
            }
            if let Some(summary) = builder.finish(wf_id)
                && filter.matches(&summary)
            {
                results.push(summary);
            }
        }
        Ok(results)
    }
}

#[cfg(feature = "scheduler")]
impl NatsStore {
    async fn load_flow_once(&self, key: &str) -> Result<Option<VersionedRecord>, Failure> {
        self.ensure_connected("load", CanoError::scheduler_store)?;
        let entry =
            Self::leader_entry(&self.scheduler_kv, key, "load", CanoError::scheduler_store).await?;
        Ok(entry.and_then(|entry| live_record(entry.operation, entry.revision, &entry.value)))
    }

    async fn swap_once(
        &self,
        key: &str,
        expected: Option<u64>,
        value: &Bytes,
        write_id_hex: &str,
        target_rev: &AtomicU64,
        sent_target: &AtomicBool,
    ) -> Result<CasOutcome, Failure> {
        if expected == Some(0) {
            // JetStream revisions start at 1; passing 0 to `kv.update` means "create".
            return Ok(CasOutcome::Conflict);
        }
        self.ensure_connected("swap", CanoError::scheduler_store)?;
        self.check_max_payload(value.len(), "swap", CanoError::scheduler_store)?;
        // Revision 0 means "the subject has no message". A deleted or purged key has a
        // marker message whose revision stands in for "absent". Attach `Cano-Write-Id`
        // header so lost-ACK verification distinguishes two writers sending identical bytes.
        let subject = format!("{}{key}", self.scheduler_kv.prefix);
        let mut revision = target_rev.load(Ordering::Relaxed);
        loop {
            let prior_sent = sent_target.swap(true, Ordering::Relaxed);
            let mut headers = async_nats::HeaderMap::new();
            headers.insert(CANO_WRITE_ID_HEADER, write_id_hex);
            let publish = async_nats::jetstream::message::PublishMessage::build()
                .payload(value.clone())
                .headers(headers)
                .expected_last_subject_sequence(revision);
            match self.jetstream.send_publish(subject.clone(), publish).await {
                Ok(ack_fut) => match ack_fut.await {
                    Ok(ack) => return Ok(CasOutcome::Written(ack.sequence)),
                    Err(e) => {
                        if !is_wrong_last_sequence(&e) {
                            let fatal = matches!(
                                e.kind(),
                                JsPublishErrorKind::MaxPayloadExceeded
                                    | JsPublishErrorKind::StreamNotFound
                            ) || has_fatal_source(&e);
                            return Err(Failure {
                                error: CanoError::scheduler_store(format!("nats swap: {e}")),
                                transient: !fatal,
                            });
                        }
                    }
                },
                Err(e) => {
                    let fatal = matches!(
                        e.kind(),
                        JsPublishErrorKind::MaxPayloadExceeded | JsPublishErrorKind::StreamNotFound
                    ) || has_fatal_source(&e);
                    return Err(Failure {
                        error: CanoError::scheduler_store(format!("nats swap: {e}")),
                        transient: !fatal,
                    });
                }
            }
            if !prior_sent && expected.is_some() {
                return Ok(CasOutcome::Conflict);
            }
            let current =
                Self::leader_entry(&self.scheduler_kv, key, "swap", CanoError::scheduler_store)
                    .await?;
            match current {
                Some(entry)
                    if !prior_sent
                        && expected.is_none()
                        && entry.operation != kv::Operation::Put
                        && entry.revision > revision =>
                {
                    target_rev.store(entry.revision, Ordering::Relaxed);
                    sent_target.store(false, Ordering::Relaxed);
                    revision = entry.revision;
                    continue;
                }
                Some(entry)
                    if prior_sent
                        && entry.operation == kv::Operation::Put
                        && entry.write_id.as_deref() == Some(write_id_hex)
                        && entry.value == *value
                        && entry.revision > revision =>
                {
                    return Ok(CasOutcome::Written(entry.revision));
                }
                _ if prior_sent => {
                    return Err(Failure::fatal(CanoError::scheduler_store(format!(
                        "nats scheduler swap: outcome indeterminate for key={key:?} after lost acknowledgement"
                    ))));
                }
                _ => return Ok(CasOutcome::Conflict),
            }
        }
    }

    async fn remove_once(&self, key: &str, target_rev: &AtomicU64) -> Result<(), Failure> {
        self.ensure_connected("remove", CanoError::scheduler_store)?;
        let mut pinned = target_rev.load(Ordering::Relaxed);
        if pinned == 0 {
            let entry = Self::leader_entry(
                &self.scheduler_kv,
                key,
                "remove",
                CanoError::scheduler_store,
            )
            .await?;
            let Some(entry) = entry.filter(|entry| entry.operation == kv::Operation::Put) else {
                return Ok(());
            };
            pinned = entry.revision;
            target_rev.store(pinned, Ordering::Relaxed);
        }
        // Only purge the pinned revision: if a concurrent swap or remove already moved
        // past it (including our own lost-ACK purge), never re-read and wipe a newer lease.
        match self
            .scheduler_kv
            .purge_expect_revision(key, Some(pinned))
            .await
        {
            Ok(()) => Ok(()),
            // Concurrent swap or remove already moved past the pinned revision (or our
            // own lost-ACK purge already landed): never re-read and wipe a newer lease.
            Err(error) if error.kind() == UpdateErrorKind::WrongLastRevision => Ok(()),
            Err(error) => Err(classify_update_error(
                "remove",
                &error,
                CanoError::scheduler_store,
            )),
        }
    }
}

#[checkpoint_store]
impl CheckpointStore for NatsStore {
    async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
        let sequence = row.sequence;
        let fencing_token = row.fencing_token;
        let key = format!("{}.{sequence}", encode_id(workflow_id));
        let write_id = rand::random::<u128>();
        let payload = Bytes::from(codec::encode_with_write_id(row, write_id)?);
        let (key, payload) = (key.as_str(), &payload);
        let target_rev = AtomicU64::new(0);
        let sent = AtomicBool::new(false);
        let (target_rev, sent) = (&target_rev, &sent);
        retry::run(&self.retry, move |_| {
            retry::bounded(
                "nats append",
                self.operation_timeout,
                self.append_once(
                    workflow_id,
                    sequence,
                    key,
                    payload,
                    fencing_token,
                    target_rev,
                    sent,
                ),
            )
        })
        .await
    }

    async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
        retry::run(&self.retry, |_| {
            retry::bounded(
                "nats load_run",
                self.operation_timeout,
                self.load_once(workflow_id),
            )
        })
        .await
    }

    async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
        let watermark = AtomicU64::new(0);
        let watermark = &watermark;
        retry::run(&self.retry, |_| {
            retry::bounded(
                "nats clear",
                self.operation_timeout,
                self.clear_once(workflow_id, watermark),
            )
        })
        .await
    }

    async fn clear_if_max_sequence(
        &self,
        workflow_id: &str,
        expected_max_sequence: u64,
    ) -> Result<bool, CanoError> {
        let pinned_fence_seq = AtomicU64::new(0);
        let pinned_fence_seq = &pinned_fence_seq;
        retry::run(&self.retry, |_| {
            retry::bounded(
                "nats clear_if_max_sequence",
                self.operation_timeout,
                self.clear_if_expected_once(
                    workflow_id,
                    expected_max_sequence,
                    None,
                    pinned_fence_seq,
                ),
            )
        })
        .await
    }

    async fn clear_if_head(
        &self,
        workflow_id: &str,
        expected_head: &CheckpointRow,
    ) -> Result<bool, CanoError> {
        let pinned_fence_seq = AtomicU64::new(0);
        let pinned_fence_seq = &pinned_fence_seq;
        retry::run(&self.retry, |_| {
            retry::bounded(
                "nats clear_if_head",
                self.operation_timeout,
                self.clear_if_expected_once(
                    workflow_id,
                    expected_head.sequence,
                    Some(expected_head),
                    pinned_fence_seq,
                ),
            )
        })
        .await
    }

    async fn now_ms(&self) -> Result<u64, CanoError> {
        let stream_name = self.kv.stream.cached_info().config.name.clone();
        let stream_name = stream_name.as_str();
        retry::run(&self.retry, |_| {
            retry::bounded(
                "nats now_ms",
                self.operation_timeout,
                self.server_now_ms_once(stream_name, "now_ms", CanoError::checkpoint_store),
            )
        })
        .await
    }

    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<RunSummary>, CanoError> {
        retry::run(&self.retry, |_| {
            retry::bounded(
                "nats list_runs",
                self.operation_timeout,
                self.list_runs_once(filter),
            )
        })
        .await
    }

    async fn prune_older_than(&self, cutoff_ms: u64) -> Result<u64, CanoError> {
        let summaries = self
            .list_runs(&RunFilter::new().with_older_than_ms(cutoff_ms))
            .await?;
        let candidates: Vec<(String, u64)> = summaries
            .into_iter()
            .filter(|s| s.updated_at_ms > 0)
            .map(|s| (s.workflow_id, s.last_sequence))
            .collect();
        if candidates.is_empty() {
            return Ok(0);
        }
        let mut pruned = 0u64;
        let mut stream = futures_util::stream::iter(candidates)
            .map(|(wf_id, last_seq)| async move {
                // Use conditional clear_if_max_sequence so a run resumed concurrently
                // after `list_runs` is skipped instead of wiped.
                self.clear_if_max_sequence(&wf_id, last_seq).await
            })
            .buffer_unordered(8);
        while let Some(res) = stream.next().await {
            if res? {
                pruned += 1;
            }
        }
        Ok(pruned)
    }
}

#[cfg(feature = "scheduler")]
#[scheduler_store]
impl SchedulerStore for NatsStore {
    async fn load(&self, flow_id: &str) -> Result<Option<VersionedRecord>, CanoError> {
        let key = encode_id(flow_id);
        let key = key.as_str();
        retry::run(&self.retry, |_| {
            scheduler_bounded(
                "nats scheduler load",
                self.operation_timeout,
                self.load_flow_once(key),
            )
        })
        .await
    }

    async fn load_stamped(
        &self,
        flow_id: &str,
    ) -> Result<
        (
            Option<VersionedRecord>,
            Option<chrono::DateTime<chrono::Utc>>,
        ),
        CanoError,
    > {
        let key = encode_id(flow_id);
        let key = key.as_str();
        let stream_name = self.scheduler_kv.stream.cached_info().config.name.clone();
        let stream_name = stream_name.as_str();
        retry::run(&self.retry, |_| {
            scheduler_bounded("nats scheduler load", self.operation_timeout, async {
                let (rec, ms) = tokio::try_join!(
                    self.load_flow_once(key),
                    self.server_now_ms_once(
                        stream_name,
                        "scheduler load",
                        CanoError::scheduler_store
                    )
                )?;
                let server_now = i64::try_from(ms)
                    .ok()
                    .and_then(chrono::DateTime::from_timestamp_millis);
                Ok((rec, server_now))
            })
        })
        .await
    }

    async fn compare_and_swap(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<CasOutcome, CanoError> {
        let key = encode_id(flow_id);
        let (key, value) = (key.as_str(), &Bytes::from(value));
        let write_id_hex = format!("{:032x}", rand::random::<u128>());
        let write_id_hex = write_id_hex.as_str();
        let target_rev = AtomicU64::new(expected.unwrap_or(0));
        let sent_target = AtomicBool::new(false);
        let (target_rev, sent_target) = (&target_rev, &sent_target);
        retry::run(&self.retry, move |_| {
            scheduler_bounded(
                "nats scheduler swap",
                self.operation_timeout,
                self.swap_once(key, expected, value, write_id_hex, target_rev, sent_target),
            )
        })
        .await
    }

    async fn compare_and_swap_stamped(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        value: Vec<u8>,
    ) -> Result<(CasOutcome, Option<chrono::DateTime<chrono::Utc>>), CanoError> {
        let key = encode_id(flow_id);
        let (key, value) = (key.as_str(), &Bytes::from(value));
        let write_id_hex = format!("{:032x}", rand::random::<u128>());
        let write_id_hex = write_id_hex.as_str();
        let target_rev = AtomicU64::new(expected.unwrap_or(0));
        let sent_target = AtomicBool::new(false);
        let (target_rev, sent_target) = (&target_rev, &sent_target);
        let committed_outcome = std::sync::Mutex::new(None::<CasOutcome>);
        let committed_outcome = &committed_outcome;
        let stream_name = self.scheduler_kv.stream.cached_info().config.name.clone();
        let stream_name = stream_name.as_str();
        retry::run(&self.retry, move |_| {
            scheduler_bounded("nats scheduler swap", self.operation_timeout, async move {
                let outcome = {
                    let cached = *committed_outcome.lock().unwrap_or_else(|e| e.into_inner());
                    match cached {
                        Some(outcome) => outcome,
                        None => {
                            let outcome = self
                                .swap_once(
                                    key,
                                    expected,
                                    value,
                                    write_id_hex,
                                    target_rev,
                                    sent_target,
                                )
                                .await?;
                            *committed_outcome.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(outcome);
                            outcome
                        }
                    }
                };
                let ms = self
                    .server_now_ms_once(stream_name, "scheduler swap", CanoError::scheduler_store)
                    .await?;
                let server_now = i64::try_from(ms)
                    .ok()
                    .and_then(chrono::DateTime::from_timestamp_millis);
                Ok((outcome, server_now))
            })
        })
        .await
    }

    async fn remove(&self, flow_id: &str) -> Result<(), CanoError> {
        let key = encode_id(flow_id);
        let key = key.as_str();
        let target_rev = AtomicU64::new(0);
        let target_rev = &target_rev;
        retry::run(&self.retry, |_| {
            scheduler_bounded(
                "nats scheduler remove",
                self.operation_timeout,
                self.remove_once(key, target_rev),
            )
        })
        .await
    }
}

/// Settings for a [`NatsStore`]; start from [`NatsStore::builder`].
#[derive(Debug, Clone)]
pub struct NatsStoreBuilder {
    config: kv::Config,
    create_bucket: bool,
    domain: Option<String>,
    api_prefix: Option<String>,
    operation_timeout: Duration,
    retry: RetryMode,
    #[cfg(feature = "scheduler")]
    scheduler_config: kv::Config,
}

impl Default for NatsStoreBuilder {
    fn default() -> Self {
        Self {
            config: kv::Config {
                bucket: DEFAULT_CHECKPOINT_BUCKET.to_owned(),
                description: "cano workflow checkpoints".to_owned(),
                history: 1,
                ..Default::default()
            },
            create_bucket: true,
            domain: None,
            api_prefix: None,
            operation_timeout: DEFAULT_OPERATION_TIMEOUT,
            retry: RetryMode::None,
            #[cfg(feature = "scheduler")]
            scheduler_config: kv::Config {
                bucket: DEFAULT_SCHEDULER_BUCKET.to_owned(),
                description: "cano scheduler flow records".to_owned(),
                history: 1,
                ..Default::default()
            },
        }
    }
}

impl NatsStoreBuilder {
    /// The bucket name. Default [`DEFAULT_CHECKPOINT_BUCKET`]. Must be one or more of
    /// `[A-Za-z0-9_-]`.
    #[must_use]
    pub fn with_checkpoint_bucket(mut self, bucket: impl Into<String>) -> Self {
        self.config.bucket = bucket.into();
        self
    }

    /// The full bucket configuration used when the store creates the bucket: storage,
    /// replicas, placement, compression, mirror. `max_age` must remain zero so checkpoint
    /// and suspended state cannot silently expire. An empty `bucket` keeps the name already
    /// set ([`DEFAULT_CHECKPOINT_BUCKET`] unless [`with_checkpoint_bucket`](Self::with_checkpoint_bucket) ran).
    /// Default: `history: 1`, a description, everything else at the server's defaults.
    #[must_use]
    pub fn with_checkpoint_bucket_config(mut self, config: kv::Config) -> Self {
        let bucket = std::mem::take(&mut self.config.bucket);
        self.config = config;
        if self.config.bucket.is_empty() {
            self.config.bucket = bucket;
        }
        self
    }

    /// The scheduler bucket name. Default [`DEFAULT_SCHEDULER_BUCKET`]. Must be one or more
    /// of `[A-Za-z0-9_-]` and differ from the checkpoint bucket. Instances that share a
    /// scheduler bucket form one scheduler cluster.
    #[cfg(feature = "scheduler")]
    #[must_use]
    pub fn with_scheduler_bucket(mut self, bucket: impl Into<String>) -> Self {
        self.scheduler_config.bucket = bucket.into();
        self
    }

    /// The full configuration used when the store creates the scheduler bucket: storage,
    /// replicas, placement, compression, mirror. `max_age` must remain zero so `Tripped`
    /// and `Backoff` state cannot silently expire. An empty `bucket` keeps the name already
    /// set ([`DEFAULT_SCHEDULER_BUCKET`] unless
    /// [`with_scheduler_bucket`](Self::with_scheduler_bucket) ran). Default: `history: 1`, a
    /// description, everything else at the server's defaults.
    #[cfg(feature = "scheduler")]
    #[must_use]
    pub fn with_scheduler_bucket_config(mut self, config: kv::Config) -> Self {
        let bucket = std::mem::take(&mut self.scheduler_config.bucket);
        self.scheduler_config = config;
        if self.scheduler_config.bucket.is_empty() {
            self.scheduler_config.bucket = bucket;
        }
        self
    }

    /// Whether to create the buckets on connect when they are missing. Default `true`.
    #[must_use]
    pub fn with_create_bucket(mut self, create_bucket: bool) -> Self {
        self.create_bucket = create_bucket;
        self
    }

    /// Reach JetStream in another domain, such as a hub from a leaf node. Exclusive with
    /// [`with_api_prefix`](Self::with_api_prefix); ignored by
    /// [`build_with_context`](Self::build_with_context).
    #[must_use]
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }

    /// Reach JetStream through an API prefix imported from another account. Exclusive with
    /// [`with_domain`](Self::with_domain); ignored by
    /// [`build_with_context`](Self::build_with_context).
    #[must_use]
    pub fn with_api_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.api_prefix = Some(prefix.into());
        self
    }

    /// The bound on each attempt of `append`, `load_run` and `clear` (and, with the
    /// `scheduler` feature, of the scheduler calls), and on opening a bucket. Default
    /// [`DEFAULT_OPERATION_TIMEOUT`].
    #[must_use]
    pub fn with_operation_timeout(mut self, timeout: Duration) -> Self {
        self.operation_timeout = timeout;
        self
    }

    /// Retry policy for transient failures. Default [`RetryMode::None`]. Conflicts and
    /// malformed rows are never retried. See the [module docs](self) for how a retried
    /// `append` handles its own earlier write.
    #[must_use]
    pub fn with_retry(mut self, retry: RetryMode) -> Self {
        self.retry = retry;
        self
    }

    /// Connect with the connection name [`DEFAULT_CONNECTION_NAME`], `request_timeout` aligned
    /// to `operation_timeout`, and the other [`ConnectOptions`](async_nats::ConnectOptions) at
    /// their defaults.
    pub async fn connect(
        self,
        addrs: impl async_nats::ToServerAddrs,
    ) -> Result<NatsStore, CanoError> {
        let options = async_nats::ConnectOptions::new()
            .name(DEFAULT_CONNECTION_NAME)
            .request_timeout(Some(self.operation_timeout));
        self.connect_with_options(addrs, options).await
    }

    /// Connect with your [`ConnectOptions`](async_nats::ConnectOptions), used as given:
    /// credentials, TLS, timeouts, reconnect policy, connection name.
    pub async fn connect_with_options(
        self,
        addrs: impl async_nats::ToServerAddrs,
        options: async_nats::ConnectOptions,
    ) -> Result<NatsStore, CanoError> {
        self.validate()?;
        let limit = self.operation_timeout;
        let client = tokio::time::timeout(limit, options.connect(addrs))
            .await
            .map_err(|_| {
                CanoError::checkpoint_store(format!("nats connect: timed out after {limit:?}"))
            })?
            .map_err(|e| CanoError::checkpoint_store(format!("nats connect: {e}")))?;
        self.build_with_client(client).await
    }

    /// Use a client you connected. The domain or API prefix setting picks the JetStream
    /// context.
    pub async fn build_with_client(
        self,
        client: async_nats::Client,
    ) -> Result<NatsStore, CanoError> {
        self.validate()?;
        let context = match (&self.domain, &self.api_prefix) {
            (Some(domain), None) => async_nats::jetstream::with_domain(client, domain),
            (None, Some(prefix)) => async_nats::jetstream::with_prefix(client, prefix),
            _ => async_nats::jetstream::new(client),
        };
        self.build_with_context(context).await
    }

    /// Use a JetStream context you built. The domain and API prefix settings do not apply;
    /// the context's timeout is aligned to `operation_timeout`.
    pub async fn build_with_context(
        self,
        mut context: async_nats::jetstream::Context,
    ) -> Result<NatsStore, CanoError> {
        self.validate_buckets()?;
        context.set_timeout(self.operation_timeout);
        let kv = open_bucket(
            &context,
            self.config,
            self.create_bucket,
            self.operation_timeout,
            &self.retry,
            CanoError::checkpoint_store::<String>,
        )
        .await?;
        #[cfg(feature = "scheduler")]
        let scheduler_kv = open_bucket(
            &context,
            self.scheduler_config,
            self.create_bucket,
            self.operation_timeout,
            &self.retry,
            CanoError::scheduler_store::<String>,
        )
        .await?;
        Ok(NatsStore {
            client: context.client(),
            jetstream: context,
            kv,
            #[cfg(feature = "scheduler")]
            scheduler_kv,
            operation_timeout: self.operation_timeout,
            retry: self.retry,
        })
    }

    fn validate(&self) -> Result<(), CanoError> {
        self.validate_buckets()?;
        if self.domain.is_some() && self.api_prefix.is_some() {
            return Err(CanoError::configuration(
                "set either a JetStream domain or an API prefix, not both",
            ));
        }
        Ok(())
    }

    fn validate_buckets(&self) -> Result<(), CanoError> {
        validate_bucket(&self.config.bucket)?;
        if !self.config.max_age.is_zero() {
            return Err(CanoError::configuration(
                "checkpoint bucket max_age must be zero so recovery and suspended state cannot expire",
            ));
        }
        #[cfg(feature = "scheduler")]
        {
            validate_bucket(&self.scheduler_config.bucket)?;
            if !self.scheduler_config.max_age.is_zero() {
                return Err(CanoError::configuration(
                    "scheduler bucket max_age must be zero so tripped and backoff state cannot expire",
                ));
            }
            if self.scheduler_config.bucket == self.config.bucket {
                return Err(CanoError::configuration(format!(
                    "the checkpoint and scheduler buckets must differ, both are {:?}",
                    self.config.bucket
                )));
            }
        }
        Ok(())
    }
}

fn validate_bucket(bucket: &str) -> Result<(), CanoError> {
    let valid = !bucket.is_empty()
        && bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(CanoError::configuration(format!(
            "invalid NATS bucket name {bucket:?}"
        )))
    }
}

/// Opens `config`'s bucket, creating it when missing and `create_bucket` is set. `error`
/// builds the store's error for a failure.
async fn open_bucket(
    context: &async_nats::jetstream::Context,
    config: kv::Config,
    create_bucket: bool,
    timeout: Duration,
    retry_mode: &RetryMode,
    error: fn(String) -> CanoError,
) -> Result<kv::Store, CanoError> {
    let bucket = config.bucket.clone();
    retry::run(retry_mode, |_| {
        let config = config.clone();
        let bucket = bucket.as_str();
        bounded_with("nats open bucket", timeout, error, async move {
            let get_err = match context.get_key_value(bucket).await {
                Ok(kv) => return Ok(kv),
                Err(e) => e,
            };
            if get_err.kind() == KeyValueErrorKind::InvalidStoreName {
                return Err(Failure::fatal(error(format!(
                    "nats bucket {bucket:?}: {get_err}"
                ))));
            }
            if !create_bucket
                || !matches!(get_err.kind(), KeyValueErrorKind::GetBucket)
                || !is_stream_not_found(&get_err)
            {
                let err = error(format!("nats bucket {bucket:?} unavailable: {get_err}"));
                return Err(if is_fatal_get_kv(&get_err) {
                    Failure::fatal(err)
                } else {
                    Failure::transient(err)
                });
            }
            match context.create_key_value(config).await {
                Ok(kv) => Ok(kv),
                Err(create_err) => {
                    // If another replica raced us creating the bucket (STREAM_NAME_EXIST),
                    // retry `get_key_value` once before failing.
                    if is_stream_name_exist(&create_err)
                        && let Ok(kv) = context.get_key_value(bucket).await
                    {
                        return Ok(kv);
                    }
                    let err = error(format!(
                        "nats open bucket {bucket:?}: {get_err}; create: {create_err}"
                    ));
                    Err(if is_fatal_create_kv(&create_err) {
                        Failure::fatal(err)
                    } else {
                        Failure::transient(err)
                    })
                }
            }
        })
    })
    .await
}

fn transient(op: &str, e: impl fmt::Display) -> Failure {
    Failure::transient(CanoError::checkpoint_store(format!("nats {op}: {e}")))
}

fn is_fatal_jetstream_error(err: &async_nats::jetstream::Error) -> bool {
    use async_nats::jetstream::ErrorCode;
    matches!(
        err.error_code(),
        ErrorCode::BAD_REQUEST
            | ErrorCode::INVALID_JSON
            | ErrorCode::STREAM_INVALID_CONFIG
            | ErrorCode::STREAM_MESSAGE_EXCEEDS_MAXIMUM
            | ErrorCode::STREAM_NOT_FOUND
            | ErrorCode::STREAM_SUBJECT_OVERLAP
            | ErrorCode::STREAM_INVALID
            | ErrorCode::STREAM_LIMITS
            | ErrorCode::STREAM_REPLICAS_NOT_SUPPORTED
            | ErrorCode::JETSTREAM_NOT_ENABLED
            | ErrorCode::JETSTREAM_NOT_ENABLED_FOR_ACCOUNT
            | ErrorCode::NO_ACCOUNT
            | ErrorCode::NOT_SUPPORTED_IN_CLUSTER_MODE
            | ErrorCode::REQUIRED_API_LEVEL
            | ErrorCode::NAME_NOT_MATCH_SUBJECT
            | ErrorCode::STREAM_MISMATCH
            | ErrorCode::STREAM_NOT_MATCH
            | ErrorCode::CONSUMER_INVALID_POLICY
            | ErrorCode::CONSUMER_CONFIG_REQUIRED
            | ErrorCode::CONSUMER_NAME_TOO_LONG
            | ErrorCode::CONSUMER_BAD_DURABLE_NAME
            | ErrorCode::CONSUMER_EMPTY_FILTER
    ) || matches!(err.code(), 400 | 403)
}

fn has_fatal_source(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = err.source();
    while let Some(src) = current {
        if let Some(js_err) = src.downcast_ref::<async_nats::jetstream::Error>()
            && is_fatal_jetstream_error(js_err)
        {
            return true;
        }
        if let Some(pub_err) = src.downcast_ref::<JsPublishError>()
            && matches!(
                pub_err.kind(),
                JsPublishErrorKind::MaxPayloadExceeded | JsPublishErrorKind::StreamNotFound
            )
        {
            return true;
        }
        if let Some(pub_err) = src.downcast_ref::<async_nats::client::PublishError>()
            && matches!(
                pub_err.kind(),
                async_nats::client::PublishErrorKind::MaxPayloadExceeded
                    | async_nats::client::PublishErrorKind::InvalidSubject
            )
        {
            return true;
        }
        if let Some(req_err) = src.downcast_ref::<async_nats::client::RequestError>()
            && matches!(
                req_err.kind(),
                async_nats::client::RequestErrorKind::InvalidSubject
                    | async_nats::client::RequestErrorKind::MaxPayloadExceeded
            )
        {
            return true;
        }
        if let Some(req_err) = src.downcast_ref::<JsRequestError>()
            && matches!(req_err.kind(), JsRequestErrorKind::InvalidSubject)
        {
            return true;
        }
        if let Some(get_err) = src.downcast_ref::<async_nats::jetstream::context::GetStreamError>()
        {
            use async_nats::jetstream::context::GetStreamErrorKind;
            match get_err.kind() {
                GetStreamErrorKind::EmptyName | GetStreamErrorKind::InvalidStreamName => {
                    return true;
                }
                GetStreamErrorKind::JetStream(js) if is_fatal_jetstream_error(&js) => return true,
                _ => {}
            }
        }
        if let Some(create_err) =
            src.downcast_ref::<async_nats::jetstream::context::CreateStreamError>()
        {
            use async_nats::jetstream::context::CreateStreamErrorKind;
            match create_err.kind() {
                CreateStreamErrorKind::EmptyStreamName
                | CreateStreamErrorKind::InvalidStreamName
                | CreateStreamErrorKind::DomainAndExternalSet => return true,
                CreateStreamErrorKind::JetStream(js) if is_fatal_jetstream_error(&js) => {
                    return true;
                }
                _ => {}
            }
        }
        if let Some(account_err) =
            src.downcast_ref::<async_nats::jetstream::context::AccountError>()
            && let async_nats::jetstream::context::AccountErrorKind::JetStream(js) =
                account_err.kind()
            && is_fatal_jetstream_error(&js)
        {
            return true;
        }
        current = src.source();
    }
    false
}

const CANO_CLEAR_FENCE_HEADER: &str = "Cano-Clear-Fence";
#[cfg(feature = "scheduler")]
const CANO_WRITE_ID_HEADER: &str = "Cano-Write-Id";

enum LoadReadResult {
    Rows(Vec<CheckpointRow>),
    ConcurrentPurge,
}

struct LeaderEntry {
    revision: u64,
    operation: kv::Operation,
    is_clear_fence: bool,
    value: Bytes,
    #[cfg(feature = "scheduler")]
    write_id: Option<String>,
}

fn is_wrong_last_sequence(e: &JsPublishError) -> bool {
    use std::error::Error as _;
    e.kind() == JsPublishErrorKind::WrongLastSequence
        || e.source().is_some_and(|s| {
            s.downcast_ref::<async_nats::jetstream::Error>()
                .is_some_and(|js| {
                    js.error_code() == async_nats::jetstream::ErrorCode::STREAM_WRONG_LAST_SEQUENCE
                })
        })
        || e.to_string().contains("wrong last sequence")
}

fn is_clear_fence_message(message: &async_nats::Message) -> bool {
    message
        .headers
        .as_ref()
        .is_some_and(|headers| headers.get(CANO_CLEAR_FENCE_HEADER).is_some())
}

fn is_stream_not_found(err: &async_nats::jetstream::context::KeyValueError) -> bool {
    use async_nats::jetstream::ErrorCode;
    use async_nats::jetstream::context::{
        GetStreamByNameError, GetStreamByNameErrorKind, GetStreamError, GetStreamErrorKind,
    };
    let is_not_found_js = |js: &async_nats::jetstream::Error| {
        js.error_code() == ErrorCode::STREAM_NOT_FOUND || js.code() == 404
    };
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(src) = cur {
        if let Some(js) = src.downcast_ref::<async_nats::jetstream::Error>()
            && is_not_found_js(js)
        {
            return true;
        }
        if let Some(get_err) = src.downcast_ref::<GetStreamError>()
            && let GetStreamErrorKind::JetStream(js) = get_err.kind()
            && is_not_found_js(&js)
        {
            return true;
        }
        if let Some(get_err) = src.downcast_ref::<GetStreamByNameError>() {
            match get_err.kind() {
                GetStreamByNameErrorKind::NotFound => return true,
                GetStreamByNameErrorKind::JetStream(js) if is_not_found_js(&js) => return true,
                _ => {}
            }
        }
        cur = src.source();
    }
    false
}

fn is_stream_name_exist(err: &async_nats::jetstream::context::CreateKeyValueError) -> bool {
    use async_nats::jetstream::ErrorCode;
    use async_nats::jetstream::context::{CreateStreamError, CreateStreamErrorKind};
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(src) = cur {
        if let Some(js) = src.downcast_ref::<async_nats::jetstream::Error>()
            && js.error_code() == ErrorCode::STREAM_NAME_EXIST
        {
            return true;
        }
        if let Some(create_err) = src.downcast_ref::<CreateStreamError>()
            && let CreateStreamErrorKind::JetStream(js) = create_err.kind()
            && js.error_code() == ErrorCode::STREAM_NAME_EXIST
        {
            return true;
        }
        cur = src.source();
    }
    false
}

fn is_fatal_get_kv(err: &async_nats::jetstream::context::KeyValueError) -> bool {
    matches!(err.kind(), KeyValueErrorKind::InvalidStoreName) || has_fatal_source(err)
}

fn is_fatal_create_kv(err: &async_nats::jetstream::context::CreateKeyValueError) -> bool {
    matches!(
        err.kind(),
        CreateKeyValueErrorKind::InvalidStoreName
            | CreateKeyValueErrorKind::TooLongHistory
            | CreateKeyValueErrorKind::LimitMarkersNotSupported
    ) || has_fatal_source(err)
}

fn classify_last_raw_message_error(
    op: &str,
    err: &async_nats::jetstream::stream::LastRawMessageError,
    make_error: fn(String) -> CanoError,
) -> Option<Failure> {
    use async_nats::jetstream::ErrorCode;
    use async_nats::jetstream::stream::LastRawMessageErrorKind;
    match err.kind() {
        LastRawMessageErrorKind::NoMessageFound => None,
        LastRawMessageErrorKind::JetStream(ref js)
            if js.error_code() == ErrorCode::NO_MESSAGE_FOUND =>
        {
            None
        }
        LastRawMessageErrorKind::InvalidSubject => {
            Some(Failure::fatal(make_error(format!("nats {op}: {err}"))))
        }
        LastRawMessageErrorKind::JetStream(ref js) if is_fatal_jetstream_error(js) => {
            Some(Failure::fatal(make_error(format!("nats {op}: {err}"))))
        }
        _ => Some(Failure {
            error: make_error(format!("nats {op}: {err}")),
            transient: !has_fatal_source(err),
        }),
    }
}

fn classify_update_error(
    op: &str,
    err: &kv::UpdateError,
    make_error: fn(String) -> CanoError,
) -> Failure {
    let fatal = matches!(err.kind(), UpdateErrorKind::InvalidKey) || has_fatal_source(err);
    Failure {
        error: make_error(format!("nats {op}: {err}")),
        transient: !fatal,
    }
}

fn classify_purge_error(op: &str, err: &async_nats::error::Error<PurgeErrorKind>) -> Failure {
    let fatal = match err.kind() {
        PurgeErrorKind::JetStream(js) => is_fatal_jetstream_error(&js),
        PurgeErrorKind::TimedOut => false,
        PurgeErrorKind::Request => has_fatal_source(err),
    };
    Failure {
        error: CanoError::checkpoint_store(format!("nats {op}: {err}")),
        transient: !fatal,
    }
}

fn classify_consumer_error(op: &str, err: &async_nats::error::Error<ConsumerErrorKind>) -> Failure {
    let fatal = match err.kind() {
        ConsumerErrorKind::InvalidConsumerType | ConsumerErrorKind::InvalidName => true,
        ConsumerErrorKind::JetStream(js) => is_fatal_jetstream_error(&js),
        ConsumerErrorKind::TimedOut => false,
        ConsumerErrorKind::Request | ConsumerErrorKind::Other => has_fatal_source(err),
    };
    Failure {
        error: CanoError::checkpoint_store(format!("nats {op}: {err}")),
        transient: !fatal,
    }
}

fn classify_consumer_info_error(
    op: &str,
    err: &async_nats::jetstream::context::ConsumerInfoError,
) -> Failure {
    let fatal = match err.kind() {
        ConsumerInfoErrorKind::InvalidName | ConsumerInfoErrorKind::StreamNotFound => true,
        ConsumerInfoErrorKind::JetStream(js) => is_fatal_jetstream_error(&js),
        ConsumerInfoErrorKind::Offline
        | ConsumerInfoErrorKind::NotFound
        | ConsumerInfoErrorKind::TimedOut
        | ConsumerInfoErrorKind::NoResponders => false,
        ConsumerInfoErrorKind::Request => has_fatal_source(err),
    };
    Failure {
        error: CanoError::checkpoint_store(format!("nats {op}: {err}")),
        transient: !fatal,
    }
}

fn classify_ordered_error(op: &str, err: &async_nats::error::Error<OrderedErrorKind>) -> Failure {
    let fatal = matches!(err.kind(), OrderedErrorKind::PullBasedConsumer) || has_fatal_source(err);
    Failure {
        error: CanoError::checkpoint_store(format!("nats {op}: {err}")),
        transient: !fatal,
    }
}

async fn bounded_with<T>(
    what: &str,
    limit: Duration,
    make_error: fn(String) -> CanoError,
    fut: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    match tokio::time::timeout(limit, fut).await {
        Ok(result) => result,
        Err(_) => Err(Failure::transient(make_error(format!(
            "{what}: timed out after {limit:?}"
        )))),
    }
}

/// [`retry::bounded`] with the scheduler store's error for an elapsed limit.
#[cfg(feature = "scheduler")]
async fn scheduler_bounded<T>(
    what: &str,
    limit: Duration,
    fut: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    bounded_with(what, limit, CanoError::scheduler_store::<String>, fut).await
}

/// The record of a key's latest entry; a delete or purge marker means no record.
#[cfg(feature = "scheduler")]
fn live_record(operation: kv::Operation, revision: u64, value: &Bytes) -> Option<VersionedRecord> {
    (operation == kv::Operation::Put).then(|| VersionedRecord {
        version: revision,
        value: value.to_vec(),
    })
}

/// A delete or purge marker, or a server marker such as a TTL expiry.
fn is_tombstone(message: &async_nats::Message) -> bool {
    message.headers.as_ref().is_some_and(|headers| {
        headers
            .get("KV-Operation")
            .is_some_and(|op| matches!(op.as_str(), "DEL" | "PURGE"))
            || headers.get("Nats-Marker-Reason").is_some()
    })
}

/// One subject token for `workflow_id`: bytes in `[A-Za-z0-9_-]` as is, every other byte as
/// `=` and two uppercase hex digits, the empty id as `=`. Injective, and never contains `.`.
fn encode_id(workflow_id: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    if workflow_id.is_empty() {
        return "=".to_owned();
    }
    let mut encoded = String::with_capacity(workflow_id.len());
    for b in workflow_id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            encoded.push(char::from(b));
        } else {
            encoded.push('=');
            encoded.push(char::from(HEX[usize::from(b >> 4)]));
            encoded.push(char::from(HEX[usize::from(b & 0x0F)]));
        }
    }
    encoded
}

fn decode_id(encoded: &str) -> Option<String> {
    if encoded == "=" {
        return Some(String::new());
    }
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse an RFC3339 timestamp (as returned by JetStream `STREAM.INFO`'s `ts` field)
/// into Unix epoch milliseconds without requiring `chrono`.
fn parse_rfc3339_millis(s: &str) -> Option<u64> {
    let bytes = s.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let parse_u64 = |range: std::ops::Range<usize>| -> Option<u64> {
        std::str::from_utf8(bytes.get(range)?).ok()?.parse().ok()
    };
    let year = i64::try_from(parse_u64(0..4)?).ok()?;
    let month = parse_u64(5..7)?;
    let day = parse_u64(8..10)?;
    let hour = parse_u64(11..13)?;
    let min = parse_u64(14..16)?;
    let sec = parse_u64(17..19)?;
    if bytes[13] != b':'
        || bytes[16] != b':'
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    let mut idx = 19;
    let mut millis = 0u64;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == start {
            return None;
        }
        let frac = &bytes[start..idx];
        let mut factor = 100u64;
        for &d in frac.iter().take(3) {
            millis += u64::from(d - b'0') * factor;
            factor /= 10;
        }
    }
    let tz_offset_secs: i64 = match bytes.get(idx)? {
        b'Z' | b'z' => {
            if idx + 1 != bytes.len() {
                return None;
            }
            0
        }
        sign @ (b'+' | b'-') => {
            if idx + 6 != bytes.len() || bytes[idx + 3] != b':' {
                return None;
            }
            let oh = i64::try_from(parse_u64(idx + 1..idx + 3)?).ok()?;
            let om = i64::try_from(parse_u64(idx + 4..idx + 6)?).ok()?;
            if oh > 23 || om > 59 {
                return None;
            }
            let secs = oh * 3600 + om * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };
    // Howard Hinnant's civil-from-days inverse.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::try_from(month).ok()?;
    let d = i64::try_from(day).ok()?;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::try_from(hour * 3600 + min * 60 + sec).ok()?)?
        .checked_sub(tz_offset_secs)?;
    let total_ms = total_secs
        .checked_mul(1_000)?
        .checked_add(i64::try_from(millis).ok()?)?;
    u64::try_from(total_ms).ok()
}

/// The stream subject filter matching every row of one run.
fn run_filter(prefix: &str, encoded_id: &str) -> String {
    format!("{prefix}{encoded_id}.*")
}

/// The sequence in the last `.`-separated token of a row's subject.
fn sequence_from_subject(subject: &str) -> Option<u64> {
    subject.rsplit('.').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_id_examples() {
        assert_eq!(encode_id("order-1"), "order-1");
        assert_eq!(encode_id(""), "=");
        assert_eq!(encode_id("a.b"), "a=2Eb");
        assert_eq!(encode_id("a=b"), "a=3Db");
        assert_eq!(encode_id("é"), "=C3=A9");
        assert_eq!(encode_id("wild*card>"), "wild=2Acard=3E");
        for sample in [
            "",
            "=",
            "order-1",
            "a.b",
            "a/b",
            "a=2Eb",
            "spaced id",
            "ünï©ode-✓",
        ] {
            assert_eq!(decode_id(&encode_id(sample)).as_deref(), Some(sample));
        }
    }

    #[test]
    fn encode_id_is_injective_and_yields_one_valid_token() {
        let inputs = ["a", "a.b", "a=2Eb", "", "=", " x", "a/b", "ünï©ode-✓"];
        let outputs: Vec<String> = inputs.iter().map(|id| encode_id(id)).collect();
        for (i, a) in outputs.iter().enumerate() {
            for b in &outputs[i + 1..] {
                assert_ne!(a, b);
            }
            assert!(!a.is_empty());
            assert!(!a.contains('.'), "{a}");
            assert!(
                a.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-/_=.".contains(&b)),
                "{a}"
            );
        }
    }

    #[test]
    fn subjects_and_filters() {
        assert_eq!(
            sequence_from_subject("$KV.cano_checkpoints.order-1.42"),
            Some(42)
        );
        assert_eq!(
            sequence_from_subject("$KV.cano_checkpoints.order-1.x"),
            None
        );
        assert_eq!(
            run_filter("$KV.cano_checkpoints.", "order=2E2"),
            "$KV.cano_checkpoints.order=2E2.*"
        );
    }

    #[test]
    fn bucket_names_are_validated() {
        validate_bucket("cano_checkpoints").unwrap();
        validate_bucket("Orders-1").unwrap();
        for bad in ["", "a.b", "a b", "a*", "ü"] {
            assert_eq!(
                validate_bucket(bad).unwrap_err().category(),
                "configuration",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn bucket_config_keeps_the_name_when_empty() {
        let builder = NatsStore::builder().with_checkpoint_bucket_config(kv::Config {
            history: 5,
            ..Default::default()
        });
        assert_eq!(builder.config.bucket, DEFAULT_CHECKPOINT_BUCKET);
        assert_eq!(builder.config.history, 5);
        let builder = NatsStore::builder()
            .with_checkpoint_bucket("custom")
            .with_checkpoint_bucket_config(kv::Config::default());
        assert_eq!(builder.config.bucket, "custom");
    }

    #[cfg(feature = "scheduler")]
    #[test]
    fn scheduler_bucket_defaults_and_config() {
        let builder = NatsStore::builder();
        assert_eq!(builder.scheduler_config.bucket, DEFAULT_SCHEDULER_BUCKET);
        assert_eq!(DEFAULT_SCHEDULER_BUCKET, "cano_scheduler");
        assert_eq!(builder.scheduler_config.history, 1);
        builder.validate().unwrap();

        let builder = NatsStore::builder().with_scheduler_bucket_config(kv::Config {
            history: 3,
            ..Default::default()
        });
        assert_eq!(builder.scheduler_config.bucket, DEFAULT_SCHEDULER_BUCKET);
        assert_eq!(builder.scheduler_config.history, 3);
        let builder = NatsStore::builder()
            .with_scheduler_bucket("custom")
            .with_scheduler_bucket_config(kv::Config::default());
        assert_eq!(builder.scheduler_config.bucket, "custom");
        assert_eq!(builder.config.bucket, DEFAULT_CHECKPOINT_BUCKET);
    }

    #[cfg(feature = "scheduler")]
    #[test]
    fn scheduler_buckets_are_validated() {
        for builder in [
            NatsStore::builder().with_scheduler_bucket("a.b"),
            NatsStore::builder().with_scheduler_bucket(""),
            NatsStore::builder().with_scheduler_bucket(DEFAULT_CHECKPOINT_BUCKET),
            NatsStore::builder().with_checkpoint_bucket(DEFAULT_SCHEDULER_BUCKET),
        ] {
            assert_eq!(builder.validate().unwrap_err().category(), "configuration");
        }
    }

    #[cfg(feature = "scheduler")]
    #[test]
    fn flow_ids_become_one_subject_token() {
        // The scheduler key is `encode_id` alone: no `.`, so a flow id never forms a
        // wildcard-matchable multi-token subject, and ids that differ stay distinct.
        let ids = ["a", "a.b", "a/b", "ab", "x y", "wild*", "é", ""];
        let keys: Vec<String> = ids.iter().map(|id| encode_id(id)).collect();
        for (i, a) in keys.iter().enumerate() {
            assert!(!a.is_empty() && !a.contains('.'), "{a}");
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(encode_id(&"x".repeat(200)).len(), 200);
    }

    #[cfg(feature = "scheduler")]
    #[test]
    fn markers_are_not_records() {
        let value = Bytes::from_static(b"v");
        assert_eq!(
            live_record(kv::Operation::Put, 7, &value),
            Some(VersionedRecord {
                version: 7,
                value: b"v".to_vec()
            })
        );
        assert_eq!(live_record(kv::Operation::Delete, 8, &value), None);
        assert_eq!(live_record(kv::Operation::Purge, 9, &value), None);
    }

    #[cfg(feature = "scheduler")]
    #[tokio::test]
    async fn scheduler_bucket_name_is_checked_before_connecting() {
        let err = NatsStore::builder()
            .with_scheduler_bucket("a.b")
            .connect("nats://127.0.0.1:1")
            .await
            .unwrap_err();
        assert_eq!(err.category(), "configuration");
    }

    #[tokio::test]
    async fn domain_and_prefix_are_exclusive() {
        let err = NatsStore::builder()
            .with_domain("hub")
            .with_api_prefix("JS.acc")
            .connect("nats://127.0.0.1:1")
            .await
            .unwrap_err();
        assert_eq!(err.category(), "configuration");
    }

    #[test]
    fn non_zero_bucket_max_age_is_rejected() {
        let err = NatsStore::builder()
            .with_checkpoint_bucket_config(kv::Config {
                max_age: Duration::from_secs(60),
                ..Default::default()
            })
            .validate()
            .unwrap_err();
        assert_eq!(err.category(), "configuration");
        assert!(err.to_string().contains("max_age"), "{err}");

        #[cfg(feature = "scheduler")]
        {
            let err = NatsStore::builder()
                .with_scheduler_bucket_config(kv::Config {
                    max_age: Duration::from_secs(60),
                    ..Default::default()
                })
                .validate()
                .unwrap_err();
            assert_eq!(err.category(), "configuration");
            assert!(err.to_string().contains("max_age"), "{err}");
        }
    }

    #[test]
    fn permanent_jetstream_errors_are_classified_fatal() {
        use async_nats::jetstream::{Error as JsError, ErrorCode};
        for code in [
            ErrorCode::BAD_REQUEST,
            ErrorCode::STREAM_NOT_FOUND,
            ErrorCode::STREAM_MESSAGE_EXCEEDS_MAXIMUM,
            ErrorCode::JETSTREAM_NOT_ENABLED,
        ] {
            let err: JsError = serde_json::from_value(serde_json::json!({
                "code": 400,
                "err_code": code.0,
                "description": "permanent error"
            }))
            .unwrap();
            assert!(is_fatal_jetstream_error(&err), "code={code:?}");
        }
        let transient_js: JsError = serde_json::from_value(serde_json::json!({
            "code": 503,
            "err_code": ErrorCode::CLUSTER_NOT_AVAILABLE.0,
            "description": "cluster unavailable"
        }))
        .unwrap();
        assert!(!is_fatal_jetstream_error(&transient_js));
    }

    #[test]
    fn stream_not_found_and_stream_name_exist_detect_wrapped_errors() {
        use async_nats::jetstream::context::{
            CreateKeyValueError, CreateStreamError, CreateStreamErrorKind, GetStreamError,
            GetStreamErrorKind, KeyValueError,
        };
        use async_nats::jetstream::{Error as JsError, ErrorCode};

        let js_404: JsError = serde_json::from_value(serde_json::json!({
            "code": 404,
            "err_code": ErrorCode::STREAM_NOT_FOUND.0,
            "description": "stream not found"
        }))
        .unwrap();
        let get_err = KeyValueError::with_source(
            KeyValueErrorKind::GetBucket,
            GetStreamError::new(GetStreamErrorKind::JetStream(js_404)),
        );
        assert!(is_stream_not_found(&get_err));

        let js_exist: JsError = serde_json::from_value(serde_json::json!({
            "code": 400,
            "err_code": ErrorCode::STREAM_NAME_EXIST.0,
            "description": "stream name already in use"
        }))
        .unwrap();
        let create_err = CreateKeyValueError::with_source(
            CreateKeyValueErrorKind::BucketCreate,
            CreateStreamError::new(CreateStreamErrorKind::JetStream(js_exist)),
        );
        assert!(is_stream_name_exist(&create_err));

        let js_503: JsError = serde_json::from_value(serde_json::json!({
            "code": 503,
            "err_code": ErrorCode::CLUSTER_NOT_AVAILABLE.0,
            "description": "cluster unavailable"
        }))
        .unwrap();
        let get_503 = KeyValueError::with_source(
            KeyValueErrorKind::GetBucket,
            GetStreamError::new(GetStreamErrorKind::JetStream(js_503.clone())),
        );
        assert!(!is_stream_not_found(&get_503));
        let create_503 = CreateKeyValueError::with_source(
            CreateKeyValueErrorKind::BucketCreate,
            CreateStreamError::new(CreateStreamErrorKind::JetStream(js_503)),
        );
        assert!(!is_stream_name_exist(&create_503));
    }

    #[test]
    fn classify_last_raw_message_error_handles_missing_and_other_kinds() {
        use async_nats::jetstream::stream::{LastRawMessageError, LastRawMessageErrorKind};
        use async_nats::jetstream::{Error as JsError, ErrorCode};

        let missing = LastRawMessageError::new(LastRawMessageErrorKind::NoMessageFound);
        assert!(
            classify_last_raw_message_error("load", &missing, CanoError::checkpoint_store)
                .is_none()
        );

        let js_missing: JsError = serde_json::from_value(serde_json::json!({
            "code": 404,
            "err_code": ErrorCode::NO_MESSAGE_FOUND.0,
            "description": "no message found"
        }))
        .unwrap();
        let js_missing_err =
            LastRawMessageError::new(LastRawMessageErrorKind::JetStream(js_missing));
        assert!(
            classify_last_raw_message_error("load", &js_missing_err, CanoError::checkpoint_store)
                .is_none()
        );

        let invalid = LastRawMessageError::new(LastRawMessageErrorKind::InvalidSubject);
        let invalid_fail =
            classify_last_raw_message_error("load", &invalid, CanoError::checkpoint_store)
                .expect("invalid subject must be an error");
        assert!(!invalid_fail.transient);

        let other = LastRawMessageError::new(LastRawMessageErrorKind::Other);
        let other_fail =
            classify_last_raw_message_error("load", &other, CanoError::checkpoint_store)
                .expect("other must be an error");
        assert!(other_fail.transient);
    }

    #[test]
    fn parse_rfc3339_millis_handles_utc_fractions_and_offsets() {
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_millis("2026-12-30T18:00:00.123456789Z"),
            Some(1_798_653_600_123)
        );
        assert_eq!(
            parse_rfc3339_millis("1970-01-01T01:00:00.5+01:00"),
            Some(500)
        );
        assert_eq!(
            parse_rfc3339_millis("1969-12-31T23:59:59-00:01"),
            Some(59_000)
        );
        assert_eq!(parse_rfc3339_millis("not-a-timestamp"), None);
    }
}
