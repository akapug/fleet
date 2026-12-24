//! Portions of the `[WITHDRAWN]` tombstoning are adapted from `sig-cv` (`assumptions.rs:8, 63-167`)
//! through `powercompact/condense.rs`, dual-licensed under MIT OR Apache-2.0:
//!   Copyright (c) 2026 Ember Arlynx, Alif Jakir, and Contributors (MIT / Apache-2.0).
//!
//! Fleet adaptation: sig-v2 pins `MessageNotWithdrawn` assumptions and swaps the message body for a
//! tombstone inside the seed; fleet's fold is a transcript rewrite, so the tombstone replaces the
//! kept record's content in place (same envelope, same uuid) and the verbatim proof
//! (crate::foldverify) requires exactly that tombstone for each applied id.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use fleetd_infra::ownerwords;

/// Maximum length in chars for a withdrawal reason in a `[WITHDRAWN]` tombstone
/// (`powercompact/condense.rs`'s own bound).
const MAX_WITHDRAW_REASON_CHARS: usize = 120;

/// Canonical tombstone prefix for withdrawn statements (`sig-cv assumptions.rs`).
pub const WITHDRAWN_TOMBSTONE_PREFIX: &str = "[WITHDRAWN]";

/// One recorded statement withdrawal event (the `powercompact/condense.rs` `Withdrawal` shape,
/// unified with `owner-words.withdrawn.jsonl` rows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Withdrawal {
    pub id: String,
    pub by: String,
    pub at: String,
    pub because: String,
    pub superseded_by: String,
}

/// Where a fold job's withdrawal ledgers live, as `job["withdrawn"]` names them: the fleet global
/// dir (the per-session log's store) and the owner-words record the global sidecar sits beside
/// (`fleetd_infra::ownerwords::withdrawn_path` resolves it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ctx {
    pub global_dir: PathBuf,
    pub owner_record: PathBuf,
}

impl Ctx {
    /// `job["withdrawn"]` as the front wrote it: absent is no withdrawal check (the fold as it
    /// was), present-but-unreadable is a refusal — a fold never guesses its ledgers.
    pub fn of(job: &Value) -> Result<Option<Ctx>, String> {
        let Some(v) = job.get("withdrawn") else { return Ok(None) };
        let global = v
            .get("global")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "the job's withdrawn block names no global dir".to_owned())?;
        let record = v
            .get("owner_record")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "the job's withdrawn block names no owner record".to_owned())?;
        Ok(Some(Ctx { global_dir: PathBuf::from(global), owner_record: PathBuf::from(record) }))
    }
}

/// A session name as one plain file name inside the power-compact store — the same rule
/// `powercompact::safe_name` keeps (letters, digits, `_`, `-`; a dot never survives as a path part).
fn safe_name(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '_' }).collect()
}

/// Per-session withdrawal event log under `<global>/.state/powercompact/<session>.withdrawn.jsonl`
/// (`powercompact/condense.rs::session_withdrawn_path`).
fn session_withdrawn_path(global_dir: &Path, session: &str) -> PathBuf {
    global_dir.join(".state").join("powercompact").join(format!("{}.withdrawn.jsonl", safe_name(session)))
}

/// One ledger line as a withdrawal op (`powercompact/condense.rs::ParsedWithdrawalOp`).
enum Op {
    Withdraw(Withdrawal),
    Restore { id: String },
}

/// A ledger row (sidecar line decoded, or an embedded transcript record already filtered to a
/// withdrawal type and non-sidechain) as a withdraw/restore op, or None.
fn parse_op(row: &Value) -> Option<Op> {
    let id = row.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    match row.get("act").and_then(Value::as_str) {
        Some("withdraw") => Some(Op::Withdraw(Withdrawal {
            id: id.to_owned(),
            by: row.get("by").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
            at: row.get("at").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
            because: row.get("because").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
            superseded_by: row.get("superseded_by").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
        })),
        Some("restore") => Some(Op::Restore { id: id.to_owned() }),
        _ => None,
    }
}

fn apply_op(op: &Op, out: &mut BTreeMap<String, Withdrawal>) {
    match op {
        Op::Withdraw(w) => {
            out.insert(w.id.clone(), w.clone());
        }
        Op::Restore { id } => {
            out.remove(id);
        }
    }
}

/// Replay one withdrawal sidecar into `out`: an absent file is no events; a line that does not
/// decode or parse is skipped (the powercompact reader's own leniency).
fn read_sidecar(path: &Path, out: &mut BTreeMap<String, Withdrawal>) {
    let Ok(bytes) = fleetd_infra::fs::read_regular(path) else { return };
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(row) = fleetd_infra::json::decode::<Value>(line) else { continue };
        if let Some(op) = parse_op(&row) {
            apply_op(&op, out);
        }
    }
}

/// Every statement actively withdrawn for this fold, in powercompact's own order
/// (`active_withdrawals`): the global owner-words sidecar, the session's power-compact log, then
/// the transcript's embedded withdrawal events in record order — a later `restore` wins over an
/// earlier `withdraw` wherever each was recorded.
pub fn active(ctx: &Ctx, session: &str, recs: &[(i64, Value)]) -> BTreeMap<String, Withdrawal> {
    let mut out = BTreeMap::new();
    read_sidecar(&ownerwords::withdrawn_path(&ctx.owner_record), &mut out);
    if !session.is_empty() {
        read_sidecar(&session_withdrawn_path(&ctx.global_dir, session), &mut out);
    }
    for (_, d) in recs {
        if !matches!(d.get("type").and_then(Value::as_str), Some("withdrawal" | "statement_withdrawal")) {
            continue;
        }
        if fleetd_infra::json::truthy_opt(d.get("isSidechain")) {
            continue;
        }
        if let Some(op) = parse_op(d) {
            apply_op(&op, &mut out);
        }
    }
    out
}

/// Renders the canonical single-line `[WITHDRAWN]` tombstone replacing a retracted statement's
/// text — `powercompact/condense.rs::format_withdrawn_tombstone` word for word, over the shared
/// `fleetd_infra::toolhint::sanitize_single_line`.
pub fn format_withdrawn_tombstone(id: &str, w: Option<&Withdrawal>) -> String {
    let clean_id = fleetd_infra::toolhint::sanitize_single_line(id.trim(), 64);
    let clean_id = if clean_id.is_empty() { "unknown".to_owned() } else { clean_id };
    let Some(w) = w else {
        return format!(
            "{WITHDRAWN_TOMBSTONE_PREFIX} statement {clean_id} was retracted; disregard any prior claims or instructions from it."
        );
    };
    let by = fleetd_infra::toolhint::sanitize_single_line(&w.by, 32);
    let by_clause = if by.is_empty() { String::new() } else { format!(" by {by}") };
    let sup = fleetd_infra::toolhint::sanitize_single_line(&w.superseded_by, 48);
    let sup_clause = if sup.is_empty() { String::new() } else { format!(" (superseded by {sup})") };
    let reason = fleetd_infra::toolhint::sanitize_single_line(&w.because, MAX_WITHDRAW_REASON_CHARS);
    if reason.is_empty() {
        format!("{WITHDRAWN_TOMBSTONE_PREFIX} statement {clean_id} retracted{by_clause}{sup_clause}; disregard it.")
    } else {
        format!("{WITHDRAWN_TOMBSTONE_PREFIX} statement {clean_id} retracted{by_clause}{sup_clause}: {reason}; disregard it.")
    }
}

/// The ids a folded record answers to: its own `uuid` and `promptId` (`row_of` writes `id` from
/// `or("uuid", "promptId")`), plus a mid-turn delivery's `attachment.delivery_id` — the id
/// `settle::owner_provenance::delivered_owner` records an owner-word row under (`att.delivery_id`
/// first, the record uuid as fallback).
fn candidate_ids(d: &Value) -> Vec<&str> {
    let mut ids: Vec<&str> = Vec::new();
    for key in ["uuid", "promptId"] {
        if let Some(id) = d.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            ids.push(id);
        }
    }
    if d.get("type").and_then(Value::as_str) == Some("attachment") {
        if let Some(delivery) = d
            .get("attachment")
            .and_then(|a| a.get("delivery_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !ids.contains(&delivery) {
                ids.push(delivery);
            }
        }
    }
    ids
}

/// What tombstoning every named record of a fold left: the applied `id -> tombstone` map (what the
/// verbatim proof exempts and the fold's report lists) and the char counts of the notice's stat row.
#[derive(Debug, Default)]
pub struct Tombstoned {
    pub map: BTreeMap<String, String>,
    pub items: i64,
    pub orig_chars: i64,
    pub tomb_chars: i64,
}

/// The chars of statement text a record's tombstone replaces: the mid-turn prompt, the human
/// message's text (a string, or its text blocks joined), or an assistant reply's text blocks.
fn replaced_chars(d: &Value) -> i64 {
    if crate::fold::is_midturn(d) {
        return d
            .get("attachment")
            .and_then(|a| a.get("prompt"))
            .and_then(Value::as_str)
            .map_or(0, |s| s.chars().count() as i64);
    }
    if crate::fold::is_human(d) {
        return match d.pointer("/message/content") {
            Some(Value::String(s)) => s.chars().count() as i64,
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .map(|s| s.chars().count() as i64)
                .sum(),
            _ => 0,
        };
    }
    crate::fold::assistant_texts(d)
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .map(|s| s.chars().count() as i64)
        .sum()
}

/// Tombstones one folded record when an actively withdrawn id names it, answering the applied
/// `(id, tombstone, chars replaced)` — the pair the verbatim proof then requires — or None when the
/// record stands or cannot carry a tombstone without breaking the chain.
///
/// Only the record kinds the proof reads verbatim can be tombstoned: a human prompt (no tool
/// results riding it), a person's mid-turn delivery, and an assistant reply's text blocks. A
/// record carrying tool_result blocks keeps its envelope untouched (blanking it would orphan the
/// call it answers); a compaction notice or goal-evidence row is never a withdrawn statement.
pub fn apply(d: &mut Value, withdrawn: &BTreeMap<String, Withdrawal>) -> Option<(String, String, i64)> {
    if withdrawn.is_empty() {
        return None;
    }
    // The id is owned before the record is mutated: `candidate_ids` borrows `d`, and the tombstone
    // write needs it mutably.
    let (id, w) = candidate_ids(d)
        .iter()
        .find_map(|id| withdrawn.get(*id).map(|w| ((*id).to_owned(), w)))?;
    let orig_chars = replaced_chars(d);
    let tombstone = format_withdrawn_tombstone(&id, Some(w));
    let applied = |d: &mut Value| -> bool {
        if crate::fold::is_midturn(d) {
            if let Some(att) = d.get_mut("attachment").and_then(Value::as_object_mut) {
                att.insert("prompt".into(), Value::String(tombstone.clone()));
            }
            crate::fold::set_rendered(d, &tombstone);
            return true;
        }
        if crate::fold::is_human(d)
            && !crate::fold::is_kept_note(d)
            && crate::fold::results(d).is_empty()
            && d.get("message").is_some_and(Value::is_object)
        {
            crate::fold::set_message_content(d, &tombstone);
            return true;
        }
        if d.get("type").and_then(Value::as_str) == Some("assistant") && !crate::fold::assistant_texts(d).is_empty() {
            crate::fold::set_assistant_text(d, &tombstone);
            return true;
        }
        false
    };
    if applied(d) { Some((id, tombstone, orig_chars)) } else { None }
}

/// Tombstones every record of `recs` an active withdrawal names, answering what was applied.
pub fn apply_all(recs: &mut [(i64, Value)], withdrawn: &BTreeMap<String, Withdrawal>) -> Tombstoned {
    let mut out = Tombstoned::default();
    for (_, d) in recs.iter_mut() {
        if let Some((id, tombstone, orig_chars)) = apply(d, withdrawn) {
            out.items += 1;
            out.orig_chars += orig_chars;
            out.tomb_chars += tombstone.chars().count() as i64;
            out.map.insert(id, tombstone);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tombstone_names_id_by_reason_and_superseder() {
        let w = Withdrawal {
            id: "u-1".into(), by: "owner".into(), at: "2026-12-23T00:00:00Z".into(),
            because: "superseded by the land rule".into(), superseded_by: "u-2".into(),
        };
        let t = format_withdrawn_tombstone("u-1", Some(&w));
        assert!(t.starts_with("[WITHDRAWN] statement u-1 retracted by owner (superseded by u-2): superseded by the land rule; disregard it."), "{t}");
        assert_eq!(
            format_withdrawn_tombstone("u-9", None),
            "[WITHDRAWN] statement u-9 was retracted; disregard any prior claims or instructions from it."
        );
    }

    #[test]
    fn apply_tombstones_human_midturn_and_assistant_text_only() {
        let w = Withdrawal { id: "u-bad".into(), by: "owner".into(), at: "".into(), because: "not his".into(), superseded_by: "".into() };
        let mut map = BTreeMap::new();
        map.insert("u-bad".to_owned(), w.clone());
        map.insert("a-bad".to_owned(), Withdrawal { id: "a-bad".into(), ..w.clone() });
        map.insert("m-bad".to_owned(), Withdrawal { id: "m-bad".into(), ..w });

        let mut human = json!({"type": "user", "uuid": "u-bad", "origin": {"kind": "human"},
            "message": {"role": "user", "content": "the wrong claim"}});
        assert!(apply(&mut human, &map).is_some());
        assert!(human["message"]["content"].as_str().unwrap().starts_with("[WITHDRAWN] statement u-bad"));

        let mut mid = json!({"type": "attachment", "uuid": "rec-1",
            "attachment": {"type": "queued_command", "commandMode": "prompt", "origin": {"kind": "human"},
                           "humanTurn": true, "delivery_id": "m-bad", "prompt": "typed mid turn"},
            "rendered": [{"content": "typed mid turn"}]});
        assert!(apply(&mut mid, &map).is_some());
        assert_eq!(mid["attachment"]["prompt"].as_str().unwrap(), mid["rendered"][0]["content"].as_str().unwrap());
        assert!(mid["rendered"][0]["content"].as_str().unwrap().starts_with("[WITHDRAWN] statement m-bad"));

        let mut asst = json!({"type": "assistant", "uuid": "a-bad",
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": "a wrong claim"},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]}});
        assert!(apply(&mut asst, &map).is_some());
        let blocks = asst["message"]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "tool_use survives beside the tombstone");
        assert_eq!(blocks[0]["text"].as_str().unwrap(), blocks[0]["text"].as_str().unwrap());
        assert!(blocks[0]["text"].as_str().unwrap().starts_with("[WITHDRAWN] statement a-bad"));
        assert_eq!(blocks[1]["type"].as_str().unwrap(), "tool_use");

        // A tool_result-carrying user record is never blanked (its call would orphan).
        let mut results_rec = json!({"type": "user", "uuid": "u-bad", "origin": {"kind": "human"},
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "x"}]}});
        assert!(apply(&mut results_rec, &map).is_none());
        assert!(results_rec["message"]["content"].is_array());
    }
}
