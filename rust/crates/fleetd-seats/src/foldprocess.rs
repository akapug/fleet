//! This module is the part a fold runs through before and around [`crate::foldnotice`]'s body: read, stamp, compose, check
//! the bound, place.
//! The notice body and the composition are [`crate::foldnotice`] and [`crate::foldchild`]; the interpreter spawn itself is
//! [`run`], which answers the child's contract (one JSON line on stdout) so a caller can pipe a job to it.

use serde_json::Value;
use std::io::Read;
use std::path::Path;

pub type Record = (i64, Value);

pub fn load(path: &Path) -> Result<Vec<Record>, String> {
    snapshot(path).map(|(recs, _)| recs)
}

/// The bytes one read of the source holds at a time: the reader's buffer, never the file.
const READ_CHUNK: usize = 1 << 20;

pub fn snapshot(path: &Path) -> Result<(Vec<Record>, Stamp), String> {
    use std::io::BufRead;
    use std::os::unix::fs::MetadataExt;
    let named = |e: std::io::Error| format!("{}: {e}", path.display());
    // Through fleetd-infra's opener: a transcript is a state file, and a substituted link or FIFO is refused, not read.
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(named)?;
    let meta = file.metadata().map_err(named)?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file; a fold binds a file, not a link or a device", path.display()));
    }
    let mut reader = std::io::BufReader::with_capacity(READ_CHUNK, file.take(meta.len()));
    let mut digest = fleetd_infra::crypto::Sha256Running::new();
    let (mut out, mut line, mut read, mut number) = (Vec::new(), Vec::new(), 0u64, 0i64);
    loop {
        line.clear();
        let got = reader.read_until(b'\n', &mut line).map_err(named)?;
        if got == 0 || line.last() != Some(&b'\n') {
            break;
        }
        read += got as u64;
        number += 1;
        digest.update(&line);
        if let Ok(d) = serde_json::from_slice::<Value>(&line) {
            if d.is_object() {
                out.push((number, d));
            }
        }
    }
    Ok((out, Stamp { dev: meta.dev(), ino: meta.ino(), start: 0, size: read, sha256: digest.hexdigest() }))
}

/// The last `tail_bytes` of `path` read as a fold source when the file is longer than that; a file no longer than the
/// window reads whole, as [`snapshot`] does. The window starts at a line boundary (a partial leading line is dropped,
/// never parsed; a cut that lands exactly on a line start keeps that line) and then at the first record that opens a
/// turn ([`opens_turn`]): a window that began on a tool_result whose tool_use lies before it folds an orphan result, and
/// the fold's own shape proof refuses it. With no turn opener in the window it keeps the line boundary. Only the bytes
/// the file had when it opened are read; what the seat appends meanwhile is the placement's sealed handoff tail.
/// Returns the records (numbered from 1 within the window), their seal (the digest covers exactly the window's bytes
/// `[start, size)`) and, for a windowed read, the [`SourceWindow`] it read.
/// A source over `compaction.fold_child_memory_bytes`'s fold bound folds this tail instead of being refused: its records
/// are all inside the window, earlier owner words stay in their own records (named in the notice).
pub fn snapshot_tail(path: &Path, tail_bytes: Option<u64>) -> Result<(Vec<Record>, Stamp, Option<crate::foldnotice::SourceWindow>), String> {
    use std::io::{BufRead, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let Some(tail) = tail_bytes.filter(|n| *n > 0) else {
        let (recs, stamp) = snapshot(path)?;
        return Ok((recs, stamp, None));
    };
    let named = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(named)?;
    let meta = file.metadata().map_err(named)?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file; a fold binds a file, not a link or a device", path.display()));
    }
    let total = meta.len();
    if total <= tail {
        drop(file);
        let (recs, stamp) = snapshot(path)?;
        return Ok((recs, stamp, None));
    }
    // The cut: read from the byte BEFORE the window (total > tail >= 1, so it exists) through its newline, so a window
    // whose first byte starts a line keeps that line and a partial leading line is dropped.
    let before = total - tail - 1;
    file.seek(SeekFrom::Start(before)).map_err(named)?;
    let mut reader = std::io::BufReader::with_capacity(READ_CHUNK, (&mut file).take(total - before));
    let mut line = Vec::new();
    let got = reader.read_until(b'\n', &mut line).map_err(named)?;
    let boundary = before + got as u64;
    let mut start = total;
    if got > 0 && line.last() == Some(&b'\n') {
        // The first turn opener at or after the line boundary; none keeps the boundary.
        start = boundary;
        let mut at = boundary;
        loop {
            line.clear();
            let got = reader.read_until(b'\n', &mut line).map_err(named)?;
            if got == 0 || line.last() != Some(&b'\n') {
                break;
            }
            if serde_json::from_slice::<Value>(&line).is_ok_and(|d| opens_turn(&d)) {
                start = at;
                break;
            }
            at += got as u64;
        }
    }
    drop(reader);
    file.seek(SeekFrom::Start(start)).map_err(named)?;
    let mut reader = std::io::BufReader::with_capacity(READ_CHUNK, file.take(total - start));
    let mut digest = fleetd_infra::crypto::Sha256Running::new();
    let (mut out, mut read, mut number) = (Vec::new(), 0u64, 0i64);
    loop {
        line.clear();
        let got = reader.read_until(b'\n', &mut line).map_err(named)?;
        if got == 0 || line.last() != Some(&b'\n') {
            break;
        }
        read += got as u64;
        number += 1;
        digest.update(&line);
        if let Ok(d) = serde_json::from_slice::<Value>(&line) {
            if d.is_object() {
                out.push((number, d));
            }
        }
    }
    let stamp = Stamp { dev: meta.dev(), ino: meta.ino(), start, size: start + read, sha256: digest.hexdigest() };
    Ok((out, stamp, Some(crate::foldnotice::SourceWindow { tail_bytes: tail, source_bytes: total })))
}

/// A record a tail window may start at: a user message that answers no tool call (a prompt, not a tool_result) and is
/// neither meta nor a compaction summary. Every tool_result after it answers a tool_use inside the window.
fn opens_turn(d: &Value) -> bool {
    let flag = |k: &str| d.get(k).and_then(Value::as_bool).unwrap_or(false);
    d.get("type").and_then(Value::as_str) == Some("user")
        && crate::fold::results(d).is_empty()
        && d.pointer("/message/content").is_some_and(|c| c.is_string() || c.is_array())
        && !flag("isMeta")
        && !flag("isCompactSummary")
}

/// [`load`] over bytes already in hand: the child may have the file's tail, not its path.
pub fn parse(raw: &[u8]) -> Vec<Record> {
    let mut out = Vec::new();
    for (i, line) in raw.split(|b| *b == b'\n').enumerate() {
        if let Ok(d) = serde_json::from_slice::<Value>(line) {
            if d.is_object() {
                out.push((i as i64 + 1, d));
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    /// The first sealed byte: 0 for a whole read, or where a tail window's first complete line starts.
    pub start: u64,
    /// The end of the sealed bytes (the source's length read, for a whole read; the window's last sealed byte for a tail).
    pub size: u64,
    pub sha256: String,
}

impl Stamp {
    /// Read the seal from the file: its identity and a digest of every byte it holds now.
    pub fn of(path: &Path) -> Result<Stamp, String> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a regular file; a fold binds a file, not a link or a device", path.display()));
        }
        use std::os::unix::fs::MetadataExt;
        let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
        // Through fleetd-infra's opener, like every other state-file read here (`fail-open-reads`), and as a stream: the
        // digest takes the bytes a buffer at a time, never the whole file.
        let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let fmeta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
        if !fmeta.is_file() {
            return Err(format!("{} is not a regular file; a fold binds a file, not a link or a device", path.display()));
        }
        let (sha256, read) = digest_prefix(file, size).map_err(|e| format!("{}: {e}", path.display()))?;
        // A file that grew or shrank between the stat and the read is not a seal: take it again next time, never guess.
        if read != size || std::fs::symlink_metadata(path).map(|m| m.len()).ok() != Some(size) {
            return Err(format!("{} moved while its seal was read; nothing is bound", path.display()));
        }
        Ok(Stamp { dev, ino, start: 0, size, sha256 })
    }

    pub fn still_holds(&self, now: &Stamp) -> bool {
        self.start == 0 && now.start == 0 && self.dev == now.dev && self.ino == now.ino && now.size >= self.size && self.sha256 == now.sha256
    }
}

pub fn prefix_still_holds(path: &Path, seal: &Stamp) -> Result<bool, String> {
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file; a fold binds a file, not a link or a device", path.display()));
    }
    let mut file = file;
    let (sha256, read) = digest_range(&mut file, seal.start, seal.size).map_err(|e| format!("{}: {e}", path.display()))?;
    if read != seal.size.saturating_sub(seal.start) {
        return Err("the fold source was truncated during handoff".to_owned());
    }
    Ok(sha256 == seal.sha256)
}

/// Whether the sealed bytes `[seal.start, seal.size)` of `path` still hash to `seal.sha256` at the same file identity
/// and a length at least `seal.size` (a tail window's post-fold proof: an append leaves the window intact).
pub fn window_digest_holds(path: &Path, seal: &Stamp) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file; a fold binds a file, not a link or a device", path.display()));
    }
    if meta.dev() != seal.dev || meta.ino() != seal.ino || meta.len() < seal.size {
        return Ok(false);
    }
    let (sha256, read) = digest_range(&mut file, seal.start, seal.size).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(read == seal.size.saturating_sub(seal.start) && sha256 == seal.sha256)
}

/// SHA-256 of the bytes `[start, end)` of `file` (fewer when it is shorter) and how many it read, a buffer at a time.
pub(crate) fn digest_range(file: &mut (impl Read + std::io::Seek), start: u64, end: u64) -> std::io::Result<(String, u64)> {
    file.seek(std::io::SeekFrom::Start(start))?;
    digest_prefix(file, end.saturating_sub(start))
}

/// SHA-256 of the first `size` bytes of `file` (fewer when it is shorter) and how many it read, a buffer at a time.
pub(crate) fn digest_prefix(file: impl Read, size: u64) -> std::io::Result<(String, u64)> {
    let mut reader = file.take(size);
    let mut digest = fleetd_infra::crypto::Sha256Running::new();
    let (mut buf, mut read) = (vec![0u8; READ_CHUNK], 0u64);
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok((digest.hexdigest(), read));
        }
        digest.update(&buf[..n]);
        read += n as u64;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Refused {
    Why(String),
    OverBound(crate::fold::OverBound),
}

impl Refused {
    /// The refusal's words: the reason, or the over-bound fold's JSON numbers.
    pub fn why(&self) -> &str {
        match self {
            Refused::Why(why) => why,
            Refused::OverBound(over) => &over.why,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Made {
    pub records: Vec<Value>,
    /// The source session id.
    pub source: String,
    /// The bytes and lines read: the sealed prefix the fold is of.
    pub read_bytes: u64,
    pub read_lines: i64,
    pub size: crate::fold::SizeReading,
    /// The resume size the notice was priced at, and the source's last request.
    pub estimate: i64,
    pub source_real: i64,
    pub verbatim: crate::foldverify::Counts,
    pub walk: Value,
    pub seal: Stamp,
    pub tip: Option<String>,
    pub per_char: f64,
    pub per_sig: f64,
    /// Set when the fold read a tail window of an over-bound source instead of the whole file.
    pub window: Option<crate::foldnotice::SourceWindow>,
    pub withheld: Option<crate::fold::WithholdReport>,
    pub withdrawn: std::collections::BTreeMap<String, String>,
    pub audit: crate::foldaudit::Audit,
}

#[allow(clippy::too_many_arguments)]
pub fn fold_source(
    path: &Path,
    carried: Option<String>,
    mut inputs: crate::foldnotice::Inputs,
    new_id: &str,
    made_at: &str,
    knobs: &crate::fold::FoldKnobs,
    draft: bool,
    withdrawn_ctx: Option<&crate::foldwithdraw::Ctx>,
) -> Result<Made, Refused> {
    let bound = knobs.bound;
    crate::fold::fold_target(None, bound).map_err(|e| Refused::Why(e.to_string()))?;
    if inputs.lean.is_some() || inputs.expert.is_some() {
        return Err(Refused::Why(
            "only the legacy recipe's notice is ported; a lean/expert fold is refused".to_owned(),
        ));
    }
    // ONE read of the source: the records and the seal of exactly the bytes they came from. An over-bound source names
    // a tail window (`knobs.source_tail_bytes`, the front's compaction.fold_source_tail_bytes): the last that many
    // bytes, cut at a line boundary, fold instead of the whole file, and the notice names where earlier owner words stay.
    let (mut recs, stamp, window) = snapshot_tail(path, knobs.source_tail_bytes).map_err(Refused::Why)?;
    if let Some(w) = &window {
        inputs.source_window = Some(w.clone());
    }
    if recs.is_empty() {
        return Err(Refused::Why("the session is empty".to_owned()));
    }
    let audit = crate::foldaudit::audit_records(&recs);
    let withheld = crate::fold::withhold_refused_turn(&mut recs);
    let carried = match withheld.as_ref().filter(|w| !w.lines.is_empty()) {
        None => carried,
        Some(w) => {
            let note = format!(
                "[fleet] The provider refused this session's last turn (content refusal: {}); this fold withheld its {} tool \
                 result(s). Do not fetch them again and do not re-send them to this provider: the source session file still \
                 holds them, and a provider refusal reroutes the work rather than holding it, so hand it to a seat or \
                 subagent of another family pointed at that file.",
                w.code,
                w.lines.len()
            );
            Some(carried.filter(|c| !c.is_empty()).map_or(note.clone(), |c| format!("{c}\n{note}")))
        }
    };
    let read_lines = recs.last().map(|(line, _)| *line).unwrap_or(0);
    let tip = crate::fold::chain(&recs).last().and_then(|(_, d)| d.get("uuid")).and_then(Value::as_str).map(str::to_owned);
    let source_id =
        source_session(&recs).ok_or_else(|| Refused::Why("the session names no source session id".to_owned()))?;
    // The source's half of the size estimate is read BEFORE the fold, which moves the records it keeps out of the source
    // (fold::history_take): the fold holds the session once. Its refusal still answers where the estimate stood, after
    // the fold's own.
    let source = crate::fold::source_size(&recs, 200_000.0, 93.0, 20_000);
    let withdrawn = withdrawn_ctx.map(|ctx| crate::foldwithdraw::active(ctx, &source_id, &recs));
    let tombstoned = match withdrawn.as_ref() {
        Some(active) if !active.is_empty() => crate::foldwithdraw::apply_all(&mut recs, active),
        _ => crate::foldwithdraw::Tombstoned::default(),
    };
    let mut fold = crate::fold::Fold::new(recs, source_id.clone());
    let mut folded = match knobs.recipe.as_deref() {
        Some(crate::foldfresh::RECIPE) => crate::foldfresh::fold(&mut fold, made_at)
            .map_err(|e| Refused::Why(format!("the fold: {e}")))?,
        Some(other) => {
            return Err(Refused::Why(format!(
                "the {other} recipe is not ported in the fold child; the fold runs the legacy recipe or fresh-eyes"
            )))
        }
        None => {
            knobs.apply(&mut fold);
            fold.outcome_hints = true;
            match fold.run().map_err(|e| Refused::Why(format!("the fold: {e}")))? {
                crate::fold::FoldAnswer::Folded(recs) => {
                    let (recs, moved, closed) = crate::fold::paired(&recs, &made_at.replace('Z', ".000Z"), !draft, &crate::fold::uuid4);
                    if let Value::Object(walk) = &mut fold.walk {
                        walk.insert("moved_after_results".into(), Value::from(moved));
                        walk.insert("open_calls_closed".into(), Value::from(closed));
                    }
                    crate::fold::FoldAnswer::Folded(recs)
                }
                other => other,
            }
        }
    };
    if tombstoned.items > 0 {
        fold.stats.insert(
            crate::fold::STAT_WITHDRAWN.to_owned(),
            [tombstoned.items, tombstoned.orig_chars, tombstoned.tomb_chars],
        );
    }
    inputs.src = fold.src.clone();
    inputs.cut = fold.cut.clone();
    // The notice's body names the recipe that ran: fresh-eyes gets its own honest sentence (crate::foldnotice).
    inputs.fresh = matches!(knobs.recipe.as_deref(), Some(crate::foldfresh::RECIPE));
    inputs.walk = fold.walk.clone();
    inputs.beacon_wakes = fold.walk.get("beacon_wakes").and_then(Value::as_i64).unwrap_or(0);
    inputs.reports = fold.rep.clone();
    inputs.carried_crons = fold
        .carried_crons
        .iter()
        .map(|t| crate::foldnotice::CarriedCron {
            cron: t.cron.clone(),
            id: t.id.clone(),
            next_ms: t.next.map(|n| n as f64),
            prompt: t.prompt.clone(),
        })
        .collect();
    let mut condensed_replies = std::collections::BTreeSet::new();
    let mut condensed_owners = std::collections::BTreeSet::new();
    if let (crate::fold::FoldAnswer::Folded(ref mut recs), Ok(ref src)) = (&mut folded, &source) {
        let mut total_reply_before = 0i64;
        let mut total_reply_after = 0i64;
        let mut total_owner_before = 0i64;
        let mut total_owner_after = 0i64;
        let measure_notice = |recs: &[Value], stats: &crate::fold::FoldStats| -> Result<(usize, i64, f64), Refused> {
            let est = crate::fold::estimate_from(src, recs, None)
                .map_err(|e| Refused::Why(format!("the fold's size estimate: {e}")))?;
            let rate = (est.cal.per_char * 10_000.0).round() / 10_000.0;
            let mut preview = inputs.clone();
            preview.new_id = new_id.to_owned();
            preview.made_at = made_at.to_owned();
            preview.carried = carried.clone();
            preview.stats = stats.clone();
            preview.est = est.est;
            preview.real = est.real;
            preview.src_chars = est.src_chars;
            preview.fold_chars = est.fold_chars;
            preview.fold_signature_chars = recs.iter().map(crate::fold::signature_chars).map(|n| n as i64).sum();
            preview.per_char = est.cal.per_char;
            preview.per_signature_char = est.cal.per_sig;
            preview.requests = est.cal.requests;
            let note_chars = crate::fold::jslen(&crate::foldnotice::notice(&preview));
            let note_delta = rate * note_chars as f64;
            if !note_delta.is_finite() {
                return Err(Refused::Why("fold notice size estimate is non-finite".to_owned()));
            }
            let est_total = est.est.saturating_add(crate::fold::round_half_up(note_delta));
            let projected = crate::fold::projected_size_with_notice(recs, est_total, note_chars)
                .map_err(|e| Refused::Why(e.to_string()))?;
            Ok((note_chars, projected, rate))
        };
        for _ in 0..3 {
            let (note_chars, _, rate) = measure_notice(recs, &fold.stats)?;
            let shed = crate::fold::shed_over_bound(
                recs,
                &source_id,
                rate,
                bound,
                Some((src, note_chars)),
            )
            .map_err(|e| Refused::Why(e.to_string()))?;
            if shed.replies_condensed == 0 && shed.condensed == 0 {
                break;
            }
            if shed.replies_condensed > 0 {
                condensed_replies.extend(shed.condensed_reply_ids);
                total_reply_before += shed.reply_chars_before;
                total_reply_after += shed.reply_chars_after;
                fold.stats.insert(
                    crate::fold::STAT_REPLIES_CONDENSED.to_owned(),
                    [condensed_replies.len() as i64, total_reply_before, total_reply_after],
                );
            }
            if shed.condensed > 0 {
                condensed_owners.extend(shed.condensed_ids);
                total_owner_before += shed.chars_before;
                total_owner_after += shed.chars_after;
                fold.stats.insert(
                    crate::fold::STAT_OWNERS_CONDENSED.to_owned(),
                    [condensed_owners.len() as i64, total_owner_before, total_owner_after],
                );
            }
            let (_, projected_after, _) = measure_notice(recs, &fold.stats)?;
            if projected_after < shed.limit_tokens {
                break;
            }
        }
    }
    inputs.stats = fold.stats.clone();
    let folded_records: &[Value] = match &folded {
        crate::fold::FoldAnswer::Folded(recs) => recs,
        _ => &[],
    };
    let est = source
        .and_then(|source| crate::fold::estimate_from(&source, folded_records, None))
        .map_err(|e| Refused::Why(format!("the fold's size estimate: {e}")))?;
    let per_char = (est.cal.per_char * 10_000.0).round() / 10_000.0;
    inputs.est = est.est;
    inputs.real = est.real;
    inputs.src_chars = est.src_chars;
    inputs.fold_chars = est.fold_chars;
    inputs.fold_signature_chars = folded_records.iter().map(crate::fold::signature_chars).map(|n| n as i64).sum();
    inputs.per_char = est.cal.per_char;
    inputs.per_signature_char = est.cal.per_sig;
    inputs.requests = est.cal.requests;
    let mut out = crate::foldchild::compose(crate::foldchild::Compose {
        folded: &folded,
        source_id: &source_id,
        new_id,
        made_at,
        carried,
        inputs,
    })
    .map_err(|r| match r {
        crate::foldchild::Refused::Empty(why) | crate::foldchild::Refused::Unfoldable(why) => Refused::Why(why),
    })?;
    drop(folded);
    let note_chars = out.last().and_then(|r| r["message"]["content"].as_str()).map(crate::fold::jslen).unwrap_or(0);
    let note_delta = per_char * note_chars as f64;
    if !note_delta.is_finite() {
        return Err(Refused::Why("fold notice size estimate is non-finite".to_owned()));
    }
    let est_total = est.est.saturating_add(crate::fold::round_half_up(note_delta));
    if out.iter().any(|d| matches!(crate::fold::counted_usage(d, true), Ok(Some(_)))) {
        crate::fold::set_usage(&mut out, est_total, crate::fold::MAKE_WINDOW, 93.0, 20_000, &crate::fold::uuid4)
            .map_err(|e| Refused::Why(e.to_string()))?;
    }
    let walked = crate::foldverify::Walked {
        source_id: &source_id,
        hist_ids: &fold.hist_ids,
        dropped: &fold.dropped,
        narrated: &fold.narrated,
        summaries_dropped: fold.drop_summaries,
        draft,
    };
    let (verbatim, bad) = crate::foldverify::verify_windowed(
        path,
        stamp.start,
        stamp.size,
        &out,
        &walked,
        &condensed_replies,
        &condensed_owners,
        &tombstoned.map,
    )
    .map_err(Refused::Why)?;
    let size = match crate::fold::check_bound(&out, per_char, bound).map_err(|e| Refused::Why(e.to_string()))? {
        crate::fold::Bound::Over(over, _) if bad.is_empty() => return Err(Refused::OverBound(over)),
        crate::fold::Bound::Over(_, reading) | crate::fold::Bound::Within(reading) => reading,
    };
    if !bad.is_empty() {
        return Err(Refused::Why(
            serde_json::json!({
                "harness_size": size.harness_size, "bound": size.bound, "threshold": size.threshold,
                "protected_tokens": size.protected_tokens, "violation_count": bad.len(),
                "violations": bad.iter().take(20).map(|(what, at)| serde_json::json!([what, at])).collect::<Vec<_>>(),
            })
            .to_string(),
        ));
    }
    if stamp.start > 0 {
        let after = std::fs::symlink_metadata(path).map_err(|e| Refused::Why(format!("{}: {e}", path.display())))?;
        use std::os::unix::fs::MetadataExt;
        if !after.is_file() || stamp.dev != after.dev() || stamp.ino != after.ino() || after.len() < stamp.size {
            return Err(Refused::Why("the source was replaced or truncated after the fold snapshot".to_owned()));
        }
        if !window_digest_holds(path, &stamp).map_err(Refused::Why)? {
            return Err(Refused::Why("the source prefix changed after the fold snapshot".to_owned()));
        }
    } else {
        // A whole read: the SAME file at the same length holds its whole digest (`still_holds`); one that GREW holds its
        // sealed prefix (an append is fine, a rewrite in place is not).
        let after = Stamp::of(path).map_err(Refused::Why)?;
        if after.size == stamp.size {
            if !stamp.still_holds(&after) {
                return Err(Refused::Why("the source prefix changed after the fold snapshot".to_owned()));
            }
        } else {
            if stamp.dev != after.dev || stamp.ino != after.ino || after.size < stamp.size {
                return Err(Refused::Why("the source was replaced or truncated after the fold snapshot".to_owned()));
            }
            if !prefix_still_holds(path, &stamp).map_err(Refused::Why)? {
                return Err(Refused::Why("the source prefix changed after the fold snapshot".to_owned()));
            }
        }
    }
    Ok(Made {
        records: out,
        source: source_id,
        read_bytes: stamp.size.saturating_sub(stamp.start),
        read_lines,
        size,
        estimate: est_total,
        source_real: est.real,
        verbatim,
        walk: fold.walk,
        seal: stamp,
        tip,
        per_char,
        per_sig: est.cal.per_sig,
        window,
        withheld,
        withdrawn: tombstoned.map,
        audit,
    })
}

pub fn source_session(recs: &[Record]) -> Option<String> {
    recs.iter()
        .find_map(|(_, d)| d.get("sessionId").and_then(Value::as_str))
        .map(str::to_owned)
}

/// The front's pid, as the fold runner names it to its child (crate::foldjob::run_child): the child dies with it.
pub const PARENT_ENV: &str = "FLEETD_FOLD_PARENT";

pub fn child_main(args: &[String]) -> i32 {
    let bytes = match args {
        [flag, n] if flag == "--memory-bytes" => n.parse::<u64>().ok().filter(|n| *n > 0),
        _ => None,
    };
    let Some(bytes) = bytes else {
        eprintln!("usage: fleetd fold-child --memory-bytes N   (one fold job as JSON on stdin, one JSON line answered)");
        return 2;
    };
    // The runner spawns without a pre-exec hook, so the child arms its own death with the front (a fold past a reload's
    // exit tail must not outlive it). A child run by hand names no parent and is not armed.
    if let Some(parent) = std::env::var(PARENT_ENV).ok().and_then(|p| p.parse::<u32>().ok()) {
        if let Err(why) = fleetd_infra::proc::die_with_parent(parent) {
            println!("{}", serde_json::json!({"why": format!("the fold's child could not tie itself to the front: {why}"), "unfinished": true}));
            return 0;
        }
    }
    if let Err(why) = fleetd_infra::proc::limit_own_data(bytes) {
        // Unbounded is exactly the failure this process exists to prevent: refuse, never fold without the limit.
        println!("{}", serde_json::json!({"why": format!("the fold's child could not bound its memory: {why}"), "unfinished": true}));
        return 0;
    }
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    fleetd_infra::proc::lower_own_priority(10);
    match run(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("fleetd fold-child: {err}");
            1
        }
    }
}

/// The child's stdin/stdout contract (foldjob.run_child:679-717): read one JSON job, answer one JSON line. The spawn of
/// this binary, its niceness and its process group are the caller's; this is the function it runs.
pub fn run<R: Read, W: std::io::Write>(mut stdin: R, mut stdout: W) -> std::io::Result<()> {
    let mut body = String::new();
    stdin.read_to_string(&mut body)?;
    let answer = crate::foldchild::answer_for(serde_json::from_str(&body).unwrap_or(Value::Null));
    writeln!(stdout, "{answer}")
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn prefix_still_holds_refuses_fifo_and_directory() {
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-foldproc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.jsonl");
        std::fs::write(&empty, b"").unwrap();
        let stamp = Stamp::of(&empty).unwrap();
        let pipe = dir.join("pipe.jsonl");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        assert!(prefix_still_holds(&pipe, &stamp).is_err());
        assert!(prefix_still_holds(&dir, &stamp).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
