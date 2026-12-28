//! Pane host table, target, metadata, composer, presence, and custody readers.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use serde_json::{json, Value};

use super::chat_stop::sanitize_segment;
use crate::facts::{read_json_opt, LiveFactContext};

/// herdr's words are its adapter's own (`host::herdr::slots`). tmux's and Orca's stand here: their adapters declare fewer.
pub(super) fn hosts_sends_value() -> Value {
    let herdr = fleetd_seats::host::herdr::slots().sends;
    json!({ "tmux": [["send-keys"], ["send"], ["paste-buffer"], ["set-buffer"]], "orca": [["terminal", "send"], ["terminal", "write"]], "herdr": herdr["herdr"] })
}

pub(super) fn read_pane_tables(_: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let herdr = fleetd_seats::host::herdr::slots();
    Ok(json!({
        "sends": hosts_sends_value(),
        "texts": { "tmux": ["-l"], "orca": ["--text", "-t"], "herdr": herdr.texts["herdr"] },
        "submits": { "tmux": ["Enter", "C-m", "KPEnter"], "orca": ["--submit", "--enter"], "herdr": herdr.submits["herdr"] },
        "targets": { "tmux": ["-t"], "orca": ["--terminal", "--id", "--pane"], "herdr": herdr.targets["herdr"] },
        "grammar": {
            "tmux": { "style": "getopt", "options": "f:L:S:T:", "separator": ";", "aliases": { "send": "send-keys" }, "values": { "send-keys": "t:N:" } },
            "orca": { "style": "long" }, "herdr": { "style": "long" }
        }
    }))
}

pub(super) fn read_pane_target(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let arr = args.as_array().ok_or("pane.target wants [program, words]")?;
    let prog = arr.first().and_then(Value::as_str).unwrap_or("");
    let words: Vec<&str> = arr.get(1).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let flags: &[&str] = match prog {
        "tmux" => &["-t"], "orca" => &["--terminal", "--id", "--pane"],
        "herdr" => {
            let (pane, text_at) = fleetd_seats::host::herdr::pane_and_text(&words);
            return Ok(match pane {
                Some(at) => json!({ "handle": words[at], "why": null, "text_at": text_at }),
                None => json!({ "handle": null, "why": "it names no pane (the host refuses the send)", "text_at": text_at }),
            });
        }
        _ => return Ok(json!({ "handle": null, "why": "unknown pane host" })),
    };
    let (mut seen, mut value, mut i) = (false, None, if prog == "tmux" { usize::from(matches!(words.first().copied(), Some("send-keys" | "send" | "paste-buffer" | "set-buffer"))) } else { 0 });
    while i < words.len() {
        let w = words[i];
        if prog == "tmux" {
            if w == "--" || w == "-" || !w.starts_with('-') { break; }
            for (off, ch) in w[1..].char_indices() {
                let rest = &w[1 + off + ch.len_utf8()..];
                if ch == 't' { seen = true; value = if !rest.is_empty() { Some(rest) } else { words.get(i + 1).copied().inspect(|_| i += 1) }; break; }
                if ch == 'N' { if rest.is_empty() { i += 1; } break; }
            }
        } else if flags.contains(&w) { seen = true; value = words.get(i + 1).copied().filter(|nxt| !(w.starts_with("--") && nxt.starts_with("--"))).inspect(|_| i += 1);
        } else if let Some(h) = flags.iter().find_map(|f| w.strip_prefix(&format!("{f}=")).or_else(|| (f.starts_with('-') && !f.starts_with("--")).then(|| w.strip_prefix(f).filter(|r| !r.is_empty())).flatten())) { seen = true; value = Some(h); }
        i += 1;
    }
    Ok(if !seen { json!({ "handle": null, "why": "it names no pane (the host types into its active terminal)" }) }
       else if let Some(h) = value { json!({ "handle": h, "why": null }) }
       else { json!({ "handle": null, "why": "its target flag names no pane (the host refuses the send)" }) })
}

/// How long a row the producer wrote answers before [`read_pane_meta`] asks the host again, when `seats.pane_list_ttl_s` names no number.
const PANE_STATE_TTL_S: f64 = 2.0;

fn pane_state_ttl(settings: &BTreeMap<String, Value>) -> f64 {
    settings.get("seats.pane_list_ttl_s").and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(PANE_STATE_TTL_S)
}

use fleetd_infra::time::now_epoch as pane_state_now_s;

/// Whether a row still answers. Only a row THIS producer wrote carries `pane_state_at`: past its hold
/// the host is asked again, so neither a hit nor a miss stays true forever. A row another writer left
/// (a test's bed, an earlier read) names no timestamp and never expires — the reader's "a row that
/// reads is the answer" property stands for it.
fn pane_row_held(row: &Value, ttl_s: f64) -> bool {
    let Some(at) = row.get("pane_state_at").and_then(Value::as_f64) else { return true };
    let age = pane_state_now_s() - at;
    age >= 0.0 && age <= ttl_s
}

fn pane_handle(args: &Value) -> Option<&str> {
    args.as_array().and_then(|a| a.get(1)).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn read_pane_meta(ctx: &LiveFactContext, args: &Value) -> Option<Value> {
    let h = pane_handle(args)?;
    let safe = sanitize_segment(h);
    let path = ctx.global_dir.join(".state/panes").join(format!("{safe}.json"));
    match read_json_opt(&path) {
        // A row that reads and is still held is the answer, whatever wrote it: a test's bed, a
        // producer's write, an earlier host read. Nothing changes the reader.
        Ok(Some(row)) if pane_row_held(&row, pane_state_ttl(&ctx.settings)) => Some(row),
        _ => produce_pane_state(ctx, h, &path),
    }
}

/// The shipped catalog's own hold on the presence settle (`seats.presence_settle_s`, default 1.5:
/// "The gap between two reads of a Claude Code pane's box; text that changed between them is a person
/// typing"), the gap [`fleetd_seats::host::attended`] waits between its two box reads. The shipped
/// default when the settings name no number; 0 is the catalog's own "turns this reading off".
fn pane_presence_settle_s(settings: &BTreeMap<String, Value>) -> f64 {
    settings.get("seats.presence_settle_s").and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(1.5)
}

/// Why the host's list names no such pane — the miss row's `composer_why`, which
/// [`read_pane_composer`] answers without spending a draft read on a pane that does not exist.
const PANE_MISS: &str = "the pane host names no such pane";

/// Write `<global>/.state/panes/<handle>.json` from the pane host the settings name, so the row
/// [`read_pane_meta`] reads is the host's own read put on disk.
///
/// `agent` and `shell` describe the host's pane. `present` stays null on disk: the live
/// [`read_pane_present`] verdict is specific to one send, not pane metadata.
///
/// A person's unsent composer text is never written: [`read_pane_composer`] re-reads the host's
/// draft live on every call, as `read_draft` does by design. The miss tombstone keeps
/// `composer: null` and `composer_why` naming the miss so a reader keeps the answer it had.
///
/// Every failure is `None` — the answer [`read_pane_meta`] gave before this existed. A write is best
/// effort: the answer stands on the host read this call made, whether or not the row lands. The row
/// is written owner-only (0o600): even without the draft it names panes and agents.
///
/// A pane the host HELD a list of and names none of is not a failure but a reading, and it is written:
/// the miss answers from the file for a whole hold ([`PANE_STATE_TTL_S`]) rather than spending
/// `host.list` again on every call.
fn produce_pane_state(ctx: &LiveFactContext, handle: &str, path: &Path) -> Option<Value> {
    let Ok(Some(host)) = fleetd_seats::host::shared_for(&ctx.settings) else { return None };
    let Ok(rows) = host.list(None) else { return None };
    let record = match rows.iter().find(|p| p.handle == handle) {
        Some(row) => json!({
            "present": Value::Null,
            "agent": row.agent,
            "shell": row.shell,
            "pane_state_at": pane_state_now_s(),
        }),
        // The host answered and names no such pane. Every field a reader reads is absent or null, so a
        // reader that asks for this handle keeps the answer it had (no agent, no composer, no presence
        // claim) — and the row says why it is empty, never an empty pane a reader could take for a
        // measured one.
        None => json!({
            "present": Value::Null,
            "composer": Value::Null,
            "composer_why": PANE_MISS,
            "pane_state_at": pane_state_now_s(),
        }),
    };
    let parent = path.parent()?;
    let _ = fs::create_dir_all(parent);
    let _ = replace_atomic(path, record.to_string().as_bytes(), ReplaceOptions { mode: 0o600 });
    Some(record)
}

pub(super) fn read_pane_agent(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(handle) = pane_handle(args) else { return Ok(Value::Null) };
    let meta = read_pane_meta(ctx, args);
    Ok(pane_agent(ctx, handle, meta.as_ref()).map_or(Value::Null, Value::String))
}

fn pane_agent(ctx: &LiveFactContext, handle: &str, meta: Option<&Value>) -> Option<String> {
    let named = meta.and_then(|m| m.get("agent")).and_then(Value::as_str).filter(|a| !a.trim().is_empty());
    if let Some(agent) = named { return Some(agent.to_owned()); }
    if meta.and_then(|m| m.get("shell")).and_then(Value::as_bool) == Some(true) { return None; }
    recorded_harness(&ctx.front_state_root().join("seats"), handle)
}

/// The one harness every seat record in `dir` that names pane `handle` agrees on, else `None`.
fn recorded_harness(dir: &std::path::Path, handle: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
        let Ok(Some(record)) = crate::facts::seat::read_json_cached(&path) else { continue };
        if record.get("handle").and_then(Value::as_str) != Some(handle) { continue; }
        let harness = record.get("harness").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty())?;
        match &found {
            Some(seen) if seen != harness => return None,
            _ => found = Some(harness.to_owned()),
        }
    }
    found
}

pub(super) fn read_pane_composer(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use fleetd_seats::host::DraftState;

    let Some(meta) = read_pane_meta(ctx, args) else {
        return Ok(json!({ "text": "", "why": "pane state unavailable" }));
    };
    // A row another writer left — a test's bed, an earlier read — names no `pane_state_at` and
    // supplies its own composer, exactly as the reader always answered it. A producer MISS names no
    // pane to read, so it answers its own word without spending a draft read.
    if meta.get("pane_state_at").and_then(Value::as_f64).is_none() {
        return Ok(json!({ "text": meta.get("composer").and_then(Value::as_str).unwrap_or(""), "why": meta.get("composer_why").cloned().unwrap_or(Value::Null) }));
    }
    if meta.get("composer_why").and_then(Value::as_str) == Some(PANE_MISS) {
        return Ok(json!({ "text": "", "why": PANE_MISS }));
    }
    // Every producer HIT re-reads the host's draft NOW: a person's unsent text is never persisted
    // (the row holds no composer), so even a draft an older producer cached is ignored, and the
    // answer is as fresh as `read_draft`'s own every-time read (fleetd-seats host.rs).
    let draft = fleetd_seats::host::shared_for(&ctx.settings).ok().flatten()
        .and_then(|host| host.draft(pane_handle(args)?));
    let Some(Ok((text, state))) = draft else {
        return Ok(json!({ "text": "", "why": "no draft read" }));
    };
    let why = match state {
        DraftState::String => None,
        DraftState::Missing => Some("missing"),
        DraftState::Null => Some("null"),
        DraftState::NonString => Some("non_string"),
        DraftState::Unknown => Some("unknown"),
    };
    Ok(json!({ "text": text, "why": why }))
}

/// `pane.present`: why a person is in the pane the send targets, or null when the send may go.
pub(super) fn read_pane_present(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    Ok(
        read_pane_meta(ctx, args)
            .map(|meta| match meta.get("pane_state_at").and_then(Value::as_f64) {
                // Preserve the reader contract for rows supplied by another writer.
                None => meta.get("present").cloned().unwrap_or(Value::Null),
                Some(_) if meta.get("composer_why").and_then(Value::as_str) == Some(PANE_MISS) => Value::Null,
                Some(_) => pane_handle(args).map_or(Value::Null, |handle| sample_pane_presence(ctx, handle, &meta)),
            })
            .unwrap_or(Value::Null),
    )
}

fn sample_pane_presence(ctx: &LiveFactContext, handle: &str, meta: &Value) -> Value {
    // A non-Claude draft is checked by pane.composer; only Claude's changing box needs the
    // attended sample. Use the same agent resolution as pane.agent.
    if fleetd_seats::host::draft_counts(pane_agent(ctx, handle, Some(meta)).as_deref()) {
        return Value::Null;
    }
    let settle_s = pane_presence_settle_s(&ctx.settings);
    let Ok(settle) = std::time::Duration::try_from_secs_f64(settle_s) else { return Value::Null; };
    if settle.is_zero() { return Value::Null; }
    let Ok(Some(host)) = fleetd_seats::host::shared_for(&ctx.settings) else { return Value::Null; };
    let mut read = || host.draft(handle)
        .unwrap_or_else(|| Err(fleetd_seats::host::HostError::unreadable("no draft slot")));
    json!(fleetd_seats::host::attended(&mut read, settle_s, &mut |_| std::thread::sleep(settle)))
}

/// `pane.custody`: whether the box holds exactly this seat's own unsent text (crate::panecustody). Never of a Claude Code
/// pane: the rule asks there only once the box was seen changing, which is a person typing.
pub(super) fn read_pane_custody(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let a = args.as_array();
    let (seat, h, draft) = (a.and_then(|x| x.first()).and_then(Value::as_str).unwrap_or(""), a.and_then(|x| x.get(1)).and_then(Value::as_str).unwrap_or(""), a.and_then(|x| x.get(2)).and_then(Value::as_str).unwrap_or(""));
    if seat.is_empty() || h.is_empty() { return Ok(Value::Bool(false)); }
    let meta = read_pane_meta(ctx, args);
    if !fleetd_seats::host::draft_counts(pane_agent(ctx, h, meta.as_ref()).as_deref()) { return Ok(Value::Bool(false)); }
    let rows = crate::panecustody::live(&ctx.global_dir, &ctx.settings, ctx.now_epoch);
    Ok(Value::Bool(crate::panecustody::explains(&rows, seat, h, draft)))
}
