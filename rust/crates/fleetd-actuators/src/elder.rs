//! `fleet elder <sha> [--repo PATH] [--apply] [--json]`: the session that authored a commit, from the elder note fleet's
//! post-commit writer leaves under `work.commit_notes_ref`, and with --apply that session rewound to the commit as a NEW
//! session (`cv rewind`). Ported from gen3 fleetd/history.py (read at gen3 7f732aa2; moved there from fleet/elder.py). The
//! note is a pointer, never a copy: no transcript store, no provider or session launcher is called.
//!
//! Roots are settings, and an unbound ask refuses before Git, a transcript stat or cv: `history.repo_roots` (empty: the
//! registered projects), `history.transcript_roots` (empty: the Claude config homes `door.hook_homes` names). A repository is
//! read only as a standalone clone whose metadata carries no link, common dir, object alternate or config include out of
//! its fence; a read never fetches (a partial clone's missing object stays a failed read). --apply needs `history.rewind`.
//!
//! What changed from gen3 (ledger/divergences.jsonl): the metadata fence is walked once per call, where gen3 walked it
//! twice (once to resolve the commit, once to read its note). The registered projects are duty 11's registry lens.

use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::child::{capped, Bounded};
use serde_json::{json, Map, Value};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const USAGE: &str = "usage: fleet elder <sha> [--repo PATH] [--apply] [--json]";
const CV_CLAUSE: &str = "cv is not installed — it installs from https://github.com/emberian/cv";
const MAX_OUTPUT_BYTES: usize = 16 << 20;

/// A refusal: its stable code and the line the caller reads.
#[derive(Debug, PartialEq)]
pub struct Refused(pub &'static str, pub String);

fn no(code: &'static str, why: impl Into<String>) -> Refused {
    Refused(code, why.into())
}

fn valid_id(s: &str) -> bool { !s.is_empty() && !s.starts_with('-') && !s.chars().any(char::is_control) }

/// Python's shlex.quote.
fn quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c);
    if !s.is_empty() && s.chars().all(safe) { s.to_owned() } else { format!("'{}'", s.replace('\'', "'\"'\"'")) }
}

/// Resolve an absolute path like Python's `Path.resolve(strict=False)`, failing closed on non-NotFound errors,
/// unresolved `..` components, or dangling symlinks so a fallback never leaves lexical `..` or links inside a root.
fn resolve_within_fs(path: &Path) -> Option<PathBuf> {
    let (mut parts, mut tail) = (path.components().collect::<Vec<_>>(), Vec::new());
    while !parts.is_empty() {
        let cur: PathBuf = parts.iter().copied().map(Component::as_os_str).collect();
        match std::fs::canonicalize(cur) {
            Ok(mut real) => {
                if tail.last().is_some_and(|&first| !matches!(std::fs::symlink_metadata(real.join(first)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)) {
                    return None;
                }
                real.extend(tail.into_iter().rev());
                return Some(real);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match parts.pop()? {
                Component::Normal(name) => tail.push(name),
                _ => return None,
            },
            Err(_) => return None,
        }
    }
    None
}

/// `path`, resolved, when it is absolute and inside one of `roots` (gen3 history.bound).
fn bound(path: Option<&str>, roots: &[PathBuf], label: &str) -> Result<PathBuf, Refused> {
    let path = path.filter(|p| Path::new(p).is_absolute())
        .ok_or_else(|| no("unbound", format!("{label} needs an explicit absolute path")))?;
    let target = resolve_within_fs(Path::new(path))
        .ok_or_else(|| no("unbound", format!("{label} is outside its configured roots")))?;
    roots.iter().filter(|r| r.is_absolute()).filter_map(|r| std::fs::canonicalize(r).ok())
        .any(|r| target.starts_with(r)).then_some(target)
        .ok_or_else(|| no("unbound", format!("{label} is outside its configured roots")))
}

/// Whether a Git config file opens an `[include]` or `[includeIf ...]` section (matching Git's `config.c`: optional
/// leading UTF-8 BOM, comments `#`/`;` to `\n`, and back-to-back section headers on one line or separated by `\r`).
fn has_git_config_include(raw: &[u8]) -> bool {
    let bytes = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let (mut i, mut can_start) = (0, true);
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            (can_start, i) = (true, i + 1);
        } else if matches!(b, b' ' | b'\t' | b'\r') {
            i += 1;
        } else if matches!(b, b'#' | b';') {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
        } else if can_start && b == b'[' {
            i += 1;
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b']' && bytes[i] != b'"' { i += 1; }
            if bytes[start..i].get(..7).is_some_and(|s| s.eq_ignore_ascii_case(b"include")) {
                return true;
            }
            let mut in_quote = false;
            while i < bytes.len() && bytes[i] != b'\n' {
                if in_quote && bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] != b'\n' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' { in_quote = !in_quote; }
                else if !in_quote && bytes[i] == b']' { i += 1; break; }
                i += 1;
            }
        } else {
            can_start = false;
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
        }
    }
    false
}

/// Run `program` with `args` and exactly `env`, bounded by `secs` and `MAX_OUTPUT_BYTES` (fleetd_infra::child);
/// Err("missing"|"timeout"|"overflow") when it did not run, did not end, or exceeded the output byte cap.
fn run(program: &str, args: &[&OsStr], env: &[(String, String)], secs: f64) -> Result<Bounded, &'static str> {
    let mut cmd = Command::new(program);
    cmd.args(args).env_clear().envs(env.iter().cloned());
    let bound_s = if secs.is_finite() { secs.clamp(0.0, 1e6) } else { 0.0 };
    let got = capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(bound_s), MAX_OUTPUT_BYTES + 1).map_err(|_| "missing")?;
    match (got.finished(), got.out.len() > MAX_OUTPUT_BYTES || got.err.len() > MAX_OUTPUT_BYTES) {
        (false, _) => Err("timeout"), (_, true) => Err("overflow"), _ => Ok(got),
    }
}

/// `fleet elder` on the front's seam (duty 14; the CLI ledger's `invocation:routes:fleet elder` row).
pub struct Elder {
    global: PathBuf,
    settings: fleetd_store::SettingsDuty,
    registry: fleetd_store::ProjectLens,
}

impl Elder {
    /// Over the fleet global dir (its parent is the fleet home `door.hook_homes` expands against).
    pub fn new(global: &Path) -> Elder {
        Elder { global: global.to_path_buf(), settings: fleetd_store::SettingsDuty::new(global),
                registry: fleetd_store::ProjectLens::new(global) }
    }

    fn setting(&self, key: &str) -> Value {
        let product = self.settings.fold().get("fleet");
        product.and_then(|p| p.lookup(key, None)).map_or(Value::Null, |(v, _)| fleetd_store::settings::val::to_serde(&v))
    }

    fn words(&self, key: &str) -> Vec<String> {
        self.setting(key).as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
    }

    /// A standalone repository inside the bound roots whose metadata the fence admits (gen3 History.git's checks), once.
    fn fenced(&self, repo: &str) -> Result<PathBuf, Refused> {
        let roots = match self.words("history.repo_roots") {
            r if r.is_empty() => self.registry.project_paths(),
            r => r.into_iter().map(PathBuf::from).collect(),
        };
        let repo = bound(Some(repo), &roots, "repository")?;
        let meta = repo.join(".git");
        if meta.is_symlink() || !meta.is_dir() {
            return Err(no("unbound", "history needs a standalone repository with its own .git directory"));
        }
        // A directory alone is no fence: Git follows object alternates, config includes and metadata links.
        // Skip the top-level hooks and reflog directories, a linked one included, without walking into either.
        let mut pending = vec![meta.clone()];
        while let Some(top) = pending.pop() {
            let listing = std::fs::read_dir(&top).map_err(|e| no("unbound", format!("history Git metadata does not read: {e}")))?;
            for entry in listing {
                let entry = entry.map_err(|e| no("unbound", format!("history Git metadata does not read: {e}")))?;
                let kind = entry.file_type().map_err(|e| no("unbound", format!("history Git metadata does not read: {e}")))?;
                // gen3 judged these by entry.is_dir(), which follows a link: a shared hook folder linked in is skipped.
                let named = matches!(entry.file_name().to_str(), Some("hooks" | "logs"));
                if top == meta && named && (kind.is_dir() || kind.is_symlink() && entry.path().is_dir()) {
                    continue;
                }
                if kind.is_symlink() {
                    return Err(no("unbound", "history Git metadata symlinks are not bound"));
                }
                if kind.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        if !matches!(std::fs::symlink_metadata(meta.join("commondir")), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            return Err(no("unbound", "history Git common directories are not bound"));
        }
        let most = self.setting("history.metadata_max_bytes").as_u64().unwrap_or(16 << 20);
        let bytes = |p: PathBuf| match fleetd_infra::fs::read_no_follow(&p, most, false) {
            Ok((b, _)) => Ok(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(no("unbound", format!("history Git metadata does not read: {e}"))),
        };
        for name in ["alternates", "http-alternates"] {
            if !bytes(meta.join("objects/info").join(name))?.trim_ascii().is_empty() {
                return Err(no("unbound", "history Git object alternates are not bound"));
            }
        }
        for name in ["config", "config.worktree"] {
            if has_git_config_include(&bytes(meta.join(name))?) {
                return Err(no("unbound", "history Git config includes are not bound"));
            }
        }
        Ok(repo)
    }

    fn git(&self, repo: &Path, args: &[&str]) -> Result<Bounded, Refused> {
        const HARDEN: [&str; 10] = ["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "protocol.ext.allow=never", "-c", "maintenance.auto=false", "-c", "gc.auto=0"];
        let git_dir = repo.join(".git");
        let mut argv: Vec<&OsStr> = vec![OsStr::new("--git-dir"), git_dir.as_os_str()];
        argv.extend(HARDEN.into_iter().map(OsStr::new));
        argv.extend(args.iter().copied().map(OsStr::new));
        let env: Vec<(String, String)> = [("PATH", std::env::var("PATH").unwrap_or_default()), ("LC_ALL", "C".into()),
            ("GIT_CONFIG_NOSYSTEM", "1".into()), ("GIT_CONFIG_GLOBAL", "/dev/null".into()), ("GIT_TERMINAL_PROMPT", "0".into()),
            ("GIT_NO_LAZY_FETCH", "1".into()), ("GIT_OPTIONAL_LOCKS", "0".into())]
            .into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        run("git", &argv, &env, self.setting("history.git_timeout_s").as_f64().unwrap_or(30.0)).map_err(|e| match e {
            "missing" => no("git-missing", "git not installed"),
            "overflow" => no("git-failed", "git history output exceeded size limit"),
            _ => no("git-timeout", "git history request timed out"),
        })
    }

    /// The note fleet's post-commit writer left on `sha` (gen3 elder_note, its commit read inside the same fence).
    fn note(&self, sha: &str, repo: &str) -> Result<Map<String, Value>, Refused> {
        if !(7..=40).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(no("revision", "history needs a commit hex id (7 to 40 digits)"));
        }
        let repo = self.fenced(repo)?;
        let got = self.git(&repo, &["rev-parse", "--verify", "--end-of-options", &format!("{sha}^{{commit}}")])?;
        if got.code() != Some(0) {
            return Err(no("git-failed", format!("commit could not be resolved: {}", got.err_text().trim())));
        }
        let resolved_out = got.out_text();
        let resolved = resolved_out.trim();
        if !(40..=64).contains(&resolved.len()) || !resolved.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(no("git-failed", format!("commit resolved to invalid oid: {resolved}"))); }
        let reference = format!("--ref={}", self.setting("work.commit_notes_ref").as_str().unwrap_or_default());
        let got = self.git(&repo, &["notes", &reference, "show", "--end-of-options", resolved])?;
        let err = got.err_text();
        if got.code() != Some(0) {
            return Err(if err.contains("no note found") {
                no("no-note", format!("no elder note on {sha} — the commit was made without work.commit_notes, or the note was never fetched"))
            } else {
                no("git-failed", format!("git notes read failed: {}", err.trim()))
            });
        }
        let note: Value = serde_json::from_str(&got.out_text()).map_err(|e| no("note-not-json", format!("elder note on {sha} is not JSON: {e}")))?;
        match note {
            Value::Object(n) if n.get("session").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) => Ok(n),
            _ => Err(no("note-no-session", format!("elder note on {sha} carries no session id"))),
        }
    }

    /// gen3 History.elder_open: the dry answer names the cv call; --apply runs it under the explicit homes `history.cv_env`
    /// names, and a copy cv may already have made is never retried blind.
    pub fn open(&self, sha: &str, repo: &str, apply: bool) -> Result<Value, Refused> {
        let note = self.note(sha, repo)?;
        let text = |k: &str| note.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let sid = text("session").unwrap_or_default();
        if !valid_id(sid) { return Err(no("note-invalid", "elder session id must not start with '-' or carry control characters")); }
        let harness = text("harness").unwrap_or("claude");
        if harness != "claude" {
            return Err(no("harness", format!("cv rewind supports claude sessions only (this commit's elder is {harness})")));
        }
        let roots = match self.words("history.transcript_roots") {
            r if r.is_empty() => fleetd_seats::home::config_homes(&self.words("door.hook_homes"), self.global.parent().unwrap_or(&self.global)),
            r => r.into_iter().map(PathBuf::from).collect(),
        };
        let transcript = bound(text("transcript"), &roots, "transcript")?;
        if !std::fs::symlink_metadata(&transcript).is_ok_and(|m| m.is_file()) {
            return Err(no("transcript-gone", format!("the elder's transcript is gone: {} — the note is a pointer, not a copy", transcript.display())));
        }
        let agent = text("subagent");
        if agent.is_some_and(|a| !valid_id(a)) { return Err(no("note-invalid", "elder subagent id must not start with '-' or carry control characters")); }
        let writers = match note.get("writers") {
            None => 0,
            Some(w) => w.as_u64().filter(|_| w.is_u64()).ok_or_else(|| no("note-invalid", "elder writers must be a nonnegative integer"))?,
        };
        if agent.is_none() && writers > 1 {
            return Err(no("ambiguous-author", format!("the elder note on {sha} records {writers} writers in the commit window and names no subagent — the author is ambiguous; NOT guessing")));
        }
        if agent.is_some_and(|a| transcript.file_stem().and_then(|s| s.to_str()) != Some(a)) {
            return Err(no("ambiguous-author", "the elder subagent does not match its transcript pointer; NOT guessing"));
        }
        let mut cmd = vec!["cv", "rewind", "--at", sha];
        cmd.extend(agent.iter().flat_map(|a| ["--agent", a]));
        cmd.push(sid);
        let base = json!({"ok": true, "dry": !apply, "sha": sha, "session": sid, "harness": harness, "offset": note.get("offset")});
        let mut out = base.as_object().cloned().unwrap_or_default();
        if !apply {
            out.insert("willRun".into(), json!(cmd.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")));
            out.insert("note".into(), json!("dry run — pass --apply to write the rewound copy"));
            return Ok(Value::Object(out));
        }
        // A path, not an id search: cv owns the only new copy. The resident's homes, credentials and provider env are never
        // inherited.
        const HOMES: [&str; 5] = ["HOME", "CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"];
        let unbound = || no("unbound", "cv needs explicit HOME, CLAUDE_CONFIG_DIR and XDG config/data/cache homes in history.cv_env");
        let given: Value = serde_json::from_str(self.setting("history.cv_env").as_str().unwrap_or_default())
            .map_err(|_| no("unbound", "history.cv_env must be a JSON object of explicit homes"))?;
        let home = |k: &str| given.get(k).and_then(Value::as_str).filter(|p| Path::new(p).is_absolute() && !p.contains('\0') && !Path::new(p).components().any(|c| matches!(c, Component::ParentDir))).map(str::to_owned);
        let mut env: Vec<(String, String)> = HOMES.iter().map(|k| home(k).map(|v| (k.to_string(), v))).collect::<Option<_>>().ok_or_else(unbound)?;
        let cfg_dir = home("CLAUDE_CONFIG_DIR").unwrap_or_default();
        let Ok(cfg) = std::fs::canonicalize(cfg_dir) else {
            return Err(no("unbound", "cv config home does not own the noted transcript"));
        };
        let projects = cfg.join("projects");
        if !std::fs::symlink_metadata(&projects).is_ok_and(|m| m.is_dir()) || transcript == projects || !transcript.starts_with(&projects) {
            return Err(no("unbound", "cv config home does not own the noted transcript"));
        }
        env.push(("PATH".into(), std::env::var("PATH").unwrap_or_default()));
        env.push(("CLUSTERVISION_CLAUDE_ROOTS".into(), projects.display().to_string()));
        let argv = [OsStr::new("rewind"), OsStr::new("--at"), OsStr::new(sha), transcript.as_os_str(), OsStr::new("--json")];
        let got = run("cv", &argv, &env, self.setting("history.cv_timeout_s").as_f64().unwrap_or(300.0)).map_err(|e| match e {
            "missing" => no("cv-missing", format!("{CV_CLAUSE}; elder open needs cv rewind")),
            "overflow" => no("receipt-unreadable", "cv rewind output exceeded size limit — the rewound copy may already exist; NOT retrying would be safe, a blind retry double-mints"),
            _ => no("cv-timeout", "cv rewind timed out; its copy may exist; do not blindly retry"),
        })?;
        let (stdout, stderr) = (got.out_text(), got.err_text());
        if got.code() != Some(0) {
            let why: String = if stderr.trim().is_empty() { &stdout } else { &stderr }.trim().chars().take(400).collect();
            return Err(no("cv-failed", format!("cv rewind failed: {why}")));
        }
        let receipt: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
        let new_id = receipt.get("new_id").and_then(Value::as_str).filter(|&s| valid_id(s));
        let resume = receipt.get("resume").filter(|r| !r.is_null());
        let lines = |r: &Value| r.as_array().and_then(|a| a.iter().map(|l| l.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>());
        let (Some(new_id), true) = (new_id, resume.is_none_or(|r| r.is_string() || lines(r).is_some())) else {
            return Err(no("receipt-unreadable", "cv rewind exited 0 but its new session id is unreadable — the rewound copy may already exist; NOT retrying would be safe, a blind retry double-mints"));
        };
        // The default Claude home is the absence of a pin, not an explicit pin back to ~/.claude (fleet/294).
        let home_claude = home("HOME").map(|h| std::fs::canonicalize(&h).unwrap_or_else(|_| PathBuf::from(&h)).join(".claude"));
        let prefix = if home_claude.as_ref() == Some(&cfg) { "env -u CLAUDE_CONFIG_DIR ".to_owned() }
                     else { format!("CLAUDE_CONFIG_DIR={} ", quote(&cfg.display().to_string())) };
        let pin = |l: &str| if l.starts_with("claude") { format!("{prefix}{l}") } else { l.to_owned() };
        let resume = match resume {
            Some(Value::String(s)) if !s.is_empty() => json!(pin(s)),
            Some(r) if lines(r).is_some_and(|l| !l.is_empty()) => json!(lines(r).unwrap_or_default().iter().map(|l| pin(l)).collect::<Vec<_>>()),
            _ => json!(pin(&format!("claude --resume {} --fork-session", quote(new_id)))),
        };
        out.insert("newSession".into(), json!(new_id));
        out.insert("resume".into(), resume);
        let short_id: String = new_id.chars().take(8).collect();
        out.insert("note".into(), json!(format!("the elder as of {}, as a NEW session {}; the source is untouched",
                                                 sha.get(..12).unwrap_or(sha), short_id)));
        Ok(Value::Object(out))
    }

    /// gen3 History.elder: the verb's words to its answer. No --repo is the caller's own cwd; a relative --repo reads
    /// against it.
    pub fn answer(&self, args: &[String], cwd: Option<&str>, can_rewind: bool) -> CliAnswer {
        let (parsed, as_json) = parse(args, cwd);
        let got = match parsed {
            Some(Parsed { apply: true, .. }) if !can_rewind => Err(no("capability", "elder --apply needs history.rewind")),
            Some(Parsed { sha, repo, apply }) => self.open(sha, &repo, apply),
            None => Err(no("usage", USAGE)),
        };
        let rc = |code: &str| if code == "usage" { 2 } else { 1 };
        match (got, as_json) {
            (Ok(v), true) => CliAnswer::out(0, json_lines(&v)),
            (Err(Refused(code, why)), true) => CliAnswer::out(rc(code), json_lines(&json!({"error": why, "code": code}))),
            (Err(Refused(code, why)), false) => CliAnswer::refuse(rc(code), format!("fleet elder: {why}")),
            (Ok(v), false) if v["dry"] == json!(true) => CliAnswer::out(0, vec![
                format!("fleet elder: {} authored by session {} ({})", short(&v["sha"], 12), short(&v["session"], 8), short(&v["harness"], 99)),
                format!("  will run: {}", short(&v["willRun"], usize::MAX)), format!("  {}", short(&v["note"], usize::MAX))]),
            (Ok(v), false) => {
                let resume = v["resume"].as_array().cloned().unwrap_or_else(|| vec![v["resume"].clone()]);
                let mut lines = vec![format!("fleet elder: {} -> new session {}", short(&v["sha"], 12), short(&v["newSession"], usize::MAX)),
                                     "  resume it:".to_owned()];
                lines.extend(resume.iter().map(|l| format!("    {}", short(l, usize::MAX))));
                lines.push(format!("  {}", short(&v["note"], usize::MAX)));
                CliAnswer::out(0, lines)
            }
        }
    }
}

struct Parsed<'a> {
    sha: &'a str,
    repo: String,
    apply: bool,
}

/// The write classifier and the door agree on which words are flags, including flags consumed as `--repo`'s value.
fn parse<'a>(args: &'a [String], cwd: Option<&'a str>) -> (Option<Parsed<'a>>, bool) {
    // Gen3's shared parser stops at the first bad flag; for that refusal, --json is read off the whole argv.
    let bad_flag = || (None, args.iter().any(|a| a == "--json"));
    let (mut words, mut repo, mut apply, mut as_json) = (Vec::new(), None, false, false);
    let mut it = args.iter().map(String::as_str);
    while let Some(word) = it.next() {
        match word {
            "--repo" if repo.is_none() => {
                repo = it.next();
                if repo.is_none_or(str::is_empty) {
                    return bad_flag();
                }
            }
            "--apply" => apply = true,
            "--json" => as_json = true,
            w if w == "-h" || w.starts_with("--") => return bad_flag(),
            w => words.push(w),
        }
    }
    let repo = repo.or(cwd).map(|r| match cwd {
        Some(c) if !Path::new(r).is_absolute() && Path::new(c).is_absolute() => Path::new(c).join(r).display().to_string(),
        _ => r.to_owned(),
    });
    let parsed = match (words.as_slice(), repo) {
        ([sha], Some(repo)) if !repo.is_empty() => Some(Parsed { sha, repo, apply }),
        _ => None,
    };
    (parsed, as_json)
}

fn short(v: &Value, n: usize) -> String {
    v.as_str().unwrap_or_default().chars().take(n).collect()
}

/// gen3 verbs.json_answer: indent 2, sorted keys, one line per printed line.
fn json_lines(v: &Value) -> Vec<String> {
    fleetd_infra::pyjson::dumps_value(v, Some(2), true).split('\n').map(str::to_owned).collect()
}

impl Duty for Elder {
    fn number(&self) -> u8 {
        14
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn verbs(&self) -> &[&'static str] {
        &["elder"]
    }
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(|request| {
            let Some(words) = fleetd_infra::duty::words(request) else { return false; };
            let cwd = request.get("cwd").and_then(Value::as_str);
            words[0] == "elder" && parse(&words[1..], cwd).0.is_some_and(|parsed| parsed.apply)
        })
    }
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let words = call.words();
        if call.op != WORDS_OP || words.first().map(String::as_str) != Some("elder") {
            return Err(Refusal::new("unsupported_operation"));
        }
        let can = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
            .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("history.rewind")));
        let cwd = call.request.get("cwd").and_then(Value::as_str);
        Ok(self.answer(&words[1..], cwd, can).to_value())
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct HardeningFixture {
        base: PathBuf,
        global: PathBuf,
        repo: PathBuf,
        cfg: PathBuf,
        transcript: PathBuf,
        sha: String,
    }

    impl Drop for HardeningFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn scratch_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("elder-harden-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "a")
            .env("GIT_AUTHOR_EMAIL", "a@b")
            .env("GIT_COMMITTER_NAME", "a")
            .env("GIT_COMMITTER_EMAIL", "a@b")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn make_fixture(label: &str, mut note: Value) -> HardeningFixture {
        let base = scratch_dir(label);
        let global = base.join("fleet/_global");
        let repo = base.join("repos/r");
        let cfg = base.join("cfg");
        for d in [&global, &repo, &cfg.join("projects/p")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let transcript = cfg.join("projects/p/sess.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        test_git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("f"), "x").unwrap();
        test_git(&repo, &["add", "f"]);
        test_git(&repo, &["commit", "-qm", "c"]);
        let sha = test_git(&repo, &["rev-parse", "HEAD"]);
        if note.get("transcript").is_none() {
            note["transcript"] = json!(&transcript);
        }
        test_git(
            &repo,
            &["notes", "--ref=refs/notes/test-elder", "add", "-m", &note.to_string(), &sha],
        );
        std::fs::write(
            global.join("settings.json"),
            json!({
                "history.repo_roots": [base.join("repos")],
                "history.transcript_roots": [&cfg],
                "work.commit_notes_ref": "refs/notes/test-elder",
            })
            .to_string(),
        )
        .unwrap();
        HardeningFixture { base, global, repo, cfg, transcript, sha }
    }

    #[test]
    fn run_caps_child_stdout_to_prevent_oom() {
        let env = vec![("PATH".to_owned(), std::env::var("PATH").unwrap_or_default())];
        let args = [
            OsStr::new("-c"),
            OsStr::new("dd if=/dev/zero bs=65536 count=272 2>/dev/null"),
        ];
        let res = run("sh", &args, &env, 15.0);
        assert_eq!(res.err(), Some("overflow"));
    }

    #[test]
    fn note_reads_peeled_commit_not_annotated_tag_object() {
        let f = make_fixture("tag-peel", json!({"session": "commit-sess"}));
        test_git(&f.repo, &["tag", "-a", "deadbeef", "-m", "tag", &f.sha]);
        let tag_oid = test_git(&f.repo, &["rev-parse", "deadbeef"]);
        let spoof = json!({"session": "tag-spoofed", "transcript": &f.transcript}).to_string();
        test_git(
            &f.repo,
            &["notes", "--ref=refs/notes/test-elder", "add", "-m", &spoof, &tag_oid],
        );
        let got = Elder::new(&f.global)
            .open("deadbeef", f.repo.to_str().unwrap(), false)
            .unwrap();
        assert_eq!(got["session"], json!("commit-sess"));
    }

    #[test]
    fn git_passes_hardening_config_flags_and_end_of_options() {
        if std::env::var_os("ELDER_HARDEN_GIT_SHIM").is_none() {
            let base = scratch_dir("git-shim");
            let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|p| p.join("git"))
                .find_map(|p| p.canonicalize().ok().filter(|p| p.is_file()))
                .unwrap();
            let log_path = base.join("git-argv.log");
            let shim = base.join("git");
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                log_path.display(),
                real_git.display()
            );
            fleetd_infra::fs::replace_unsynced(
                &shim,
                script.as_bytes(),
                fleetd_infra::fs::ReplaceOptions { mode: 0o700 },
            )
            .unwrap();
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "elder::hardening_tests::git_passes_hardening_config_flags_and_end_of_options",
                ])
                .env("ELDER_HARDEN_GIT_SHIM", &log_path)
                .env("PATH", &base)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&base);
            let stdout = String::from_utf8_lossy(&child.stdout);
            let stderr = String::from_utf8_lossy(&child.stderr);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{stderr}"
            );
            return;
        }
        let log_path = PathBuf::from(std::env::var_os("ELDER_HARDEN_GIT_SHIM").unwrap());
        let f = make_fixture("git-flags", json!({"session": "sess"}));
        std::fs::write(&log_path, "").unwrap();
        let got = Elder::new(&f.global)
            .open(&f.sha, f.repo.to_str().unwrap(), false)
            .unwrap();
        assert_eq!(got["session"], json!("sess"));
        let logged = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2, "expected rev-parse and notes show: {logged}");
        for line in lines {
            assert!(line.contains("-c core.fsmonitor=false"), "{line}");
            assert!(line.contains("-c core.hooksPath=/dev/null"), "{line}");
            assert!(line.contains("-c protocol.ext.allow=never"), "{line}");
            assert!(line.contains("--end-of-options"), "{line}");
        }
    }

    #[test]
    fn apply_refuses_file_named_projects_at_claude_config_root() {
        let f = make_fixture("projects-file", json!({"session": "sess"}));
        let projects = f.cfg.join("projects");
        std::fs::remove_dir_all(&projects).unwrap();
        std::fs::write(&projects, "{}\n").unwrap();
        let note = json!({"session": "sess", "transcript": &projects}).to_string();
        test_git(
            &f.repo,
            &["notes", "--ref=refs/notes/test-elder", "add", "-f", "-m", &note, &f.sha],
        );
        let cv_env = json!({
            "HOME": &f.cfg,
            "CLAUDE_CONFIG_DIR": &f.cfg,
            "XDG_CONFIG_HOME": &f.cfg,
            "XDG_DATA_HOME": &f.cfg,
            "XDG_CACHE_HOME": &f.cfg,
        })
        .to_string();
        std::fs::write(
            f.global.join("settings.json"),
            json!({
                "history.repo_roots": [f.repo.parent().unwrap()],
                "history.transcript_roots": [&f.cfg],
                "work.commit_notes_ref": "refs/notes/test-elder",
                "history.cv_env": cv_env,
            })
            .to_string(),
        )
        .unwrap();
        let err = Elder::new(&f.global)
            .open(&f.sha, f.repo.to_str().unwrap(), true)
            .unwrap_err();
        assert_eq!(err.0, "unbound", "{err:?}");
    }

    #[test]
    fn parse_refuses_empty_repo_flag_instead_of_falling_back_to_cwd() {
        let args: Vec<String> = ["deadbeef", "--repo", "", "--apply"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (parsed, as_json) = parse(&args, Some("/tmp/repo"));
        assert!(parsed.is_none() && !as_json);
        let f = make_fixture("empty-repo", json!({"session": "sess"}));
        let elder = Elder::new(&f.global);
        let writes = elder.writes(WORDS_OP).unwrap();
        let req = json!({"words": ["elder", &f.sha, "--repo", "", "--apply"], "cwd": &f.repo});
        assert!(!writes(req.as_object().unwrap()));
    }

    #[test]
    fn open_refuses_flag_and_control_char_session_ids() {
        let f = make_fixture("bad-sid", json!({"session": "sess"}));
        let repo = f.repo.to_str().unwrap();
        for bad in ["--force", "-x", "sess\ninjected", "sess\r\n", "sess\x1b[31m"] {
            let note = json!({"session": bad, "transcript": &f.transcript}).to_string();
            test_git(
                &f.repo,
                &["notes", "--ref=refs/notes/test-elder", "add", "-f", "-m", &note, &f.sha],
            );
            let err = Elder::new(&f.global).open(&f.sha, repo, false).unwrap_err();
            assert_eq!(err.0, "note-invalid", "session {bad:?}: {err:?}");
        }
        let evil_t = f.cfg.join("projects/p/-evil.jsonl");
        std::fs::write(&evil_t, "{}\n").unwrap();
        let note = json!({"session": "sess", "subagent": "-evil", "transcript": &evil_t}).to_string();
        test_git(
            &f.repo,
            &["notes", "--ref=refs/notes/test-elder", "add", "-f", "-m", &note, &f.sha],
        );
        let err = Elder::new(&f.global).open(&f.sha, repo, false).unwrap_err();
        assert_eq!(err.0, "note-invalid", "subagent: {err:?}");
    }

    #[test]
    fn apply_refuses_nul_and_parent_traversal_in_cv_env_homes() {
        let f = make_fixture("cv-env-bad", json!({"session": "sess"}));
        let repo = f.repo.to_str().unwrap();
        let bad_homes = [
            format!("{}/a\0b", f.cfg.display()),
            format!("{}/projects/../cfg", f.cfg.display()),
        ];
        for bad in bad_homes {
            let cv_env = json!({
                "HOME": &bad,
                "CLAUDE_CONFIG_DIR": &f.cfg,
                "XDG_CONFIG_HOME": &f.cfg,
                "XDG_DATA_HOME": &f.cfg,
                "XDG_CACHE_HOME": &f.cfg,
            })
            .to_string();
            std::fs::write(
                f.global.join("settings.json"),
                json!({
                    "history.repo_roots": [f.repo.parent().unwrap()],
                    "history.transcript_roots": [&f.cfg],
                    "work.commit_notes_ref": "refs/notes/test-elder",
                    "history.cv_env": cv_env,
                })
                .to_string(),
            )
            .unwrap();
            let err = Elder::new(&f.global).open(&f.sha, repo, true).unwrap_err();
            assert_eq!(err.0, "unbound", "{err:?}");
        }
    }
}
