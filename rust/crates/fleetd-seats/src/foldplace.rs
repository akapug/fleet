//! Placing a fold beside its source, and proving what was placed. gen3, ported: fleetd/sessionfold.py:4712-4731 (`place`,
//! `rollback_line`), fleetd/seats/foldjob.py:571-676 (`_child`'s place branch), fleetd/seats/
//! fold_import.py:45-69 and :428-443 (`_read`, `verify_placed`), fleetd/seats/fold.py:761-790 (`_record_generated`).
//!
//! The child half ([`Place`]) runs in `fleetd fold-child` under the fold's memory bound: it writes the fold to the job's
//! work dir, has cv place it as a NEW session in the source's project folder, and re-reads what cv wrote. The front half
//! ([`certify`]) trusts none of that: it re-reads the placed file, re-checks both stamps, and only then records the way back
//! (foldresume::record_way_back) that `fleet seat fold undo` reads.
//!
//! Every placement is gen3's busy catch-up (sessionfold.py:4568-4709 `sealed_tail`, `finish_snapshot`): the seat may go on
//! writing while its fold is built, and what it appended is proved and carried in whole.

use crate::foldprocess::Made;
use crate::foldresume::{self as fr, Stamp};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// gen3 `place(timeout=300)`.
const CV_TIMEOUT: Duration = Duration::from_secs(300);

/// gen3 `statkey.identity` as the job carries it: `[dev, ino, size, mtime_ns, ctime_ns]`.
pub fn stamp_list(s: &Stamp) -> Value {
    json!([s.dev, s.ino, s.size, s.mtime_ns, s.ctime_ns])
}

fn stamp_of(v: &Value) -> Option<Stamp> {
    let a = v.as_array().filter(|a| a.len() == 5)?;
    Some(Stamp { dev: a[0].as_u64()?, ino: a[1].as_u64()?, size: a[2].as_u64()?, mtime_ns: a[3].as_i64()?, ctime_ns: a[4].as_i64()? })
}

/// gen3 sessionfold.SID: a lowercase uuid.
fn is_sid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12]) && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// gen3 `rollback_line`: how to take a placed fold back out of the store.
pub fn rollback_line(placed: &str) -> String {
    format!("mv {placed} {}.rewind.json /work/.trash/", placed.strip_suffix(".jsonl").unwrap_or(placed))
}

/// The child's half of a placing job (gen3 foldjob.spec's `work_dir`, `place_dir`, `knobs.cv_exe`, `source_stamp` and
/// `handoff_cap`, with `busy_snapshot`): every placement is gen3's same-child catch-up, the path its native folds take
/// (fold.py:925-928). The job binds the source's identity and the size it had when the verb ran; the child folds what it
/// reads as a draft, then reads what the seat appended meanwhile, proves it continues the draft's chain, and places the
/// whole of it. A seat folding itself is busy by definition: its own call is the transcript's last record.
pub struct Place {
    work_dir: PathBuf,
    place_dir: PathBuf,
    cv_exe: String,
    /// `(dev, ino, size)` of the source when the verb ran.
    bound: (u64, u64, u64),
    /// `compaction.fold_handoff_max_bytes`: the most the seat may append while the fold is built.
    cap: u64,
}

impl Place {
    /// The job's placement, None for a job that only makes (`--dry-run`), or why a placing job does not read.
    pub fn of(job: &Value) -> Result<Option<Place>, String> {
        if job.get("place").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let text = |key: &str| {
            job.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(|| format!("the placing job names no {key}"))
        };
        let bound = job.get("source_stamp").and_then(Value::as_array).filter(|a| a.len() == 3)
            .and_then(|a| Some((a[0].as_u64()?, a[1].as_u64()?, a[2].as_u64()?)))
            .ok_or("busy fold construction requires a bound source")?;
        let cap = job.get("handoff_cap").and_then(Value::as_u64).ok_or("the placing job names no handoff_cap")?;
        let cv_exe = job.pointer("/knobs/cv_exe").and_then(Value::as_str).unwrap_or_default().to_owned();
        Ok(Some(Place { work_dir: text("work_dir")?.into(), place_dir: text("place_dir")?.into(), cv_exe, bound, cap }))
    }

    /// Why the source is no longer the bound file, or is shorter than it was (foldjob.py:611-612, :627-628).
    pub fn replaced(&self, path: &str) -> Option<String> {
        match fr::transcript_stamp(path, None) {
            Ok(now) if (now.dev, now.ino) == (self.bound.0, self.bound.1) && now.size >= self.bound.2 => None,
            _ => Some("the bound source was replaced or truncated before the fold snapshot".to_owned()),
        }
    }

    /// Catch up, write, place and re-read the fold the child made: `{"report": …}`, or `{"why": "REFUSED - …"}`
    /// (foldjob.py:671-672).
    pub fn place_made(&self, path: &str, new_id: &str, made: Made) -> Value {
        match self.place(path, new_id, made) {
            Ok(report) => json!({"report": report}),
            Err(why) => json!({"why": format!("REFUSED - {why}")}),
        }
    }

    fn place(&self, path: &str, new_id: &str, made: Made) -> Result<Value, String> {
        let seal = &made.seal;
        if (seal.dev, seal.ino) != (self.bound.0, self.bound.1) || seal.size < self.bound.2 {
            return Err("the bound source was replaced or truncated before the fold snapshot".to_owned());
        }
        let (tail, final_stamp) = sealed_tail(Path::new(path), seal, self.cap)?;
        let caught = finish_snapshot(&made, tail)?;
        if (final_stamp.dev, final_stamp.ino) != (self.bound.0, self.bound.1) || final_stamp.size < seal.size {
            return Err("the bound source was replaced or truncated during fold catch-up".to_owned());
        }
        // The work file is never named by the new id: cv takes a transcript path's stem as its source id and refuses a
        // rewind whose --to equals it (sessionfold.py:4913-4914).
        let out = self.work_dir.join(format!("handoff-{new_id}.jsonl"));
        write_fold(&out, &caught.records)?;
        if self.cv_exe.is_empty() {
            return Err(format!("no cv binary to place the fold with (sessions.cv_exe); {}", crate::sessions::CV_CLAUSE));
        }
        if fr::transcript_stamp(path, None).ok() != Some(final_stamp) {
            return Err("the source moved before placing the busy fold".to_owned());
        }
        let placed = place(&self.cv_exe, &out, new_id, &self.place_dir)?;
        let rollback = rollback_line(&placed);
        let destination = fr::transcript_stamp(&placed, None).map_err(|e| format!("{}; remove it: {rollback}", fr::words(&e)))?;
        verify_placed(&placed, new_id, caught.size.harness_size, &out).map_err(|why| format!("{why}; remove it: {rollback}"))?;
        if fr::transcript_stamp(&placed, None).ok() != Some(destination) {
            return Err(format!("the destination changed after placement; remove it: {rollback}"));
        }
        if fr::transcript_stamp(path, None).ok() != Some(final_stamp) {
            return Err(format!("the source moved after placing the busy fold; remove it: {rollback}"));
        }
        let s = &caught.size;
        Ok(json!({
            "source": made.source, "new_session": new_id, "out": out.to_string_lossy(), "records": caught.records.len(),
            "estimate": caught.estimate, "source_real": made.source_real, "harness_size": s.harness_size,
            "threshold": s.threshold, "bound": s.bound, "anchor": s.anchor, "protected_tokens": s.protected_tokens,
            "verbatim": made.verbatim, "violations": [], "violation_count": 0, "history": made.walk,
            "read_lines": made.read_lines, "read_bytes": final_stamp.size, "handoff_records": caught.tail,
            "placed": placed, "rollback": rollback, "destination_stamp": stamp_list(&destination),
            "source_stamp": stamp_list(&final_stamp),
        }))
    }
}

/// gen3 `sealed_tail` (sessionfold.py:4568-4609): prove the folded prefix by its digest, read the complete records the seat
/// appended after it (at most `cap` bytes), and the file's exact stamp at that read.
fn sealed_tail(path: &Path, seal: &crate::foldprocess::Stamp, cap: u64) -> Result<(Vec<Value>, Stamp), String> {
    use std::io::Read;
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    let stamp = Stamp::of(&meta);
    if !meta.file_type().is_file() || (stamp.dev, stamp.ino) != (seal.dev, seal.ino) || stamp.size < seal.size {
        return Err("the source was replaced or truncated after the fold snapshot".to_owned());
    }
    let size = stamp.size - seal.size;
    if size > cap {
        return Err("the appended transcript exceeds the fold handoff bound".to_owned());
    }
    let (digest, read) = crate::foldprocess::digest_prefix(&file, seal.size).map_err(|e| format!("{}: {e}", path.display()))?;
    if read != seal.size {
        return Err("the fold source was truncated during handoff".to_owned());
    }
    if digest != seal.sha256 {
        return Err("the source prefix changed after the fold snapshot".to_owned());
    }
    let mut tail = Vec::with_capacity(size as usize);
    (&file).take(size).read_to_end(&mut tail).map_err(|e| format!("{}: {e}", path.display()))?;
    let after = file.metadata().ok().map(|m| Stamp::of(&m));
    let now = std::fs::symlink_metadata(path).ok().map(|m| Stamp::of(&m));
    if tail.len() as u64 != size || after != Some(stamp) || now != Some(stamp) {
        return Err("the source moved while reading the fold handoff".to_owned());
    }
    if !tail.is_empty() && tail.last() != Some(&b'\n') {
        return Err("the handoff ends in an incomplete transcript record".to_owned());
    }
    let mut records = Vec::new();
    for line in tail.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let d: Value = serde_json::from_slice(line).map_err(|_| "the handoff contains malformed transcript JSON".to_owned())?;
        if !d.is_object() || d.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            return Err("the handoff crosses a compaction boundary or contains a non-record".to_owned());
        }
        records.push(d);
    }
    Ok((records, stamp))
}

/// What a caught-up fold is: its records, its size, its priced estimate, and how many records the seat appended.
struct Caught {
    records: Vec<Value>,
    size: crate::fold::SizeReading,
    estimate: i64,
    tail: usize,
}

fn uses(d: &Value) -> BTreeSet<String> {
    blocks(d, "assistant", "tool_use", "id")
}

fn results(d: &Value) -> BTreeSet<String> {
    blocks(d, "user", "tool_result", "tool_use_id")
}

fn blocks(d: &Value, kind: &str, block: &str, key: &str) -> BTreeSet<String> {
    if d.get("type").and_then(Value::as_str) != Some(kind) {
        return BTreeSet::new();
    }
    crate::fold::content(d).and_then(Value::as_array).into_iter().flatten()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some(block))
        .map(|b| b.get(key).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).unwrap_or_default())
        .collect()
}

/// gen3 `_unfire_carried` (sessionfold.py:3196-3222): a CronDelete or a one-shot's fire in the tail spends the task the
/// draft's carry attachment still lists.
fn unfire_carried(records: &mut [Value], tail: &[Value]) {
    let (mut deleted, mut fired) = (BTreeSet::new(), BTreeSet::new());
    for d in tail {
        for b in crate::fold::content(d).and_then(Value::as_array).into_iter().flatten() {
            if b.get("type").and_then(Value::as_str) == Some("tool_use") && b.get("name").and_then(Value::as_str) == Some("CronDelete") {
                if let Some(id) = b.pointer("/input/id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    deleted.insert(id.to_owned());
                }
            }
        }
        let kind = d.get("type").and_then(Value::as_str);
        if kind == Some("system") && d.get("subtype").and_then(Value::as_str) == Some("scheduled_task_fire") {
            if let Some(id) = d.get("taskId").and_then(Value::as_str) {
                fired.insert(id.to_owned());
            }
        } else if kind == Some("user") && d.get("turnOrigin").and_then(Value::as_str) == Some("scheduled") {
            if let Some(id) = d.get("scheduledTaskId").and_then(Value::as_str) {
                fired.insert(id.to_owned());
            }
        }
    }
    if deleted.is_empty() && fired.is_empty() {
        return;
    }
    for d in records.iter_mut() {
        if d.get("type").and_then(Value::as_str) != Some("attachment") {
            continue;
        }
        let Some(a) = d.get_mut("attachment").and_then(Value::as_object_mut) else { continue };
        if a.get("type").and_then(Value::as_str) != Some("session_cron_carry") {
            continue;
        }
        if let Some(Value::Array(tasks)) = a.get_mut("tasks") {
            tasks.retain(|t| {
                let id = t.get("id").and_then(Value::as_str).unwrap_or_default();
                !(deleted.contains(id) || (fired.contains(id) && t.get("recurring") == Some(&Value::Bool(false))))
            });
        }
    }
}

/// gen3 `finish_snapshot` (sessionfold.py:4612-4709), for gen5's legacy fold (no REPL block and no mode row to carry):
/// join the proved tail to the draft, before its notice. Every appended record must continue the draft's chain from the
/// source's last record, bind each tool call and result exactly once, and belong to the source session; the result is
/// paired (an open call stays open: the seat's own call is still running), stamped with the draft's size plus the tail's
/// price, proved by its own shape, and bounded.
fn finish_snapshot(made: &Made, tail: Vec<Value>) -> Result<Caught, String> {
    let (prefix, note) = match made.records.split_last() {
        Some((note, prefix)) if note.get("uuid").is_some() && note.pointer("/message/content").and_then(Value::as_str).is_some_and(|c| c.starts_with("[fleet fold ")) => {
            (prefix.to_vec(), note.clone())
        }
        _ => return Err("the private fold draft lost its notice".to_owned()),
    };
    let source = made.source.as_str();
    let mut seen: BTreeSet<String> = prefix.iter().chain([&note]).filter_map(|d| d.get("uuid").and_then(Value::as_str)).map(str::to_owned).collect();
    let mut parent = made.tip.clone();
    let mut call_of: BTreeMap<String, Option<String>> = BTreeMap::new();
    for d in &prefix {
        for t in uses(d) {
            call_of.insert(t, d.get("uuid").and_then(Value::as_str).map(str::to_owned));
        }
    }
    let answered: BTreeSet<String> = prefix.iter().flat_map(results).collect();
    let mut pending: BTreeSet<String> = call_of.keys().filter(|t| !answered.contains(*t)).cloned().collect();
    for d in &tail {
        let uid = d.get("uuid").and_then(Value::as_str);
        let linked = d.get("parentUuid").and_then(Value::as_str);
        let (got, calls) = (results(d), uses(d));
        let kind = d.get("type").and_then(Value::as_str).unwrap_or_default();
        if matches!(kind, "user" | "assistant" | "attachment" | "system") && uid.is_none() {
            return Err("an appended message has no UUID".to_owned());
        }
        if crate::fold::goal_evidence(d) && !crate::fold::owned_goal(d, Some(source)) {
            return Err("the appended goal evidence does not belong to the snapshot's session".to_owned());
        }
        if kind == "repl-mode" {
            return Err("the harness mode changed after the fold snapshot".to_owned());
        }
        if !got.is_subset(&pending) || calls.iter().any(|t| call_of.contains_key(t)) {
            return Err("a tool result or call in the handoff does not bind exactly once".to_owned());
        }
        if let Some(uid) = uid {
            // Parallel tools can write results pointing at their call rather than at a sibling result.
            let tool_parent = !got.is_empty() && got.iter().all(|t| call_of.get(t).cloned().flatten().as_deref() == linked);
            let same_session = d.get("sessionId").and_then(Value::as_str).unwrap_or(source) == source;
            if uid.is_empty() || seen.contains(uid) || !(linked == parent.as_deref() || tool_parent)
                || crate::pytext::py_truthy(d.get("isSidechain")) || !same_session
            {
                return Err("the appended transcript is not a continuation of the snapshot".to_owned());
            }
            seen.insert(uid.to_owned());
            parent = Some(uid.to_owned());
        }
        for t in &calls {
            call_of.insert(t.clone(), uid.map(str::to_owned));
        }
        pending.extend(calls);
        pending.retain(|t| !got.contains(t));
    }
    let mut joined = prefix;
    joined.extend(tail.iter().cloned());
    unfire_carried(&mut joined, &tail);
    let stamp_at = note.get("timestamp").and_then(Value::as_str).unwrap_or_default().to_owned();
    let (paired, _, _) = crate::fold::paired(&joined, &stamp_at, false, &crate::fold::uuid4);
    let mut records = crate::fold::linear(&[paired, vec![note]].concat(), source);
    let chars: usize = tail.iter().map(crate::fold::sent_chars).sum();
    let sigs: usize = tail.iter().map(crate::fold::signature_chars).sum();
    let delta = made.per_char.max(1.0 / 3.0) * chars as f64 + made.per_sig * sigs as f64;
    if !delta.is_finite() {
        return Err("catch-up fold size delta is non-finite".to_owned());
    }
    let base = made.size.harness_size;
    if base <= 0 {
        return Err(format!("catch-up fold requires a positive integer draft harness_size, got {base}"));
    }
    let estimate = base.saturating_add(delta.ceil() as i64);
    if records.iter().any(|d| matches!(crate::fold::counted_usage(d, true), Ok(Some(_)))) {
        crate::fold::set_usage(&mut records, estimate, crate::fold::MAKE_WINDOW, 93.0, 20_000, &crate::fold::uuid4).map_err(|e| e.to_string())?;
    }
    let bad = crate::foldverify::shape(&records, false);
    if !bad.is_empty() {
        return Err(format!("the busy fold tail does not complete a resumable transcript: {:?}", &bad[..bad.len().min(5)]));
    }
    let size = match crate::fold::check_bound(&records, made.per_char, made.size.bound).map_err(|e| e.to_string())? {
        crate::fold::Bound::Within(reading) => reading,
        crate::fold::Bound::Over(_, reading) => {
            return Err(format!("the finished busy fold reads {} tokens, over its {} bound", reading.harness_size, reading.bound.min(reading.threshold)));
        }
    };
    Ok(Caught { records, size, estimate, tail: tail.len() })
}

/// The fold as JSONL, written whole and private (gen3 `pk.atomic_write(out_path, text, mode=0o600)`), its folder made 0700.
pub(crate) fn write_fold(out: &Path, records: &[Value]) -> Result<(), String> {
    let dir = out.parent().ok_or("the fold's work file has no folder")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let text: String = records.iter().map(|d| format!("{d}\n")).collect();
    fleetd_infra::fs::replace_atomic(out, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", out.display()))
}

/// gen3 `place`: `cv rewind <fold> --full --thinking native --to <new> --out <project_dir> --json` writes the fold as a NEW
/// session beside the source (and its `.rewind.json` provenance); nothing here writes in the session store. The placed path.
pub fn place(cv_exe: &str, fold: &Path, new_id: &str, project_dir: &Path) -> Result<String, String> {
    let valid_id = !new_id.is_empty()
        && !matches!(new_id, "." | "..")
        && !new_id.starts_with('-')
        && !new_id.bytes().any(|b| b == b'/' || b == b'\\' || b == 0 || b.is_ascii_control());
    if !valid_id {
        return Err(format!("cv rewind: invalid session id {new_id:?}"));
    }
    let fold_str = fold.to_string_lossy();
    if fold_str.starts_with('-') || fold_str.contains('\0') {
        return Err(format!("cv rewind: invalid fold path {}", fold.display()));
    }
    let mut cmd = std::process::Command::new(cv_exe);
    cmd.arg("rewind").arg(fold).args(["--full", "--thinking", "native", "--to", new_id, "--out"]).arg(project_dir).arg("--json");
    let got = fleetd_infra::child::bounded(&mut cmd, None, CV_TIMEOUT).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("cv rewind: {}", crate::sessions::CV_CLAUSE),
        _ => format!("cv rewind: {e}"),
    })?;
    if !got.finished() {
        return Err(format!("cv rewind did not finish inside {} s", CV_TIMEOUT.as_secs()));
    }
    if !got.ok() {
        let err = got.err_text();
        let last = err.trim().lines().last().unwrap_or("no stderr").to_owned();
        return Err(format!("cv rewind exited {}: {last}", got.code().map_or("by a signal".to_owned(), |c| c.to_string())));
    }
    let placed = project_dir.join(format!("{new_id}.jsonl"));
    if !placed.is_file() {
        return Err(format!("cv rewind reported success but {} is absent", placed.display()));
    }
    Ok(placed.to_string_lossy().into_owned())
}

/// gen3 fold_import `_read`: every row of a regular local file, each a JSON object, the file unchanged while it was read.
fn read_rows(path: &Path, label: &str) -> Result<Vec<(i64, Value)>, String> {
    let unreadable = || format!("{label} is not a readable regular local file");
    // gen3 `os.open(path, O_RDONLY | O_NONBLOCK | O_NOFOLLOW)` and `S_ISREG(fstat)`.
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(|_| unreadable())?;
    let meta = file.metadata().map_err(|_| unreadable())?;
    if !meta.file_type().is_file() {
        return Err(unreadable());
    }
    let before = Stamp::of(&meta);
    let mut reader = BufReader::new(&file);
    let (mut rows, mut line, mut n) = (Vec::new(), Vec::new(), 0i64);
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(|_| unreadable())? == 0 {
            break;
        }
        n += 1;
        match serde_json::from_slice::<Value>(&line) {
            Ok(d) if d.is_object() => rows.push((n, d)),
            _ => return Err(format!("{label} has malformed JSONL at line {n}")),
        }
    }
    if Stamp::of(&file.metadata().map_err(|_| unreadable())?) != before {
        return Err(format!("{label} changed while being read; retry on a stable file"));
    }
    if rows.is_empty() {
        return Err(format!("{label} is empty"));
    }
    Ok(rows)
}

/// gen3 `_restamp`: the only change cv may make, its top-level session id.
fn restamp(d: &Value, new_id: &str) -> Value {
    let mut d = d.clone();
    if let Some(o) = d.as_object_mut() {
        o.insert("sessionId".into(), Value::from(new_id));
        if o.contains_key("session_id") {
            o.insert("session_id".into(), Value::from(new_id));
        }
    }
    d
}

/// gen3 `verify_placed`: re-read both files; only cv's top-level session id restamp may differ, and the placed fold reads
/// the size that was checked.
pub fn verify_placed(placed: &str, new_id: &str, checked_size: i64, prepared: &Path) -> Result<(), String> {
    let placed_rows = read_rows(Path::new(placed), "placed fold")?;
    let prepared_rows = read_rows(prepared, "prepared fold")?;
    let wrong_id = |d: &Value| {
        d.get("sessionId").and_then(Value::as_str) != Some(new_id) || d.get("session_id").is_some_and(|s| s.as_str() != Some(new_id))
    };
    if placed_rows.iter().any(|(_, d)| wrong_id(d)) {
        return Err("placed fold has an incorrect session ID".to_owned());
    }
    let same = placed_rows.len() == prepared_rows.len()
        && placed_rows.iter().zip(&prepared_rows).all(|((_, actual), (_, wanted))| *actual == restamp(wanted, new_id));
    if !same {
        return Err("placed fold content differs from the prepared fold".to_owned());
    }
    let (size, _, _) = crate::fold::harness_size(&placed_rows, crate::fold::MAKE_WINDOW, 93.0, 20_000, None, false)
        .map_err(|_| "supplied fold has malformed transcript size fields".to_owned())?;
    if size != checked_size {
        return Err(format!("placed fold reads {size} tokens; checked fold read {checked_size}"));
    }
    Ok(())
}

/// The front's half (gen3 fold.py:761-790 `_record_generated` with `catch_up`): the child's final stamp must be the bound
/// file at least as long as it was; then prove the report binds this seat's source and project, re-read the placed fold
/// against the one that was checked, re-check both stamps, and record the way back. Answers why not, and records nothing
/// then.
pub fn certify(global: &Path, seat: &str, target: &fr::Target, bound: &Stamp, report: &Value) -> Result<(), String> {
    let incomplete = || "the placed fold does not prove a complete copy of the source".to_owned();
    let stamp = &report.get("source_stamp").and_then(stamp_of).ok_or_else(incomplete)?;
    if (stamp.dev, stamp.ino) != (bound.dev, bound.ino) || stamp.size < bound.size {
        return Err(incomplete());
    }
    let field = |key: &str| report.get(key).and_then(Value::as_str);
    let new = field("new_session").filter(|n| is_sid(n) && *n != target.session).ok_or_else(incomplete)?;
    if field("source") != Some(target.session.as_str()) || report.get("read_bytes").and_then(Value::as_u64) != Some(stamp.size) {
        return Err(incomplete());
    }
    let placed = fr::project_transcript(&target.project, &target.home, new).map_err(|e| fr::words(&e))?;
    if field("placed") != Some(placed.as_str()) {
        return Err("the placed fold does not bind the source project".to_owned());
    }
    let size = report.get("harness_size").and_then(Value::as_i64).ok_or_else(incomplete)?;
    let out = field("out").ok_or_else(incomplete)?;
    let destination = fr::transcript_stamp(&placed, None).map_err(|e| fr::words(&e))?;
    verify_placed(&placed, new, size, Path::new(out))?;
    if fr::transcript_stamp(&placed, None).ok() != Some(destination) {
        return Err("the placed fold changed during verification".to_owned());
    }
    if fr::transcript_stamp(&target.source, None).ok().as_ref() != Some(stamp) {
        return Err("the source transcript advanced after the read; build a fresh fold".to_owned());
    }
    fr::record_way_back(global, seat, target, new, Some(size)).map_err(|e| fr::words(&e))
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn place_refuses_path_traversal_and_cli_option_injection() {
        let dir = std::env::temp_dir().join(format!("g5-w2-foldplace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let victim = dir.join("evil.jsonl");
        std::fs::write(&victim, "{}\n").unwrap();
        let fold = dir.join("draft.jsonl");
        std::fs::write(&fold, "{}\n").unwrap();

        assert!(place("/bin/true", &fold, "../evil", &project).is_err());
        assert!(place("/bin/true", &fold, "--flag", &project).is_err());
        assert!(place("/bin/true", Path::new("-flag"), "valid-id", &project).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_snapshot_handles_i64_max_harness_size_without_overflow_panic() {
        let note = json!({
            "type": "user",
            "uuid": "n1",
            "sessionId": "src-1",
            "timestamp": "2026-12-10T00:00:00.000Z",
            "message": {"role": "user", "content": "[fleet fold note]"}
        });
        let made = Made {
            records: vec![note],
            source: "src-1".into(),
            read_bytes: 10,
            read_lines: 1,
            size: crate::fold::SizeReading {
                harness_size: i64::MAX,
                threshold: 400_000,
                anchor: "test".into(),
                bound: 400_000,
                protected_tokens: 0,
            },
            estimate: i64::MAX,
            source_real: 100,
            verbatim: crate::foldverify::Counts { human: 0, midturn: 0, assistant_text: 0, notes: 1 },
            walk: json!({}),
            seal: crate::foldprocess::Stamp { dev: 1, ino: 1, size: 10, sha256: "00".into() },
            tip: None,
            per_char: 1.0,
            per_sig: 0.0,
        };
        let tail = vec![json!({
            "type": "user",
            "uuid": "u2",
            "parentUuid": null,
            "sessionId": "src-1",
            "message": {"role": "user", "content": "hello world"}
        })];
        let _ = finish_snapshot(&made, tail);
    }
}
