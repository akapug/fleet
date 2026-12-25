//! The note lives under the notes ref the install baked from `work.commit_notes_ref` (default `elder`, git's
//! refs/notes/elder), so the session behind any commit is found from the commit id with git alone
//! (`git notes --ref=elder show <sha>`; `fleet elder`, fleetd-actuators elder.rs, reads it back), and the author's context as
//! of that commit is the transcript's first `offset` bytes. Notes stay on this machine; nothing here pushes them.
//!
//! THE CARRY (`work.commit_notes_carry`, default `clones`): a clone's notes would stay in that clone, and a commit reaches
//! its lane by a local fetch that carries no note. So a clone whose origin is a local path has that origin fetch its notes,
//! each clone to its own ref refs/notes/<carry>/<clone id>. The fetch runs from the origin's side because the guard's
//! pre-push refuses a notes push. An origin that holds no ref yet is left alone: a notes ref would be the only ref it
//! advertises, and the shared-history rung then reads no default branch and refuses the first push.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleetd_infra::pyjson::PyJson;
use fleetd_infra::transcript;
use serde_json::Value;

use super::git::Repo;
use super::provenance::SESSION_ENV;
const RECENT_S: f64 = 60.0;
const CHUNK: u64 = 1 << 20;
const ATTEMPTS: u32 = 3;
const CARRY_TIMEOUT: Duration = Duration::from_secs(10);
const USAGE: &str = "usage: fleetd commit-guard commit-note [--ref REF] [--carry PREFIX] [--sha REV] [--print]";

/// `fleetd commit-guard commit-note [--ref REF] [--carry PREFIX] [--sha REV] [--print]`.
pub fn main(args: &[String], repo: &Repo, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (mut reference, mut carry_to, mut sha, mut print) = ("elder".to_owned(), String::new(), "HEAD".to_owned(), false);
    let mut it = args.iter();
    while let Some(w) = it.next() {
        let slot = match w.as_str() {
            "--ref" => &mut reference,
            "--carry" => &mut carry_to,
            "--sha" => &mut sha,
            "--print" => {
                print = true;
                continue;
            }
            _ => {
                let _ = writeln!(err, "{USAGE}");
                return 2;
            }
        };
        let Some(v) = it.next() else {
            let _ = writeln!(err, "{USAGE}");
            return 2;
        };
        v.clone_into(slot);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let Some(row) = note(repo, now) else { return 0 };
    let body = fleetd_infra::pyjson::dumps_spaced(&row);
    if print {
        let _ = writeln!(out, "{body}");
        return 0;
    }
    if write(repo, &reference, &sha, &body) && !carry_to.is_empty() {
        carry(repo, &reference, &carry_to);
    }
    0
}

/// git's notes-ref expansion: `elder` is refs/notes/elder, a full ref stays as it is.
fn notes_ref(reference: &str) -> String {
    if reference.starts_with("refs/notes/") {
        reference.to_owned()
    } else if let Some(rest) = reference.strip_prefix("notes/") {
        format!("refs/notes/{rest}")
    } else {
        format!("refs/notes/{reference}")
    }
}

fn mtime(path: &Path) -> Option<f64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()))
}

/// The newest of `paths` by mtime, the first on a tie (Python's `max`).
fn newest(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(f64, &PathBuf)> = None;
    for p in paths {
        let t = mtime(p).unwrap_or(f64::NEG_INFINITY);
        if best.is_none_or(|(b, _)| t > b) {
            best = Some((t, p));
        }
    }
    best.map(|(_, p)| p.clone())
}

fn sorted_dir(dir: &Path) -> Vec<PathBuf> {
    let mut rows: Vec<PathBuf> = std::fs::read_dir(dir).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    rows.sort();
    rows
}

fn claude_transcripts(sid: &str, repo: &Repo) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in [repo.var("CLAUDE_CONFIG_DIR").map(PathBuf::from), repo.var("HOME").map(|h| Path::new(&h).join(".claude"))].into_iter().flatten() {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    for root in roots {
        let Some((parent, _)) = sorted_dir(&root.join("projects")).into_iter().find_map(|d| transcript::in_folder(&d, sid)) else { continue };
        let sub_dir = parent.with_file_name(sid).join("subagents");
        let mut stems = std::collections::BTreeSet::new();
        for p in sorted_dir(&sub_dir) {
            if let Some(stem) = p.file_name().and_then(|n| n.to_str()).and_then(transcript::stem) {
                if stem.starts_with("agent-") {
                    stems.insert(stem.to_owned());
                }
            }
        }
        let subs = stems.into_iter().filter_map(|s| transcript::in_folder(&sub_dir, &s).map(|(p, _)| p)).collect();
        return (Some(parent), subs);
    }
    (None, Vec::new())
}

fn codex_transcript(sid: &str, repo: &Repo) -> Option<PathBuf> {
    let root = repo.var("CODEX_HOME").map(PathBuf::from).or_else(|| repo.var("HOME").map(|h| Path::new(&h).join(".codex")))?;
    let tail = format!("{sid}.jsonl");
    let mut found = Vec::new();
    for y in sorted_dir(&root.join("sessions")) {
        for m in sorted_dir(&y) {
            for d in sorted_dir(&m) {
                found.extend(sorted_dir(&d).into_iter().filter(|p| p.file_name().and_then(|n| n.to_str())
                    .is_some_and(|n| n.len() >= "rollout-".len() + tail.len() && n.starts_with("rollout-") && n.ends_with(&tail))));
            }
        }
    }
    newest(&found)
}

fn tail(path: &Path, size: u64) -> Vec<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let start = size.saturating_sub(CHUNK);
    // fail-open-allow: a transcript that does not open leaves the note without its cut and model; post-commit never refuses.
    let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
    let mut raw = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_err() || f.take(size - start).read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let lines = raw.split(|b| *b == b'\n').skip(usize::from(start > 0));
    lines.filter_map(|l| serde_json::from_slice(l).ok()).collect()
}

/// Uncompressed byte length and tail JSON records for a plain or packed transcript.
fn tail_and_size(path: &Path) -> Option<(u64, Vec<Value>)> {
    if transcript::is_packed(path) || transcript::partly_packed(path) {
        let (raw, size) = transcript::tail_and_length(path, CHUNK).ok()?;
        let lines = raw.split(|b| *b == b'\n').skip(usize::from(size > CHUNK));
        return Some((size, lines.filter_map(|l| serde_json::from_slice(l).ok()).collect()));
    }
    let size = std::fs::metadata(path).ok()?.len();
    Some((size, tail(path, size)))
}

fn last_cut(records: &[Value]) -> (Option<String>, Option<String>) {
    let (mut cut, mut model) = (None, None);
    let text = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    for r in records.iter().rev() {
        let Some(r) = r.as_object() else { continue };
        let kind = r.get("type").and_then(Value::as_str);
        if cut.is_none() && matches!(kind, Some("user" | "assistant")) {
            cut = text(r.get("uuid"));
        }
        if model.is_none() {
            model = match kind {
                Some("assistant") => text(r.get("message").filter(|m| m.is_object()).and_then(|m| m.get("model"))),
                Some("turn_context") => text(r.get("payload").filter(|p| p.is_object()).and_then(|p| p.get("model"))),
                _ => None,
            };
        }
        if cut.is_some() && model.is_some() {
            break;
        }
    }
    (cut, model)
}

pub fn note(repo: &Repo, now: f64) -> Option<PyJson> {
    let (sid, harness) = SESSION_ENV.iter().find_map(|(k, h)| repo.var(k).map(|v| (v, *h)))?;
    let mut row: Vec<(&str, PyJson)> = vec![("v", PyJson::int(1)), ("session", PyJson::str(&sid)), ("harness", PyJson::str(harness))];
    // A session id names one file; a separator or a parent step would make it a path.
    let safe = !sid.contains('/') && sid != "." && sid != "..";
    let path = if harness == "claude" {
        let (parent, subs) = if safe { claude_transcripts(&sid, repo) } else { (None, Vec::new()) };
        let all: Vec<PathBuf> = parent.iter().cloned().chain(subs).collect();
        let path = newest(&all);
        if let (Some(p), Some(parent)) = (&path, &parent) {
            if p != parent {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                row.push(("subagent", PyJson::str(transcript::stem(name).unwrap_or(name))));
            }
            let writers = all.iter().filter(|p| mtime(p).is_some_and(|t| now - t <= RECENT_S)).count();
            row.push(("writers", PyJson::int(writers as i64)));
        }
        path
    } else if harness == "codex" && safe {
        codex_transcript(&sid, repo)
    } else {
        None
    };
    if let Some(path) = path {
        if let Some((size, records)) = tail_and_size(&path) {
            let (cut, model) = last_cut(&records);
            row.push(("transcript", PyJson::str(&path.to_string_lossy())));
            row.push(("offset", PyJson::Int(size.to_string())));
            if let Some(c) = cut {
                row.push(("cut", PyJson::str(&c)));
            }
            if let Some(m) = model {
                row.push(("model", PyJson::str(&m)));
            }
        }
    }
    if let Some(seat) = repo.var("FAB_CHAT_NAME").or_else(|| repo.var("FLEET_CHAT_NAME")) {
        row.push(("seat", PyJson::str(&seat)));
    }
    let at = fleetd_infra::time::UtcTimestamp::from_unix_parts(now.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
    row.push(("at", PyJson::str(&at)));
    row.sort_by(|a, b| a.0.cmp(b.0));
    Some(PyJson::Object(row.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()))
}

fn write(repo: &Repo, reference: &str, sha: &str, body: &str) -> bool {
    for i in 0..ATTEMPTS {
        if repo.git(&["notes", "--ref", reference, "add", "-f", "-m", body, sha]).ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50 * u64::from(i + 1)));
    }
    false
}

fn carry(repo: &Repo, reference: &str, prefix: &str) -> bool {
    let origin = repo.git(&["config", "--get", "remote.origin.url"]).text().trim().to_owned();
    let origin = Path::new(&origin);
    if !origin.is_absolute() || !origin.is_dir() {
        return false;
    }
    let common = repo.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]).text().trim().to_owned();
    if common.is_empty() {
        return false;
    }
    let at_origin = |args: &[&str]| -> Option<fleetd_infra::child::Bounded> {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(origin).args(args);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(&k);
            }
        }
        for (k, v) in repo.env.iter().filter(|(k, _)| !k.starts_with("GIT_")) {
            cmd.env(k, v);
        }
        fleetd_infra::child::capped(&mut cmd, None, CARRY_TIMEOUT, 1 << 20).ok().filter(|b| b.finished())
    };
    if at_origin(&["for-each-ref", "--count=1"]).is_none_or(|b| String::from_utf8_lossy(&b.out).trim().is_empty()) {
        return false;
    }
    let clone = &fleetd_infra::crypto::sha256_hex(common.as_bytes())[..16];
    let spec = format!("+{}:refs/notes/{prefix}/{clone}", notes_ref(reference));
    at_origin(&["fetch", "-q", "--no-tags", "--no-write-fetch-head", "--no-auto-maintenance", &common, &spec]).is_some_and(|b| b.code() == Some(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::transcript::stored_frame;

    #[test]
    fn a_packed_transcript_and_subagent_are_recorded_in_commit_note() {
        let dir = std::env::temp_dir().join(format!("g5-commit-note-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("projects/-w");
        let subs = proj.join("sess-1/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let parent_plain = concat!(
            r#"{"type":"user","uuid":"u-parent","message":{"role":"user","content":"go"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a-parent","message":{"role":"assistant","model":"claude-parent-1","content":[]}}"#, "\n",
        );
        let parent_packed = proj.join("sess-1.jsonl.zst");
        std::fs::write(&parent_packed, stored_frame(parent_plain.as_bytes())).unwrap();
        let repo = Repo {
            root: dir.clone(),
            env: vec![
                ("CLAUDE_SESSION_ID".into(), "sess-1".into()),
                ("CLAUDE_CONFIG_DIR".into(), dir.to_string_lossy().into_owned()),
            ],
        };
        let got: Value = serde_json::from_str(&fleetd_infra::pyjson::dumps_spaced(&note(&repo, 1_800_000_000.0).unwrap())).unwrap();
        assert_eq!(got["transcript"].as_str(), Some(parent_packed.to_string_lossy().as_ref()), "packed parent found: {got}");
        assert_eq!(got["offset"].as_u64(), Some(parent_plain.len() as u64), "uncompressed offset: {got}");
        assert_eq!(got["cut"].as_str(), Some("a-parent"), "cut decoded from zst: {got}");
        assert_eq!(got["model"].as_str(), Some("claude-parent-1"), "model decoded from zst: {got}");

        let sub_plain = concat!(
            r#"{"type":"assistant","uuid":"a-sub","message":{"role":"assistant","model":"claude-sub-1","content":[]}}"#, "\n",
        );
        let sub_packed = subs.join("agent-helper1.jsonl.zst");
        std::fs::write(&sub_packed, stored_frame(sub_plain.as_bytes())).unwrap();
        // Make subagent strictly newer than parent so note picks it.
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = SystemTime::UNIX_EPOCH + Duration::from_secs(1_799_999_990);
        std::fs::File::options().write(true).open(&parent_packed).unwrap().set_modified(older).unwrap();
        std::fs::File::options().write(true).open(&sub_packed).unwrap().set_modified(newer).unwrap();

        let got_sub: Value = serde_json::from_str(&fleetd_infra::pyjson::dumps_spaced(&note(&repo, 1_800_000_000.0).unwrap())).unwrap();
        assert_eq!(got_sub["subagent"].as_str(), Some("agent-helper1"), "packed subagent stem stripped: {got_sub}");
        assert_eq!(got_sub["offset"].as_u64(), Some(sub_plain.len() as u64), "subagent uncompressed offset: {got_sub}");
        assert_eq!(got_sub["cut"].as_str(), Some("a-sub"), "subagent cut decoded: {got_sub}");
        assert_eq!(got_sub["model"].as_str(), Some("claude-sub-1"), "subagent model decoded: {got_sub}");

        // Corrupt zst must not emit bogus compressed length as offset.
        std::fs::write(&sub_packed, b"not-a-valid-zstd-frame").unwrap();
        std::fs::File::options().write(true).open(&sub_packed).unwrap().set_modified(newer).unwrap();
        let got_bad: Value = serde_json::from_str(&fleetd_infra::pyjson::dumps_spaced(&note(&repo, 1_800_000_000.0).unwrap())).unwrap();
        assert!(got_bad.get("offset").is_none(), "corrupt zst must not report compressed size as offset: {got_bad}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
