//! The commit -> session link, native (gen1 fab/commit_note.py, which gen1's post-commit v1 ran from its `.fab-scanners/`
//! snapshot, and gen3 land/pushhook/scanners/commit_note.py, byte for byte the same; task/6607 part 4): one git note per
//! commit naming the agent session that made it.
//!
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
//!
//! The note is one JSON line, keys sorted (gen1's `json.dumps(row, sort_keys=True)`): v 1; session (the harness session id in
//! the committing process's environment); harness (claude, codex, muse); transcript and offset (its size in bytes when the
//! commit ran), when one is found; cut (the uuid of the last message record inside those bytes) and model (of the last
//! assistant turn inside them), when read; subagent (the sub-agent transcript's name when one of the session's sub-agents
//! wrote after the parent did) and writers (how many of the session's transcripts were written in the last 60 s: above 1,
//! the subagent pick is a guess), for claude; seat (`$FAB_CHAT_NAME`, else `$FLEET_CHAT_NAME`); at (UTC, to the second).
//!
//! No session in the environment means a person committed: no note. post-commit cannot undo a commit, so this verb never
//! refuses: every failure is silent and exits 0. Only a malformed call is a usage error (2), as gen1's argparse.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleetd_infra::pyjson::PyJson;
use serde_json::Value;

use super::git::Repo;

/// gen1 SESSION_ENV: the first one set names the session and its harness.
const SESSION_ENV: [(&str, &str); 5] = [("CLAUDE_CODE_SESSION_ID", "claude"), ("CLAUDE_SESSION_ID", "claude"),
    ("CODEX_SESSION_ID", "codex"), ("CODEX_THREAD_ID", "codex"), ("MUSE_SESSION_ID", "muse")];
/// gen1's defaults: a transcript written this recently is a writer; the tail read for the cut; `git notes` attempts.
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

/// gen1 `claude_transcripts`: the session's own transcript and its sub-agents', for the first config dir that holds it.
fn claude_transcripts(sid: &str, repo: &Repo) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in [repo.var("CLAUDE_CONFIG_DIR").map(PathBuf::from), repo.var("HOME").map(|h| Path::new(&h).join(".claude"))].into_iter().flatten() {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let name = format!("{sid}.jsonl");
    for root in roots {
        let Some(parent) = sorted_dir(&root.join("projects")).into_iter().map(|d| d.join(&name)).find(|p| p.is_file()) else { continue };
        let subs = sorted_dir(&parent.with_file_name(sid).join("subagents"))
            .into_iter().filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("agent-") && n.ends_with(".jsonl")))
            .collect();
        return (Some(parent), subs);
    }
    (None, Vec::new())
}

/// gen1 `codex_transcript`: the newest `<codex home>/sessions/*/*/*/rollout-*<sid>.jsonl`.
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

/// gen1 `tail`: the complete JSON records in the last `CHUNK` bytes before `size`.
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

/// gen1 `last_cut`: the last message record's uuid and the last turn's model, reading back from the end.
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

/// gen1 `note`: the note's row, keys sorted, or None when no session committed.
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
                row.push(("subagent", PyJson::str(name.strip_suffix(".jsonl").unwrap_or(name))));
            }
            let writers = all.iter().filter(|p| mtime(p).is_some_and(|t| now - t <= RECENT_S)).count();
            row.push(("writers", PyJson::int(writers as i64)));
        }
        path
    } else if safe {
        codex_transcript(&sid, repo)
    } else {
        None
    };
    if let Some(path) = path {
        if let Ok(meta) = std::fs::metadata(&path) {
            let size = meta.len();
            let (cut, model) = last_cut(&tail(&path, size));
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

/// gen1 `write`: `git notes add -f`, retried: sibling worktrees share the notes ref and a concurrent writer holds its lock
/// for milliseconds.
fn write(repo: &Repo, reference: &str, sha: &str, body: &str) -> bool {
    for i in 0..ATTEMPTS {
        if repo.git(&["notes", "--ref", reference, "add", "-f", "-m", body, sha]).ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50 * u64::from(i + 1)));
    }
    false
}

/// gen1 `carry`: have a local origin fetch this clone's notes; false when nothing did. A hook's GIT_* environment names THIS
/// repository, so the origin's git runs without it; the fetch leaves the origin's FETCH_HEAD alone and starts no maintenance.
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
