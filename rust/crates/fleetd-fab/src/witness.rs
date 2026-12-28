//! Notary witness heads and fork refusal.

use crate::store::{FabStore, WitnessHead, ZERO_HASH};
use crate::{now_ms, ErrorCode, FabError};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub fn witness_put(
    store: &mut dyn FabStore,
    stream: &str,
    seq: u64,
    prev_hash: &str,
    commit_hash: &str,
    signer: &str,
) -> Result<Value, FabError> {
    if seq == 0 {
        return Err(FabError::bad_request("witness seq must be >= 1"));
    }

    // Check existing history at this (stream, seq) for equivocation / fork.
    if let Some(history) = store.snapshot().witness_history.get(stream) {
        if let Some(existing) = history.iter().find(|h| h.seq == seq) {
            if existing.commit_hash == commit_hash && existing.prev_hash == prev_hash {
                return Ok(json!({
                    "head": existing,
                    "idempotent": true,
                }));
            }
            return Err(FabError::with_details(
                ErrorCode::ForkRefused,
                format!(
                    "witness fork refused on stream '{stream}' at seq {seq}: existing commit {} != {}",
                    existing.commit_hash, commit_hash
                ),
                json!({
                    "stream": stream,
                    "seq": seq,
                    "existing_commit": existing.commit_hash,
                    "attempted_commit": commit_hash,
                }),
            ));
        }
    }

    // Check continuity against current head.
    match store.snapshot().witness_heads.get(stream) {
        None => {
            if seq != 1 || prev_hash != ZERO_HASH {
                return Err(FabError::with_details(
                    ErrorCode::ForkRefused,
                    format!(
                        "initial witness entry on '{stream}' must have seq=1 and prev_hash=ZERO_HASH"
                    ),
                    json!({ "stream": stream, "seq": seq, "prev_hash": prev_hash }),
                ));
            }
        }
        Some(head) => {
            let expected_seq = head.seq.saturating_add(1);
            if seq != expected_seq || prev_hash != head.commit_hash {
                return Err(FabError::with_details(
                    ErrorCode::ForkRefused,
                    format!(
                        "witness fork refused on stream '{stream}': expected seq={expected_seq} prev_hash={}, got seq={seq} prev_hash={prev_hash}",
                        head.commit_hash
                    ),
                    json!({
                        "stream": stream,
                        "expected_seq": expected_seq,
                        "expected_prev_hash": head.commit_hash,
                        "got_seq": seq,
                        "got_prev_hash": prev_hash,
                    }),
                ));
            }
        }
    }

    let head = WitnessHead {
        stream: stream.to_owned(),
        seq,
        prev_hash: prev_hash.to_owned(),
        commit_hash: commit_hash.to_owned(),
        signer: signer.to_owned(),
        ts_ms: now_ms(),
        extra: BTreeMap::new(),
    };
    store
        .snapshot_mut()
        .witness_heads
        .insert(stream.to_owned(), head.clone());
    store
        .snapshot_mut()
        .witness_history
        .entry(stream.to_owned())
        .or_default()
        .push(head.clone());
    store.commit()?;
    Ok(json!({ "head": head, "idempotent": false }))
}

pub fn witness_heads(store: &dyn FabStore, stream: Option<&str>) -> Value {
    match stream {
        Some(s) => json!({ "head": store.snapshot().witness_heads.get(s) }),
        None => json!({ "heads": store.snapshot().witness_heads }),
    }
}
