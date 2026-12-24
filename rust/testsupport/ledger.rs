//! One shared writer for a test fixture that seeds a ledger with many rows.
//!
//! `Ledger::append` is right for production and wrong for a fixture: every row takes the writer lock, writes,
//! `sync_data`s and seals on its own, so a 5,000-row estate costs 5,000 syncs. Production keeps that shape — the
//! durability of ONE row is the point, and `fleetd_infra::ledger::Ledger` stays the writer every daemon uses.
//! A test seeding a fixture wants the same durable, chain-sealed ledger for the price of one append.
//!
//! This is the batch form of the mechanism the tree already proves, composed from the parts, never a new one:
//! `append_sealed` and `seed_large_ledger` in
//! `rust/crates/fleetd-housekeeping/tests/ledger_verify_incremental_resume.rs:73` and `:102` do exactly this
//! (2,100 rows into one buffer, one write, one seal), and production does it at
//! `rust/crates/fleetd-planner/src/stated.rs:1048` (`append_unlocked`: one write plus one `sync_data`). Every
//! fixture that grew its own copy of that shape is now one call.
//!
//! A suite binary includes this file by path, as with `alone.rs` and `wait.rs`:
//! `#[path = "../../../testsupport/ledger.rs"] mod ledger;`
#![allow(dead_code)]

use fleetd_infra::fs::chain;
use fleetd_infra::ledger::Bounds;
use std::path::Path;
use std::time::Instant;

/// Append `rows` — each already a complete, newline-terminated line — to the ledger at `path` and seal the whole
/// span in one append: the writer lock taken once, the chain verified once, every line checked, one write, one
/// sync, one seal. The result is a ledger a later `Ledger::open` cold-verifies and accepts.
///
/// Nothing is written unless every row passes: a row that is not newline-terminated, or longer than
/// `bounds.max_row_bytes`, refuses the whole batch before the first byte moves.
pub fn append_rows_once(path: &Path, rows: &[Vec<u8>], bounds: &Bounds) -> Result<(), String> {
    // Every line whole and within the cap, before anything is written. This is the pair of checks `Ledger::line`
    // (`max_row_bytes`, Fault::TooBig) and `chain::ready` (the trailing newline, AppendFault::Torn) make per row;
    // a batch makes them of the batch, once, and refuses the whole of it rather than half of it.
    let mut total: u64 = 0;
    for (n, row) in rows.iter().enumerate() {
        if row.iter().position(|&b| b == b'\n') != Some(row.len().wrapping_sub(1)) {
            return Err(format!("row {n} is not one newline-terminated line: a ledger never takes a torn line"));
        }
        if row.len() > bounds.max_row_bytes {
            return Err(format!(
                "row {n} exceeds the ledger cap ({} bytes; ledger.max_row_bytes)",
                bounds.max_row_bytes
            ));
        }
        total += row.len() as u64;
    }
    if rows.is_empty() {
        return Ok(());
    }

    let mut buffer = Vec::with_capacity(total as usize);
    for row in rows {
        buffer.extend_from_slice(row);
    }

    let deadline = Instant::now() + bounds.lock_wait;
    let _held = chain::lock(path, deadline, bounds.lock_poll)
        .map_err(|_| format!("ledger {} is unwritable: the writer lock was not had", path.display()))?;

    // `chain::append_bytes` is already the batch append: it refuses a ledger whose own tail is torn, verifies the
    // chain, writes once, syncs the ledger BEFORE it seals, and cuts a failed write back.
    chain::append_bytes(path, &mut None, &buffer).map_err(|why| format!("{why} ({})", path.display()))
}

pub fn append_rows_once_encoded<R: serde::Serialize>(
    path: &Path,
    rows: &[R],
    bounds: &Bounds,
) -> Result<(), String> {
    let mut lines = Vec::with_capacity(rows.len());
    for (n, row) in rows.iter().enumerate() {
        let mut line = fleetd_infra::json::encode(row).map_err(|e| format!("row {n} encode: {e}"))?;
        line.push(b'\n');
        if line.len() > bounds.max_row_bytes {
            return Err(format!(
                "row {n} exceeds the ledger cap ({} bytes; ledger.max_row_bytes)",
                bounds.max_row_bytes
            ));
        }
        lines.push(line);
    }
    append_rows_once(path, &lines, bounds)
}
