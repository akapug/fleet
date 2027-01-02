//! What the legacy fold keeps whole by TIME (the newest seconds/tokens suffix), fresh-eyes keeps by KIND: a
//! stuck seat's oldest owner words are exactly what it must not lose, so no keep-recent window applies. The
//! kept records move out of [`Fold::recs`] (no second copy of the session), the dropped mass is counted into
//! `fold.stats` for the notice's own rows, and the armed one-shot crons are carried the legacy way
//! ([`Fold::carry_oneshots`]) — read off the WHOLE source ([`fold::pending_oneshots_refs`]), because the kept
//! set holds no tool pairs for the ledger to see.

use crate::fold::{self, Fold, FoldAnswer};
use crate::pytext::truthy;
use serde_json::{json, Value};
use std::collections::HashSet;

/// The recipe name [`fold::RECIPES`] carries and a fold job's `knobs.recipe` names.
pub const RECIPE: &str = "fresh";

const OBLIGATION_CHARS: usize = 420;
const OBLIGATION_MAX: usize = 8;

/// Fold `fold.recs` fresh-eyes style: move the kept records out in source order, carry the pending one-shot
/// crons and append the obligations record; the notice and the verbatim proof then run unchanged downstream
/// (crate::foldprocess::fold_source). `made_at` stamps the synthetic record.
pub fn fold(f: &mut Fold, made_at: &str) -> Result<FoldAnswer, crate::Error> {
    let src = f.src.clone();
    // The immutable reads first, while every source record is still in place: the cron ledger wants the whole
    // chain's tool pairs (the kept set holds none), and the obligation ledger wants every promise/obligation
    // row — rare enough that a full scan costs nothing the tail-window bound would have saved.
    let refs: Vec<(i64, &Value)> = f
        .recs
        .iter()
        .filter(|(_, d)| !truthy(fold::get(d, "isSidechain").unwrap_or(&Value::Null)))
        .map(|(line, d)| (*line, d))
        .collect();
    let cron_carry = fold::pending_oneshots_refs(&refs);
    let (opened, revision, unknown) = obligations(&f.recs);
    // The newest compaction summary stands for the folded past; older ones are superseded and left out (the
    // proof exempts a summary off the kept set). Notices and mement records are NOT summaries — every one stays.
    let newest_summary = f
        .recs
        .iter()
        .rposition(|(_, d)| truthy(fold::get(d, "isCompactSummary").unwrap_or(&Value::Null)));

    // Move the kept records out in source order; count what stays and what goes for the notice's rows.
    let (mut kept_items, mut kept_chars) = (0i64, 0i64);
    let (mut gone_items, mut gone_chars, mut summaries_gone) = (0i64, 0i64, 0i64);
    let (mut humans, mut midturns, mut notes, mut goals, mut crons, mut summaries) = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    let mut kept: Vec<Value> = Vec::new();
    let mut hist_ids: HashSet<String> = HashSet::new();
    for (pos, (_, d)) in f.recs.iter_mut().enumerate() {
        let summary = truthy(fold::get(d, "isCompactSummary").unwrap_or(&Value::Null));
        let keep = fold::is_human(d)
            || fold::is_midturn(d)
            || (fold::is_kept_note(d) && (!summary || Some(pos) == newest_summary))
            || (fold::goal_evidence(d) && fold::owned_goal(d, Some(&src)))
            || cron_carry_record(d);
        if summary && Some(pos) != newest_summary {
            summaries_gone += 1;
        }
        if !keep {
            gone_items += 1;
            gone_chars += fold::sent_chars(d) as i64;
            continue;
        }
        let d = std::mem::take(d);
        kept_items += 1;
        kept_chars += fold::sent_chars(&d) as i64;
        if fold::is_human(&d) {
            humans += 1;
        } else if fold::is_midturn(&d) {
            midturns += 1;
        } else if summary {
            summaries += 1;
        } else if fold::goal_evidence(&d) {
            goals += 1;
        } else if cron_carry_record(&d) {
            crons += 1;
        } else {
            notes += 1;
        }
        if let Some(u) = fold::get_str(&d, "uuid") {
            hist_ids.insert(u.to_owned());
        }
        kept.push(d);
    }
    // The notice's own rows: what stayed and what was left out, heaviest shrink first like every fold's.
    f.stats.insert("fresh-eyes records kept".to_owned(), [kept_items, kept_chars, kept_chars]);
    f.stats.insert(
        "fresh-eyes records left out (assistant prose, tool pairs, deliveries)".to_owned(),
        [gone_items, gone_chars, 0],
    );
    f.walk = json!({
        "records": kept.len() as i64,
        "boundaries_crossed": 0,
        "added": {"human": humans, "midturn": midturns, "notes": notes, "goal": goals, "cron_carry": crons, "summary": summaries},
        "summaries_superseded": summaries_gone,
        "compaction_rejoins": [],
    });
    f.hist_ids = hist_ids;
    f.recipe = Some(RECIPE.to_owned());

    // The armed one-shot crons ride the same `session_cron_carry` attachment the legacy fold writes — merged
    // into a kept one when the source already carries it, appended otherwise.
    f.cron_carry = cron_carry;
    let mut out = f.carry_oneshots(kept);
    out.push(obligations_record(&opened, &revision, unknown, made_at, &src));
    Ok(FoldAnswer::Folded(out))
}

/// A `session_cron_carry` attachment record: kept so the armed timers survive the fold even when the tool
/// pairs that armed them do not (crate::fold::armed_timers reads exactly this shape).
fn cron_carry_record(d: &Value) -> bool {
    fold::get_str(d, "type") == Some("attachment")
        && fold::get(d, "attachment")
            .and_then(|a| fold::get_str(a, "type"))
            .is_some_and(|t| t == "session_cron_carry")
}

/// The open typed obligations, folded by id and newest revision over EVERY `promise`/`obligation` row in the
/// source — the same ledger [`crate::handoff::typed_open_promises`] folds for the compaction hint, fed the
/// parsed records instead of raw tail lines (obligation rows are rare; a full scan costs less than a tail
/// window's bookkeeping and misses nothing the window would have cut).
fn obligations(recs: &[(i64, Value)]) -> (Vec<Value>, String, bool) {
    let lines: Vec<Vec<u8>> = recs
        .iter()
        .filter(|(_, d)| matches!(fold::get_str(d, "type"), Some("promise" | "obligation")))
        .filter_map(|(_, d)| serde_json::to_vec(d).ok())
        .collect();
    crate::duty::handoff::typed_open_promises(&lines)
}

/// The synthetic record the fold ends on before its notice: the open obligations as the seat's own next
/// user-role read, each at its newest revision, clipped the way the compaction hint clips them.
fn obligations_record(opened: &[Value], revision: &str, unknown: bool, made_at: &str, src: &str) -> Value {
    let mut text = format!(
        "[fleet fresh-eyes] This fold kept only what people said plus the state below; every assistant reply and tool pair was left out — the source session keeps them (cv cat {src} <id>). Open typed obligations at fold time, each at its newest revision:\n"
    );
    if opened.is_empty() {
        text.push_str("  (none recorded open)\n");
    } else {
        for row in opened.iter().take(OBLIGATION_MAX) {
            let id = fold::get_str(row, "id").unwrap_or("?");
            let rev = row
                .get("revision")
                .and_then(Value::as_i64)
                .map(|n| n.to_string())
                .unwrap_or_else(|| revision.to_owned());
            let t = fold::get_str(row, "text").unwrap_or("");
            text.push_str(&format!("  OPEN {id} revision {rev}: {}\n", crate::duty::handoff::clip_chars(t, OBLIGATION_CHARS)));
        }
        if opened.len() > OBLIGATION_MAX {
            text.push_str(&format!("  … {} more open\n", opened.len() - OBLIGATION_MAX));
        }
    }
    if unknown {
        text.push_str("  (some obligation rows had conflicting or malformed revisions and are not listed)\n");
    }
    let mut m = serde_json::Map::new();
    m.insert("type".into(), json!("user"));
    m.insert("uuid".into(), json!(fold::uuid4()));
    m.insert("timestamp".into(), json!(made_at));
    m.insert("message".into(), json!({"role": "user", "content": text}));
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(line: i64, d: Value) -> (i64, Value) {
        (line, d)
    }

    fn user(line: i64, uuid: &str, text: &str) -> (i64, Value) {
        rec(
            line,
            json!({"type": "user", "uuid": uuid, "sessionId": "sid-1", "timestamp": "2026-12-10T00:00:00Z",
                   "origin": {"kind": "human"}, "message": {"role": "user", "content": text}}),
        )
    }

    fn assistant(line: i64, uuid: &str) -> (i64, Value) {
        rec(
            line,
            json!({"type": "assistant", "uuid": uuid, "sessionId": "sid-1", "parentUuid": "u1",
                   "timestamp": "2026-12-10T00:00:01Z",
                   "message": {"role": "assistant", "content": [
                       {"type": "text", "text": "a long narration the fresh-eyes fold must drop"},
                       {"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": "ls"}}]}}),
        )
    }

    fn tool_result(line: i64, uuid: &str) -> (i64, Value) {
        rec(
            line,
            json!({"type": "user", "uuid": uuid, "sessionId": "sid-1", "parentUuid": "a1",
                   "timestamp": "2026-12-10T00:00:02Z",
                   "message": {"role": "user", "content": [
                       {"type": "tool_result", "tool_use_id": "tu1", "content": "huge tool output"}]}}),
        )
    }

    /// danger: lost-data: the recipe's whole point is which records survive; without this a fold that drops owner
    /// words, keeps the narration, or loses the newest summary lands green.
    #[test]
    fn fresh_keeps_human_words_and_state_and_drops_the_narration() {
        let recs = vec![
            user(1, "u1", "first ask"),
            assistant(2, "a1"),
            tool_result(3, "u2"),
            user(4, "u3", "second ask"),
            rec(5, json!({"type": "user", "uuid": "u4", "sessionId": "sid-1",
                          "timestamp": "2026-12-10T00:00:03Z", "isCompactSummary": true,
                          "message": {"role": "user", "content": "older summary"}})),
            rec(6, json!({"type": "user", "uuid": "u5", "sessionId": "sid-1",
                          "timestamp": "2026-12-10T00:00:04Z", "isCompactSummary": true,
                          "message": {"role": "user", "content": "newest summary"}})),
            rec(7, json!({"type": "promise", "id": "p1", "revision": 2, "state": "open",
                          "text": "still owed: land the lane", "sessionId": "sid-1",
                          "timestamp": "2026-12-10T00:00:05Z"})),
        ];
        let mut f = Fold::new(recs, "sid-1".to_owned());
        let answer = fold(&mut f, "2026-12-10T01:00:00Z").expect("fresh folds");
        let FoldAnswer::Folded(out) = answer else { panic!("fresh must fold") };
        let texts: Vec<String> = out
            .iter()
            .filter_map(|d| fold::content(d).and_then(Value::as_str).map(str::to_owned))
            .collect();
        // Every human word verbatim, the newest summary only, the obligations record last-before-notice shape.
        assert!(texts.iter().any(|t| t == "first ask"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "second ask"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "newest summary"), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "older summary"), "old summaries are superseded: {texts:?}");
        assert!(!out.iter().any(|d| fold::get_str(d, "type") == Some("assistant")), "no assistant records: {out:?}");
        let obligations = out.iter().find(|d| {
            fold::content(d).and_then(Value::as_str).is_some_and(|t| t.contains("still owed: land the lane"))
        });
        let Some(ob) = obligations else { panic!("the obligations record names the open promise: {out:?}") };
        assert!(fold::content(ob).and_then(Value::as_str).unwrap().contains("OPEN p1 revision 2"));
        // The kept set is exactly the proof's hist_ids: humans, the newest summary; nothing else.
        assert!(f.hist_ids.contains("u1") && f.hist_ids.contains("u3") && f.hist_ids.contains("u5"));
        assert!(!f.hist_ids.contains("a1") && !f.hist_ids.contains("u2") && !f.hist_ids.contains("u4"));
        assert_eq!(f.recipe.as_deref(), Some(RECIPE));
    }

    /// danger: lost-data: an armed one-shot cron the fold fails to carry never fires; without this the drop is silent.
    #[test]
    fn fresh_carries_a_pending_one_shot_cron() {
        let create = rec(
            2,
            json!({"type": "assistant", "uuid": "a1", "sessionId": "sid-1", "parentUuid": "u1",
                   "timestamp": "2026-12-10T00:00:01Z",
                   "message": {"role": "assistant", "content": [
                       {"type": "tool_use", "id": "tu9", "name": "CronCreate",
                        "input": {"cron": "0 9 * * *", "prompt": "check the lane", "recurring": false}}]}}),
        );
        let result = rec(
            3,
            json!({"type": "user", "uuid": "u2", "sessionId": "sid-1", "parentUuid": "a1",
                   "timestamp": "2026-12-10T00:00:02Z", "toolUseResult": {"id": "job-1", "recurring": false},
                   "message": {"role": "user", "content": [
                       {"type": "tool_result", "tool_use_id": "tu9", "content": "Created job job-1"}]}}),
        );
        let recs = vec![user(1, "u1", "arm a check"), create, result];
        let mut f = Fold::new(recs, "sid-1".to_owned());
        let FoldAnswer::Folded(out) = fold(&mut f, "2026-12-10T01:00:00Z").expect("fresh folds") else {
            panic!("fresh must fold")
        };
        let carry = out.iter().find(|d| {
            fold::get(d, "attachment")
                .and_then(|a| fold::get_str(a, "type"))
                .is_some_and(|t| t == "session_cron_carry")
        });
        let Some(c) = carry else { panic!("the one-shot cron is carried: {out:?}") };
        let tasks = fold::get(c, "attachment").and_then(|a| fold::get(a, "tasks")).and_then(Value::as_array).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(fold::get_str(&tasks[0], "id"), Some("job-1"));
        assert_eq!(fold::get_str(&tasks[0], "prompt"), Some("check the lane"));
        assert_eq!(f.carried_crons.len(), 1);
    }

    /// danger: lost-data: the whole child path — snapshot, fresh fold, notice, verbatim proof, bound — on a real
    /// session file; without it a recipe that drops what the proof requires (or keeps what it forbids) lands green.
    #[test]
    fn fold_source_fresh_passes_the_verbatim_proof() {
        let dir = std::env::temp_dir().join(format!("foldfresh-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sid = "sid-fresh";
        let path = dir.join(format!("{sid}.jsonl"));
        let lines = [
            json!({"type": "user", "uuid": "u1", "sessionId": sid, "origin": {"kind": "human"},
                   "timestamp": "2026-12-10T00:00:00Z", "message": {"role": "user", "content": "the owner ask"}}),
            json!({"type": "assistant", "uuid": "a1", "sessionId": sid, "parentUuid": "u1",
                   "timestamp": "2026-12-10T00:00:01Z",
                   "message": {"role": "assistant", "content": [{"type": "text", "text": "seat narration to drop"}]}}),
            json!({"type": "user", "uuid": "u2", "sessionId": sid, "parentUuid": "a1",
                   "timestamp": "2026-12-10T00:00:02Z",
                   "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu-x", "content": "out"}]}}),
            json!({"type": "user", "uuid": "u3", "sessionId": sid, "parentUuid": "u2", "origin": {"kind": "human"},
                   "timestamp": "2026-12-10T00:00:03Z", "message": {"role": "user", "content": "second owner ask"}}),
        ];
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let knobs = fold::FoldKnobs { recipe: Some(RECIPE.to_owned()), ..fold::FoldKnobs { bound: 650_000, ..Default::default() } };
        let inputs = crate::foldnotice::Inputs {
            src: String::new(), cut: String::new(), new_id: "new-fold".to_owned(), made_at: "2026-12-10T01:00:00Z".to_owned(),
            stats: Default::default(), walk: Value::Null, est: 0, real: 0, src_chars: 0, fold_chars: 0,
            fold_signature_chars: 0, per_char: 0.0, per_signature_char: 0.0, requests: 0, dropped_payloads: 0,
            lean: None, expert: None, carried: None, reports: Vec::new(), beacon_wakes: 0, carried_crons: Vec::new(),
            source_window: None, fresh: false,
        };
        let made = crate::foldprocess::fold_source(&path, None, inputs, "new-fold", "2026-12-10T01:00:00Z", &knobs, false, None)
            .expect("a fresh fold of a real session file passes the verbatim proof");
        let texts: Vec<String> = made
            .records
            .iter()
            .filter_map(|d| fold::content(d).and_then(Value::as_str).map(str::to_owned))
            .collect();
        assert!(texts.iter().any(|t| t.contains("the owner ask")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("second owner ask")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("fresh-eyes fold")), "the notice names the recipe: {texts:?}");
        assert!(!texts.iter().any(|t| t.contains("seat narration to drop")), "{texts:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "a measurement over real transcripts, not a test: run by hand with FLEET_FRESH_TRANSCRIPT naming the file"]
    fn fresh_real_transcript_measurement() {
        let Some(path) = std::env::var("FLEET_FRESH_TRANSCRIPT").ok().map(std::path::PathBuf::from) else {
            eprintln!("set FLEET_FRESH_TRANSCRIPT to a session .jsonl");
            return;
        };
        let tail = std::env::var("FLEET_FRESH_TAIL_BYTES").ok().and_then(|v| v.parse::<u64>().ok());
        let inputs = || crate::foldnotice::Inputs {
            src: String::new(), cut: String::new(), new_id: "m".to_owned(), made_at: "2026-12-26T00:00:00Z".to_owned(),
            stats: Default::default(), walk: Value::Null, est: 0, real: 0, src_chars: 0, fold_chars: 0,
            fold_signature_chars: 0, per_char: 0.0, per_signature_char: 0.0, requests: 0, dropped_payloads: 0,
            lean: None, expert: None, carried: None, reports: Vec::new(), beacon_wakes: 0, carried_crons: Vec::new(),
            source_window: None, fresh: false,
        };
        let knobs = |recipe: Option<&str>| fold::FoldKnobs {
            recipe: recipe.map(str::to_owned),
            source_tail_bytes: tail,
            ..fold::FoldKnobs { bound: 650_000, ..Default::default() }
        };
        for (name, recipe) in [("legacy", None), ("fresh", Some(RECIPE))] {
            let made = crate::foldprocess::fold_source(&path, None, inputs(), "m", "2026-12-26T00:00:00Z", &knobs(recipe), false, None)
                .unwrap_or_else(|e| match e {
                    crate::foldprocess::Refused::Why(w) => panic!("{name} fold refused: {w}"),
                    other => panic!("{name} fold refused unexpectedly: {other:?}"),
                });
            let chars: i64 = made.records.iter().map(|d| fold::sent_chars(d) as i64).sum();
            let assistants = made
                .records
                .iter()
                .filter(|d| fold::get_str(d, "type") == Some("assistant"))
                .count();
            println!("{name}: {} records, {chars} sent chars, {assistants} assistant records, estimate {}", made.records.len(), made.estimate);
        }
    }
}
