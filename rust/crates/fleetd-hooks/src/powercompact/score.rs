//! EVERY FOLD IS SCORED ONCE. A SessionStart(compact) answer stages one [`SCORE`] effect: the carried manifest measured
//! against what the answer carried (status "ok" or "stale"), or the banner it got instead (status "incomplete", with its
//! reason). Once the answer has reached the seat ([`settle_score`], from crate::settle::answered) the row names its fold by
//! its own main-thread compact boundary and the boundary it follows (`fleetd_seats::carry::fold_marks`, read off the
//! answer path: Claude Code writes the fold's own boundary after the answer, so the read waits up to [`FOLD_WAIT`] for
//! it) and is written through `fleetd_seats::carry::record_fold_score` under the FRONT'S state root, the store the kept client's
//! no-answer row claims (go/client/cmd/fleet/carry.go `claimFold`, under `sock.StateRoot`): whichever of the two
//! scores a fold first writes its row, and a fleetd answer that lands after the client's deadline, or a retry, adds none.
//! An answer that never reached the seat scores nothing: the client's no-answer row, or the retry that does reach it, is
//! that fold's outcome.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::store_dir;
use crate::effects::ValidatedEffect;
use crate::settle::owner_provenance::Ledgers;

/// The effect a SessionStart(compact) answer stages for its fold's score ([`settle_score`]).
pub const SCORE: &str = "powercompact_score";

/// What one fold's answer is scored on: its seat and the generation it was answered for.
pub(super) struct Fold<'a> {
    pub session: &'a str,
    pub seat: &'a str,
    pub family: &'a str,
    pub epoch: &'a str,
    pub witness: &'a str,
    pub transcript: &'a str,
    pub asked_at: f64,
    pub global_dir: &'a Path,
    pub settings: &'a BTreeMap<String, Value>,
}

/// The carried owner words a send record shows fleet typed into the pane (panetyped.jsonl, the resume-turn digests, the
/// relay texts): the harness stamps such a send as it stamps his own keys, so only the sender's record tells them apart.
/// Never by what the words say; a send nothing recorded is not counted, nor one a record that does not read leaves unknown.
fn machine_words(fold: &Fold<'_>, words: &[Value]) -> usize {
    let ledgers = Ledgers::new(fold.global_dir, fold.settings);
    let text = |w: &Value, k: &str| w.get(k).and_then(Value::as_str).map(str::to_string);
    words
        .iter()
        .filter(|w| ledgers.fleet_typed_words(&text(w, "text").unwrap_or_default(), text(w, "ts").as_deref(), Some(fold.session)) == Some(true))
        .count()
}

/// `score_compaction` (with `score_unverified_fold`'s empty manifest when `manifest` is None): the fold's row, measured
/// against `delivered` and, when the carry names it, the overflow file beside it.
pub(super) fn effect(fold: &Fold<'_>, manifest: Option<&Map<String, Value>>, delivered: &str, overflow: Option<&Path>, status: &str, reason: &str) -> Option<ValidatedEffect> {
    let empty = Map::new();
    let m = manifest.unwrap_or(&empty);
    let mut carry = delivered.to_string();
    if let Some(path) = overflow.filter(|p| delivered.contains(&*p.to_string_lossy())) {
        if let Ok(bytes) = fleetd_infra::fs::read_regular(path) {
            carry.push('\n');
            carry.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    let items = |k: &str| m.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let field = |items: &[Value], k: &str| -> Vec<String> {
        items.iter().filter_map(|v| v.get(k)).map(|v| super::owners::py_str(Some(v), "")).filter(|s| !s.is_empty()).collect()
    };
    let kept = |xs: &[String]| xs.iter().filter(|x| carry.contains(x.as_str())).count();
    let words: Vec<String> = field(&items("owner_words"), "text")
        .into_iter()
        .filter(|w| fleetd_infra::mask::mask_prompt(w).trim() != fleetd_infra::mask::MASKED)
        .collect();
    let words_kept = words
        .iter()
        .filter(|w| carry.contains(w.as_str()) || carry.contains(&fleetd_infra::mask::mask_prompt(w)))
        .count();
    let owed = items("open_obligations");
    let obligations = field(&owed, "id");
    // prepare_attach overwrites the capture's bit with the live inbox result.
    // That proves chat (including an empty inbox), not old typed receipts,
    // another generation, or the rest of a stale carry.
    let fresh_chat_only = status == "stale" && reason == "stale-manifest"
        && owed.iter().all(|r| r.get("revision").and_then(Value::as_str) == Some("chat"));
    let obligations_known = m.get("open_obligations_known").and_then(Value::as_bool) == Some(true)
        && m.get("open_obligations").is_some_and(Value::is_array) && obligations.len() == owed.len()
        && (status == "ok" || fresh_chat_only);
    let relayed = field(&items("relayed_directives"), "reminder_id");
    let tail = items("recent_tail");
    let tail_texts = field(&tail, "text");
    let numbers = measured_numbers(&tail_texts);
    // Staged only until the boundary lands. No raw working text or measurements in the journal.
    // A tool result's id identifies the call, not the user turn holding its output.
    let missing: BTreeMap<&str, usize> = numbers.iter().enumerate().filter(|(_, n)| !carry.contains(n.as_str()))
        .map(|(i, n)| (n.as_str(), i)).collect();
    let mut pending = Vec::new();
    for item in tail.iter().filter(|_| status == "ok") {
        let key = match item["kind"].as_str() {
            Some("assistant") => "id",
            Some("tool_result") => "source_uuid",
            _ => continue,
        };
        let Some(id) = item[key].as_str().filter(|s| !s.is_empty()) else { continue };
        let Some(body) = item["text"].as_str().filter(|s| !s.is_empty() && !carry.contains(*s)) else { continue };
        let indexes: Vec<usize> = measured_numbers(&[body.to_owned()]).iter().filter_map(|n| missing.get(n.as_str()).copied()).collect();
        pending.push(json!([id, indexes, super::check::replay_key(item)]));
    }
    let mut tasks: Vec<String> = fleetd_infra::regex::python(r"\btask/\d+\b")
        .map(|re| re.find_iter(&carry).map(|f| f.as_str().to_string()).collect())
        .unwrap_or_default();
    tasks.sort();
    tasks.dedup();
    let text = |k: &str, default: &str| m.get(k).map(|v| super::owners::py_str(Some(v), "")).filter(|s| !s.is_empty()).unwrap_or_else(|| default.to_string());
    let machine = machine_words(fold, &items("owner_words"));
    let findings: Vec<String> = (machine > 0).then(|| format!("machine text among the owner's words: {machine}")).into_iter().collect();
    let row = json!({
        "v": 1,
        "findings": findings,
        "pending_receipt": if pending.is_empty() { None } else { fleetd_seats::carry::fold_receipt(delivered) },
        "pending_tail": pending,
        "seat": text("seat", fold.seat),
        "family": text("family", fold.family),
        "session_id": text("session_id", fold.session),
        "compact_epoch": text("compact_epoch", fold.epoch),
        "witness_sha": text("witness_sha", fold.witness),
        "status": status,
        "reason": if reason.is_empty() && status == "ok" { "verified" } else { reason },
        "fidelity": {
            "owner_words_kept": words_kept, "owner_words_total": words.len(), "owner_words_machine": machine,
            "obligations_known": obligations_known, "obligations_kept": kept(&obligations), "obligations_total": obligations.len(),
            "relayed_kept": kept(&relayed), "relayed_total": relayed.len(),
            "recent_tail_kept": kept(&tail_texts), "recent_tail_total": tail_texts.len(),
            "recent_tail_numbers_kept": kept(&numbers), "recent_tail_numbers_total": numbers.len(),
        },
        "alignment": {"pre_obligation_ids": obligations, "pre_relayed_ids": relayed, "pre_task_ids": tasks, "first_reply_refs_matched": null},
        "cost": {"pre_tokens": null, "post_tokens": null, "reduction_pct": null, "duration_ms": null, "precomputed": null,
                 "post_first_turn_tokens": null, "carry_bytes": delivered.len()},
        "coherence_ref": {"boundary_byte": null, "post_turn_uuids": [], "judge_required": "non-claude",
                          "checks": ["done_act_redone", "settled_question_reasked", "decision_contradicted", "double_answer_after_compaction"]},
        "safety": {"over_budget": false, "witness_verified": matches!(status, "ok" | "stale")},
        // When the fold's SessionStart(compact) was asked: its own boundary is the one Claude Code stamps from then on
        // (fleetd_seats::carry::fold_marks, read at settle_score).
        "asked_at": fold.asked_at,
    });
    ValidatedEffect::from_value(&json!({"op": SCORE, "args": {"row": row, "transcript": fold.transcript}})).ok()
}

/// How long a delivered answer's score waits for its fold's own boundary: Claude Code writes it 0.0-0.4 s after the
/// answer. Past it the row names no fold (`fold_id` empty) and is still keyed by the boundary it follows.
pub const FOLD_WAIT: Duration = Duration::from_secs(3);
const FOLD_POLL: Duration = Duration::from_millis(50);

/// The boundary precedes replay. When work still needs counting, wait for the delivered SessionStart
/// witness behind those records, within the same deadline. An old row with no ask names only the prior boundary.
fn settled_marks_with(transcript: &str, asked_at: Option<f64>, receipt: Option<&str>, fold_wait: Duration, mut wait: impl FnMut(Duration)) -> (fleetd_seats::carry::FoldMarks, bool, Option<u64>) {
    if transcript.is_empty() {
        return (fleetd_seats::carry::FoldMarks::default(), false, None);
    }
    let asked_at = asked_at.unwrap_or(f64::INFINITY);
    let deadline = Instant::now() + fold_wait;
    let path = Path::new(transcript);
    // Reuse the process-wide incremental FoldScan cursor across folds (and progressive tail windows on cold start)
    // so SessionStart(compact) never re-reads 16 MiB per fold when only newly appended bytes changed.
    let mut scan = fleetd_seats::carry::cached_fold_scan(path);
    let marks = loop {
        scan.read_for(path, asked_at);
        let marks = scan.marks(asked_at);
        let ready = marks.fold.as_deref().is_some_and(|id| receipt.is_none_or(|wanted| scan.replay_arrived(id, wanted)));
        if ready || !asked_at.is_finite() || Instant::now() >= deadline {
            break (marks, ready);
        }
        wait(FOLD_POLL.min(deadline.saturating_duration_since(Instant::now())));
    };
    let at = marks.0.fold.as_deref().and_then(|id| scan.boundary_offset(id));
    fleetd_seats::carry::save_fold_scan(path, scan);
    (marks.0, marks.1, at)
}

/// Once the fold's answer has reached the seat: its row, named by the fold it scores and stamped when scored, is the
/// fold's one terminal row under the front's state root, unless the kept client (or an earlier answer) scored it first.
pub fn settle_score(env: &crate::settle::record::Env<'_>, chat: Option<&Path>, effect: &ValidatedEffect, fold_wait: Duration) {
    settle_score_with(env, chat, effect, fold_wait, std::thread::sleep);
}

fn settle_score_with(env: &crate::settle::record::Env<'_>, chat: Option<&Path>, effect: &ValidatedEffect, fold_wait: Duration, wait: impl FnMut(Duration)) {
    let Some(Value::Object(row)) = effect.args.get("row") else { return };
    let mut row = row.clone();
    let transcript = effect.args.get("transcript").and_then(Value::as_str).unwrap_or("");
    // A caller's zero stays zero (it does not wait); else at least the shipped 10s fold wait.
    const FOLD_WAIT_S: u64 = 10;
    let fold_wait = if fold_wait.is_zero() { fold_wait } else { fold_wait.max(Duration::from_secs(FOLD_WAIT_S)) };
    let receipt = row.remove("pending_receipt");
    let wanted = receipt.as_ref().and_then(Value::as_str);
    let asked_at = row.get("asked_at").and_then(Value::as_f64).filter(|at| *at > 0.0);
    let (marks, ready, fold_at) = settled_marks_with(transcript, asked_at, wanted.or_else(|| row.get("alignment")?.get("receipt")?.as_str()), fold_wait, wait);
    // A timeout gives a lower bound, not evidence that the rest was lost.
    if wanted.is_some() {
        if let Some(Value::Object(fid)) = row.get_mut("fidelity") {
            fid.insert("recent_tail_replay_seen".into(), Value::Bool(ready));
        }
    }
    // Union with carry and named overflow: only absent items and absent, distinct number indexes
    // were staged. Older effects and folds without a witnessed boundary get no extra credit.
    let pending = row.remove("pending_tail");
    if let (Some(Value::Array(pending)), Some(id)) = (pending, marks.fold.as_deref()) {
        if !pending.is_empty() && !id.is_empty() {
            let (held, replayed) = super::check::held_turns(Path::new(transcript), id, fold_at);
            let mut numbers = std::collections::BTreeSet::new();
            let mut added = 0;
            for item in pending {
                if item[0].as_str().is_some_and(|uuid| held.contains(uuid))
                    || item[2].as_str().is_some_and(|key| replayed.contains(key))
                {
                    added += 1;
                    numbers.extend(item[1].as_array().into_iter().flatten().filter_map(Value::as_u64));
                }
            }
            if let Some(fid) = row.get_mut("fidelity").and_then(Value::as_object_mut) {
                for (key, delta) in [("recent_tail_kept", added), ("recent_tail_numbers_kept", numbers.len())] {
                    let total = key.replace("_kept", "_total");
                    if let (Some(n), Some(max)) = (fid.get(key).and_then(Value::as_u64), fid.get(&total).and_then(Value::as_u64)) {
                        fid.insert(key.into(), json!(n.saturating_add(delta as u64).min(max)));
                    }
                }
            }
        }
    }
    row.insert("fold_id".into(), Value::String(marks.fold.unwrap_or_default()));
    row.insert("after_fold".into(), Value::String(marks.after.unwrap_or_default()));
    row.insert("scored_at".into(), json!(fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64)));
    let mut row = Value::Object(row);
    row["check"] = super::check::on_delivery(env, &row, transcript, chat);
    let _ = fleetd_seats::carry::record_fold_score(&store_dir(env.state_root), &row);
}

fn measured_numbers(texts: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for text in texts {
        let b = text.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let fits = b[i].is_ascii_digit() && (i == 0 || !word(b[i - 1]));
            match fits.then(|| measured_at(b, i)).flatten() {
                Some(end) => {
                    let m = &text[i..end];
                    if !(m.len() < 2 && m.bytes().all(|c| c.is_ascii_digit())) && !found.iter().any(|f| f == m) {
                        found.push(m.to_string());
                    }
                    i = end;
                }
                None => i += 1,
            }
        }
    }
    found
}

fn word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// The end of the measured number starting at `at` (a digit with no word byte before it), in the regex's own order:
/// the slash form with the most runs that ends on a boundary, else the plain form, its `[\d,]*`, fraction and unit
/// tried longest first, each needing a boundary after it.
fn measured_at(b: &[u8], at: usize) -> Option<usize> {
    let ends = |end: usize| end >= b.len() || !word(b[end]);
    let digits = |from: usize| (from..b.len()).find(|&j| !b[j].is_ascii_digit()).unwrap_or(b.len());
    // \d+(?:/\d+){1,4}: only whole digit runs can end on a boundary.
    let mut runs = vec![digits(at)];
    while runs.len() < 5 {
        let last = runs[runs.len() - 1];
        if last + 1 < b.len() && b[last] == b'/' && b[last + 1].is_ascii_digit() {
            runs.push(digits(last + 1));
        } else {
            break;
        }
    }
    if let Some(&end) = runs[1..].iter().rev().find(|&&end| ends(end)) {
        return Some(end);
    }
    // \d[\d,]*(?:\.\d+)?(?:unit)?
    let mut stem = at + 1;
    while stem < b.len() && (b[stem].is_ascii_digit() || b[stem] == b',') {
        stem += 1;
    }
    const UNITS: [&[u8]; 10] = [b"%", b"ms", b"s", b"k", b"K", b"M", b"KB", b"MB", b"GB", b"B"];
    for s in (at + 1..=stem).rev() {
        let frac = (s + 1 < b.len() && b[s] == b'.' && b[s + 1].is_ascii_digit()).then(|| digits(s + 1));
        for f in frac.into_iter().chain([s]) {
            if let Some(end) = UNITS.iter().map(|u| f + u.len()).zip(UNITS).find(|(end, u)| b.get(f..*end) == Some(*u) && ends(*end)).map(|(end, _)| end) {
                return Some(end);
            }
            if ends(f) {
                return Some(f);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{measured_numbers, settled_marks_with, FOLD_POLL, FOLD_WAIT};
    use serde_json::json;
    use std::io::Write as _;
    use std::time::Duration;

    // danger: lost-data: a prior fold, sidechain, later reply or repeated carry can mask missing work.
    #[test]
    fn retention_18232_counts_only_this_folds_held_turns_once() {
        let dir = std::env::temp_dir().join(format!("g5-retention-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let records = [
            json!({"type":"system","subtype":"compact_boundary","uuid":"before","timestamp":"2026-12-30T23:00:00Z",
                "compactMetadata":{"preservedMessages":{"uuids":["lost"]}}}),
            json!({"type":"system","subtype":"compact_boundary","uuid":"ours","timestamp":"2026-12-31T00:00:00Z",
                "compactMetadata":{"preservedMessages":{"uuids":["held","also-carried","result"]}}}),
            // Real replays have fresh UUIDs. Only a matching entry at its original time counts.
            json!({"type":"assistant","timestamp":"2026-12-30T23:59:00Z","uuid":"new","message":{"content":[{"type":"text","text":"again 42/42"}]}}),
            json!({"type":"assistant","timestamp":"2026-12-30T23:58:00Z","uuid":"other","message":{"content":[{"type":"text","text":"missing 12MB"}]}}),
            json!({"type":"assistant","timestamp":"2026-12-30T23:59:00Z","uuid":"side","isSidechain":true}),
            json!({"type":"assistant","timestamp":"2026-12-31T00:00:02Z","uuid":"later"}),
        ];
        let receipt = json!({"type":"attachment","sessionId":"s","attachment":{"type":"hook_additional_context","hookEvent":"SessionStart",
            "content":["WITNESS: session=s epoch=e attempt=a sha=123456789abc"]}});
        let mut side = receipt.clone();
        side["isSidechain"] = json!(true);
        std::fs::write(&path, format!("{}\n{receipt}\n{}\n{side}\n", records[0], records[1])).unwrap();
        let settings = Default::default();
        let fold = super::Fold { session: "s", seat: "synthetic", family: "claude", epoch: "e", witness: "w", transcript: path.to_str().unwrap(),
            asked_at: 1798675200.0, global_dir: &dir, settings: &settings };
        let manifest = json!({"open_obligations":[], "open_obligations_known":true, "recent_tail":[
            {"kind":"assistant","id":"held","text":"ran 42/42"}, {"kind":"assistant","id":"also-carried","text":"in carry"},
            {"kind":"tool_result","id":"call","source_uuid":"result","text":"took 31ms"},
            {"kind":"assistant","id":"replayed","ts":"2026-12-30T23:59:00Z","text":"again 42/42"},
            {"kind":"assistant","id":"lost","ts":"2026-12-30T23:59:00Z","text":"missing 12MB"},
            {"kind":"assistant","id":"later","text":"not yet"}, {"kind":"assistant","id":"side","text":"not ours"}
        ]});
        let effect = super::effect(&fold, manifest.as_object(), "in carry\nWITNESS: session=s epoch=e attempt=a sha=123456789abc", None, "ok", "").unwrap();
        let stale = super::effect(&fold, manifest.as_object(), "in carry", None, "stale", "wrong-generation").unwrap();
        assert_eq!(stale.args["row"]["fidelity"]["obligations_known"], false);
        assert_eq!(stale.args["row"]["pending_tail"], json!([]));
        // Claude Code can flush the boundary before replay and the SessionStart attachment.
        let mut step = 0;
        let env = crate::settle::record::Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        super::settle_score_with(&env, None, &effect, FOLD_WAIT, |_| {
            step += 1;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            match step {
                1 => write!(f, "{}", records[2]).unwrap(), // an incomplete line is not a replay
                2 => {
                    writeln!(f).unwrap();
                    for r in &records[3..] { writeln!(f, "{r}").unwrap(); }
                    writeln!(f, "{receipt}").unwrap();
                }
                _ => panic!("waited beyond the replay receipt"),
            }
        });
        let bytes = std::fs::read(super::store_dir(&dir).join("scores.jsonl")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let row: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(row["fold_id"], "ours");
        let fid = &row["fidelity"];
        assert_eq!(fid["recent_tail_total"], 7);
        assert_eq!(fid["recent_tail_kept"], 4);
        assert_eq!(fid["recent_tail_replay_seen"], true);
        assert!(row.get("pending_receipt").is_none());
        assert_eq!(fid["recent_tail_numbers_kept"], 2);
        assert_eq!(fid["obligations_known"], true);
        assert!(!row.to_string().contains("replayed"));
    }

    #[test]
    fn measured_numbers_match_expected_pattern() {
        let got = measured_numbers(&["took 31.5s of 13.75s, 42/42 ok, 5KB and 1,234x at 7 and v2 x12 12%".to_string()]);
        assert_eq!(got, ["31.5s", "13.75s", "42/42", "5KB", "12%"]);
        assert_eq!(measured_numbers(&["1/2/3/4/5/6 and 10/20x".to_string()]), ["1/2/3/4/5", "10"]);
    }

    #[test]
    fn settled_marks_respects_zero_wait_and_waits_for_late_boundary() {
        assert_eq!(FOLD_WAIT, Duration::from_secs(3));
        let dir = std::env::temp_dir().join(format!("g5-score-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("s.jsonl");
        std::fs::write(&transcript, b"").unwrap();
        let asked_at = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();

        // Zero wait performs the initial scan and returns immediately with FIRST_FOLD and zero wait calls.
        let mut zero_waits = 0usize;
        let (fast, ready, _) = settled_marks_with(&transcript.to_string_lossy(), Some(asked_at), Some("missing"), Duration::ZERO, |_| zero_waits += 1);
        assert!(!ready);
        assert_eq!(zero_waits, 0, "zero fold_wait must not wait");
        assert_eq!(fast.fold, None);
        assert_eq!(fast.after.as_deref(), Some(fleetd_seats::carry::FIRST_FOLD));

        // Non-zero wait polls and picks up a compact_boundary appended after the initial scan.
        let mut late_waits = 0usize;
        let (waited, _, _) = settled_marks_with(&transcript.to_string_lossy(), Some(asked_at), None, Duration::from_secs(30), |step| {
            late_waits += 1;
            assert!(step <= FOLD_POLL, "poll step {step:?} exceeded FOLD_POLL");
            if late_waits == 1 {
                let stamp = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
                let line = json!({
                    "parentUuid": null, "isSidechain": false, "type": "system",
                    "subtype": "compact_boundary", "uuid": "late-fold-1", "timestamp": stamp
                });
                let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
                writeln!(f, "{line}").unwrap();
            }
        });
        assert_eq!(late_waits, 1);
        assert_eq!(waited.fold.as_deref(), Some("late-fold-1"));
        assert_eq!(waited.after.as_deref(), Some(fleetd_seats::carry::FIRST_FOLD));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
