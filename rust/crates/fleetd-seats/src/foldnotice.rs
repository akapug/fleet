
use crate::fold::{FoldStats, NOTICE, STAT_OWNERS_CONDENSED, STAT_REPLIES_CONDENSED, STAT_WITHDRAWN};

/// The carried one-shot cron a notice lists: its cron line, its id, its next fire (epoch ms) and its prompt.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CarriedCron {
    pub cron: String,
    pub id: String,
    pub next_ms: Option<f64>,
    pub prompt: String,
}

/// The tail window an over-bound fold read instead of its whole source: a seat whose fold would need more child memory
/// than `compaction.fold_child_memory_bytes` folds the last `compaction.fold_source_tail_bytes` of its transcript
/// (foldprocess::fold_source). The fold names both the window and the whole source.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceWindow {
    pub tail_bytes: u64,
    pub source_bytes: u64,
}

/// A byte count as a person reads it: GB from 1 GiB, MB from 1 MiB, else bytes.
pub fn size_words(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.0} MB", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} bytes")
    }
}

/// The one line a tail-window fold prints in its notice, its answer and its job record: the words of the source,
/// its size, and where the owner words older than the window still stand (their own records, outside the transcript).
pub fn window_line(w: &SourceWindow) -> String {
    format!(
        "folded from the last {} of a {} source, cut at a line boundary: records older than the window are not in this fold; \
         owner words typed earlier stay in the owner-words record (quote_check.record_file, default {{fleet global}}/.state/owner-words.jsonl) \
         and the power-compact carry ledger ({{fleet global}}/.state/powercompact/<session>.fallback.carry.full.txt).",
        size_words(w.tail_bytes),
        size_words(w.source_bytes)
    )
}

/// The window a fold report names (`source_tail_bytes` and `source_bytes` at its top level), when it folded a tail.
pub fn window_from_report(report: &serde_json::Value) -> Option<SourceWindow> {
    Some(SourceWindow {
        tail_bytes: report.get("source_tail_bytes")?.as_u64()?,
        source_bytes: report.get("source_bytes")?.as_u64()?,
    })
}

/// Everything `notice` reads. `fold_session` has each of these at the call site, so the function is pure and a test builds
/// one without a session on disk. `Deserialize` so a child's job JSON carries one across the pipe (foldprocess::run).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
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
    /// Set when the fold read a tail window of an over-bound source (foldprocess::fold_source); none folds the whole source.
    #[serde(default)]
    pub source_window: Option<SourceWindow>,
    #[serde(default)]
    pub fresh: bool,
}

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
    // A tail-window fold names its window at the head, before the lineage: the reader knows at once what the fold is of.
    if let Some(window) = &input.source_window {
        body.push(window_line(window));
        body.push(String::new());
    }
    if let Some(carried) = input.carried.as_deref().filter(|c| !c.is_empty()) {
        body.push(carried.to_owned());
        body.push(String::new());
    }
    body.push(if input.fresh { fresh_body(input) } else { legacy_body(input) });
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

fn legacy_body(input: &Inputs) -> String {
    let condensed_replies = input.stats.get(STAT_REPLIES_CONDENSED).map(|v| v[0]).unwrap_or(0).max(0);
    let condensed_owners = input.stats.get(STAT_OWNERS_CONDENSED).map(|v| v[0]).unwrap_or(0).max(0);
    let withdrawn = input.stats.get(STAT_WITHDRAWN).map(|v| v[0]).unwrap_or(0).max(0);
    let prefix = if withdrawn == 0 {
        String::new()
    } else {
        let noun = if withdrawn == 1 { "statement" } else { "statements" };
        format!("{withdrawn} {noun} the withdrawal ledger names stood as [WITHDRAWN] tombstones in place of their text; the source session keeps the originals. ")
    };
    let body = if condensed_replies == 0 && condensed_owners == 0 {
        format!(
            "This session is a fold of {} (a read-only copy; the source stays in the store). Kept byte for byte: every human message, every mid-turn message, every assistant text reply, every compaction summary on the walked chain, earlier fold notice and mement record, the opening of each journal report through FOR THE NEXT STEP, the head of each task notification, and every record after {}Z. Folded, each into a one-line marker that says where the original is (cv cat {} <id>, cv cat --input for a call's input, or the source line); older reasoning is left out unmarked, as cv prune --drop-thinking does:",
            input.src, input.cut, input.src
        )
    } else {
        let reply_noun = if condensed_replies == 1 { "reply" } else { "replies" };
        let owner_noun = if condensed_owners == 1 { "message" } else { "messages" };
        format!(
            "This session is a fold of {} (a read-only copy; the source stays in the store). Because the fold was over its bound, {} assistant {} and {} owner {} were shortened, oldest first, into one-line markers (read any of them back with cv show {} --around <id> --context 0). Kept byte for byte: every remaining human message, mid-turn message, and assistant text reply, every compaction summary on the walked chain, earlier fold notice and mement record, the opening of each journal report through FOR THE NEXT STEP, the head of each task notification, and every record after {}Z. Folded tool calls and attachments, each into a one-line marker that says where the original is (cv cat {} <id>, cv cat --input for a call's input, or the source line); older reasoning is left out unmarked, as cv prune --drop-thinking does:",
            input.src, condensed_replies, reply_noun, condensed_owners, owner_noun, input.src, input.cut, input.src
        )
    };
    format!("{prefix}{body}")
}

fn fresh_body(input: &Inputs) -> String {
    format!(
        "This session is a fresh-eyes fold of {} (a read-only copy; the source stays in the store). It keeps byte for byte: every human message, every mid-turn message, the newest compaction summary when the source has one, every earlier fold notice and mement record, every owned goal-evidence record, and the armed one-shot cron carries; then one record lists the typed obligations still open at fold time. Every assistant reply, tool call and tool result was left out on purpose — the seat re-reads what people said and what it still owes, not its own narration. The source session {} keeps everything (cv cat {} <id>).",
        input.src, input.src, input.src
    )
}

fn size_line(input: &Inputs) -> String {
    format!(
        "Size: the source's last request read {} tokens over {} sent chars; this fold sends {} chars ({} reasoning signature chars), estimated at {} tokens ({:.4} per char, {:.4} per signature char, fit on {} of the source's requests), stamped on its last counted assistant record less what the harness counts for the records after it, so the harness reads that estimate. The first request after a resume reports the true size.",
        input.real, input.src_chars, input.fold_chars, input.fold_signature_chars, input.est,
        input.per_char, input.per_signature_char, input.requests
    )
}

fn history_line(input: &Inputs) -> String {
    let get = |k: &str| input.walk.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0);
    let added = input.walk.get("added").cloned().unwrap_or(serde_json::json!({}));
    format!(
        "History: {} records, {} compaction boundaries crossed, added from off the walked chain: {}; compaction summaries off it, superseded and left out: {}.",
        get("records"), get("boundaries_crossed"), added, get("summaries_superseded")
    )
}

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

fn first_140(prompt: &str) -> String {
    prompt.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(140).collect()
}
