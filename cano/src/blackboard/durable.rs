//! Checkpointed, JSON-serializable blackboard for durable workflow state.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::CanoError;
use crate::sync::RwLock;

/// A JSON-serializable key-value blackboard whose mutations are automatically
/// snapshotted into the workflow's [`CheckpointStore`](crate::CheckpointStore)
/// as [`RowKind::StateSnapshot`](crate::RowKind::StateSnapshot) rows.
///
/// Register one in [`Resources`] alongside a checkpoint store. Whenever a task
/// mutates it, the engine appends a snapshot row after the task completes (and
/// before a `SuspendTask` writes its `Suspended` row). On
/// [`Workflow::resume_from`](crate::Workflow::resume_from) or
/// [`Workflow::resume_with`](crate::Workflow::resume_with), the latest snapshot
/// is automatically restored before the resumed state runs.
#[derive(Default, Clone, Debug)]
pub struct DurableBlackboard {
    data: Arc<RwLock<BTreeMap<String, serde_json::Value>>>,
    dirty: Arc<AtomicBool>,
}

impl DurableBlackboard {
    /// Create a new empty `DurableBlackboard`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Serialize `value` as JSON and store it under `key`, marking the board dirty.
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
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }

    /// Deserialize the value stored under `key`.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<T, CanoError> {
        let data = self.data.read();
        let val = data.get(key).ok_or_else(|| {
            CanoError::blackboard(format!("Key '{key}' not found in durable blackboard"))
        })?;
        serde_json::from_value(val.clone()).map_err(|e| {
            CanoError::blackboard(format!("deserialize durable blackboard key {key:?}: {e}"))
        })
    }

    /// Deserialize the value stored under `key`, returning `Ok(None)` if absent.
    pub fn get_opt<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, CanoError> {
        let data = self.data.read();
        let Some(val) = data.get(key) else {
            return Ok(None);
        };
        serde_json::from_value(val.clone()).map(Some).map_err(|e| {
            CanoError::blackboard(format!("deserialize durable blackboard key {key:?}: {e}"))
        })
    }

    /// Remove `key`, returning `true` if a value was present.
    pub fn remove(&self, key: &str) -> bool {
        let removed = self.data.write().remove(key).is_some();
        if removed {
            self.dirty.store(true, Ordering::Release);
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

    /// Remove all entries and mark the board dirty if it was non-empty.
    pub fn clear(&self) {
        let mut data = self.data.write();
        if !data.is_empty() {
            data.clear();
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Snapshot the current map as JSON bytes if it has been mutated since the last
    /// snapshot or restore.
    pub(crate) fn take_dirty_snapshot(&self) -> Result<Option<Vec<u8>>, CanoError> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(None);
        }
        let data = self.data.read();
        let bytes = serde_json::to_vec(&*data)
            .map_err(|e| CanoError::blackboard(format!("encode durable blackboard: {e}")))?;
        Ok(Some(bytes))
    }

    /// Replace the map contents from a JSON snapshot and clear the dirty flag.
    pub(crate) fn restore_snapshot(&self, bytes: &[u8]) -> Result<(), CanoError> {
        let map: BTreeMap<String, serde_json::Value> = serde_json::from_slice(bytes)
            .map_err(|e| CanoError::blackboard(format!("decode durable blackboard: {e}")))?;
        *self.data.write() = map;
        self.dirty.store(false, Ordering::Release);
        Ok(())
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
        assert!(board.take_dirty_snapshot().unwrap().is_none());
        board.put("count", &7u32).unwrap();
        board.put("label", &"ok").unwrap();
        assert_eq!(board.get::<u32>("count").unwrap(), 7);
        assert_eq!(board.get_opt::<u32>("missing").unwrap(), None);

        let snap = board
            .take_dirty_snapshot()
            .unwrap()
            .expect("dirty after put");
        assert!(board.take_dirty_snapshot().unwrap().is_none());

        let restored = DurableBlackboard::new();
        restored.restore_snapshot(&snap).unwrap();
        assert_eq!(restored.get::<u32>("count").unwrap(), 7);
        assert_eq!(restored.get::<String>("label").unwrap(), "ok");
        assert!(restored.take_dirty_snapshot().unwrap().is_none());
    }
}
