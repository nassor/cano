//! The tagged, [`postcard`]-encoded row payload shared by the byte-oriented stores
//! (`RedbStore`, `NatsStore`).
//!
//! A V1 payload is [`ROW_TAG_V1`] followed by `postcard(StoredRow)`.
//! A V2 payload is [`ROW_TAG_V2`] followed by a 16-byte little-endian `write_id` (`u128`)
//! and `postcard(StoredRow)`.
//! A V3 payload is [`ROW_TAG_V3`] followed by `postcard(StoredRowV3)` (adds `created_at_ms`).
//! A V4 payload is [`ROW_TAG_V4`] followed by a 16-byte `write_id` and `postcard(StoredRowV3)`.
//! A V5 payload is [`ROW_TAG_V5`] followed by `postcard(StoredRowV5)` (adds `metadata`).
//! A V6 payload is [`ROW_TAG_V6`] followed by a 16-byte `write_id` and `postcard(StoredRowV5)`.
//! A V7 payload is [`ROW_TAG_V7`] followed by `postcard(StoredRowV7)` (adds `state_snapshot`).
//! A V8 payload is [`ROW_TAG_V8`] followed by a 16-byte `write_id` and `postcard(StoredRowV7)`.
//! A V9 payload is [`ROW_TAG_V9`] followed by `postcard(StoredRowV9)` (adds `fencing_token`).
//! A V10 payload is [`ROW_TAG_V10`] followed by a 16-byte `write_id` and `postcard(StoredRowV9)`.
//! The row's `sequence` is not part of the payload: every store carries it in its key.

use std::collections::BTreeMap;

use crate::checkpoint::{CheckpointRow, RowKind};
use crate::error::CanoError;

/// Magic prefix stamped on V1 rows (`RedbStore`).
///
/// A legacy (untagged) row's first bytes are the postcard length-prefix of its
/// `state` string, so a single tag byte could collide with real legacy rows (e.g.
/// `0x01` = a one-character state label, which the test suites use liberally).
/// Two printable bytes make the collision vanishingly unlikely — a legacy row
/// would need a 67-character state label whose first UTF-8 byte is `V` — and even
/// then the misread is a loud decode error, never silent corruption.
pub(super) const ROW_TAG_V1: [u8; 2] = *b"CV";

/// Magic prefix stamped on V2 rows (`NatsStore`), carrying a 16-byte `write_id`
/// before `postcard(StoredRow)` so lost-ACK retries only match their own write.
pub(super) const ROW_TAG_V2: [u8; 2] = *b"CW";

/// Magic prefix stamped on V3 rows (`RedbStore`), carrying `created_at_ms`.
pub(super) const ROW_TAG_V3: [u8; 2] = *b"CX";

/// Magic prefix stamped on V4 rows (`NatsStore`), carrying a 16-byte `write_id`
/// followed by `postcard(StoredRowV3)`.
pub(super) const ROW_TAG_V4: [u8; 2] = *b"CY";

/// Magic prefix stamped on V5 rows (`RedbStore`), carrying `created_at_ms` and `metadata`.
pub(super) const ROW_TAG_V5: [u8; 2] = *b"CZ";

/// Magic prefix stamped on V6 rows (`NatsStore`), carrying a 16-byte `write_id`
/// followed by `postcard(StoredRowV5)`.
pub(super) const ROW_TAG_V6: [u8; 2] = *b"C6";

/// Magic prefix stamped on V7 rows (`RedbStore`), carrying `state_snapshot`.
pub(super) const ROW_TAG_V7: [u8; 2] = *b"C7";

/// Magic prefix stamped on V8 rows (`NatsStore`), carrying a 16-byte `write_id`
/// followed by `postcard(StoredRowV7)`.
pub(super) const ROW_TAG_V8: [u8; 2] = *b"C8";

/// Magic prefix stamped on V9 rows (`RedbStore`), carrying `fencing_token`.
pub(super) const ROW_TAG_V9: [u8; 2] = *b"C9";

/// Magic prefix stamped on V10 rows (`NatsStore`), carrying a 16-byte `write_id`
/// followed by `postcard(StoredRowV9)`.
pub(super) const ROW_TAG_V10: [u8; 2] = *b"CA";

/// `true` when `bytes` carries a recognized version tag.
#[cfg_attr(not(feature = "store-redb"), allow(dead_code))]
pub(super) fn is_tagged(bytes: &[u8]) -> bool {
    bytes.starts_with(&ROW_TAG_V1)
        || bytes.starts_with(&ROW_TAG_V2)
        || bytes.starts_with(&ROW_TAG_V3)
        || bytes.starts_with(&ROW_TAG_V4)
        || bytes.starts_with(&ROW_TAG_V5)
        || bytes.starts_with(&ROW_TAG_V6)
        || bytes.starts_with(&ROW_TAG_V7)
        || bytes.starts_with(&ROW_TAG_V8)
        || bytes.starts_with(&ROW_TAG_V9)
        || bytes.starts_with(&ROW_TAG_V10)
}

/// The payload half of a [`CheckpointRow`] (V1/V2, pre-timestamp).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct StoredRow {
    pub(super) state: String,
    pub(super) task_id: String,
    pub(super) output_blob: Option<Vec<u8>>,
    pub(super) kind: RowKind,
    pub(super) workflow_version: u32,
}

/// The payload half of a [`CheckpointRow`] (V3/V4, with `created_at_ms`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct StoredRowV3 {
    pub(super) state: String,
    pub(super) task_id: String,
    pub(super) output_blob: Option<Vec<u8>>,
    pub(super) kind: RowKind,
    pub(super) workflow_version: u32,
    pub(super) created_at_ms: u64,
}

/// The payload half of a [`CheckpointRow`] (V5/V6, with `created_at_ms` and `metadata`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct StoredRowV5 {
    pub(super) state: String,
    pub(super) task_id: String,
    pub(super) output_blob: Option<Vec<u8>>,
    pub(super) kind: RowKind,
    pub(super) workflow_version: u32,
    pub(super) created_at_ms: u64,
    pub(super) metadata: BTreeMap<String, String>,
}

/// The payload half of a [`CheckpointRow`] (V7/V8, adds `state_snapshot`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct StoredRowV7 {
    pub(super) state: String,
    pub(super) task_id: String,
    pub(super) output_blob: Option<Vec<u8>>,
    pub(super) kind: RowKind,
    pub(super) workflow_version: u32,
    pub(super) created_at_ms: u64,
    pub(super) metadata: BTreeMap<String, String>,
    pub(super) state_snapshot: Option<Vec<u8>>,
}

/// The payload half of a [`CheckpointRow`] (V9/V10, adds `fencing_token`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct StoredRowV9 {
    pub(super) state: String,
    pub(super) task_id: String,
    pub(super) output_blob: Option<Vec<u8>>,
    pub(super) kind: RowKind,
    pub(super) workflow_version: u32,
    pub(super) created_at_ms: u64,
    pub(super) metadata: BTreeMap<String, String>,
    pub(super) state_snapshot: Option<Vec<u8>>,
    pub(super) fencing_token: Option<u64>,
}

fn encode_into(row: CheckpointRow, mut out: Vec<u8>) -> Result<Vec<u8>, CanoError> {
    let payload = StoredRowV9 {
        state: row.state,
        task_id: row.task_id,
        output_blob: row.output_blob,
        kind: row.kind,
        workflow_version: row.workflow_version,
        created_at_ms: row.created_at_ms,
        metadata: row.metadata,
        state_snapshot: row.state_snapshot,
        fencing_token: row.fencing_token,
    };
    postcard::to_io(&payload, &mut out)
        .map_err(|e| CanoError::CheckpointStore(format!("encode checkpoint row: {e}")))?;
    Ok(out)
}

/// Estimate encoded payload size to avoid repeated reallocations in `postcard::to_io`.
#[inline]
fn estimated_row_cap(prefix_len: usize, row: &CheckpointRow) -> usize {
    let meta_len: usize = row
        .metadata
        .iter()
        .map(|(k, v)| k.len() + v.len() + 4)
        .sum();
    prefix_len
        + row.state.len()
        + row.task_id.len()
        + row.output_blob.as_ref().map_or(0, Vec::len)
        + row.state_snapshot.as_ref().map_or(0, Vec::len)
        + meta_len
        + 32
}

/// Encode `row` as `ROW_TAG_V9 ++ postcard(StoredRowV9)`.
#[cfg_attr(not(feature = "store-redb"), allow(dead_code))]
pub(super) fn encode(row: CheckpointRow) -> Result<Vec<u8>, CanoError> {
    let mut out = Vec::with_capacity(estimated_row_cap(ROW_TAG_V9.len(), &row) + 10);
    out.extend_from_slice(&ROW_TAG_V9);
    encode_into(row, out)
}

/// Encode `row` as `ROW_TAG_V10 ++ write_id.to_le_bytes() ++ postcard(StoredRowV9)`.
#[cfg_attr(not(feature = "store-nats"), allow(dead_code))]
pub(super) fn encode_with_write_id(
    row: CheckpointRow,
    write_id: u128,
) -> Result<Vec<u8>, CanoError> {
    let mut out = Vec::with_capacity(
        estimated_row_cap(ROW_TAG_V10.len() + std::mem::size_of::<u128>(), &row) + 10,
    );
    out.extend_from_slice(&ROW_TAG_V10);
    out.extend_from_slice(&write_id.to_le_bytes());
    encode_into(row, out)
}

/// Decode a tagged payload (V1..=V10) into the row at `sequence`.
pub(super) fn decode(
    workflow_id: &str,
    sequence: u64,
    bytes: &[u8],
) -> Result<CheckpointRow, CanoError> {
    let fail = |reason: &dyn std::fmt::Display| {
        CanoError::CheckpointStore(format!(
            "decode checkpoint row at workflow_id={workflow_id:?} sequence={sequence}: {reason}"
        ))
    };
    #[derive(Clone, Copy)]
    enum Version {
        V1V2,
        V3V4,
        V5V6,
        V7V8,
        V9V10,
    }
    let (body, ver) = if let Some(body) = bytes.strip_prefix(&ROW_TAG_V9) {
        (body, Version::V9V10)
    } else if let Some(rest) = bytes.strip_prefix(&ROW_TAG_V10) {
        let (_, body) = rest
            .split_at_checked(std::mem::size_of::<u128>())
            .ok_or_else(|| fail(&"truncated write_id"))?;
        (body, Version::V9V10)
    } else if let Some(body) = bytes.strip_prefix(&ROW_TAG_V7) {
        (body, Version::V7V8)
    } else if let Some(rest) = bytes.strip_prefix(&ROW_TAG_V8) {
        let (_, body) = rest
            .split_at_checked(std::mem::size_of::<u128>())
            .ok_or_else(|| fail(&"truncated write_id"))?;
        (body, Version::V7V8)
    } else if let Some(body) = bytes.strip_prefix(&ROW_TAG_V5) {
        (body, Version::V5V6)
    } else if let Some(rest) = bytes.strip_prefix(&ROW_TAG_V6) {
        let (_, body) = rest
            .split_at_checked(std::mem::size_of::<u128>())
            .ok_or_else(|| fail(&"truncated write_id"))?;
        (body, Version::V5V6)
    } else if let Some(body) = bytes.strip_prefix(&ROW_TAG_V3) {
        (body, Version::V3V4)
    } else if let Some(rest) = bytes.strip_prefix(&ROW_TAG_V4) {
        let (_, body) = rest
            .split_at_checked(std::mem::size_of::<u128>())
            .ok_or_else(|| fail(&"truncated write_id"))?;
        (body, Version::V3V4)
    } else if let Some(body) = bytes.strip_prefix(&ROW_TAG_V1) {
        (body, Version::V1V2)
    } else if let Some(rest) = bytes.strip_prefix(&ROW_TAG_V2) {
        let (_, body) = rest
            .split_at_checked(std::mem::size_of::<u128>())
            .ok_or_else(|| fail(&"truncated write_id"))?;
        (body, Version::V1V2)
    } else {
        return Err(fail(&"missing row tag"));
    };
    match ver {
        Version::V9V10 => {
            let (stored, rest) =
                postcard::take_from_bytes::<StoredRowV9>(body).map_err(|e| fail(&e))?;
            if !rest.is_empty() {
                return Err(fail(&format!(
                    "{} trailing bytes after payload",
                    rest.len()
                )));
            }
            Ok(CheckpointRow {
                sequence,
                state: stored.state,
                task_id: stored.task_id,
                output_blob: stored.output_blob,
                kind: stored.kind,
                workflow_version: stored.workflow_version,
                created_at_ms: stored.created_at_ms,
                metadata: stored.metadata,
                state_snapshot: stored.state_snapshot,
                fencing_token: stored.fencing_token,
            })
        }
        Version::V7V8 => {
            let (stored, rest) =
                postcard::take_from_bytes::<StoredRowV7>(body).map_err(|e| fail(&e))?;
            if !rest.is_empty() {
                return Err(fail(&format!(
                    "{} trailing bytes after payload",
                    rest.len()
                )));
            }
            Ok(CheckpointRow {
                sequence,
                state: stored.state,
                task_id: stored.task_id,
                output_blob: stored.output_blob,
                kind: stored.kind,
                workflow_version: stored.workflow_version,
                created_at_ms: stored.created_at_ms,
                metadata: stored.metadata,
                state_snapshot: stored.state_snapshot,
                fencing_token: None,
            })
        }
        Version::V5V6 => {
            let (stored, rest) =
                postcard::take_from_bytes::<StoredRowV5>(body).map_err(|e| fail(&e))?;
            if !rest.is_empty() {
                return Err(fail(&format!(
                    "{} trailing bytes after payload",
                    rest.len()
                )));
            }
            Ok(CheckpointRow {
                sequence,
                state: stored.state,
                task_id: stored.task_id,
                output_blob: stored.output_blob,
                kind: stored.kind,
                workflow_version: stored.workflow_version,
                created_at_ms: stored.created_at_ms,
                metadata: stored.metadata,
                state_snapshot: None,
                fencing_token: None,
            })
        }
        Version::V3V4 => {
            let (stored, rest) =
                postcard::take_from_bytes::<StoredRowV3>(body).map_err(|e| fail(&e))?;
            if !rest.is_empty() {
                return Err(fail(&format!(
                    "{} trailing bytes after payload",
                    rest.len()
                )));
            }
            Ok(CheckpointRow {
                sequence,
                state: stored.state,
                task_id: stored.task_id,
                output_blob: stored.output_blob,
                kind: stored.kind,
                workflow_version: stored.workflow_version,
                created_at_ms: stored.created_at_ms,
                metadata: BTreeMap::new(),
                state_snapshot: None,
                fencing_token: None,
            })
        }
        Version::V1V2 => {
            let (stored, rest) =
                postcard::take_from_bytes::<StoredRow>(body).map_err(|e| fail(&e))?;
            if !rest.is_empty() {
                return Err(fail(&format!(
                    "{} trailing bytes after payload",
                    rest.len()
                )));
            }
            Ok(CheckpointRow {
                sequence,
                state: stored.state,
                task_id: stored.task_id,
                output_blob: stored.output_blob,
                kind: stored.kind,
                workflow_version: stored.workflow_version,
                created_at_ms: 0,
                metadata: BTreeMap::new(),
                state_snapshot: None,
                fencing_token: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        let row = CheckpointRow::new(7, "S", "t")
            .with_cursor(vec![1, 2, 3])
            .with_workflow_version(4)
            .with_metadata("trace_id", "abc123")
            .with_fencing_token(42);
        let bytes = encode(row.clone()).unwrap();
        assert!(bytes.starts_with(&ROW_TAG_V9));
        assert!(is_tagged(&bytes));
        assert_eq!(decode("wf", 7, &bytes).unwrap(), row);
    }

    #[test]
    fn encode_with_write_id_roundtrip_and_uniqueness() {
        let row = CheckpointRow::new(0, "Start", "t0")
            .with_output(vec![4, 5, 6])
            .with_workflow_version(9)
            .with_metadata("tenant", "acme")
            .with_fencing_token(99);
        let id_a = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
        let id_b = id_a + 1;
        let bytes_a = encode_with_write_id(row.clone(), id_a).unwrap();
        let bytes_b = encode_with_write_id(row.clone(), id_b).unwrap();

        assert!(bytes_a.starts_with(&ROW_TAG_V10));
        assert!(is_tagged(&bytes_a));
        assert_eq!(&bytes_a[2..18], &id_a.to_le_bytes());
        assert_ne!(
            bytes_a, bytes_b,
            "distinct write_ids must yield distinct payloads for identical rows"
        );
        assert_eq!(decode("wf", 0, &bytes_a).unwrap(), row);
        assert_eq!(decode("wf", 0, &bytes_b).unwrap(), row);
    }

    #[test]
    fn decode_v1_and_v2_legacy_rows_default_created_at_ms_to_zero() {
        let legacy = StoredRow {
            state: "S".into(),
            task_id: "t".into(),
            output_blob: Some(vec![1]),
            kind: RowKind::CompensationCompletion,
            workflow_version: 2,
        };
        let mut v1 = ROW_TAG_V1.to_vec();
        postcard::to_io(&legacy, &mut v1).unwrap();
        let decoded = decode("wf", 4, &v1).unwrap();
        assert_eq!(decoded.created_at_ms, 0);
        assert_eq!(decoded.workflow_version, 2);

        let mut v2 = ROW_TAG_V2.to_vec();
        v2.extend_from_slice(&42u128.to_le_bytes());
        postcard::to_io(&legacy, &mut v2).unwrap();
        let decoded = decode("wf", 5, &v2).unwrap();
        assert_eq!(decoded.created_at_ms, 0);
        assert_eq!(decoded.sequence, 5);
        assert!(decoded.metadata.is_empty());

        let v3_row = StoredRowV3 {
            state: "S".into(),
            task_id: "t".into(),
            output_blob: None,
            kind: RowKind::StateEntry,
            workflow_version: 3,
            created_at_ms: 999,
        };
        let mut v3 = ROW_TAG_V3.to_vec();
        postcard::to_io(&v3_row, &mut v3).unwrap();
        let d3 = decode("wf", 6, &v3).unwrap();
        assert_eq!(d3.created_at_ms, 999);
        assert!(d3.metadata.is_empty());

        let mut v4 = ROW_TAG_V4.to_vec();
        v4.extend_from_slice(&7u128.to_le_bytes());
        postcard::to_io(&v3_row, &mut v4).unwrap();
        let d4 = decode("wf", 7, &v4).unwrap();
        assert_eq!(d4.created_at_ms, 999);
        assert!(d4.metadata.is_empty());
    }

    #[test]
    fn decode_rejects_an_untagged_payload() {
        let untagged = postcard::to_stdvec(&StoredRow {
            state: "S".into(),
            task_id: "t".into(),
            output_blob: None,
            kind: RowKind::StateEntry,
            workflow_version: 0,
        })
        .unwrap();
        assert!(!is_tagged(&untagged));
        let err = decode("wf", 3, &untagged).unwrap_err();
        assert_eq!(err.category(), "checkpoint_store");
        assert!(err.to_string().contains("missing row tag"), "{err}");
        assert!(err.to_string().contains("sequence=3"), "{err}");
    }

    #[test]
    fn decode_reports_a_corrupt_tagged_payload() {
        let mut corrupt = ROW_TAG_V1.to_vec();
        corrupt.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
        let err = decode("wf", 0, &corrupt).unwrap_err();
        assert!(
            err.to_string().contains("decode checkpoint row at"),
            "{err}"
        );
    }

    #[test]
    fn decode_rejects_truncated_and_trailing_byte_payloads() {
        let valid =
            encode(CheckpointRow::new(1, "StateA", "task_a").with_output(vec![9, 8, 7])).unwrap();
        for cut in 0..valid.len() {
            let err = decode("wf", 1, &valid[..cut]).unwrap_err();
            assert_eq!(err.category(), "checkpoint_store", "cut={cut}: {err}");
        }
        let mut trailing = valid;
        trailing.push(0xAA);
        let err = decode("wf", 1, &trailing).unwrap_err();
        assert_eq!(err.category(), "checkpoint_store");
        assert!(err.to_string().contains("trailing bytes"), "{err}");
    }

    #[test]
    fn decode_rejects_truncated_and_trailing_v2_payloads() {
        let valid = encode_with_write_id(
            CheckpointRow::new(2, "Wait", "task_w").with_resume_input(vec![1, 2]),
            42,
        )
        .unwrap();
        for cut in 0..valid.len() {
            let err = decode("wf", 2, &valid[..cut]).unwrap_err();
            assert_eq!(err.category(), "checkpoint_store", "cut={cut}: {err}");
            if (2..18).contains(&cut) {
                assert!(err.to_string().contains("truncated write_id"), "{err}");
            }
        }
        let mut trailing = valid;
        trailing.push(0xBB);
        let err = decode("wf", 2, &trailing).unwrap_err();
        assert_eq!(err.category(), "checkpoint_store");
        assert!(err.to_string().contains("trailing bytes"), "{err}");
    }
}
