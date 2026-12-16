//! The fold's **notice record** body: gen3 `sessionfold.py:4244-4320` `notice()`, ported as a pure function over [`Inputs`]
//! (the values `fold_session` already holds at its call site, sessionfold.py:4444).
//!
//! The notice is the first record a replacement session reads after a fold, and the ONE place the seat's carried context
//! lands (gen3 `fold.py:572 carried = seed_carried(...)` → `foldjob` → `fold_session(carried=)` → here). gen5 shipped the
//! composer (`crate::seed::seed_carried`) with no notice to write into, so a composed summary reached nothing.
//!
//! The carried summary is written where gen3 writes it: a line directly under the head line and its blank, before the
//! recipe body — the lineage first, so a fold of a fold lists ancestors forward through every consolidation.
//!
//! Only the LEGACY recipe's body is ported: gen5's `fold::Fold` names Lean and Expert out of scope (see `fold.rs`'s module
//! doc), and a Lean/Expert body would print text this tree does not produce. A caller passing `lean`/`expert` is refused
//! rather than printed with the wrong body.

use crate::fold::{FoldStats, NOTICE};

/// The carried one-shot cron a notice lists: its cron line, its id, its next fire (epoch ms) and its prompt.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CarriedCron {
    pub cron: String,
    pub id: String,
    pub next_ms: Option<f64>,
    pub prompt: String,
}

/// Everything `notice` reads. `fold_session` has each of these at the call site, so the function is pure and a test builds
/// one without a session on disk. `Deserialize` so a child's job JSON carries one across the pipe (foldprocess::run).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Inputs {
    pub src: String,
    pub cut: String,
    pub new_id: String,
    pub made_at: String,
    pub stats: FoldStats,
    pub walk: serde_json::Value,
    pub est: i64,
    pub real: i64,
    pub src_chars: i64,
    pub fold_chars: i64,
    pub fold_signature_chars: i64,
    pub per_char: f64,
    pub per_signature_char: f64,
    pub requests: i64,
    /// `fold.dropped_payloads`: the count of results the fold replaced with a marker.
    pub dropped_payloads: i64,
    /// `fold.lean`'s recipe body, when the fold is a lean one. Refused here (see the module doc).
    pub lean: Option<String>,
    /// `fold.expert`'s recipe body, when the fold is an expert one. Refused here.
    pub expert: Option<String>,
    /// The seat's carried context (`seed_carried`'s answer), written directly under the head line.
    pub carried: Option<String>,
    /// `fold.reports`: the journal reports kept to their opening.
    pub reports: Vec<String>,
    /// `fold.walk["beacon_wakes"]`: the beacon wakes left out whole.
    pub beacon_wakes: i64,
    /// `fold.carried_crons`: one-shot crons carried into the session.
    pub carried_crons: Vec<CarriedCron>,
}

/// The fold notice body: gen3 `sessionfold.py:4244` `notice()`.
///
/// Order (gen3): the head line and a blank; then the carried summary and a blank, when one was carried; then the recipe
/// body; then one row per folded kind, heaviest first; then a blank and the size, history, rejoin, beacon and cron lines.
pub fn notice(input: &Inputs) -> String {
    // A recipe this tree does not build has no body to write. Refusing beats printing the legacy body over a lean fold.
    assert!(
        input.lean.is_none() && input.expert.is_none(),
        "fold notice: only the legacy recipe's body is ported; a lean/expert fold must not reach this tree's notice"
    );
    let mut body: Vec<String> = vec![
        format!("{NOTICE}{}, written mechanically at {}, not a human message]", input.new_id, input.made_at),
        String::new(),
    ];
    // The lineage line (owner 11-22): carried where the fold's own record already lives.
    if let Some(carried) = input.carried.as_deref().filter(|c| !c.is_empty()) {
        body.push(carried.to_owned());
        body.push(String::new());
    }
    body.push(legacy_body(input));
    // Per-kind rows, heaviest shrink first (sessionfold.py:4245).
    let mut rows: Vec<(&String, &[i64; 3])> = input.stats.iter().collect();
    rows.sort_by_key(|(_, v)| std::cmp::Reverse(v[1].saturating_sub(v[2])));
    for (kind, v) in rows {
        body.push(format!("- {kind}: {} items, {} -> {} chars", v[0], v[1], v[2]));
    }
    body.push(String::new());
    body.push(size_line(input));
    body.push(history_line(input));
    for (boundary, previous) in rejoins(&input.walk) {
        body.push(format!(
            "Rejoined dangling compaction parent at source line {boundary} to the preceding main-thread record at line {previous}; the source was not changed."
        ));
    }
    if input.beacon_wakes > 0 {
        body.push(format!(
            "Beacon wakes left out whole: {} (a task notification for a chat beacon, its re-arm call and result, and a bare '.' ending, nothing else), one marker an hour with the chat rows they surfaced; the '.' endings are the only assistant text not kept.",
            input.beacon_wakes
        ));
    }
    if !input.carried_crons.is_empty() {
        body.push("One-shot cron reminders carried into this session (each fires once at its own time, then is gone; the CronCreate record itself folded away, so the session_cron_carry attachment re-arms it):".to_owned());
        for t in &input.carried_crons {
            body.push(format!("- {} ({}){}: {}", t.cron, t.id, cron_when(t.next_ms), first_140(&t.prompt)));
        }
    }
    if !input.reports.is_empty() {
        body.push(format!("Journal reports kept to their opening: {}.", input.reports.join(", ")));
    }
    body.join("\n")
}

/// The legacy recipe's body sentence (sessionfold.py:4291-4298).
fn legacy_body(input: &Inputs) -> String {
    format!(
        "This session is a fold of {} (a read-only copy; the source stays in the store). Kept byte for byte: every human message, every mid-turn message, every assistant text reply, every compaction summary on the walked chain, earlier fold notice and mement record, the opening of each journal report through FOR THE NEXT STEP, the head of each task notification, and every record after {}Z. Folded, each into a one-line marker that says where the original is (cv cat {} <id>, cv cat --input for a call's input, or the source line); older reasoning is left out unmarked, as cv prune --drop-thinking does:",
        input.src, input.cut, input.src
    )
}

/// The size line (sessionfold.py:4299-4307).
fn size_line(input: &Inputs) -> String {
    format!(
        "Size: the source's last request read {} tokens over {} sent chars; this fold sends {} chars ({} reasoning signature chars), estimated at {} tokens ({:.4} per char, {:.4} per signature char, fit on {} of the source's requests), stamped on its last counted assistant record less what the harness counts for the records after it, so the harness reads that estimate. The first request after a resume reports the true size.",
        input.real, input.src_chars, input.fold_chars, input.fold_signature_chars, input.est,
        input.per_char, input.per_signature_char, input.requests
    )
}

/// The history line (sessionfold.py:4308-4310).
fn history_line(input: &Inputs) -> String {
    let get = |k: &str| input.walk.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0);
    let added = input.walk.get("added").cloned().unwrap_or(serde_json::json!({}));
    format!(
        "History: {} records, {} compaction boundaries crossed, added from off the walked chain: {}; compaction summaries off it, superseded and left out: {}.",
        get("records"), get("boundaries_crossed"), added, get("summaries_superseded")
    )
}

/// `fold.walk["compaction_rejoins"]` as `(boundary, previous)` pairs (sessionfold.py:4311-4313).
fn rejoins(walk: &serde_json::Value) -> Vec<(i64, i64)> {
    walk.get("compaction_rejoins")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let pair = r.as_array()?;
                    Some((pair.first()?.as_i64()?, pair.get(1)?.as_i64()?))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `", next <UTC>"` for a positive epoch-ms, else empty (sessionfold.py:4315-4318).
fn cron_when(next_ms: Option<f64>) -> String {
    match next_ms {
        Some(ms) if ms > 0.0 => format!(", next {}", utc_stamp(ms / 1000.0)),
        _ => String::new(),
    }
}

/// `%Y-%m-%dT%H:%MZ` in UTC.
fn utc_stamp(secs: f64) -> String {
    let secs = secs as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = fleetd_infra::time::civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60)
}

/// The prompt's first 140 characters, its whitespace runs collapsed (sessionfold.py:4321).
fn first_140(prompt: &str) -> String {
    prompt.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(140).collect()
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn notice_sort_handles_extreme_i64_stats_without_overflow_panic() {
        let mut stats = crate::fold::FoldStats::new();
        stats.insert("max_shrink".into(), [1, i64::MAX, -1]);
        stats.insert("min_shrink".into(), [1, i64::MIN, 1]);
        let inputs = Inputs {
            src: "src-1".into(),
            cut: "cut-1".into(),
            new_id: "new-1".into(),
            made_at: "2026-12-10T00:00:00Z".into(),
            stats,
            walk: serde_json::json!({}),
            est: 100,
            real: 100,
            src_chars: 100,
            fold_chars: 50,
            fold_signature_chars: 0,
            per_char: 0.25,
            per_signature_char: 0.0,
            requests: 1,
            dropped_payloads: 0,
            lean: None,
            expert: None,
            carried: None,
            reports: Vec::new(),
            beacon_wakes: 0,
            carried_crons: Vec::new(),
        };
        let rendered = notice(&inputs);
        assert!(rendered.contains("max_shrink"));
        assert!(rendered.contains("min_shrink"));
    }
}
