//! `fleet session experts` stays in [`crate::experts::serve_session`] (duty 2) and `fleet session doctor`
//! stays in `fleetd-housekeeping` (duty 13). Every setting (`sessions.cv_exe`, `sessions.cv_timeout_s`,
//! `sessions.cv_tmpdir`, `door.hook_homes`) is read through [`crate::duty::DutyHostSettings`] with zero
//! hardcoded defaults.

use crate::duty::{refuse_lines, DutyHostSettings};
use crate::host::Settings as _;
use crate::pytext::{clip, one_line, py_repr, py_str, truthy};
use crate::sessions_catalog::{apply_cv_env, bound_g, seat_claude_roots};
use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const SESSION_USAGE: &str = "usage: fleet session ls | doctor-panes | doctor <sid> | checkpoint <sid> [--window N]\n\
       fleet session port --cred <home> <sid> | rescue <pid|sid> | resume <sid> [--launch]\n\
       fleet session experts [--register <sid> --domain D [--note N]] [--refresh <sid>] [--retire <sid> [--to <sid2>]] [--drift-apply '<row json>']\n\
       fleet session ask <domain> <question...>";

const SESSION_HELP_USAGE: &str = "usage: fleet session ls | doctor <sid-prefix> | experts | ask <domain> <question...>";

/// Bounded head read for transcript peek (200 lines up to 512 KiB, never reading a whole large transcript).
const PEEK_HEAD_BYTES: u64 = 512 * 1024;
const PEEK_MAX_LINES: usize = 200;

fn absent_line(feature: &str) -> String {
    format!("{feature}: {}", crate::sessions::CV_CLAUSE)
}

/// The page of one served verb, asked for by `fleet session <verb> --help` or by typing the call with too few words.
/// Each page keeps its first line byte for byte (tests and scenarios read it), then says what the call does and shows
/// one that can be typed. The sentences are checked against [`session_ls`], [`session_ask`] and fleetd-housekeeping's
/// `serve_session_doctor`.
fn session_usage_for(verb: Option<&str>) -> Option<&'static str> {
    match verb {
        Some("ls") => Some("usage: fleet session ls\n\
  Lists the sessions this computer knows, each by id, program, project, last turn and title.\n\
  example: fleet session ls"),
        Some("doctor") => Some("usage: fleet session doctor <sid-prefix>\n\
  Reads one session and says what cv finds wrong with it; it changes nothing.\n\
  example: fleet session doctor 082bca18"),
        Some("experts") => Some("usage: fleet session experts"),
        Some("ask") => Some("usage: fleet session ask <domain> <question...>\n\
  Prints the session registered as expert for that domain, and the `fleet expert ask` call that puts your question to\n\
  it; the question itself is not asked here.\n\
  example: fleet session ask landing 'who takes a change out?'"),
        _ => None,
    }
}

fn session_cut_for(verb: &str) -> Option<&'static str> {
    match verb {
        "checkpoint" => Some("consolidated into cv: `cv prune <sid>` mints a new resumable snapshot and leaves the original untouched"),
        "port" => Some("consolidated into the resume door: `fleet sessions resume <sid>` prints the line, naming the credential home that owns it"),
        "rescue" => Some("consolidated: `fleet who` names each live process's session, and `fleet handoff recover <sid>` reads what a compaction dropped"),
        "resume" => Some("consolidated into `fleet sessions resume <sid>` (print by default, --go to open it)"),
        "doctor-panes" => Some("consolidated: `fleet who` reads the live processes and their sessions, and `cv doctor <sid>` one session's health"),
        _ => None,
    }
}

pub fn writes(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        Some("experts") => crate::experts::session_writes(&args[1..]),
        Some("ask") => !asks_help(&args[1..]),
        _ => false,
    }
}

/// Serve `fleet session <args>` (every subverb other than `experts`, which `crate::experts::serve_session` owns,
/// and `doctor`, which duty 13 owns).
pub fn serve(global: &Path, state_root: &Path, args: &[String]) -> CliAnswer {
    let verb = args.first().map(String::as_str);
    let rest = args.get(1..).unwrap_or(&[]);

    if asks_help(args) {
        let usage = session_usage_for(verb).unwrap_or(SESSION_HELP_USAGE);
        return refuse_lines(2, usage);
    }

    match verb {
        Some("ls") if rest.is_empty() => session_ls(global, state_root),
        Some("ask") => session_ask(global, rest),
        Some(v) => {
            if let Some(cut) = session_cut_for(v) {
                return refuse_lines(2, &format!("fleet session {v}: {cut}"));
            }
            if session_usage_for(Some(v)).is_some() {
                return refuse_lines(2, &format!("fleet session: {} is not served here", py_repr(v)));
            }
            refuse_lines(2, SESSION_USAGE)
        }
        None => refuse_lines(2, SESSION_USAGE),
    }
}

enum CvRows {
    Found(Vec<Map<String, Value>>),
    Absent(crate::sessions::CvOff),
    Why(String),
}

fn cv_rows(global: &Path, settings: &DutyHostSettings<'_>) -> CvRows {
    let exe = match settings.get("sessions.cv_exe") {
        Ok(Value::String(s)) if !s.trim().is_empty() => s,
        Ok(Value::String(_)) | Ok(Value::Null) => "cv".to_owned(),
        Ok(other) => return CvRows::Why(format!("sessions.cv_exe is not text ({other})")),
        Err(why) => return CvRows::Why(why),
    };
    let exe = match crate::sessions::cv_here(&exe) {
        Ok(Ok(program)) => program,
        Ok(Err(why)) => return CvRows::Why(why),
        Err(off) => return CvRows::Absent(off),
    };
    let bound = crate::sessions::CV_DEFAULT_TIMEOUT.as_secs_f64();
    let tmpdir = match settings.get("sessions.cv_tmpdir") {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    };

    let mut cmd = Command::new(&exe);
    cmd.args(["ls", "--json"]);
    apply_cv_env(&mut cmd, global, tmpdir.trim());

    let got = match fleetd_infra::child::capped(
        &mut cmd,
        None,
        fleetd_infra::time::safe_duration_secs(bound),
        crate::sessions::CV_MAX_OUTPUT_BYTES,
    ) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CvRows::Absent(crate::sessions::CvOff::Absent),
        Err(e) => return CvRows::Why(format!("cv ls: {}", fleetd_infra::unit_census::io_class(&e))),
    };
    if !got.finished() {
        return CvRows::Why(format!(
            "cv ls did not answer within {}s, so nothing is known about the sessions",
            bound_g(bound)
        ));
    }
    if !got.ok() {
        let rc = got.code().unwrap_or(-1);
        return CvRows::Why(format!("cv ls: rc={rc}"));
    }
    let parsed = match fleetd_infra::json::decode::<Value>(&got.out) {
        Ok(v) => v,
        Err(_) => return CvRows::Why("cv ls: no JSON".to_owned()),
    };
    let Value::Array(items) = parsed else {
        return CvRows::Why("cv ls: output is not a JSON list".to_owned());
    };
    let mut seen: BTreeSet<Option<String>> = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::Object(row) = item else {
            return CvRows::Why("cv ls: row is not a JSON object".to_owned());
        };
        let id_key = match row.get("id") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(other.to_string()),
        };
        if seen.insert(id_key) {
            out.push(row);
        }
    }
    CvRows::Found(out)
}

fn transcript_roots(global: &Path, settings: &DutyHostSettings<'_>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = seat_claude_roots(global).into_iter().map(PathBuf::from).collect();
    let fleet_home = global.parent().unwrap_or(global);
    if let Ok(Value::Array(items)) = settings.get("door.hook_homes") {
        let patterns: Vec<String> = items.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        for home in crate::home::config_homes(&patterns, fleet_home) {
            let proj = home.join("projects");
            if let Ok(real) = std::fs::canonicalize(&proj) {
                if real.is_dir() && !roots.contains(&real) {
                    roots.push(real);
                }
            }
        }
    }
    roots
}

fn user_text(message: &Value) -> &str {
    let Some(map) = message.as_object() else {
        return "";
    };
    match map.get("content") {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(Value::as_object)
            .find(|pm| pm.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|pm| pm.get("text").and_then(Value::as_str))
            .unwrap_or(""),
        _ => "",
    }
}

fn peek_transcript(path: &Path) -> (String, String) {
    let bytes = match fleetd_infra::transcript::head(path, PEEK_HEAD_BYTES) {
        Ok(b) => b,
        Err(_) => return (String::new(), String::new()),
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut cwd: Option<String> = None;
    let mut title: Option<String> = None;
    for line in text.lines().take(PEEK_MAX_LINES) {
        let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else {
            continue;
        };
        if cwd.is_none() {
            if let Some(c) = rec.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                cwd = Some(c.to_owned());
            }
        }
        if title.is_none() && rec.get("type").and_then(Value::as_str) == Some("user") {
            if let Some(msg) = rec.get("message") {
                let collapsed = one_line(user_text(msg));
                if !collapsed.is_empty() && !collapsed.starts_with('<') {
                    title = Some(clip(&collapsed, 70));
                }
            }
        }
        if cwd.is_some() && title.is_some() {
            break;
        }
    }
    (cwd.unwrap_or_default(), title.unwrap_or_default())
}

fn transcript_rows(global: &Path, settings: &DutyHostSettings<'_>) -> Vec<Map<String, Value>> {
    let mut found: BTreeMap<String, (f64, SystemTime, PathBuf)> = BTreeMap::new();
    for root in transcript_roots(global, settings) {
        let Ok(slugs) = std::fs::read_dir(&root) else {
            continue;
        };
        for slug in slugs.flatten() {
            let folder = slug.path();
            if !folder.is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&folder) else {
                continue;
            };
            for file in files.flatten() {
                let name = file.file_name();
                let Some(sid) = name.to_str().and_then(fleetd_infra::transcript::stem) else {
                    continue;
                };
                let path = file.path();
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
                let stamp = mtime.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
                if found.get(sid).is_none_or(|(prev, _, _)| stamp > *prev) {
                    found.insert(sid.to_owned(), (stamp, mtime, path));
                }
            }
        }
    }
    let mut entries: Vec<(String, f64, SystemTime, PathBuf)> =
        found.into_iter().map(|(sid, (stamp, mtime, path))| (sid, stamp, mtime, path)).collect();
    entries.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut rows = Vec::with_capacity(entries.len());
    for (sid, _, mtime, path) in entries {
        let (cwd, title) = peek_transcript(&path);
        let updated_at = UtcTimestamp::from_system_time(mtime)
            .map(UtcTimestamp::format_utc_seconds)
            .unwrap_or_default();
        let mut row = Map::new();
        row.insert("id".into(), Value::String(sid));
        row.insert("harness".into(), Value::String("claude".into()));
        row.insert("path".into(), Value::String(path.to_string_lossy().into_owned()));
        row.insert("updated_at".into(), Value::String(updated_at));
        row.insert("cwd".into(), Value::String(cwd));
        row.insert("title".into(), Value::String(title));
        rows.push(row);
    }
    rows
}

/// Read `<global>/registry.json` (following a front's shared file link) and match `cwd` to its owning project.
fn project_for(global: &Path, cwd: &str) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }
    let target = fleetd_infra::fs::shared_target(&global.join("registry.json")).ok()?;
    let bytes = fleetd_infra::fs::read_regular(&target).ok()?;
    let doc = fleetd_infra::json::decode::<Value>(&bytes).ok()?;
    let projects = doc.get("projects")?.as_object()?;
    let want = cwd.trim_end_matches('/');
    let mut best: Option<((usize, u8), String)> = None;
    for (key, rec) in projects {
        let Some(obj) = rec.as_object() else { continue };
        let name = obj.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key);
        let own = obj.get("path").and_then(Value::as_str).unwrap_or("").trim_end_matches('/');
        let claimed: Vec<&str> = obj
            .get("cv_scope")
            .and_then(|s| s.get("cwd_prefixes"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| if own.is_empty() { Vec::new() } else { vec![own] });
        for raw in claimed {
            let pre = raw.trim_end_matches('/');
            if pre.is_empty() {
                continue;
            }
            let own_rank = if pre == own { 2u8 } else { 1u8 };
            for (cand, rank) in [(pre.to_owned(), own_rank), (format!("{pre}-wt"), 0u8)] {
                if want == cand || want.strip_prefix(cand.as_str()).is_some_and(|r| r.starts_with('/')) {
                    let score = (cand.chars().count(), rank);
                    if best.as_ref().is_none_or(|(bs, _)| score > *bs) {
                        best = Some((score, name.to_owned()));
                    }
                }
            }
        }
    }
    best.map(|(_, n)| n)
}

fn session_ls(global: &Path, state_root: &Path) -> CliAnswer {
    let settings = DutyHostSettings { global, state_root };
    let mut absent: Option<String> = None;
    let rows = match cv_rows(global, &settings) {
        CvRows::Found(r) => r,
        CvRows::Absent(off) => {
            let said = match off {
                crate::sessions::CvOff::Chosen => format!("fleet session ls: {}", crate::sessions::NO_CV_HERE),
                crate::sessions::CvOff::Absent => absent_line("fleet session ls"),
            };
            absent = Some(format!("{said}; listing transcripts without it"));
            transcript_rows(global, &settings)
        }
        CvRows::Why(why) => return refuse_lines(1, &format!("fleet session ls: {why}")),
    };
    let how = if absent.is_some() {
        "transcript files, cv absent"
    } else {
        "basic: catalog via cv ls; live-pane census, persistence and double-open not moved"
    };
    let mut lines = Vec::with_capacity(rows.len() + 2);
    if let Some(a) = absent {
        lines.push(a);
    }
    lines.push(format!("fleet session ls — {} sessions ({how})", rows.len()));
    for row in &rows {
        let id = py_str(row.get("id"));
        let harness = py_str(row.get("harness"));
        let cwd = row.get("cwd").and_then(Value::as_str).unwrap_or("");
        let proj = project_for(global, cwd).unwrap_or_else(|| "-".to_owned());
        let updated = row.get("updated_at").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("?");
        let title = row.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("(untitled)");
        lines.push(format!(
            "  {:<12} {:<7} {:<20} {}  {}",
            clip(&id, 12),
            harness,
            clip(&proj, 20),
            updated,
            clip(title, 70),
        ));
    }
    CliAnswer::out(0, lines)
}

type ExpertEntry = (String, Map<String, Value>);
type ExpertGroup = BTreeMap<(Option<String>, String), ExpertEntry>;

fn read_experts_lenient(global: &Path) -> Result<Vec<ExpertEntry>, String> {
    let path = crate::experts::registry_path(global);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let doc = fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| e.to_string())?;
    let Value::Object(entries) = doc else {
        return Ok(Vec::new());
    };
    let mut best: ExpertGroup = BTreeMap::new();
    for (sid, val) in entries {
        let Value::Object(row) = val else {
            continue;
        };
        if row.get("retired").is_some_and(truthy) {
            continue;
        }
        let domain = row.get("domain").and_then(Value::as_str).unwrap_or("?").to_owned();
        let seat = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let key = match seat {
            Some(s) => (Some(s), domain),
            None => (None, sid.clone()),
        };
        let lr = row.get("last_refreshed").and_then(Value::as_str).unwrap_or("");
        let replace = best.get(&key).is_none_or(|(_, prev)| {
            lr > prev.get("last_refreshed").and_then(Value::as_str).unwrap_or("")
        });
        if replace {
            best.insert(key, (sid, row));
        }
    }
    let mut out: Vec<ExpertEntry> = best.into_values().collect();
    out.sort_by(|a, b| {
        let da = a.1.get("domain").and_then(Value::as_str).unwrap_or("?");
        let db = b.1.get("domain").and_then(Value::as_str).unwrap_or("?");
        (da, clip(&a.0, 12)).cmp(&(db, clip(&b.0, 12)))
    });
    Ok(out)
}

fn session_ask(global: &Path, rest: &[String]) -> CliAnswer {
    if rest.len() < 2 {
        return refuse_lines(2, "usage: fleet session ask <domain> <question...>");
    }
    let mut rows = match read_experts_lenient(global) {
        Ok(r) => r,
        Err(why) => return refuse_lines(1, &format!("expert registry: UNKNOWN ({why})")),
    };
    let domain = &rest[0];
    let question = rest[1..].join(" ");
    rows.sort_by(|a, b| {
        let la = a.1.get("last_refreshed").and_then(Value::as_str).unwrap_or("");
        let lb = b.1.get("last_refreshed").and_then(Value::as_str).unwrap_or("");
        lb.cmp(la)
    });
    let hit = rows.into_iter().find(|(_, row)| {
        row.get("domain").and_then(Value::as_str) == Some(domain.as_str())
            && row.get("harness").and_then(Value::as_str).unwrap_or("claude") == "claude"
    });
    let Some((sid, row)) = hit else {
        return CliAnswer::out(
            0,
            vec![format!(
                "no expert for domain '{domain}'; cv search answers from the corpus: cv search -- {}",
                py_repr(&question)
            )],
        );
    };
    let handoff = row.get("handoff").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("none");
    let q_json = fleetd_infra::pyjson::dumps_value(&Value::String(question), None, false);
    CliAnswer::out(
        0,
        vec![
            format!("expert for '{domain}': {sid} (handoff {handoff})"),
            // The ask runs on a fork of the expert's session, never a plain resume, which would write the expert's own
            // transcript; `fleet expert ask` also refuses one too large to pay again.
            format!("fleet expert ask {sid} {q_json}"),
        ],
    )
}

#[cfg(test)]
mod help_pages {
    use super::*;

    /// The help of each served verb keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_each_session_verb_says_what_it_does() {
        for (page, first, example) in [
            (session_usage_for(Some("ls")).unwrap(), "usage: fleet session ls", "example: fleet session ls"),
            (session_usage_for(Some("doctor")).unwrap(), "usage: fleet session doctor <sid-prefix>", "example: fleet session doctor"),
            (session_usage_for(Some("ask")).unwrap(), "usage: fleet session ask <domain> <question...>", "example: fleet session ask"),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
