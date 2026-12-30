//! Checkpointed, JSON-serializable blackboard for durable workflow state.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::CanoError;
use crate::sync::RwLock;

/// A JSON-serializable key-value blackboard whose mutations are automatically
/// snapshotted into the workflow's [`CheckpointStore`](crate::CheckpointStore)
/// as [`RowKind::StateSnapshot`](crate::RowKind::StateSnapshot) rows.
///
/// Register one in [`Resources`](crate::Resources) alongside a checkpoint store. Whenever a task
/// mutates it, the engine appends a snapshot row after the task completes (and
/// before a `SuspendTask` writes its `Suspended` row). On
/// [`Workflow::resume_from`](crate::Workflow::resume_from) or
/// [`Workflow::resume_with`](crate::Workflow::resume_with), the latest snapshot
/// is automatically restored before the resumed state runs.
#[derive(Default, Clone, Debug)]
pub struct DurableBlackboard {
    data: Arc<RwLock<BTreeMap<String, serde_json::Value>>>,
    version: Arc<AtomicU64>,
}

impl DurableBlackboard {
    /// Create a new empty `DurableBlackboard`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Serialize `value` as JSON and store it under `key`, bumping the board version.
    pub fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<(), CanoError> {
        let json = serde_json::to_value(value).map_err(|e| {
            CanoError::blackboard(format!("serialize durable blackboard key {key:?}: {e}"))
        })?;
        let mut data = self.data.write();
        if let Some(slot) = data.get_mut(key) {
            *slot = json;
        } else {
            data.insert(key.to_string(), json);
        }
        self.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Deserialize the value stored under `key`.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<T, CanoError> {
        let data = self.data.read();
        let val = data.get(key).ok_or_else(|| {
            CanoError::blackboard(format!("Key '{key}' not found in durable blackboard"))
        })?;
        T::deserialize(val).map_err(|e| {
            CanoError::blackboard(format!("deserialize durable blackboard key {key:?}: {e}"))
        })
    }

    /// Deserialize the value stored under `key`, returning `Ok(None)` if absent.
    pub fn get_opt<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, CanoError> {
        let data = self.data.read();
        let Some(val) = data.get(key) else {
            return Ok(None);
        };
        T::deserialize(val).map(Some).map_err(|e| {
            CanoError::blackboard(format!("deserialize durable blackboard key {key:?}: {e}"))
        })
    }

    /// Remove `key`, returning `true` if a value was present.
    pub fn remove(&self, key: &str) -> bool {
        let mut data = self.data.write();
        let removed = data.remove(key).is_some();
        if removed {
            self.version.fetch_add(1, Ordering::Release);
        }
        removed
    }

    /// Whether `key` is currently stored.
    pub fn contains_key(&self, key: &str) -> bool {
        self.data.read().contains_key(key)
    }

    /// Return all stored keys in sorted order.
    pub fn keys(&self) -> Vec<String> {
        self.data.read().keys().cloned().collect()
    }

    /// Number of stored key-value pairs.
    pub fn len(&self) -> usize {
        self.data.read().len()
    }

    /// Whether no entries are currently stored.
    pub fn is_empty(&self) -> bool {
        self.data.read().is_empty()
    }

    /// Remove all entries and bump the board version if it was non-empty.
    pub fn clear(&self) {
        let mut data = self.data.write();
        if !data.is_empty() {
            data.clear();
            self.version.fetch_add(1, Ordering::Release);
        }
    }

    /// Current monotonic mutation version of this board.
    #[cfg(test)]
    #[inline]
    pub(crate) fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Snapshot the current map as JSON bytes if its version differs from `last_version`.
    /// Returns `Ok(Some((new_version, bytes)))` without mutating any shared dirty flag,
    /// so callers advance their own `last_version` only after `append` succeeds and nested
    /// `SubWorkflow` runs cannot steal a parent's dirty state.
    pub(crate) fn snapshot_if_changed(
        &self,
        last_version: u64,
    ) -> Result<Option<(u64, Vec<u8>)>, CanoError> {
        let data = self.data.read();
        let current = self.version.load(Ordering::Acquire);
        if current == last_version {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(&*data)
            .map_err(|e| CanoError::blackboard(format!("encode durable blackboard: {e}")))?;
        Ok(Some((current, bytes)))
    }

    /// Replace the map contents from a JSON snapshot and return the new board version.
    pub(crate) fn restore_snapshot(&self, bytes: &[u8]) -> Result<u64, CanoError> {
        let map: BTreeMap<String, serde_json::Value> = serde_json::from_slice(bytes)
            .map_err(|e| CanoError::blackboard(format!("decode durable blackboard: {e}")))?;
        let mut data = self.data.write();
        *data = map;
        let next = self.version.fetch_add(1, Ordering::Release) + 1;
        Ok(next)
    }
}

impl crate::resource::Resource for DurableBlackboard {
    fn __cano_has_setup(&self) -> bool {
        false
    }
    fn __cano_has_teardown(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_blackboard_crud_and_snapshot_roundtrip() {
        let board = DurableBlackboard::new();
        let mut synced = board.version();
        assert!(board.snapshot_if_changed(synced).unwrap().is_none());
        board.put("count", &7u32).unwrap();
        board.put("label", &"ok").unwrap();
        assert_eq!(board.get::<u32>("count").unwrap(), 7);
        assert_eq!(board.get_opt::<u32>("missing").unwrap(), None);

        let (ver, snap) = board
            .snapshot_if_changed(synced)
            .unwrap()
            .expect("changed after put");
        // Another caller checking against the old version still sees the change.
        assert!(board.snapshot_if_changed(synced).unwrap().is_some());
        synced = ver;
        assert!(board.snapshot_if_changed(synced).unwrap().is_none());

        let restored = DurableBlackboard::new();
        let rver = restored.restore_snapshot(&snap).unwrap();
        assert_eq!(restored.get::<u32>("count").unwrap(), 7);
        assert_eq!(restored.get::<String>("label").unwrap(), "ok");
        assert!(restored.snapshot_if_changed(rver).unwrap().is_none());
    }
}
