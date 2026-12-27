//! EVERY FOLD IS SCORED ONCE. A SessionStart(compact) answer stages one [`SCORE`] effect: the carried manifest measured
//! against what the answer carried (status "ok" or "stale"), or the banner it got instead (status "incomplete", with its
//! reason). Once the answer has reached the seat ([`settle_score`], from crate::settle::answered) the row names its fold by
//! its own main-thread compact boundary and the boundary it follows (`fleetd_seats::carry::fold_marks`, read off the
//! answer path: Claude Code writes the fold's own boundary after the answer, so the read waits up to [`FOLD_WAIT`] for
//! it) and is written through `fleetd_seats::carry::record_fold_score` under the FRONT'S state root, the store the kept client's
//! no-answer row claims (go/kept-client/070-fold_score.patch `claimFold`, under `sock.StateRoot`): whichever of the two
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
    let obligations = field(&items("open_obligations"), "id");
    let relayed = field(&items("relayed_directives"), "reminder_id");
    let tail = items("recent_tail");
    let tail_texts = field(&tail, "text");
    let numbers = measured_numbers(&tail_texts);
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
        "seat": text("seat", fold.seat),
        "family": text("family", fold.family),
        "session_id": text("session_id", fold.session),
        "compact_epoch": text("compact_epoch", fold.epoch),
        "witness_sha": text("witness_sha", fold.witness),
        "status": status,
        "reason": if reason.is_empty() && status == "ok" { "verified" } else { reason },
        "fidelity": {
            "owner_words_kept": words_kept, "owner_words_total": words.len(), "owner_words_machine": machine,
            "obligations_kept": kept(&obligations), "obligations_total": obligations.len(),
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

/// `carry.fold_scan_bytes`: the transcript tail a cold fold-boundary scan may read, tighten-only under
/// [`fleetd_seats::carry::FOLD_SCAN_BYTES`]. The settings layer's value, else the shipped catalog's, else 16 MiB.
pub fn fold_scan_bound(settings: &BTreeMap<String, Value>) -> u64 {
    let key = fleetd_seats::carry::FOLD_SCAN_BOUND_SETTING;
    settings
        .get(key)
        .or_else(|| crate::facts::catalog_default(key))
        .and_then(Value::as_u64)
        .filter(|bound| *bound > 0)
        .unwrap_or(fleetd_seats::carry::FOLD_SCAN_BYTES)
        .min(fleetd_seats::carry::FOLD_SCAN_BYTES)
}

/// The fold's marks once its own boundary is written, or as they stand at `fold_wait` (production: [`FOLD_WAIT`]).
/// A row staged with no `asked_at` (journaled by an earlier build) names the boundary it follows only.
fn settled_marks(transcript: &str, asked_at: Option<f64>, fold_wait: Duration, bound: u64) -> fleetd_seats::carry::FoldMarks {
    settled_marks_bounded(transcript, asked_at, fold_wait, bound, std::thread::sleep)
}

#[cfg(test)]
fn settled_marks_with(transcript: &str, asked_at: Option<f64>, fold_wait: Duration, wait: impl FnMut(Duration)) -> fleetd_seats::carry::FoldMarks {
    settled_marks_bounded(transcript, asked_at, fold_wait, fleetd_seats::carry::FOLD_SCAN_BYTES, wait)
}

fn settled_marks_bounded(transcript: &str, asked_at: Option<f64>, fold_wait: Duration, bound: u64, mut wait: impl FnMut(Duration)) -> fleetd_seats::carry::FoldMarks {
    if transcript.is_empty() {
        return fleetd_seats::carry::FoldMarks::default();
    }
    let asked_at = asked_at.unwrap_or(f64::INFINITY);
    let deadline = Instant::now() + fold_wait;
    let path = Path::new(transcript);
    // Reuse the process-wide incremental FoldScan cursor across folds (and progressive tail windows on cold start)
    // so SessionStart(compact) never re-reads 16 MiB per fold when only newly appended bytes changed.
    let mut scan = fleetd_seats::carry::cached_fold_scan(path);
    let marks = loop {
        if bound >= fleetd_seats::carry::FOLD_SCAN_BYTES {
            scan.read_for(path, asked_at);
        } else {
            scan.read_for_bounded(path, asked_at, bound);
        }
        let marks = scan.marks(asked_at);
        if marks.fold.is_some() || !asked_at.is_finite() || Instant::now() >= deadline {
            break marks;
        }
        wait(FOLD_POLL.min(deadline.saturating_duration_since(Instant::now())));
    };
    fleetd_seats::carry::save_fold_scan(path, scan);
    marks
}

/// Once the fold's answer has reached the seat: its row, named by the fold it scores and stamped when scored, is the
/// fold's one terminal row under the front's state root, unless the kept client (or an earlier answer) scored it first.
pub fn settle_score(state_root: &Path, effect: &ValidatedEffect, fold_wait: Duration, settings: &BTreeMap<String, Value>) {
    let Some(Value::Object(row)) = effect.args.get("row") else { return };
    let mut row = row.clone();
    let transcript = effect.args.get("transcript").and_then(Value::as_str).unwrap_or("");
    let bound = fold_scan_bound(settings);
    // A caller's zero stays zero (it does not wait); else the setting may only lengthen the wait.
    let set = fleetd_infra::settings_read::off_if_unread(
        settings
            .get("carry.fold_wait_s")
            .or_else(|| crate::facts::catalog_default("carry.fold_wait_s"))
            .and_then(Value::as_u64),
    );
    let fold_wait = if fold_wait.is_zero() { fold_wait } else { fold_wait.max(Duration::from_secs(set)) };
    let marks = settled_marks(transcript, row.get("asked_at").and_then(Value::as_f64).filter(|at| *at > 0.0), fold_wait, bound);
    row.insert("fold_id".into(), Value::String(marks.fold.unwrap_or_default()));
    row.insert("after_fold".into(), Value::String(marks.after.unwrap_or_default()));
    row.insert("scored_at".into(), json!(fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64)));
    let _ = fleetd_seats::carry::record_fold_score(&store_dir(state_root), &Value::Object(row));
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
        let fast = settled_marks_with(&transcript.to_string_lossy(), Some(asked_at), Duration::ZERO, |_| zero_waits += 1);
        assert_eq!(zero_waits, 0, "zero fold_wait must not wait");
        assert_eq!(fast.fold, None);
        assert_eq!(fast.after.as_deref(), Some(fleetd_seats::carry::FIRST_FOLD));

        // Non-zero wait polls and picks up a compact_boundary appended after the initial scan.
        let mut late_waits = 0usize;
        let waited = settled_marks_with(&transcript.to_string_lossy(), Some(asked_at), Duration::from_secs(30), |step| {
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

    #[test]
    fn fold_scan_bound_reads_the_setting_and_clamps_to_the_hard_bound() {
        use super::fold_scan_bound;
        use std::collections::BTreeMap;
        let hard = fleetd_seats::carry::FOLD_SCAN_BYTES;
        let key = fleetd_seats::carry::FOLD_SCAN_BOUND_SETTING;
        assert_eq!(fold_scan_bound(&BTreeMap::new()), hard, "unset reads the shipped 16 MiB default");
        assert_eq!(fold_scan_bound(&BTreeMap::from([(key.to_string(), json!(2 << 20))])), 2 << 20, "a tighter setting is honored");
        assert_eq!(fold_scan_bound(&BTreeMap::from([(key.to_string(), json!(hard * 4))])), hard, "a value over the hard bound is clamped");
        assert_eq!(fold_scan_bound(&BTreeMap::from([(key.to_string(), json!(0))])), hard, "zero falls back to the default");
        assert_eq!(fold_scan_bound(&BTreeMap::from([(key.to_string(), json!("nope"))])), hard, "a non-number falls back to the default");
    }
}
