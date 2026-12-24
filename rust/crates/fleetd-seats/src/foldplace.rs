//! Placing a fold beside its source, and proving what was placed.
//!
//! The child half ([`Place`]) runs in `fleetd fold-child` under the fold's memory bound: it writes the fold to the job's
//! work dir, has cv place it as a NEW session in the source's project folder, and re-reads what cv wrote. The front half
//! ([`certify`]) trusts none of that: it re-reads the placed file, re-checks both stamps, and only then records the way back
//! (foldresume::record_way_back) that `fleet seat fold undo` reads.

use crate::foldprocess::Made;
use crate::foldresume::{self as fr, Stamp};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Disposable dot-hidden staging directory inside the target project folder; always cleaned up on drop.
struct StageDir(PathBuf);

impl StageDir {
    fn create_in(project_dir: &Path, new_id: &str) -> Result<Self, String> {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = project_dir.join(format!(".fold-stage-{new_id}-{}-{seq}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("create fold staging dir {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn valid_session_id_arg(new_id: &str) -> bool {
    !new_id.is_empty()
        && !matches!(new_id, "." | "..")
        && !new_id.starts_with('-')
        && !new_id.bytes().any(|b| b == b'/' || b == b'\\' || b == 0 || b.is_ascii_control())
}

fn sync_file(path: &Path) -> Result<(), String> {
    let fh = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), false)
        .map_err(|e| format!("sync {}: {e}", path.display()))?;
    fh.sync_all().map_err(|e| format!("sync {}: {e}", path.display()))
}

/// Validate a staged `cv rewind` provenance sidecar before publication: must be a regular local JSON
/// object naming matching `new_id`, matching `source.session_id` (when present), and a readable line
/// count equal to `expected_lines`.
fn verify_staged_sidecar(path: &Path, new_id: &str, source_id: &str, expected_lines: usize) -> Result<(), String> {
    let bytes = fleetd_infra::fs::read_regular(path)
        .map_err(|e| format!("staged provenance sidecar {} is unreadable: {e}", path.display()))?;
    let doc: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("staged provenance sidecar {} has malformed JSON: {e}", path.display()))?;
    let obj = doc.as_object().ok_or_else(|| "staged provenance sidecar is not a JSON object".to_owned())?;
    if let Some(id) = obj.get("new_id") {
        if id.as_str() != Some(new_id) {
            return Err(format!("staged provenance sidecar new_id does not match {new_id}"));
        }
    }
    if let Some(src) = doc.pointer("/source/session_id") {
        if src.as_str() != Some(source_id) {
            return Err(format!("staged provenance sidecar source.session_id does not match {source_id}"));
        }
    }
    let lines = ["lines_written", "end_line"].iter().find_map(|k| obj.get(*k).and_then(Value::as_i64));
    if lines != Some(expected_lines as i64) {
        return Err(format!(
            "staged provenance sidecar line count {:?} does not match prepared fold ({expected_lines})",
            lines
        ));
    }
    Ok(())
}

/// Crash-safe, collision-free, ancestry-first two-file publication on the same filesystem:
/// 1. `fsync` staged sidecar (if present), atomically `hard_link` it into `final_sidecar`, `fsync` parent dir.
/// 2. `fsync` staged transcript, atomically `hard_link` it into `final_jsonl` (rolling back `final_sidecar` on
///    failure), `fsync` parent dir.
///
/// Because `.rewind.json` becomes durable before `.jsonl` is linked, a crash never strands a discoverable
/// `.jsonl` without its provenance sidecar, and `hard_link` atomically refuses destination collisions.
fn publish_staged(
    staged_jsonl: &Path,
    staged_sidecar: Option<&Path>,
    final_jsonl: &Path,
    final_sidecar: &Path,
    place_dir: &Path,
) -> Result<(), String> {
    let mut linked_sidecar = false;
    if let Some(side) = staged_sidecar {
        sync_file(side)?;
        std::fs::hard_link(side, final_sidecar)
            .map_err(|e| format!("publish provenance sidecar {}: {e}", final_sidecar.display()))?;
        linked_sidecar = true;
        fleetd_infra::fs::sync_dir(place_dir)
            .map_err(|e| format!("sync {}: {e}", place_dir.display()))?;
    }
    sync_file(staged_jsonl)?;
    if let Err(e) = std::fs::hard_link(staged_jsonl, final_jsonl) {
        if linked_sidecar {
            let _ = std::fs::remove_file(final_sidecar);
            let _ = fleetd_infra::fs::sync_dir(place_dir);
        }
        return Err(format!("publish placed fold {}: {e}", final_jsonl.display()));
    }
    fleetd_infra::fs::sync_dir(place_dir)
        .map_err(|e| format!("sync {}: {e}", place_dir.display()))?;
    Ok(())
}

const CV_TIMEOUT: Duration = Duration::from_secs(300);

pub fn stamp_list(s: &Stamp) -> Value {
    json!([s.dev, s.ino, s.size, s.mtime_ns, s.ctime_ns])
}

fn stamp_of(v: &Value) -> Option<Stamp> {
    let a = v.as_array().filter(|a| a.len() == 5)?;
    Some(Stamp { dev: a[0].as_u64()?, ino: a[1].as_u64()?, size: a[2].as_u64()?, mtime_ns: a[3].as_i64()?, ctime_ns: a[4].as_i64()? })
}

fn is_sid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12]) && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

pub fn rollback_line(placed: &str) -> String {
    format!("mv {placed} {}.rewind.json /work/.trash/", placed.strip_suffix(".jsonl").unwrap_or(placed))
}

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

    pub fn replaced(&self, path: &str) -> Option<String> {
        match fr::transcript_stamp(path, None) {
            Ok(now) if (now.dev, now.ino) == (self.bound.0, self.bound.1) && now.size >= self.bound.2 => None,
            _ => Some("the bound source was replaced or truncated before the fold snapshot".to_owned()),
        }
    }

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
        let out = self.work_dir.join(format!("handoff-{new_id}.jsonl"));
        write_fold(&out, &caught.records)?;
        if self.cv_exe.is_empty() {
            return Err(format!("no cv binary to place the fold with (sessions.cv_exe); {}", crate::sessions::CV_CLAUSE));
        }
        if !valid_session_id_arg(new_id) {
            return Err(format!("cv rewind: invalid session id {new_id:?}"));
        }
        let final_jsonl = self.place_dir.join(format!("{new_id}.jsonl"));
        let final_sidecar = self.place_dir.join(format!("{new_id}.rewind.json"));
        if std::fs::symlink_metadata(&final_jsonl).is_ok() || std::fs::symlink_metadata(&final_sidecar).is_ok() {
            return Err(format!("refusing to overwrite existing fold destination for session {new_id}"));
        }
        if fr::transcript_stamp(path, None).ok() != Some(final_stamp) {
            return Err("the source moved before placing the busy fold".to_owned());
        }
        let stage = StageDir::create_in(&self.place_dir, new_id)?;
        let staged_jsonl_str = place(&self.cv_exe, &out, new_id, &stage.0)?;
        let staged_jsonl = PathBuf::from(&staged_jsonl_str);
        verify_placed(&staged_jsonl_str, new_id, caught.size.harness_size, &out)?;
        let staged_sidecar_path = stage.0.join(format!("{new_id}.rewind.json"));
        let staged_sidecar = if std::fs::symlink_metadata(&staged_sidecar_path).is_ok() {
            verify_staged_sidecar(&staged_sidecar_path, new_id, &made.source, caught.records.len())?;
            Some(staged_sidecar_path)
        } else {
            None
        };
        if fr::transcript_stamp(path, None).ok() != Some(final_stamp) {
            return Err("the source moved before placing the busy fold".to_owned());
        }
        publish_staged(&staged_jsonl, staged_sidecar.as_deref(), &final_jsonl, &final_sidecar, &self.place_dir)?;
        drop(stage);
        let placed = final_jsonl.to_string_lossy().into_owned();
        let rollback = rollback_line(&placed);
        let destination = fr::transcript_stamp(&placed, None).map_err(|e| format!("{}; remove it: {rollback}", fr::words(&e)))?;
        if fr::transcript_stamp(&placed, None).ok() != Some(destination) {
            return Err(format!("the destination changed after placement; remove it: {rollback}"));
        }
        if fr::transcript_stamp(path, None).ok() != Some(final_stamp) {
            return Err(format!("the source moved after placing the busy fold; remove it: {rollback}"));
        }
        let s = &caught.size;
        let mut report = json!({
            "source": made.source, "new_session": new_id, "out": out.to_string_lossy(), "records": caught.records.len(),
            "estimate": caught.estimate, "source_real": made.source_real, "harness_size": s.harness_size,
            "threshold": s.threshold, "bound": s.bound, "anchor": s.anchor, "protected_tokens": s.protected_tokens,
            "verbatim": made.verbatim, "violations": [], "violation_count": 0, "history": made.walk,
            "read_lines": made.read_lines, "read_bytes": final_stamp.size, "handoff_records": caught.tail,
            "placed": placed, "rollback": rollback, "destination_stamp": stamp_list(&destination),
            "source_stamp": stamp_list(&final_stamp), "withheld": made.withheld.as_ref().or(caught.withheld.as_ref()),
            "withdrawn": {"count": made.withdrawn.len(), "ids": made.withdrawn.keys().collect::<Vec<_>>()},
            "audit": made.audit.to_json(),
        });
        if let Some(w) = &made.window {
            report["source_tail_bytes"] = json!(w.tail_bytes);
            report["source_bytes"] = json!(w.source_bytes);
        }
        Ok(report)
    }
}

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
    let mut file = file;
    let (digest, read) = crate::foldprocess::digest_range(&mut file, seal.start, seal.size).map_err(|e| format!("{}: {e}", path.display()))?;
    if read != seal.size.saturating_sub(seal.start) {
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
    /// The turn the provider refused, when the refusal stands at the end of the whole session.
    withheld: Option<crate::fold::WithholdReport>,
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
            if uid.is_empty() || seen.contains(uid) || !(linked == parent.as_deref() || tool_parent)
                || crate::pytext::py_truthy(d.get("isSidechain")) || crate::fold::foreign_session(d, source)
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
    // A turn refused while the fold was built ends in the tail, its results on either side of the seal (lines here count
    // the fold's own records). A turn the snapshot already withheld is withheld again to the same words.
    let mut numbered: Vec<(i64, Value)> = (1..).zip(joined).collect();
    let withheld = crate::fold::withhold_refused_turn(&mut numbered);
    let joined: Vec<Value> = numbered.into_iter().map(|(_, d)| d).collect();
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
    Ok(Caught { records, size, estimate, tail: tail.len(), withheld })
}

pub(crate) fn write_fold(out: &Path, records: &[Value]) -> Result<(), String> {
    let dir = out.parent().ok_or("the fold's work file has no folder")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let text: String = records.iter().map(|d| format!("{d}\n")).collect();
    fleetd_infra::fs::replace_atomic(out, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", out.display()))
}

pub fn place(cv_exe: &str, fold: &Path, new_id: &str, project_dir: &Path) -> Result<String, String> {
    if !valid_session_id_arg(new_id) {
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

fn read_rows(path: &Path, label: &str) -> Result<Vec<(i64, Value)>, String> {
    let unreadable = || format!("{label} is not a readable regular local file");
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
            seal: crate::foldprocess::Stamp { dev: 1, ino: 1, start: 0, size: 10, sha256: "00".into() },
            tip: None,
            per_char: 1.0,
            per_sig: 0.0,
            window: None,
            withheld: None,
            withdrawn: Default::default(),
            audit: Default::default(),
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

    #[test]
    fn publish_staged_rolls_back_sidecar_when_jsonl_link_collides() {
        let dir = std::env::temp_dir().join(format!("g5-13199-publish-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let stage = dir.join(".stage");
        std::fs::create_dir_all(&stage).unwrap();
        let staged_jsonl = stage.join("new.jsonl");
        let staged_sidecar = stage.join("new.rewind.json");
        std::fs::write(&staged_jsonl, "{}\n").unwrap();
        std::fs::write(&staged_sidecar, "{\"lines_written\":1}\n").unwrap();
        let final_jsonl = dir.join("new.jsonl");
        let final_sidecar = dir.join("new.rewind.json");
        // Pre-populate final_jsonl to trigger collision AFTER final_sidecar has been linked first.
        std::fs::write(&final_jsonl, "{\"existing\":true}\n").unwrap();

        let err = publish_staged(&staged_jsonl, Some(&staged_sidecar), &final_jsonl, &final_sidecar, &dir)
            .expect_err("jsonl collision must fail");
        assert!(err.contains("publish placed fold"), "{err}");
        assert!(!final_sidecar.exists(), "sidecar must be rolled back on jsonl link failure");
        assert_eq!(std::fs::read_to_string(&final_jsonl).unwrap(), "{\"existing\":true}\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
