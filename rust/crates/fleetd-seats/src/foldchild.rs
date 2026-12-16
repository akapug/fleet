//! The fold **child**'s composition core: gen3 `foldjob.child` → `sessionfold.fold_session`'s last steps — take the folded
//! records, compose the seat's carried seed, build the notice record from it, and put it on the chain.
//!
//! This is the exact link that drops a summary in gen5 today. gen3 (sessionfold.py:4444-4460):
//!
//! ```text
//! note_text = notice(fold, est, real, src_chars, fold_chars, new_id, made_at, cal, carried=carried)
//! note = { …last user's envelope…, "type": "user", "uuid": new, "timestamp": made_at,
//!          "message": {"role": "user", "content": note_text} }
//! records = linear(records + [note] + ([row] if row is not None else []), source_id)
//! ```
//!
//! [`compose`] is that, as a pure function: the caller (the child, once it is wired) has read the source, folded it and
//! priced it; this hands back the records with the notice on the chain. Spawning the interpreter, the seal
//! (`finish_snapshot`) and placing the fold are the child's other jobs and are not this module.

use crate::fold::{linear, FoldAnswer};
use crate::foldnotice::{self, Inputs};
use serde_json::{json, Value};

/// What the child has when it reaches the notice step.
pub struct Compose<'a> {
    pub folded: &'a FoldAnswer,
    pub source_id: &'a str,
    pub new_id: &'a str,
    pub made_at: &'a str,
    /// The seat's carried seed (`crate::seed::seed_carried`'s answer), or None when nothing composed.
    pub carried: Option<String>,
    pub inputs: Inputs,
}

/// Why a child cannot compose a notice: a fold that produced nothing, or one it refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// `FoldAnswer::Nothing`: an empty session is not a fold. gen3 raises Refused("the session is empty").
    Empty(String),
    /// `FoldAnswer::Unknown(why)`: the fold could not be made.
    Unfoldable(String),
}

/// The records the child writes: the fold's own, then the notice record, on one linear chain.
///
/// gen3 puts the notice AFTER the folded records and before the replayed mode row; this function has no mode row to place,
/// so it appends the notice last (a tree that adds `mode_row` appends it after this call, as sessionfold.py:4459 does).
pub fn compose(c: Compose<'_>) -> Result<Vec<Value>, Refused> {
    let folded = match c.folded {
        FoldAnswer::Folded(records) => records.clone(),
        FoldAnswer::Nothing => return Err(Refused::Empty("the session is empty".to_owned())),
        FoldAnswer::Unknown(why) => return Err(Refused::Unfoldable(why.clone())),
    };
    // foldnotice::notice asserts on a lean/expert body (an in-tree caller's bug); a job across the pipe answers `why`.
    if c.inputs.lean.is_some() || c.inputs.expert.is_some() {
        return Err(Refused::Unfoldable("only the legacy recipe's notice is ported; a lean/expert fold is refused".to_owned()));
    }
    let mut inputs = c.inputs.clone();
    inputs.new_id = c.new_id.to_owned();
    inputs.made_at = c.made_at.to_owned();
    inputs.carried = c.carried.clone();
    let note_text = foldnotice::notice(&inputs);
    let note = notice_record(&folded, note_text, c.made_at);
    Ok(linear(&[folded, vec![note]].concat(), c.source_id))
}

/// The notice record: the last user record's envelope, retyped to a user turn carrying the notice text
/// (sessionfold.py:4451-4454).
fn notice_record(folded: &[Value], text: String, made_at: &str) -> Value {
    let last_user = folded.iter().rev().find(|d| d.get("type").and_then(Value::as_str) == Some("user"));
    let mut row = serde_json::Map::new();
    if let Some(last) = last_user {
        for key in ["userType", "entrypoint", "cwd", "version", "gitBranch"] {
            if let Some(v) = last.get(key) {
                row.insert(key.to_owned(), v.clone());
            }
        }
    }
    row.insert("type".into(), json!("user"));
    row.insert("uuid".into(), json!(crate::fold::uuid4()));
    // gen3 stamps the notice `.000Z` (a millisecond-precision boundary), not the plain made_at it prints.
    row.insert("timestamp".into(), json!(format!("{}.000Z", made_at.trim_end_matches('Z'))));
    row.insert("message".into(), json!({"role": "user", "content": text}));
    Value::Object(row)
}

/// The child's answer for one stdin job (foldjob.run_child's contract): `{"report": …}` on a fold, `{"why": …}` on a
/// refusal, `{"why": …, "over_bound": {…}}` on a fold over its bound (foldjob.py:669-670), one JSON value either way. The
/// job names the source path, the carried seed, the notice id and time, the notice inputs, and the bound under
/// `knobs.bound` (gen3 `k["bound"]`, foldjob.py:600); a job missing any of those answers `why`, never a guess. A job with
/// `place` also names its work dir, place dir, cv and the source's stamp, and the child places what it made
/// (crate::foldplace::place_made, gen3 foldjob._child's place branch).
pub fn answer_for(job: serde_json::Value) -> serde_json::Value {
    let Some(path) = job.get("source").and_then(serde_json::Value::as_str) else {
        return json!({"why": "the job names no source path"});
    };
    let Some(new_id) = job.get("new_id").and_then(serde_json::Value::as_str) else {
        return json!({"why": "the job names no fold id"});
    };
    if new_id.is_empty()
        || new_id.contains('/')
        || new_id.contains('\\')
        || new_id.contains('\0')
        || matches!(new_id, "." | "..")
    {
        return json!({"why": "the job names an unsafe fold id"});
    }
    let Some(made_at) = job.get("made_at").and_then(serde_json::Value::as_str) else {
        return json!({"why": "the job names no fold time"});
    };
    let Some(inputs) = job.get("inputs").cloned().and_then(|v| serde_json::from_value::<Inputs>(v).ok()) else {
        return json!({"why": "the job's notice inputs do not read"});
    };
    let Some(bound) = job.pointer("/knobs/bound").and_then(serde_json::Value::as_i64) else {
        return json!({"why": "the job names no fold bound (knobs.bound)"});
    };
    let carried = job.get("carried").and_then(serde_json::Value::as_str).map(str::to_owned);
    let place = crate::foldplace::Place::of(&job);
    let place = match place {
        Ok(place) => place,
        Err(why) => return json!({"why": why}),
    };
    if let Some(stale) = place.as_ref().and_then(|p| p.replaced(path)) {
        return json!({"why": format!("REFUSED - {stale}")});
    }
    // A placing fold is a busy draft (gen3 `snapshot_seal`): its last call may still be open, and its catch-up closes it.
    let draft = place.is_some();
    let made = match crate::foldprocess::fold_source(std::path::Path::new(path), carried, inputs, new_id, made_at, bound, draft) {
        Ok(made) => made,
        // Every answer the child itself returns is a FINISHED answer: gen3 `run_child` sets `unfinished` only when the child
        // ended without one (foldjob.py:698-719), never on a `why` it did return (foldjob.py:672-676 names none).
        Err(crate::foldprocess::Refused::OverBound(over)) => return json!({"why": over.why, "over_bound": over.numbers}),
        // A plain refusal is still an ANSWER (foldjob.py:672-674 `{"why": "REFUSED - ..."}`): `unfinished` is set by
        // run_child only when the child ended without one (foldjob.py:698-719), never on a `why` it did return.
        Err(crate::foldprocess::Refused::Why(why)) => return json!({"why": why}),
    };
    match place {
        // The dry run's report: the fold and gen3's size line (the switch's plan prints it, seats/recut.py:329). A job that
        // names its work dir has the fold written there as fold-<new id>.jsonl and named as `out`, beside `new_session`
        // (gen3 sessionfold writes every fold to its work dir and places it only when asked; fold.py:385,437).
        None => {
            let out = match job.get("work_dir").and_then(serde_json::Value::as_str) {
                Some(dir) => {
                    let out = std::path::Path::new(dir).join(format!("fold-{new_id}.jsonl"));
                    if let Err(why) = crate::foldplace::write_fold(&out, &made.records) {
                        return json!({"why": format!("{why}; nothing was placed")});
                    }
                    Some(out.to_string_lossy().into_owned())
                }
                None => None,
            };
            json!({"report": {
                "records": made.records.len(), "harness_size": made.size.harness_size, "estimate": made.estimate,
                "threshold": made.size.threshold, "bound": made.size.bound, "violation_count": 0, "written": made.records,
                "new_session": new_id, "out": out,
            }})
        }
        Some(place) => place.place_made(path, new_id, made),
    }
}
#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn answer_for_rejects_traversal_new_id() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-foldchild-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        std::fs::create_dir_all(work.join("fold-a")).unwrap();
        let src = base.join("src.jsonl");
        let lines = [
            json!({"type": "user", "uuid": "u1", "sessionId": "sid-1", "cwd": "/w", "version": "2.0", "timestamp": "2026-12-06T07:00:00.000Z", "message": {"role": "user", "content": "hello world"}}),
            json!({"type": "assistant", "uuid": "a1", "sessionId": "sid-1", "parentUuid": "u1", "timestamp": "2026-12-06T07:00:01.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "hi there, this is an answer"}]}}),
            json!({"type": "user", "uuid": "u2", "sessionId": "sid-1", "parentUuid": "a1", "timestamp": "2026-12-06T07:00:02.000Z", "message": {"role": "user", "content": "second ask"}}),
        ];
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&src, body).unwrap();
        let job = json!({
            "source": src.to_string_lossy(),
            "new_id": "a/../../escaped",
            "made_at": "2026-12-10T00:00:00Z",
            "work_dir": work.to_string_lossy(),
            "knobs": {"bound": 650_000},
            "inputs": {
                "src": "sid-1",
                "cut": "2026-12-10T00:00:00",
                "new_id": "",
                "made_at": "",
                "stats": {},
                "walk": {},
                "est": 100,
                "real": 200,
                "src_chars": 400,
                "fold_chars": 200,
                "fold_signature_chars": 0,
                "per_char": 0.4,
                "per_signature_char": 0.25,
                "requests": 1,
                "dropped_payloads": 0,
                "lean": null,
                "expert": null,
                "carried": null,
                "reports": [],
                "beacon_wakes": 0,
                "carried_crons": []
            }
        });
        let ans = answer_for(job);
        assert!(ans.get("why").is_some(), "traversal new_id must refuse: {ans}");
        assert!(!base.join("escaped.jsonl").exists(), "must not write outside work_dir");
        let _ = std::fs::remove_dir_all(&base);
    }
}
