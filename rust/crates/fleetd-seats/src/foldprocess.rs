//! The fold **child's process half**: gen3 `sessionfold.load` / `snapshot` / the source stamp, and `foldjob.run_child`'s
//! placement side, on top of [`crate::foldchild::compose`].
//!
//! gen3 `fleetd/sessionfold.py`:
//! * `load` (:206) — every parseable line as `(line number, record)`; a line that does not parse is skipped, never fatal.
//! * `_source_session` (:361) — the session id the records carry.
//! * `snapshot` (:4510) and `sealed_tail` (:4568) — the file's own seal `(dev, ino, size)` and the tail read against it.
//! * `foldjob.run_child` (:679) — the child is a fresh process that reads a job off stdin and answers one JSON line.
//!
//! * `make`'s size tail (:4455-4466, :4493-4501) — the notice's own size added to the estimate, the usage stamped onto the
//!   written chain (`set_usage`), and the bound check ([`crate::fold::check_bound`]): a fold that reads at or over
//!   `min(bound, threshold)` is refused [`Refused::OverBound`] with gen3's numbers, and nothing is answered as made.
//!
//! This module is the part a fold runs through before and around [`crate::foldnotice`]'s body: read, stamp, compose, check
//! the bound, place.
//! The notice body and the composition are [`crate::foldnotice`] and [`crate::foldchild`]; the interpreter spawn itself is
//! [`run`], which answers the child's contract (one JSON line on stdout) so a caller can pipe a job to it.

use serde_json::Value;
use std::io::Read;
use std::path::Path;

/// One record as read: its 1-based line number and its parsed value (sessionfold.py:206 `load`).
pub type Record = (i64, Value);

/// Every parseable line of `path`, as `(line number, record)`; a line that does not parse is skipped (sessionfold.py:206).
/// Read as a stream ([`snapshot`]): the file's bytes are never held whole.
pub fn load(path: &Path) -> Result<Vec<Record>, String> {
    snapshot(path).map(|(recs, _)| recs)
}

/// The bytes one read of the source holds at a time: the reader's buffer, never the file.
const READ_CHUNK: usize = 1 << 20;

/// ONE PASS over the source (gen3 sessionfold.py:4510 `snapshot`, after 5915cee801 "reads its source once"): every
/// complete line up to the size the file had when it opened, parsed as it is read, its bytes hashed as they pass, so the
/// seal covers exactly the bytes the records came from. A last line still being written (no newline yet) is not read and
/// not sealed. The file's bytes are never held whole: 12-08 the front read a 1.7 GB transcript three times over (two
/// whole-file seals and a whole-file load) beside its records and their clones, and the kernel OOM-killed the unit.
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
    Ok((out, Stamp { dev: meta.dev(), ino: meta.ino(), size: read, sha256: digest.hexdigest() }))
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

/// The file's own seal: `(dev, ino, size)` AND a SHA-256 of the bytes up to `size` (gen3 sessionfold.py:4510-4530 and
/// :4587-4595 `sealed_tail`). The identity triple alone cannot see a same-inode rewrite at the same length, so the digest
/// covers the source BYTES: a file changed in place under the fold refuses with gen3's own words. A stamp that cannot be
/// taken is a refusal, never a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// SHA-256 (hex) of the first `size` bytes: the prefix proof gen3 keeps in `seal["sha256"]`.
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
        Ok(Stamp { dev, ino, size, sha256 })
    }

    /// The same seal carried forward: true while it is the same file, at least as long, AND its first `self.size` bytes
    /// still hash to `self.sha256` (gen3 :4590-4595). A same-inode rewrite at equal length fails the digest.
    pub fn still_holds(&self, now: &Stamp) -> bool {
        self.dev == now.dev && self.ino == now.ino && now.size >= self.size && self.sha256 == now.sha256
    }
}

/// The prefix proof for a file that has GROWN since its seal: hash only the sealed prefix and compare, which is what gen3's
/// `sealed_tail` does before it appends the new tail. A seal that cannot read its prefix is a refusal.
pub fn prefix_still_holds(path: &Path, seal: &Stamp) -> Result<bool, String> {
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file; a fold binds a file, not a link or a device", path.display()));
    }
    let (sha256, read) = digest_prefix(file, seal.size).map_err(|e| format!("{}: {e}", path.display()))?;
    if read != seal.size {
        return Err("the fold source was truncated during handoff".to_owned());
    }
    Ok(sha256 == seal.sha256)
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

/// A refused fold: the child's `{why}` answer (foldjob.run_child returns it rather than raising across the pipe), or
/// gen3's `OverBound` (`{why, over_bound}`, foldjob.py:669-670): every word kept, but the fold reads at or over its bound.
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

/// What the child made: the fold's records and what gen3's `make` report says about them (sessionfold.py:4472-4480).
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
    /// The fold's walk (`history` in gen3's report).
    pub walk: Value,
    /// The seal of exactly the bytes folded, and the uuid of the source chain's last record: a busy fold's catch-up proves
    /// its appended tail against both (gen3 `snapshot_seal`'s offset, sha256 and tip).
    pub seal: Stamp,
    pub tip: Option<String>,
    /// The fold's rate per sent and per signature character (gen3 `calibration`), which prices a caught-up tail.
    pub per_char: f64,
    pub per_sig: f64,
}

/// Read the source and every record in it, then fold, pair, compose a notice onto the chain, prove it, and bound it — gen3
/// `make` (sessionfold.py:4400-4505) for the legacy fold, the child's main path once the source stamp holds.
///
/// `carried` is the seat's carried seed; it is passed straight through to [`crate::foldchild::compose`], which is where it
/// lands on the notice. `bound` is the fold's bound in tokens (`compaction.fold_bound_tokens`, gen3 `make(bound=)`): a
/// fold the harness would read at or over `min(bound, threshold)` is [`Refused::OverBound`]; a fold the verbatim proof
/// (crate::foldverify) faults is refused with gen3's numbers and its violations, first.
pub fn fold_source(
    path: &Path,
    carried: Option<String>,
    mut inputs: crate::foldnotice::Inputs,
    new_id: &str,
    made_at: &str,
    bound: i64,
    draft: bool,
) -> Result<Made, Refused> {
    // gen3 make() checks the bound's own contract before it folds anything (`fold_target`, sessionfold.py:4425).
    crate::fold::fold_target(None, bound).map_err(|e| Refused::Why(e.to_string()))?;
    // ONE read of the source: the records and the seal of exactly the bytes they came from.
    let (recs, stamp) = snapshot(path).map_err(Refused::Why)?;
    if recs.is_empty() {
        // gen3: "the session is empty". A file with no parseable record is the same answer, not a different failure.
        return Err(Refused::Why("the session is empty".to_owned()));
    }
    let read_lines = recs.last().map(|(line, _)| *line).unwrap_or(0);
    let tip = crate::fold::chain(&recs).last().and_then(|(_, d)| d.get("uuid")).and_then(Value::as_str).map(str::to_owned);
    let source_id =
        source_session(&recs).ok_or_else(|| Refused::Why("the session names no source session id".to_owned()))?;
    // The source's half of the size estimate is read BEFORE the fold, which moves the records it keeps out of the source
    // (fold::history_take): the fold holds the session once. Its refusal still answers where the estimate stood, after
    // the fold's own.
    let source = crate::fold::source_size(&recs, 200_000.0, 93.0, 20_000);
    let mut fold = crate::fold::Fold::new(recs, source_id.clone());
    let folded = match fold.run().map_err(|e| Refused::Why(format!("the fold: {e}")))? {
        // gen3 make(): interrupted turns move after their results and a call left open is closed (`paired`, :4436), with
        // the fold's own clock on any record it adds.
        crate::fold::FoldAnswer::Folded(recs) => {
            let (recs, moved, closed) = crate::fold::paired(&recs, &made_at.replace('Z', ".000Z"), !draft, &crate::fold::uuid4);
            if let Value::Object(walk) = &mut fold.walk {
                walk.insert("moved_after_results".into(), Value::from(moved));
                walk.insert("open_calls_closed".into(), Value::from(closed));
            }
            crate::fold::FoldAnswer::Folded(recs)
        }
        other => other,
    };
    // gen3 `notice(fold, ...)` reads these off the fold it just ran (sessionfold.py:4244-4320); the job cannot know them
    // before the child folds, so the fold's own values win over whatever the job carried.
    inputs.src = fold.src.clone();
    inputs.cut = fold.cut.clone();
    inputs.stats = fold.stats.clone();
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
    // THE SIZE LINE COMES FROM THE FOLD (gen3 make()'s `estimate(...)` before `notice`): the job cannot know the source's
    // real size or the fold's own chars before the fold runs, and a Size line of zeros is a claim, not a reading.
    let folded_records: &[Value] = match &folded {
        crate::fold::FoldAnswer::Folded(recs) => recs,
        _ => &[],
    };
    let est = source
        .and_then(|source| crate::fold::estimate_from(&source, folded_records, None))
        .map_err(|e| Refused::Why(format!("the fold's size estimate: {e}")))?;
    // gen3 `_validate_calibration(cal)` reads `cal["per_char"]`, which `estimate` rounds to 4 places (sessionfold.py:4097).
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
    // make()'s size tail (sessionfold.py:4455-4463): the notice's own chars at the fold's rate join the estimate, and the
    // chain is stamped so the harness reads that estimate for the whole of it. A fold with no counted usage anywhere has no
    // anchor to stamp (gen3 `set_usage` refuses it); its harness reading is then its chars alone, which is what a resume of
    // it reads, so the bound below still holds it.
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
    // THE PROOF (sessionfold.py:4465): the sealed source re-read one record at a time against the fold.
    let walked = crate::foldverify::Walked {
        source_id: &source_id,
        hist_ids: &fold.hist_ids,
        dropped: &fold.dropped,
        narrated: &fold.narrated,
        summaries_dropped: fold.drop_summaries,
        draft,
    };
    let (verbatim, bad) = crate::foldverify::verify(path, stamp.size, &out, &walked).map_err(Refused::Why)?;
    // THE BOUND (sessionfold.py:4493-4501): a fold the proof faults, or that reads at or over min(bound, threshold), is
    // refused with its numbers, and nothing is answered as made. A violation refuses first.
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
    // The seal re-check gen3 keeps after the fold (:4587-4595), every read a stream: the SAME file at the same length holds
    // its whole digest (`still_holds`); one that GREW holds its sealed prefix (an append is fine, a rewrite in place is not).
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
    Ok(Made {
        records: out,
        source: source_id,
        read_bytes: stamp.size,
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
    })
}

/// The session id the records carry: the first record that names one (sessionfold.py:361 `_source_session`).
pub fn source_session(recs: &[Record]) -> Option<String> {
    recs.iter()
        .find_map(|(_, d)| d.get("sessionId").and_then(Value::as_str))
        .map(str::to_owned)
}

/// The front's pid, as the fold runner names it to its child (crate::foldjob::run_child): the child dies with it.
pub const PARENT_ENV: &str = "FLEETD_FOLD_PARENT";

/// `fleetd fold-child --memory-bytes N`: the fold's own process (gen3 foldjob.py `run_child` runs `python -m
/// fleetd.seats.foldjob`, niced, in its own process group). Before it reads its job it bounds its own data to N bytes
/// (`compaction.fold_child_memory_bytes`, which [`crate::foldjob`] passes): a fold that needs more fails ITS allocation and
/// ends, so the kernel's OOM killer never reaches the front's unit (OOMPolicy=stop ends the whole unit for any one kill,
/// 12-08 22:08Z). It also makes itself the first the OOM killer takes and yields the CPU (nice 10). Exit 0 with one JSON
/// line on stdout ([`run`]); 2 for words it does not take.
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
