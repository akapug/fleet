//! `fleet expert ask` on a fork: a reader asks a Claude session a question while that session works, and the author's
//! transcript is never opened for writing. The ask copies the author's complete records beside its transcript under the
//! ask's own id (a kernel copy, nothing synced), runs Claude Code's fork of that copy in print mode (`claude -p --resume
//! <copy> --fork-session --no-session-persistence`), and removes the copy: a Claude Code that wrote into the session it
//! resumed writes into the copy, never the author's file. The ask reads the answer and the first request's usage from the
//! fork's stream-json and keeps the stream's tail beside its record. The fork keeps the author's model, config home and
//! cwd, so its first request reads the author's prefix from the prompt cache while that cache is warm.
//!
//! The ask proves the author's transcript untouched without reading it whole: the same file, no shorter, the same bytes
//! at both ends of the length it had when the fork started, and no record naming the fork's id among what was appended.
//!
//! Warmth is read from the transcript itself: the age of its last model request against the cache TTL its last cache
//! write names (a 5-minute write caps it at 300 s), never above `experts.ask_warm_ttl_s`. Warm or cold, a
//! fork writes the whole context again, so an ask is refused by its size (`experts.ask_max_tokens`), not by its age.

use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The Claude prompt cache's two TTL tiers, as a cache write names them in a usage record.
const TTL_1H_S: f64 = 3600.0;
const TTL_5M_S: f64 = 300.0;

/// The tail of a transcript the warmth read starts from; it grows fourfold until the facts it needs are in it.
const WARMTH_SPAN: u64 = 4 << 20;

/// The bytes at each end of the author's transcript an ask compares before and after its fork.
const WITNESS_WINDOW: u64 = 1 << 20;

/// The bytes of appended transcript read at once when looking for the fork's id in it.
const SCAN_CHUNK: u64 = 8 << 20;

/// Minimum transcript size before searching backward for a self-contained post-`compact_boundary` tail.
const COMPACT_COPY_MIN_BYTES: u64 = 4 << 20;

/// Progressive reverse-tail spans for locating a self-contained post-`compact_boundary` copy (zero re-reads).
const COMPACT_COPY_STEPS: [u64; 4] = [2 << 20, 8 << 20, 32 << 20, 64 << 20];

/// What the transcript says about the session a fork would resume.
#[derive(Debug, Clone, PartialEq)]
pub struct Warmth {
    /// The epoch second of the last model request (the last assistant record carrying usage), when one parses.
    pub last_request: Option<f64>,
    /// Seconds since that request; None when no request is on record.
    pub age_s: Option<f64>,
    /// The TTL the warm read is judged against: the setting, capped by the tier of the last cache write.
    pub ttl_s: f64,
    /// The TTL tier of the last cache write, when one is on record.
    pub tier_s: Option<f64>,
    pub warm: bool,
    /// The context the last request carried (input + cache read + cache write), which a cold fork pays for again.
    pub context_tokens: i64,
    /// The model of the last request; the fork asks the same one, since a cache entry belongs to one model.
    pub model: Option<String>,
    /// The cwd the session last ran in; Claude Code finds the session's project from it.
    pub cwd: Option<String>,
}

fn int(v: Option<&Value>) -> i64 {
    v.and_then(Value::as_i64).unwrap_or(0)
}

/// Read the warmth of a transcript's bytes at `now` against the `ttl_setting` ceiling. Only the lines that can carry a
/// usage record or a cwd are decoded, newest first, and the scan stops once each fact is found.
pub fn warmth(bytes: &[u8], now: f64, ttl_setting: f64) -> Warmth {
    let mut last: Option<f64> = None;
    let mut model: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut tier: Option<f64> = None;
    let mut context = 0;
    let mut seen_request = false;
    for line in bytes.split(|b| *b == b'\n').rev() {
        if seen_request && cwd.is_some() && tier.is_some() {
            break;
        }
        let has = |needle: &[u8]| line.windows(needle.len()).any(|w| w == needle);
        let wants_usage = (!seen_request || tier.is_none()) && has(b"\"usage\"");
        let wants_cwd = cwd.is_none() && has(b"\"cwd\"");
        if !wants_usage && !wants_cwd {
            continue;
        }
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line) else { continue };
        if wants_cwd {
            cwd = rec.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        }
        if rec.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let msg = &rec["message"];
        let Some(usage) = msg.get("usage").filter(|u| u.is_object()) else { continue };
        let m = msg.get("model").and_then(Value::as_str).unwrap_or("");
        if m.is_empty() || m.starts_with('<') {
            continue;
        }
        if !seen_request {
            seen_request = true;
            last = crate::experts::parse_iso(rec.get("timestamp"));
            model = Some(m.to_owned());
            context = int(usage.get("input_tokens")) + int(usage.get("cache_read_input_tokens")) + int(usage.get("cache_creation_input_tokens"));
        }
        if tier.is_none() {
            let made = &usage["cache_creation"];
            if int(made.get("ephemeral_1h_input_tokens")) > 0 {
                tier = Some(TTL_1H_S);
            } else if int(made.get("ephemeral_5m_input_tokens")) > 0 {
                tier = Some(TTL_5M_S);
            }
        }
    }
    let ttl_s = tier.map_or(ttl_setting, |t| t.min(ttl_setting));
    let age_s = last.map(|t| (now - t).max(0.0));
    Warmth { last_request: last, age_s, ttl_s, tier_s: tier, warm: age_s.is_some_and(|a| a < ttl_s), context_tokens: context, model, cwd }
}

/// [`warmth`] of the transcript at `path`, read from its tail: the newest [`WARMTH_SPAN`] bytes first, four times as many each time a fact (the last request, its cwd, the tier of the last cache write) is not yet in them, up to the whole file.
pub fn read_warmth(path: &Path, now: f64, ttl_setting: f64, stop_at_foreign_model: bool) -> Result<Warmth, String> {
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), false).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?.len();
    let mut span = WARMTH_SPAN.min(len);
    let mut w = warmth(&read_at(&file, len - span, span).map_err(|e| format!("{}: {e}", path.display()))?, now, ttl_setting);
    while span != len
        && !(w.last_request.is_some() && w.cwd.is_some() && w.tier_s.is_some())
        && !(stop_at_foreign_model && w.model.as_deref().is_some_and(|m| !is_claude_model(m)))
    {
        span = span.saturating_mul(4).min(len);
        w = warmth(&read_at(&file, len - span, span).map_err(|e| format!("{}: {e}", path.display()))?, now, ttl_setting);
    }
    if w.context_tokens == 0 {
        w.context_tokens = crate::experts::transcript_tokens(len);
    }
    Ok(w)
}

fn read_at(file: &std::fs::File, at: u64, n: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0; usize::try_from(n).map_err(|_| std::io::Error::other("a read past the address space"))?];
    file.read_exact_at(&mut buf, at)?;
    Ok(buf)
}

/// A session id that can name a transcript file: no separator, no NUL, no leading dash (it would read as a flag), and
/// not `.` or `..`.
pub fn valid_session(sid: &str) -> bool {
    !sid.is_empty() && !sid.starts_with('-') && !matches!(sid, "." | "..") && !sid.bytes().any(|b| b == b'/' || b == b'\\' || b == 0 || b.is_ascii_control())
}

/// Whether a model word names a Claude model.
pub fn is_claude_model(model: &str) -> bool {
    model.trim().to_lowercase().starts_with("claude")
}

/// The transcript of `sid` under the first Claude config home that holds one (`<home>/projects/<project>/<sid>.jsonl`,
/// found by session, not by cwd).
pub fn locate(homes: &[PathBuf], sid: &str) -> Result<PathBuf, String> {
    if !valid_session(sid) {
        return Err(format!("{} is not a session id", crate::pytext::py_repr(sid)));
    }
    for home in homes {
        let home = home.display().to_string();
        fleetd_infra::transcript::restore(&home, sid)
            .map_err(|why| format!("the packed transcript of session {sid} could not be put back: {why}"))?;
        if let Ok((_, path)) = crate::foldresume::session_transcript(&home, sid, None, true) {
            return Ok(PathBuf::from(path));
        }
    }
    Err(format!("no transcript of session {sid} under the {} Claude config home(s) door.hook_homes names", homes.len()))
}

/// How many words follow a carried flag: none, one value, or every word up to the next flag (a variadic option).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    Bare,
    One,
    Many,
}

/// The flags of a live Claude Code process that shape what its requests send or when it compacts: its settings (and the
/// env they carry, such as the auto-compact window), the model, the tool set, the MCP servers and the system prompt. A
/// fork started without them is another Claude Code: under its home's own auto-compact window a large session is
/// compacted as the fork's first request, instead of the question being asked of the prefix in the cache.
///
/// What the live process may RUN is never carried: its permission mode, a skip of the permission checks, and the tools
/// it allows. A fork answers a question, so it runs under [`Run::args`]'s own permission flags and fence, whatever the
/// author runs with; the tool definitions stay the author's, so the cached prefix holds.
const CARRIED: &[(&str, Arity)] = &[
    ("--settings", Arity::One),
    ("--setting-sources", Arity::One),
    ("--model", Arity::One),
    ("--tools", Arity::Many),
    ("--disallowedTools", Arity::Many),
    ("--disallowed-tools", Arity::Many),
    ("--strict-mcp-config", Arity::Bare),
    ("--mcp-config", Arity::Many),
    ("--system-prompt", Arity::One),
    ("--system-prompt-file", Arity::One),
    ("--append-system-prompt", Arity::One),
    ("--append-system-prompt-file", Arity::One),
    ("--add-dir", Arity::Many),
    ("--plugin-dir", Arity::One),
    ("--agents", Arity::One),
    ("--disable-slash-commands", Arity::Bare),
];

/// The carried flags (see [`CARRIED`]) of a live Claude Code process's argv, in its order, each with its values. Every
/// other word goes: the program, the session it resumed, its name, its first prompt, and flags that name its own run.
pub fn launch_words(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 1;
    while i < argv.len() {
        let word = &argv[i];
        i += 1;
        if word == "--" {
            break;
        }
        if let Some((name, _)) = word.split_once('=') {
            if CARRIED.iter().any(|(flag, arity)| *flag == name && *arity != Arity::Bare) {
                out.push(word.clone());
            }
            continue;
        }
        let Some((_, arity)) = CARRIED.iter().find(|(flag, _)| flag == word) else { continue };
        match arity {
            Arity::Bare => out.push(word.clone()),
            Arity::One => {
                if let Some(value) = argv.get(i) {
                    out.push(word.clone());
                    out.push(value.clone());
                    i += 1;
                }
            }
            Arity::Many => {
                let values: Vec<String> = argv[i..].iter().take_while(|w| !w.starts_with('-')).cloned().collect();
                i += values.len();
                if !values.is_empty() {
                    out.push(word.clone());
                    out.extend(values);
                }
            }
        }
    }
    out
}

/// The flag names among launch words, values left out: a --settings document may carry secrets, so a plan or record names
/// the flags a fork carried and never their values.
pub fn launch_flags(launch: &[String]) -> Vec<String> {
    launch.iter().filter(|w| w.starts_with("--")).map(|w| w.split_once('=').map_or(w.as_str(), |(name, _)| name).to_owned()).collect()
}

/// The model the launch words name, if any.
pub fn launch_model(launch: &[String]) -> Option<String> {
    launch.iter().enumerate().find_map(|(at, w)| match w.strip_prefix("--model") {
        Some("") => launch.get(at + 1).cloned(),
        Some(eq) => eq.strip_prefix('=').map(str::to_owned),
        None => None,
    })
}

/// The launch words without their `--settings` (either spelling), and the last value it named.
fn split_settings(launch: &[String]) -> (Vec<String>, Option<String>) {
    let (mut rest, mut settings) = (Vec::new(), None);
    let mut words = launch.iter();
    while let Some(w) = words.next() {
        if w == "--settings" {
            settings = words.next().cloned();
        } else if let Some(v) = w.strip_prefix("--settings=") {
            settings = Some(v.to_owned());
        } else {
            rest.push(w.clone());
        }
    }
    (rest, settings)
}

/// The PreToolUse hook command that fences a fork: a call to a tool named in `allowed` goes on, any other is refused
/// (exit 2, Claude Code's block). It refuses whatever the home's own allow rules say, which `--permission-mode default`
/// alone does not: a home that allows `Bash(touch:*)` lets a default-mode fork touch files. Only bare tool names allow a
/// tool here; an entry with a rule (`Bash(git log:*)`) allows nothing past the fence.
pub fn fence_hook(allowed: &[String]) -> String {
    let names: Vec<&String> = allowed.iter().filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')).collect();
    let refuse = format!("echo 'an expert ask fork may run only: {}' >&2; exit 2", if names.is_empty() { "no tool".to_owned() } else { names.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ") });
    if names.is_empty() {
        return format!("cat > /dev/null; {refuse}");
    }
    let pats: Vec<String> = names.iter().map(|n| format!("*'\"tool_name\":\"{n}\"'*")).collect();
    format!("input=$(cat); case \"$input\" in {}) exit 0;; esac; {refuse}", pats.join("|"))
}

/// The settings document a fork runs with: the live session's own `--settings` (inline JSON, else the file it names),
/// with the default permission mode, none of its own allow rules, and the [`fence_hook`] added to its PreToolUse hooks,
/// beside any it already had.
pub fn fork_settings(author: Option<&str>, allowed: &[String]) -> Result<String, String> {
    let mut doc: Value = match author.map(str::trim) {
        None | Some("") => json!({}),
        Some(inline) if inline.starts_with('{') => serde_json::from_str(inline).map_err(|e| format!("the live session's --settings is not JSON ({e})"))?,
        Some(path) => {
            let raw = fleetd_infra::fs::read_regular(Path::new(path)).map_err(|e| format!("the live session's --settings file {path}: {e}"))?;
            serde_json::from_slice(&raw).map_err(|e| format!("the live session's --settings file {path} is not JSON ({e})"))?
        }
    };
    let Some(top) = doc.as_object_mut() else { return Err("the live session's --settings is not a JSON object".to_owned()) };
    let perms = top.entry("permissions").or_insert_with(|| json!({}));
    let Some(perms) = perms.as_object_mut() else { return Err("the live session's --settings permissions is not an object".to_owned()) };
    perms.insert("defaultMode".to_owned(), json!("default"));
    perms.remove("allow");
    let hooks = top.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else { return Err("the live session's --settings hooks is not an object".to_owned()) };
    let pre = hooks.entry("PreToolUse").or_insert_with(|| json!([]));
    let Some(pre) = pre.as_array_mut() else { return Err("the live session's --settings PreToolUse hooks are not a list".to_owned()) };
    pre.push(json!({"matcher": "*", "hooks": [{"type": "command", "command": fence_hook(allowed)}]}));
    Ok(doc.to_string())
}

/// Claude Code as the experts start it: the resident's environment minus the seat and key names, with the words a seat's own
/// start gives it (duty/start.rs): no telemetry, its flags from the home's cache.
pub(crate) fn claude_command(exe: &str) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env_remove("FLEET_CHAT_NAME").env_remove("FLEETD_KEY_FILE").env_remove(crate::recipe::KEY_PLACE_ENV)
        .envs([("DISABLE_TELEMETRY", "1"), ("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF", "1"), ("DO_NOT_TRACK", "1")]);
    cmd
}

/// How one fork runs: the Claude Code program, the config home and cwd it runs in, the flags the live session was started
/// with, the tools it may run, the model it asks and its deadline.
#[derive(Debug, Clone)]
pub struct Run {
    pub claude_exe: String,
    pub config_home: Option<String>,
    pub cwd: Option<String>,
    /// The live session's own launch flags ([`launch_words`]); empty when no live process holds the session.
    pub launch: Vec<String>,
    /// The tools the fork may run (`experts.ask_allowed_tools`); every other call is refused ([`fence_hook`]).
    pub allowed_tools: Vec<String>,
    /// Where the fork's settings document ([`fork_settings`]) is written while it runs.
    pub settings_file: PathBuf,
    /// Where the tail of the fork's stream is kept after it ends (empty: nowhere).
    pub stream_file: PathBuf,
    /// How many bytes of the stream's tail are kept (`experts.ask_stream_keep_kib`).
    pub stream_keep_bytes: usize,
    pub model: String,
    pub timeout_s: f64,
}

impl Run {
    /// The argv after the program: the live session's launch flags but its settings, the fork's own settings, permission
    /// mode and allowed tools, then the session resumed as an unsaved fork. The question goes on stdin, so no word of it
    /// reads as a flag; the model is named once, the launch's own when it names one.
    pub fn args(&self, sid: &str) -> Vec<String> {
        let (mut args, _) = split_settings(&self.launch);
        args.extend(["--settings".to_owned(), self.settings_file.display().to_string(), "--permission-mode".to_owned(), "default".to_owned()]);
        if !self.allowed_tools.is_empty() {
            args.push("--allowedTools".to_owned());
            args.extend(self.allowed_tools.iter().cloned());
        }
        args.extend(["-p", "--resume", sid, "--fork-session", "--no-session-persistence"].map(str::to_owned));
        if launch_model(&self.launch).is_none() {
            args.extend(["--model".to_owned(), self.model.clone()]);
        }
        args.extend(["--output-format", "stream-json", "--verbose"].map(str::to_owned));
        args
    }

    /// The command line for a dry run and the record, the launch flags' values and the settings file left out (`…`).
    pub fn line(&self, sid: &str) -> String {
        let carried = split_settings(&self.launch).0.len() + 2;
        let shown: Vec<String> = self.args(sid).into_iter().enumerate()
            .map(|(at, w)| match (at < carried, w.split_once('=')) {
                (false, _) => w,
                (true, Some((name, _))) if name.starts_with("--") => format!("{name}=…"),
                (true, _) if w.starts_with("--") => w,
                (true, _) => "…".to_owned(),
            })
            .collect();
        format!("{} {} < QUESTION", self.claude_exe, shown.join(" "))
    }
}

/// One answered ask.
#[derive(Debug, Clone)]
pub struct Answer {
    pub text: String,
    /// The id Claude Code gave the fork (never persisted: --no-session-persistence).
    pub fork_session: Option<String>,
    /// The first request's usage: input, cache read, cache write.
    pub first_usage: Value,
    /// The whole run's usage, as the fork's result record totals it; null when it wrote none.
    pub usage: Value,
    /// The model the fork's own stream initialized with (its `system init` record): what the fork asked with, which is
    /// not always the model the ask named — the live session's launch flags carry their own `--model`.
    pub init_model: Option<String>,
    /// Seconds from the ask's start to the fork's start, and the fork's own run.
    pub prep_s: f64,
    pub elapsed_s: f64,
    /// Whether the author's transcript holds ([`Witness::holds`]): the author may append, the ask never writes.
    pub author_untouched: bool,
}

/// An ask that ended without an answer: why, and whether the author's transcript held when a fork had run (None: no fork
/// ran, so nothing could have touched it).
#[derive(Debug, Clone)]
pub struct Failed {
    pub why: String,
    pub author_untouched: Option<bool>,
}

impl From<String> for Failed {
    fn from(why: String) -> Failed {
        Failed { why, author_untouched: None }
    }
}

/// The length of the author's complete records at the witnessed length: through its last newline, so a record the
/// author is mid-way through writing is left out of the copy. Scans back from the witness's own tail.
fn complete_len(file: &std::fs::File, witness: &Witness) -> std::io::Result<Option<u64>> {
    let tail_start = witness.len - witness.tail.len() as u64;
    if let Some(at) = witness.tail.iter().rposition(|b| *b == b'\n') {
        return Ok(Some(tail_start + at as u64 + 1));
    }
    let mut end = tail_start;
    while end > 0 {
        let n = WITNESS_WINDOW.min(end);
        let chunk = read_at(file, end - n, n)?;
        if let Some(at) = chunk.iter().rposition(|b| *b == b'\n') {
            return Ok(Some(end - n + at as u64 + 1));
        }
        end -= n;
    }
    Ok(None)
}

/// Removes a file the ask wrote for its fork however the ask ends.
struct Removed(PathBuf);

impl Drop for Removed {
    // writes: fleet's own
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What an ask proves it left alone in the author's transcript: the file (device and inode), its length when the fork
/// started, and the bytes of a [`WITNESS_WINDOW`] at each end of that length.
struct Witness {
    dev: u64,
    ino: u64,
    len: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Witness {
    fn take(path: &Path) -> Result<Witness, String> {
        let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), false).map_err(|e| format!("{}: {e}", path.display()))?;
        let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a file", path.display()));
        }
        let (len, window) = (meta.len(), WITNESS_WINDOW.min(meta.len()));
        let head = read_at(&file, 0, window).map_err(|e| format!("{}: {e}", path.display()))?;
        let tail = read_at(&file, len - window, window).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Witness { dev: meta.dev(), ino: meta.ino(), len, head, tail })
    }

    /// Whether `path` is still the witnessed file, no shorter, with the same bytes at both ends of the witnessed length,
    /// and with none of `marks` (the fork's own id) in what was appended after it.
    fn holds(&self, path: &Path, marks: &[&str]) -> bool {
        // fail-open-allow: every read that fails answers false, so the ask reports the transcript changed, never untouched.
        let Ok(file) = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), false) else { return false };
        let Ok(meta) = file.metadata() else { return false };
        let window = self.head.len() as u64;
        if (meta.dev(), meta.ino()) != (self.dev, self.ino) || meta.len() < self.len
            || read_at(&file, 0, window).ok().as_ref() != Some(&self.head)
            || read_at(&file, self.len - window, window).ok().as_ref() != Some(&self.tail) {
            return false;
        }
        let overlap = marks.iter().map(|m| m.len() as u64).max().unwrap_or(0).saturating_sub(1);
        let mut at = self.len;
        while at < meta.len() {
            let n = SCAN_CHUNK.min(meta.len() - at);
            let Ok(chunk) = read_at(&file, at, n) else { return false };
            if marks.iter().any(|m| !m.is_empty() && chunk.windows(m.len()).any(|w| w == m.as_bytes())) {
                return false;
            }
            if at + n >= meta.len() {
                break;
            }
            at += n - overlap.min(n - 1);
        }
        true
    }
}

/// Keep the last `keep` bytes of a fork's stream at `path`, from a line's start, so an ask can be read after it ends.
// writes: fleet's own
fn keep_stream(path: &Path, out: &[u8], keep: usize) -> Result<(), String> {
    if keep == 0 || path.as_os_str().is_empty() {
        return Ok(());
    }
    let mut tail = &out[out.len().saturating_sub(keep)..];
    // Drop the window's first line only when it is a mid-record fragment: when the byte before the cut is not a
    // newline the window starts inside a record. When it is, the window starts at a line boundary, so every byte
    // kept is a whole record (job_0731e58777422561f78bca2d kept [] instead of its 8-byte last record).
    if tail.len() < out.len() && out[out.len() - keep - 1] != b'\n' {
        tail = tail.iter().position(|b| *b == b'\n').map_or(&tail[tail.len()..], |at| &tail[at + 1..]);
    }
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(tail).map_err(|e| format!("{}: {e}", path.display()))
}

/// The records before a compact boundary that it names as kept (`compactMetadata.preservedSegment` and
/// `preservedMessages`: Claude Code links them in again after the summary). Not `allUuids`, which also names records that
/// were never written. The anchor they are linked to is the summary after the boundary, so it is not one of them.
fn kept_uuids(boundary: &Value) -> std::collections::HashSet<String> {
    let mut kept = std::collections::HashSet::new();
    let Some(meta) = boundary.get("compactMetadata") else { return kept };
    for part in ["preservedSegment", "preservedMessages"].iter().filter_map(|p| meta.get(*p)) {
        let named = ["headUuid", "tailUuid"].iter().filter_map(|k| part.get(*k));
        let listed = part.get("uuids").and_then(Value::as_array).into_iter().flatten();
        kept.extend(named.chain(listed).filter_map(Value::as_str).map(str::to_owned));
    }
    for anchor in ["preservedSegment", "preservedMessages"].iter().filter_map(|p| meta.get(*p)?.get("anchorUuid")?.as_str()) {
        kept.remove(anchor);
    }
    kept
}

/// Find the newest main-chain `compact_boundary` line in `buf` whose following records form a
/// self-contained `parentUuid` chain (resolving both `uuid` and Claude Code v2.1 `copyOf` aliases)
/// from the newest main-chain record back to that `compact_boundary`. Returns its byte offset in `buf`.
fn self_contained_compact_tail(buf: &[u8]) -> Option<usize> {
    use std::collections::{HashMap, HashSet};

    let needle = b"compact_boundary";
    let mut search_end = buf.len();
    while search_end >= needle.len() {
        let pos = buf[..search_end]
            .windows(needle.len())
            .rposition(|w| w == needle)?;
        let line_start = buf[..pos].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let line_end = buf[pos..].iter().position(|&b| b == b'\n').map_or(buf.len(), |i| pos + i);
        search_end = line_start;
        let Ok(cb) = fleetd_infra::json::decode::<Value>(&buf[line_start..line_end]) else {
            continue;
        };
        let is_main_cb = cb.get("type").and_then(Value::as_str) == Some("system")
            && cb.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
            && cb.get("isSidechain").and_then(Value::as_bool) != Some(true)
            && cb.get("parentUuid").is_none_or(Value::is_null);
        let Some(cb_uuid) = is_main_cb
            .then(|| cb.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty()))
            .flatten()
        else {
            continue;
        };

        let mut by_id: HashMap<String, Option<String>> = HashMap::new();
        let mut last_main: Option<String> = None;
        for raw in buf[line_start..].split(|&b| b == b'\n') {
            if raw.is_empty() {
                continue;
            }
            let Ok(rec) = fleetd_infra::json::decode::<Value>(raw) else {
                continue;
            };
            let Some(uuid) = rec.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let parent = rec
                .get("parentUuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            by_id.insert(uuid.to_owned(), parent.clone());
            if let Some(copy_of) = rec.get("copyOf").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                by_id.entry(copy_of.to_owned()).or_insert(parent);
            }
            let main_kind = matches!(
                rec.get("type").and_then(Value::as_str),
                Some("user" | "assistant" | "attachment" | "system")
            );
            if main_kind && rec.get("isSidechain").and_then(Value::as_bool) != Some(true) {
                last_main = Some(uuid.to_owned());
            }
        }

        let Some(mut cur) = last_main else { continue };
        let mut seen: HashSet<String> = HashSet::new();
        let mut reached_cb = false;
        while seen.insert(cur.clone()) {
            if cur == cb_uuid {
                reached_cb = true;
                break;
            }
            match by_id.get(&cur).and_then(|p| p.as_ref()) {
                Some(parent) => cur = parent.clone(),
                None => break,
            }
        }
        if reached_cb {
            // The records the boundary names as kept lie before it, and a resume loads them too: the cut starts at the
            // earliest. One not in these bytes: no cut here, the caller reads farther back or copies the whole file.
            let mut kept = kept_uuids(&cb);
            let (mut offset, mut from) = (line_start, line_start);
            for line in buf[..line_start].split_inclusive(|&b| b == b'\n').rev() {
                if kept.is_empty() {
                    break;
                }
                offset -= line.len();
                let found = fleetd_infra::json::decode::<Value>(line.trim_ascii_end()).ok()
                    .and_then(|rec| rec.get("uuid").and_then(Value::as_str).map(|u| kept.remove(u)));
                if found == Some(true) {
                    from = offset;
                }
            }
            return kept.is_empty().then_some(from);
        }
    }
    None
}

/// The bytes of `author`'s `0..end` from its newest self-contained main-chain `compact_boundary` (and what that boundary
/// keeps), reading back from `end` in `steps`; None when no such cut is in them. The one cut an ask's fork copy and a
/// restart's small copy ([`small_copy`]) share.
fn compact_tail(author: &std::fs::File, end: u64, steps: &[u64]) -> std::io::Result<Option<Vec<u8>>> {
    let mut tail: Vec<u8> = Vec::new();
    let mut covered: u64 = 0;
    for &step in steps {
        let target = step.min(end);
        if target <= covered {
            break;
        }
        let mut prefix = read_at(author, end - target, target - covered)?;
        prefix.extend_from_slice(&tail);
        tail = prefix;
        covered = target;
        let valid_start = if covered < end {
            tail.iter().position(|&b| b == b'\n').map_or(tail.len(), |i| i + 1)
        } else {
            0
        };
        if let Some(rel) = self_contained_compact_tail(&tail[valid_start..]) {
            tail.drain(..valid_start + rel);
            if covered >= fleetd_infra::fs::COLD_FADVISE_BYTES {
                fleetd_infra::fs::fadvise_dontneed_range(author, end - covered, covered);
            }
            return Ok(Some(tail));
        }
    }
    Ok(None)
}

/// How far back a restart's small copy reads for its compaction boundary.
const RESTART_COPY_STEPS: [u64; 5] = [2 << 20, 8 << 20, 32 << 20, 128 << 20, 256 << 20];

/// Write at `new` the conversation of `old` (session `old_id`) from its last compaction on, as session `new_id`: its
/// complete records from the newest self-contained `compact_boundary`, each naming `new_id`. Claude Code loads no more of
/// a large transcript than that. `old` is only read. Err, with nothing left at `new`, whenever the copy cannot be proven:
/// no such boundary, ids of two lengths, `old` written while it was read, or a write that did not hold (a full disk).
// writes: <the agent's claude home>/projects, a new file only; asked fleet seat relaunch
pub(crate) fn small_copy(old: &Path, new: &Path, old_id: &str, new_id: &str) -> Result<u64, String> {
    let said = |e: std::io::Error| format!("{}: {e}", old.display());
    if old_id.len() != new_id.len() {
        return Err(format!("session {old_id} is not named by a uuid"));
    }
    let author = fleetd_infra::fs::open_no_follow(old, std::fs::OpenOptions::new().read(true), false).map_err(said)?;
    let end = author.metadata().map_err(said)?.len();
    let mut tail = compact_tail(&author, end, &RESTART_COPY_STEPS).map_err(said)?
        .ok_or_else(|| format!("no self-contained compaction boundary in its last {} MB", RESTART_COPY_STEPS[RESTART_COPY_STEPS.len() - 1] >> 20))?;
    if !tail.ends_with(b"\n") {
        return Err("the last conversation record has no final newline".to_owned());
    }
    if tail.len() as u64 >= end {
        return Err("a copy from its last compaction would be no smaller".to_owned());
    }
    for key in ["sessionId", "session_id"] {
        let (from, to) = (format!("\"{key}\":\"{old_id}\""), format!("\"{key}\":\"{new_id}\""));
        let mut at = 0;
        while let Some(found) = tail[at..].windows(from.len()).position(|w| w == from.as_bytes()) {
            at += found;
            tail[at..at + from.len()].copy_from_slice(to.as_bytes());
            at += from.len();
        }
    }
    if author.metadata().map_err(said)?.len() != end {
        return Err(format!("{} was written while it was copied", old.display()));
    }
    let part = new.with_extension("part");
    let wrote = fleetd_infra::fs::open_no_follow(&part, std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .and_then(|mut file| file.write_all(&tail).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&part, new));
    wrote.map(|()| tail.len() as u64).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        format!("the copy {}: {e}", new.display())
    })
}

/// Copy the resumable prefix of `author` (`0..end`) into `dest`. For large compacted transcripts,
/// copies only the verified self-contained tail from the newest main-chain `compact_boundary`
/// (avoiding multi-GB ext4 copies while falling back cleanly to `0..end` when uncompacted or
/// whenever any parent reference crosses before the boundary).
fn copy_for_fork(author: &std::fs::File, end: u64, dest: &mut std::fs::File) -> std::io::Result<u64> {
    if end > COMPACT_COPY_MIN_BYTES {
        if let Some(tail) = compact_tail(author, end, &COMPACT_COPY_STEPS)? {
            dest.write_all(&tail)?;
            return Ok(tail.len() as u64);
        }
    }
    let copied = std::io::copy(&mut std::io::Read::take(author, end), dest)?;
    if copied != end {
        return Err(std::io::Error::other(format!("took {copied} of {end} bytes")));
    }
    if end >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed_range(author, 0, end);
    }
    Ok(copied)
}

/// Ask `question` of the session `sid`, whose transcript is `transcript`, on Claude Code's unsaved fork of a copy of it
/// named `copy_id`. Every ending after the fork ran says whether the author's transcript held.
// writes: fleet's own
pub fn ask(transcript: &Path, sid: &str, question: &str, run: &Run, copy_id: &str) -> Result<Answer, Failed> {
    if !valid_session(sid) {
        return Err(format!("{} is no session id a fork can resume", crate::pytext::py_repr(sid)).into());
    }
    if !valid_session(copy_id) || copy_id == sid {
        return Err(format!("{} is no id a copy can take", crate::pytext::py_repr(copy_id)).into());
    }
    let started = Instant::now();
    // The fork's settings: the live session's own, fenced. Written first, so a fence that cannot be written runs nothing.
    let (_, author_settings) = split_settings(&run.launch);
    let settings = fork_settings(author_settings.as_deref(), &run.allowed_tools)?;
    let mut fence = fleetd_infra::fs::open_no_follow(&run.settings_file, std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| format!("the fork's settings {}: {e}", run.settings_file.display()))?;
    let fence_file = Removed(run.settings_file.clone());
    fence.write_all(settings.as_bytes()).and_then(|()| fence.sync_all()).map_err(|e| format!("the fork's settings {}: {e}", fence_file.0.display()))?;
    drop(fence);
    let witness = Witness::take(transcript)?;
    if witness.len == 0 {
        return Err(format!("{} holds no record to fork", transcript.display()).into());
    }
    // The copy: the author's complete records, copied by the kernel (std::io::copy between files is copy_file_range) and
    // never synced, since the fork reads it through the same page cache. Removed however the ask ends.
    let author = fleetd_infra::fs::open_no_follow(transcript, std::fs::OpenOptions::new().read(true), false).map_err(|e| format!("{}: {e}", transcript.display()))?;
    let end = complete_len(&author, &witness).map_err(|e| format!("{}: {e}", transcript.display()))?
        .ok_or_else(|| format!("{} holds no complete record to fork", transcript.display()))?;
    let dir = transcript.parent().ok_or_else(|| format!("{} has no folder", transcript.display()))?;
    let copy_path = dir.join(format!("{copy_id}.jsonl"));
    let mut dest = fleetd_infra::fs::open_no_follow(&copy_path, std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| format!("the fork's copy {}: {e}", copy_path.display()))?;
    let copy = Removed(copy_path);
    copy_for_fork(&author, end, &mut dest).map_err(|e| format!("the fork's copy {}: {e}", copy.0.display()))?;
    drop((dest, author));

    let mut cmd = claude_command(&run.claude_exe);
    cmd.args(run.args(copy_id));
    if let Some(home) = &run.config_home {
        crate::sessions_catalog::pin_claude_home(&mut cmd, home);
    }
    if let Some(cwd) = run.cwd.as_deref().filter(|c| Path::new(c).is_dir()) {
        cmd.current_dir(cwd);
    }
    let timeout = Duration::try_from_secs_f64(run.timeout_s).unwrap_or(Duration::from_secs(180));
    let prep_s = started.elapsed().as_secs_f64();
    let forked = Instant::now();
    let done = run_to_first_answer(&mut cmd, question.as_bytes(), timeout).map_err(|e| format!("{} did not start: {e}", run.claude_exe))?;
    drop(copy);
    let elapsed_s = forked.elapsed().as_secs_f64();
    if let Err(why) = keep_stream(&run.stream_file, &done.out, run.stream_keep_bytes) {
        eprintln!("fleet expert ask: the fork's stream was not kept: {why}");
    }
    let (result_text, fork_session, first_usage, usage, init_model, failed) = read_stream(&done.out);
    // The first reply that ended a turn is the answer; the result record is the fallback for a stream with no such reply.
    let first = first_answer(&done.out);
    let (text, failed) = if first.is_some() { (first, false) } else { (result_text, failed) };
    let marks: Vec<&str> = fork_session.as_deref().filter(|f| *f != sid).into_iter().chain([copy_id]).collect();
    let author_untouched = witness.holds(transcript, &marks);
    let failed_with = |why: String| Failed { why, author_untouched: Some(author_untouched) };
    if !done.finished() && !done.answered {
        return Err(failed_with(format!("the fork timed out after {:.0}s (experts.ask_timeout_s); {}", run.timeout_s, progress(&done.out))));
    }
    if !(done.answered || done.ok()) || failed || text.is_none() {
        let why = if done.err.is_empty() { text.unwrap_or_default() } else { done.err_text() };
        return Err(failed_with(format!("the fork failed ({}): {}", done.status.map_or_else(|| "no status".to_owned(), |s| s.to_string()), crate::pytext::clip(why.trim(), 400))));
    }
    let text = text.unwrap_or_default();
    if text.trim().is_empty() {
        return Err(failed_with(format!("the fork ended with no answer: {}", ending(&done.out))));
    }
    Ok(Answer { text, fork_session, first_usage, usage, init_model, prep_s, elapsed_s, author_untouched })
}

/// A fork run that may end at its answer: what [`fleetd_infra::child::Bounded`] holds, and whether the answer arrived
/// and the fork was ended there.
struct Forked {
    status: Option<std::process::ExitStatus>,
    out: Vec<u8>,
    err: Vec<u8>,
    answered: bool,
}

impl Forked {
    fn finished(&self) -> bool {
        self.status.is_some()
    }
    fn ok(&self) -> bool {
        self.status.is_some_and(|s| s.success())
    }
    fn err_text(&self) -> String {
        String::from_utf8_lossy(&self.err).into_owned()
    }
}

/// Finds the answer in a fork's stream as it arrives: the first model reply that holds text and no tool call, known to be
/// whole once the next record (another reply, a user record such as an inherited re-prompt, the result) follows it. A
/// fork inherits the author's stop-time re-prompts (a goal, a loop), so it would go on past its answer; the caller ends
/// it here. Claude Code streams a reply one content block per record, events sharing a message id being one reply, and
/// gives no stop_reason on them. A subagent's replies (a parent_tool_use_id) are not the fork's.
#[derive(Default)]
struct AnswerScan {
    pending: Vec<u8>,
    id: Option<String>,
    text: String,
    disqualified: bool,
}

impl AnswerScan {
    /// Feed stream bytes; the answer once a whole text-only reply is followed by another record.
    fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        self.pending.extend_from_slice(bytes);
        while let Some(at) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=at).collect();
            if let Some(answer) = self.line(&line) {
                return Some(answer);
            }
        }
        None
    }

    /// The stream ended: a reply still open is whole.
    fn end(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.pending);
        self.line(&rest).or_else(|| self.close())
    }

    fn line(&mut self, line: &[u8]) -> Option<String> {
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line) else { return None };
        if rec.get("parent_tool_use_id").is_some_and(|id| !id.is_null()) {
            return None;
        }
        match rec.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let id = rec["message"].get("id").and_then(Value::as_str).map(str::to_owned);
                let answer = if id.is_none() || id != self.id { self.close() } else { None };
                self.id = id;
                self.disqualified |= rec.get("error").is_some_and(|e| !e.is_null()) || rec["isApiErrorMessage"] == true;
                for block in rec["message"].get("content").and_then(Value::as_array).into_iter().flatten() {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => self.disqualified = true,
                        Some("text") => self.text.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
                        _ => {}
                    }
                }
                answer
            }
            // A tool can finish while the same assistant message is still streaming.
            Some("user") if rec["message"]["content"].as_array().is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result")) => {
                None
            }
            Some("result") if result_failed(&rec) => {
                self.close();
                None
            }
            Some("user" | "result") => self.close(),
            _ => None,
        }
    }

    fn close(&mut self) -> Option<String> {
        let (text, disqualified) = (std::mem::take(&mut self.text), std::mem::take(&mut self.disqualified));
        self.id = None;
        (!disqualified && !text.trim().is_empty()).then_some(text)
    }
}

/// The answer of a whole stream: the first reply that ended a turn with text.
fn first_answer(out: &[u8]) -> Option<String> {
    let mut scan = AnswerScan::default();
    scan.feed(out).or_else(|| scan.end())
}

/// [`fleetd_infra::child::bounded`] that ends the fork's process group the moment its answer is in the stream, so the
/// re-prompts it inherited cost no further request. Killed at `timeout` as bounded is, with the stream so far kept.
fn run_to_first_answer(cmd: &mut Command, stdin: &[u8], timeout: Duration) -> std::io::Result<Forked> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let deadline = Instant::now().checked_add(timeout).ok_or_else(|| std::io::Error::other("unrepresentable fork deadline"))?;
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    fleetd_infra::nofile::restore_in_child(cmd);
    let mut child = cmd.spawn()?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let mut stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout pipe"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| std::io::Error::other("no stderr pipe"))?;
    let mut pipe_in = child.stdin.take().ok_or_else(|| std::io::Error::other("no stdin pipe"))?;
    let question = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = pipe_in.write_all(&question);
    });
    let err_reader = std::thread::spawn(move || {
        fleetd_infra::dutyio::fold("expert-fork-err", || {
            let mut err = Vec::new();
            let _ = stderr.read_to_end(&mut err);
            err
        })
    });
    let out_reader = std::thread::spawn(move || {
        fleetd_infra::dutyio::fold("expert-fork-out", || {
            let mut buf = [0u8; 16 << 10];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        })
    });
    let (mut out, mut scan, mut answered, mut expired) = (Vec::new(), AnswerScan::default(), false, false);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            expired = true;
            break;
        }
        match rx.recv_timeout(left) {
            Ok(chunk) => {
                out.extend_from_slice(&chunk);
                if scan.feed(&chunk).is_some() {
                    answered = true;
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                expired = true;
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if scan.end().is_some() {
                    answered = true;
                    break;
                }
                // stdout EOF is not child exit. Keep the group leader unreaped while a
                // descendant can still hold stderr or stdin, as child::bounded does.
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        expired = true;
                        break;
                    }
                    if feeder.is_finished() && err_reader.is_finished() && fleetd_infra::child::exited_unreaped(&mut child).unwrap_or(false) {
                        break;
                    }
                    std::thread::sleep(left.min(Duration::from_millis(10)));
                }
                break;
            }
        }
    }
    if answered || expired {
        let _ = fleetd_infra::isolation::kill_process_group(child.id());
    }
    let status = child.wait()?;
    if feeder.is_finished() { let _ = feeder.join(); }
    if out_reader.is_finished() { let _ = out_reader.join(); }
    while let Ok(chunk) = rx.try_recv() {
        if !answered {
            out.extend_from_slice(&chunk);
        }
    }
    let err = if err_reader.is_finished() { err_reader.join().unwrap_or_default() } else { Vec::new() };
    Ok(Forked { status: (!expired).then_some(status), out, err, answered })
}

/// How a fork's stream ended, for a fork that wrote no answer: what its last model reply held, how many tool calls came
/// back as errors, and the result record's turns and stop. Claude Code streams a reply one content block per event, so
/// events sharing a message id are one reply.
fn ending(out: &[u8]) -> String {
    let (mut replies, mut errors, mut last_id, mut last): (usize, usize, Option<String>, Vec<String>) = (0, 0, None, Vec::new());
    let mut result = Value::Null;
    for line in out.split(|b| *b == b'\n') {
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line) else { continue };
        match rec.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let id = rec["message"].get("id").and_then(Value::as_str).map(str::to_owned);
                if id.is_none() || id != last_id {
                    replies += 1;
                    last.clear();
                }
                last_id = id;
                for block in rec["message"].get("content").and_then(Value::as_array).into_iter().flatten() {
                    last.push(match block.get("type").and_then(Value::as_str).unwrap_or("?") {
                        "tool_use" => format!("tool_use {}", block.get("name").and_then(Value::as_str).unwrap_or("?")),
                        "text" if block.get("text").and_then(Value::as_str).is_none_or(|t| t.trim().is_empty()) => "empty text".to_owned(),
                        kind => kind.to_owned(),
                    });
                }
            }
            Some("user") => {
                errors += rec["message"].get("content").and_then(Value::as_array).into_iter().flatten()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result") && b.get("is_error").and_then(Value::as_bool) == Some(true))
                    .count();
            }
            Some("result") => result = rec,
            _ => {}
        }
    }
    let held = if replies == 0 { "no model reply".to_owned() } else if last.is_empty() { "a last reply with no content".to_owned() } else { format!("a last reply holding [{}]", last.join(", ")) };
    let field = |k: &str| result.get(k).map_or_else(|| "-".to_owned(), |v| v.as_str().map_or_else(|| v.to_string(), str::to_owned));
    format!("its stream showed {replies} model repl{} and {held}; {errors} tool call{} came back as an error; the result was {}, {} turns, stop {}, terminal {}",
        if replies == 1 { "y" } else { "ies" }, if errors == 1 { "" } else { "s" }, field("subtype"), field("num_turns"), field("stop_reason"), field("terminal_reason"))
}

/// What a fork's stream showed before its deadline: how many model replies, and the system events past the hooks (an
/// `init`, a compaction), so a fork that timed out says what it was doing.
fn progress(out: &[u8]) -> String {
    let (mut replies, mut events): (usize, Vec<String>) = (0, Vec::new());
    for line in out.split(|b| *b == b'\n') {
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line) else { continue };
        match rec.get("type").and_then(Value::as_str) {
            Some("assistant") => replies += 1,
            Some("system") => {
                let sub = rec.get("subtype").and_then(Value::as_str).unwrap_or("?");
                if !sub.starts_with("hook_") && events.last().map(String::as_str) != Some(sub) {
                    events.push(sub.to_owned());
                }
            }
            _ => {}
        }
    }
    format!("its stream had shown {replies} model repl{} and the system events [{}]", if replies == 1 { "y" } else { "ies" }, events.join(", "))
}

fn result_failed(rec: &Value) -> bool {
    rec.get("is_error").and_then(Value::as_bool).unwrap_or(false) || rec.get("subtype").and_then(Value::as_str).is_some_and(|s| s != "success")
}

/// The answer, the fork's id, the first request's usage, the fork's init model and whether the result is an error,
/// from stream-json lines.
fn read_stream(out: &[u8]) -> (Option<String>, Option<String>, Value, Value, Option<String>, bool) {
    let (mut text, mut sid, mut first, mut total, mut init_model, mut failed) = (None, None, Value::Null, Value::Null, None, false);
    for line in out.split(|b| *b == b'\n') {
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line) else { continue };
        let kind = rec.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(s) = rec.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            sid = Some(s.to_owned());
        }
        match kind {
            "assistant" if first.is_null() => {
                if let Some(u) = rec["message"].get("usage").filter(|u| u.is_object()) {
                    first = json!({
                        "input_tokens": int(u.get("input_tokens")),
                        "cache_read_input_tokens": int(u.get("cache_read_input_tokens")),
                        "cache_creation_input_tokens": int(u.get("cache_creation_input_tokens")),
                    });
                }
            }
            "system" if init_model.is_none() && rec.get("subtype").and_then(Value::as_str) == Some("init") => {
                init_model = rec.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned);
            }
            "result" => {
                failed = result_failed(&rec);
                total = rec["usage"].clone();
                text = rec.get("result").and_then(Value::as_str).map(str::to_owned);
            }
            _ => {}
        }
    }
    (text, sid, first, total, init_model, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: reached-people: a question to an expert ran Claude Code with its telemetry on.
    #[test]
    fn claude_code_starts_with_its_telemetry_off() {
        let done = claude_command("/bin/sh").args(["-c", "echo $DISABLE_TELEMETRY$DO_NOT_TRACK$CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF"]).output().unwrap();
        assert_eq!(done.stdout, b"111\n");
    }

    fn rec(ts: &str, model: &str, made_1h: i64, made_5m: i64) -> String {
        json!({"type": "assistant", "timestamp": ts, "cwd": "/w", "message": {"model": model, "usage": {"input_tokens": 2, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": made_1h + made_5m,
            "cache_creation": {"ephemeral_1h_input_tokens": made_1h, "ephemeral_5m_input_tokens": made_5m}}}}).to_string()
    }

    #[test]
    fn warmth_reads_the_last_request_and_the_tier_of_the_last_cache_write() {
        let t0 = crate::experts::parse_iso(Some(&json!("2026-12-18T09:00:00Z"))).unwrap();
        // The last request only read the cache; the write before it was 1h-tier, so the 1h TTL holds.
        let text = [rec("2026-12-18T08:59:00Z", "m-old", 50, 0), rec("2026-12-18T09:00:00Z", "m-new", 0, 0), "{\"type\":\"user\",\"cwd\":\"/later\"}".to_owned(), String::new()].join("\n");
        let w = warmth(text.as_bytes(), t0 + 120.0, 3600.0);
        assert_eq!((w.model.as_deref(), w.cwd.as_deref(), w.ttl_s, w.warm, w.context_tokens), (Some("m-new"), Some("/later"), 3600.0, true, 1002));
        assert_eq!(w.age_s, Some(120.0));
        // Past the TTL is cold.
        assert!(!warmth(text.as_bytes(), t0 + 3601.0, 3600.0).warm);
        // A 5-minute write caps the TTL at 300s whatever the setting says; the setting caps a 1h write.
        let five = rec("2026-12-18T09:00:00Z", "m", 0, 9);
        assert_eq!(warmth(five.as_bytes(), t0 + 301.0, 3600.0).ttl_s, 300.0);
        assert!(!warmth(five.as_bytes(), t0 + 301.0, 3600.0).warm);
        assert_eq!(warmth(text.as_bytes(), t0, 600.0).ttl_s, 600.0);
        // A synthetic record and a transcript with no request are no request: cold, age unknown.
        let synth = rec("2026-12-18T09:00:00Z", "<synthetic>", 0, 0);
        let w = warmth(synth.as_bytes(), t0, 3600.0);
        assert_eq!((w.age_s, w.warm, w.model), (None, false, None));
    }

    #[test]
    fn read_warmth_stops_at_a_foreign_model_but_scans_on_for_a_claude_one() {
        let dir = std::env::temp_dir().join(format!("warmth-foreign-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::experts::parse_iso(Some(&json!("2026-12-18T09:00:00Z"))).unwrap() + 60.0;
        // Over WARMTH_SPAN so the first tail window cannot hold the file: the newest request — no cwd of its own and
        // no cache-write tier near it — ends the transcript, and the cwd and tier facts sit at its head.
        let deep = json!({"type":"assistant","timestamp":"2026-12-18T08:00:00Z","cwd":"/deep","message":{"model":"claude-old","usage":{"input_tokens":2,"cache_read_input_tokens":1000,"cache_creation_input_tokens":50,"cache_creation":{"ephemeral_1h_input_tokens":50,"ephemeral_5m_input_tokens":0}}}}).to_string();
        let pad = json!({"type":"user","pad":"x".repeat((WARMTH_SPAN + (1 << 20)) as usize)}).to_string();
        for model in ["glm-5.4", "claude-test-1"] {
            let path = dir.join(format!("{model}.jsonl"));
            let newest = json!({"type":"assistant","timestamp":"2026-12-18T09:00:00Z","message":{"model":model,"usage":{"input_tokens":2,"cache_read_input_tokens":1000,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0}}}}).to_string();
            std::fs::write(&path, format!("{deep}\n{pad}\n{newest}\n")).unwrap();
            let early = read_warmth(&path, now, 3600.0, true).unwrap();
            assert_eq!(early.model.as_deref(), Some(model));
            let full = read_warmth(&path, now, 3600.0, false).unwrap();
            assert_eq!((full.cwd.as_deref(), full.tier_s), (Some("/deep"), Some(3600.0)), "the unscoped scan still reaches the deep facts");
            if is_claude_model(model) {
                assert_eq!((early.cwd.as_deref(), early.tier_s), (Some("/deep"), Some(3600.0)), "a Claude model never stops the scan early");
            } else {
                assert!(early.cwd.is_none() && early.tier_s.is_none(), "a foreign model's partial warmth keeps only what the tail held");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_words_keep_the_flags_that_shape_requests_and_drop_the_run_of_the_live_process() {
        let argv: Vec<String> = [
            "/v/9.9.9", "--disallowedTools", "EnterPlanMode", "Agent(fork)", "--dangerously-skip-permissions", "--model", "m-1",
            "--permission-mode", "bypassPermissions", "--allowedTools", "Bash",
            "--resume", "s-1", "Back after a restart.", "--settings={\"env\":{}}", "--name", "seat (o_o)", "--mcp-config",
            "--strict-mcp-config", "--add-dir", "/a", "/b", "--", "--model", "late",
        ].map(str::to_owned).to_vec();
        let words = launch_words(&argv);
        assert_eq!(words, [
            "--disallowedTools", "EnterPlanMode", "Agent(fork)", "--model", "m-1",
            "--settings={\"env\":{}}", "--strict-mcp-config", "--add-dir", "/a", "/b",
        ].map(str::to_owned).to_vec(), "what the live process may run is never carried, a variadic flag with no value is dropped, and nothing past -- is read");
        assert_eq!(launch_flags(&words), ["--disallowedTools", "--model", "--settings", "--strict-mcp-config", "--add-dir"]);
        assert_eq!(launch_model(&words).as_deref(), Some("m-1"));
        assert_eq!(launch_model(&["--model=m-2".to_owned()]).as_deref(), Some("m-2"));
        let run = Run {
            claude_exe: "claude".into(), config_home: None, cwd: None, launch: words, allowed_tools: vec!["Read".into()],
            settings_file: PathBuf::from("/s/a.settings.json"), stream_file: PathBuf::new(), stream_keep_bytes: 0, model: "other".into(), timeout_s: 1.0,
        };
        let args = run.args("c-1");
        assert_eq!(args.iter().filter(|a| *a == "--model").count(), 1, "{args:?}");
        assert!(!args.iter().any(|a| a == "other" || a.starts_with("--settings=")), "{args:?}");
        let at = args.iter().position(|a| a == "--settings").unwrap();
        assert_eq!(args[at..at + 6], ["--settings", "/s/a.settings.json", "--permission-mode", "default", "--allowedTools", "Read"], "{args:?}");
        let line = run.line("c-1");
        assert!(!line.contains("EnterPlanMode") && !line.contains("env") && !line.contains("/s/a") && line.contains("--settings … --permission-mode default") && line.contains("--resume c-1"), "{line}");
    }

    #[test]
    fn fork_settings_keep_the_authors_document_and_add_the_fence() {
        let allowed: Vec<String> = vec!["Read".into(), "Grep".into(), "Bash(git log:*)".into()];
        let inline = fork_settings(Some(r#"{"env":{"A":"1"},"permissions":{"defaultMode":"bypassPermissions","allow":["Bash"],"deny":["Edit"]},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[]}]}}"#), &allowed).unwrap();
        let doc: Value = serde_json::from_str(&inline).unwrap();
        assert_eq!(doc["env"], json!({"A": "1"}));
        assert_eq!(doc["permissions"], json!({"defaultMode": "default", "deny": ["Edit"]}), "the author's allow rules and mode go, its deny rules stay");
        assert_eq!(doc["hooks"]["PreToolUse"].as_array().map(Vec::len), Some(2), "the author's hook stays beside the fence");
        let hook = doc["hooks"]["PreToolUse"][1]["hooks"][0]["command"].as_str().unwrap();
        assert!(hook.contains(r#""tool_name":"Read""#) && hook.contains(r#""tool_name":"Grep""#) && !hook.contains("git log"), "{hook}");
        let dir = std::env::temp_dir().join(format!("fork-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("s.json");
        std::fs::write(&file, r#"{"env":{"B":"2"}}"#).unwrap();
        let from_file: Value = serde_json::from_str(&fork_settings(Some(&file.display().to_string()), &allowed).unwrap()).unwrap();
        assert_eq!(from_file["env"], json!({"B": "2"}));
        assert_eq!(serde_json::from_str::<Value>(&fork_settings(None, &[]).unwrap()).unwrap()["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str(),
            Some("cat > /dev/null; echo 'an expert ask fork may run only: no tool' >&2; exit 2"));
        assert!(fork_settings(Some("[1]"), &allowed).is_err() && fork_settings(Some("{not json"), &allowed).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fork_that_runs_out_of_time_says_what_its_stream_showed() {
        let out = br#"{"type":"system","subtype":"hook_started"}
{"type":"system","subtype":"init"}
{"type":"system","subtype":"status"}
{"type":"system","subtype":"status"}
{"type":"system","subtype":"compact_boundary"}
"#;
        assert_eq!(progress(out), "its stream had shown 0 model replies and the system events [init, status, compact_boundary]");
    }


    /// danger: lost-data: a seat resumed on a copy that is not its conversation, or a copy that wrote into the old file.
    #[test]
    fn a_small_copy_holds_the_last_compaction_on_under_the_new_id_and_leaves_the_old_file_alone() {
        let (old_id, new_id) = ("00000000-0000-4000-8000-00000000000a", "00000000-0000-4000-8000-00000000000b");
        let dir = std::env::temp_dir().join(format!("small-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (old, new) = (dir.join("old.jsonl"), dir.join("new.jsonl"));
        let row = |v: Value| v.to_string() + "\n";
        let before = row(json!({"type": "user", "uuid": "a", "sessionId": old_id, "message": "BEFORE"}));
        let after = row(json!({"type": "system", "subtype": "compact_boundary", "uuid": "b", "parentUuid": null, "sessionId": old_id}))
            + &row(json!({"type": "user", "uuid": "c", "parentUuid": "b", "sessionId": old_id, "message": format!("said of {old_id}")}))
            + &row(json!({"type": "custom-title", "customTitle": "t", "sessionId": old_id}));
        std::fs::write(&old, before.clone() + &after).unwrap();
        let size = small_copy(&old, &new, old_id, new_id).unwrap();
        let copy = std::fs::read_to_string(&new).unwrap();
        assert_eq!(copy, after.replace(&format!("\"sessionId\":\"{old_id}\""), &format!("\"sessionId\":\"{new_id}\"")), "from the boundary on, and only the ids move");
        assert!(size as usize == copy.len() && copy.contains(&format!("said of {old_id}")));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), before.clone() + &after);
        // Even valid JSON without its final newline must not lose the last record on restart.
        let unterminated = before.clone() + after.strip_suffix('\n').unwrap();
        // No boundary, boundary at the first byte, or unterminated tail: no copy and nothing left behind.
        for text in [before, after, unterminated] {
            std::fs::write(&old, text).unwrap();
            assert!(small_copy(&old, &dir.join("none.jsonl"), old_id, new_id).is_err());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: a cut at the boundary left out the records it keeps, so the expert lost its newest turns.
    #[test]
    fn the_cut_starts_at_the_first_record_the_newest_boundary_keeps() {
        let user = |uuid: &str, parent: &str| json!({"type": "user", "uuid": uuid, "parentUuid": parent}).to_string() + "\n";
        let boundary = |uuid: &str, kept: &[&str]| json!({"type": "system", "subtype": "compact_boundary", "uuid": uuid, "parentUuid": null,
            "compactMetadata": {"preservedMessages": {"anchorUuid": "s", "uuids": kept, "allUuids": ["never-written"]}}}).to_string() + "\n";
        let old = user("a", "") + &boundary("b1", &[]) + &user("k1", "b1") + &user("k2", "k1");
        let after = |b: &str| user("s", b) + &user("n", "s");
        let text = old.clone() + &boundary("b2", &["k1", "k2", "s"]) + &after("b2");
        assert_eq!(self_contained_compact_tail(text.as_bytes()), text.find(&user("k1", "b1")));
        assert_eq!(self_contained_compact_tail((old.clone() + &boundary("b2", &[]) + &after("b2")).as_bytes()), Some(old.len()));
        assert_eq!(self_contained_compact_tail((old + &boundary("b2", &["gone"]) + &after("b2")).as_bytes()), None);
    }

    fn scratch_file(tag: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("expert-fork-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn the_witness_allows_an_append_and_sees_a_rewrite_a_truncation_a_replacement_and_the_forks_id() {
        let body: Vec<u8> = (0..3 * WITNESS_WINDOW).map(|i| b'a' + (i % 26) as u8).collect();
        let path = scratch_file("witness", &body);
        let w = Witness::take(&path).unwrap();
        let append = |bytes: &[u8]| std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(bytes).unwrap();
        append(b"{\"sessionId\":\"author\"}\n");
        assert!(w.holds(&path, &["f-fork"]), "the author's own append");
        // The fork's id past the witnessed length, even across a scan chunk's edge.
        let pad = vec![b'.'; (SCAN_CHUNK - 3) as usize];
        append(&pad);
        append(b"f-fork");
        assert!(!w.holds(&path, &["f-fork"]), "a record naming the fork");
        // A byte changed inside either window, a shorter file, a file put in its place.
        let mut changed = body.clone();
        changed[3] = b'#';
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().write_all_at(&changed[..8], 0).unwrap();
        assert!(!w.holds(&path, &[]), "a rewritten head");
        let w = Witness::take(&path).unwrap();
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(w.len - 1).unwrap();
        assert!(!w.holds(&path, &[]), "a truncation");
        let w = Witness::take(&path).unwrap();
        let other = path.with_extension("other");
        std::fs::write(&other, std::fs::read(&path).unwrap()).unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert!(!w.holds(&path, &[]), "another file under the same name");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_kept_stream_is_its_tail_from_a_line_start() {
        let out = b"{\"a\":1}\n{\"b\":2}\n{\"c\":3}\n";
        let path = scratch_file("keep", b"");
        std::fs::remove_file(&path).unwrap();
        keep_stream(&path, out, 12).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"c\":3}\n");
        assert!(keep_stream(&path, out, 12).is_err(), "a kept stream is never overwritten");
        std::fs::remove_file(&path).unwrap();
        let last = b"{\"c\":3}\n";
        keep_stream(&path, out, last.len()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), last, "the last complete record fits exactly");
        std::fs::remove_file(&path).unwrap();
        keep_stream(&path, out, 0).unwrap();
        assert!(!path.exists(), "0 keeps nothing");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_fork_with_no_answer_says_how_its_stream_ended() {
        let out = [
            json!({"type": "assistant", "message": {"id": "m-1", "content": [{"type": "text", "text": "Looking."}]}}).to_string(),
            json!({"type": "assistant", "message": {"id": "m-1", "content": [{"type": "tool_use", "name": "Bash"}]}}).to_string(),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "is_error": true}, {"type": "tool_result"}]}}).to_string(),
            json!({"type": "assistant", "message": {"id": "m-2", "content": [{"type": "thinking"}]}}).to_string(),
            json!({"type": "assistant", "message": {"id": "m-2", "content": [{"type": "text", "text": " "}]}}).to_string(),
            json!({"type": "result", "subtype": "success", "result": "", "num_turns": 2, "stop_reason": "end_turn", "terminal_reason": "completed"}).to_string(),
        ].join("\n");
        assert_eq!(ending(out.as_bytes()), "its stream showed 2 model replies and a last reply holding [thinking, empty text]; 1 tool call came back as an error; the result was success, 2 turns, stop end_turn, terminal completed");
        assert_eq!(ending(b""), "its stream showed 0 model replies and no model reply; 0 tool calls came back as an error; the result was -, - turns, stop -, terminal -");
    }

    /// The shape of a live ask whose fork inherited the author's goal: tool calls, the answer, then passive replies each
    /// re-prompted by a user record, then a result with no text. Shapes only; the first reply is a stand-in answer.
    fn goal_reprompted_stream(extra: usize) -> String {
        let reply = |id: &str, blocks: Value| json!({"type": "assistant", "message": {"id": id, "stop_reason": null, "content": blocks}}).to_string();
        let mut lines = vec![
            json!({"type": "system", "subtype": "init", "session_id": "f-1"}).to_string(),
            reply("m-1", json!([{"type": "thinking"}])),
            reply("m-1", json!([{"type": "tool_use", "name": "Read"}])),
            json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}}).to_string(),
            reply("m-2", json!([{"type": "text", "text": "Looking at it."}])),
            reply("m-2", json!([{"type": "tool_use", "name": "Grep"}])),
            json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}}).to_string(),
            reply("m-3", json!([{"type": "thinking"}])),
            reply("m-3", json!([{"type": "text", "text": "The page comes from the client's own copy."}])),
        ];
        for i in 0..extra {
            lines.push(json!({"type": "user", "message": {"content": [{"type": "text", "text": "re-prompt"}]}}).to_string());
            lines.push(reply(&format!("p-{i}"), json!([{"type": "text", "text": "passive"}])));
        }
        lines.push(json!({"type": "result", "subtype": "success", "result": "", "num_turns": 15}).to_string());
        lines.join("\n") + "\n"
    }

    #[test]
    fn the_answer_is_the_first_reply_that_ends_a_turn_not_the_results_last_reply() {
        let out = goal_reprompted_stream(8);
        assert_eq!(read_stream(out.as_bytes()).0.as_deref(), Some(""), "the result record is empty after inherited re-prompts");
        assert_eq!(first_answer(out.as_bytes()).as_deref(), Some("The page comes from the client's own copy."), "a text before a tool call is no answer");
        // Fed in odd chunks, the answer is out as soon as the next record starts, before the re-prompts that follow.
        let mut scan = AnswerScan::default();
        let found = out.as_bytes().chunks(7).find_map(|c| scan.feed(c));
        assert_eq!(found.as_deref(), Some("The page comes from the client's own copy."));
        // A fork with no re-prompt: the reply is whole at the result record. A fork that only calls tools has none.
        assert!(first_answer(goal_reprompted_stream(0).as_bytes()).is_some());
        let tools = out.lines().filter(|l| !l.contains("\"text\"")).collect::<Vec<_>>().join("\n");
        assert_eq!(first_answer(tools.as_bytes()), None);
    }

    #[test]
    fn review_stream_tool_results_do_not_split_a_reply() {
        let stream = br#"{"type":"assistant","message":{"id":"a","content":[{"type":"tool_use","id":"t"}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t"}]}}
{"type":"assistant","message":{"id":"a","content":[{"type":"text","text":"checking"}]}}
{"type":"assistant","message":{"id":"b","content":[{"type":"text","text":"whole "}]}}
{"type":"user","parent_tool_use_id":"sub","message":{"content":[{"type":"tool_result"}]}}
{"type":"assistant","message":{"id":"b","content":[{"type":"text","text":"answer"}]}}
{"type":"result","subtype":"success"}"#;
        assert_eq!(first_answer(stream).as_deref(), Some("whole answer"));
    }

    #[test]
    fn review_stream_error_is_not_an_answer() {
        let stream = br#"{"type":"assistant","error":"rate_limit","message":{"id":"a","content":[{"type":"text","text":"rate limited"}]}}
{"type":"result","is_error":true,"result":"rate limited"}"#;
        assert!(read_stream(stream).5);
        assert_eq!(first_answer(stream), None);
    }

    #[test]
    fn review_stream_stdout_eof_does_not_cancel_the_deadline() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec 1>&-; sleep 2"]);
        let done = run_to_first_answer(&mut cmd, b"", Duration::from_millis(300)).unwrap();
        assert!(!done.finished() && !done.answered);
    }

    #[test]
    fn the_fork_is_ended_at_its_answer_not_run_through_its_reprompts() {
        let dir = std::env::temp_dir().join(format!("expert-fork-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stream = dir.join("stream.jsonl");
        std::fs::write(&stream, goal_reprompted_stream(2)).unwrap();
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!("cat {}; sleep 60", stream.display()));
        let done = run_to_first_answer(&mut cmd, b"question", Duration::from_secs(50)).unwrap();
        assert!(done.answered, "the fork was run to its deadline instead of ended at its answer");
        assert_eq!(first_answer(&done.out).as_deref(), Some("The page comes from the client's own copy."));
        // Past its deadline a fork is killed and reported unfinished, as bounded does.
        let mut slow = Command::new("sh");
        slow.arg("-c").arg("sleep 60");
        let late = run_to_first_answer(&mut slow, b"", Duration::from_millis(300)).unwrap();
        assert!(!late.answered && !late.finished());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_id_never_reads_as_a_path_or_a_flag() {
        for bad in ["", "-p", "a/b", "..", ".", "a\0b", "a\nb"] {
            assert!(!valid_session(bad), "{bad:?}");
        }
        assert!(valid_session("d8a4df12-b7b0-4502-848d-532a383207eb"));
        assert!(locate(&[], "../x").is_err());
    }

    #[test]
    fn the_stream_names_the_answer_the_fork_and_the_first_requests_usage() {
        let out = [
            json!({"type": "system", "subtype": "init", "session_id": "f-1"}).to_string(),
            json!({"type": "assistant", "message": {"usage": {"input_tokens": 2, "cache_read_input_tokens": 36348, "cache_creation_input_tokens": 3646}}}).to_string(),
            json!({"type": "assistant", "message": {"usage": {"input_tokens": 9, "cache_read_input_tokens": 1, "cache_creation_input_tokens": 1}}}).to_string(),
            json!({"type": "result", "subtype": "success", "is_error": false, "result": "PERSIMMON", "session_id": "f-1"}).to_string(),
        ].join("\n");
        let (text, sid, first, _total, _init_model, failed) = read_stream(out.as_bytes());
        assert_eq!((text.as_deref(), sid.as_deref(), failed), (Some("PERSIMMON"), Some("f-1"), false));
        assert_eq!(first["cache_read_input_tokens"], json!(36348));
        let err = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "result": "x"}).to_string();
        assert!(read_stream(err.as_bytes()).5);
    }

    /// danger: stuck: expert_fork::ask copies entire multi-GB transcripts from byte 0 instead of the self-contained post-compact_boundary tail, blowing resident read/write rate past 100 MB/s
    #[cfg(target_os = "linux")]
    #[test]
    fn ask_copies_only_self_contained_post_compact_boundary_tail_and_falls_back_when_uncompacted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("expert-fork-compact-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tr = dir.join("author-sid.jsonl");
        let pad = "p".repeat(4000);
        let mut f = std::fs::File::create(&tr).unwrap();
        for i in 0..3200 {
            writeln!(f, "{}", json!({"type":"user","uuid":format!("old-{i}"),"parentUuid":null,"message":{"role":"user","content":pad}})).unwrap();
        }
        writeln!(f, "{}", json!({"type":"system","subtype":"compact_boundary","uuid":"cb-1","parentUuid":null,"isSidechain":false})).unwrap();
        writeln!(f, "{}", json!({"type":"user","uuid":"sum-1","parentUuid":"cb-1","isCompactSummary":true,"isSidechain":false,"message":{"role":"user","content":"summary"}})).unwrap();
        writeln!(f, "{}", json!({"type":"assistant","uuid":"a-1","parentUuid":"sum-1","copyOf":"old-3199","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"kept"}]}})).unwrap();
        writeln!(f, "{}", json!({"type":"user","uuid":"u-2","parentUuid":"old-3199","isSidechain":false,"message":{"role":"user","content":"next"}})).unwrap();
        drop(f);
        let full_len = std::fs::metadata(&tr).unwrap().len();
        assert!(full_len > 12 * 1024 * 1024);

        let seen_size = dir.join("copy.size");
        let seen_head = dir.join("copy.head");
        let stub = dir.join("claude-stub.sh");
        let ok_line = json!({"type":"result","subtype":"success","result":"OK","session_id":"f-1"}).to_string();
        std::fs::write(&stub, format!(
            "#!/bin/sh\nc=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = --resume ] && c=\"$2\"; shift; done\n\
             wc -c < \"{0}/$c.jsonl\" > \"{1}\"\nhead -n 1 \"{0}/$c.jsonl\" > \"{2}\"\nprintf '%s\\n' '{3}'\n",
            dir.display(), seen_size.display(), seen_head.display(), ok_line
        )).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run = Run {
            claude_exe: stub.display().to_string(), config_home: None, cwd: Some(dir.display().to_string()),
            launch: Vec::new(), allowed_tools: vec!["Read".into()], settings_file: dir.join("fork.settings.json"),
            stream_file: PathBuf::new(), stream_keep_bytes: 0, model: "m".into(), timeout_s: 30.0,
        };
        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let ans = ask(&tr, "author-sid", "q", &run, "copy-1").unwrap();
        let rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(b0);
        let copied: u64 = std::fs::read_to_string(&seen_size).unwrap().trim().parse().unwrap();
        let head = std::fs::read_to_string(&seen_head).unwrap();
        assert!(ans.author_untouched && ans.text == "OK");
        assert!(head.contains("compact_boundary"), "head: {head}");
        assert!(copied < 64 * 1024, "copied {copied} B vs full {full_len} B");
        assert!(rchar < 7 * 1024 * 1024, "ask read {rchar} B");

        let tr2 = dir.join("uncompacted.jsonl");
        let mut f2 = std::fs::File::create(&tr2).unwrap();
        for i in 0..1200 {
            writeln!(f2, "{}", json!({"type":"user","uuid":format!("u-{i}"),"parentUuid":null,"message":{"role":"user","content":pad}})).unwrap();
        }
        drop(f2);
        let full2 = std::fs::metadata(&tr2).unwrap().len();
        let ans2 = ask(&tr2, "uncompacted", "q", &run, "copy-2").unwrap();
        let copied2: u64 = std::fs::read_to_string(&seen_size).unwrap().trim().parse().unwrap();
        assert!(ans2.author_untouched && copied2 == full2, "fallback {copied2} vs {full2}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
