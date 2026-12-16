//! One proxy's log, read for the key 429 alarm (gen3 fleetd/proxy429.py, the parts fleetd/key429.py reads with): the one
//! classifier of a proxy log line (`answer`), the kinds of an upstream 429 (`limit_kind`), the key gate's key-wide hold
//! (`key_hold`), the bisection that finds a window in an append-ordered log (`window_offset`), the credentials a proxy's
//! config holds (`credential_ids`, `oauth_ids`, `port`), and the proxies' unit journals (`Units`, `journal_entries`): ONE
//! `systemctl --user show` and ONE journalctl call for every unit, never a process per proxy.
//!
//! THE STAMP IS LOCAL TIME: the proxy writes `[YYYY-mm-dd HH:MM:SS]` in this box's zone (gen3 `time.mktime`), read here
//! through `fleetd_infra::time::Zone::local`.

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::time::{days_from_civil, parse_date, UtcTimestamp, Zone};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The kinds of log line the counts are made of (gen3 FINAL, UPSTREAM, GATE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The proxy's answer to the client (a `gin_logger.go` line carrying a model route).
    Final,
    /// One upstream attempt (a `conductor_execution.go` line).
    Upstream,
    /// A FINAL answer one of fleet's own gates made in front of the upstream: nothing reached the vendor.
    Gate,
}

/// The kinds of one upstream 429 (gen3 `limit_kind`, 11-26).
pub(crate) const OVERLOAD: &str = "overload";
pub(crate) const MODEL_LIMIT: &str = "model";
pub(crate) const RATE_LIMIT: &str = "rate";

/// The model routes a sidecar answers a seat on (gen3 proxyusagepass `MODEL_ROUTES`), each as the access line's quoted path.
pub(crate) const MODEL_ROUTES: [&str; 3] = ["/v1/messages", "/v1/chat/completions", "/v1/responses"];
/// A FINAL answer the proxy made itself, nothing sent upstream (gen3 `LOCAL_MARKS`).
const LOCAL_MARKS: [&str; 2] = ["refusal_origin_v1=local", "nothing sent upstream"];
/// The config blocks whose list entries are each one upstream credential (gen3 `KEY_BLOCKS`).
const KEY_BLOCKS: [&str; 5] = ["claude-api-key", "codex-api-key", "gemini-api-key", "vertex-api-key", "openai-compatibility"];
/// The proxy's config, in its folder (gen3 `KEY_FILE`).
pub(crate) const KEY_FILE: &str = "config.yaml";
/// The transient unit `fleet seat up` gives a proxy (gen3 `TRANSIENT_UNITS`).
const TRANSIENT_UNITS: &str = "fleet-proxy-*.service";
/// How long one answer of the user manager names each folder's unit (gen3 `UNITS_TTL_S`).
const UNITS_TTL_S: f64 = 30.0;
/// The most one systemctl or journalctl answer is read to.
const CALL_CAP: usize = 64 << 20;

/// Whether one access-log line carries a model route as its quoted path (gen3 proxyusagepass `model_request`).
pub(crate) fn model_request(line: &str) -> bool {
    MODEL_ROUTES.iter().any(|route| line.contains(&format!("\"{route}")))
}

/// The log's own `[YYYY-mm-dd HH:MM:SS]` prefix, or None (gen3 `_stamp`).
pub(crate) fn stamp(line: &str) -> Option<&str> {
    let b = line.as_bytes();
    (b.len() >= 21 && b[0] == b'[' && b[20] == b']').then(|| &line[..21])
}

/// (y, m, d, H, M, S) of a stamp's `YYYY-mm-dd HH:MM[:SS]`.
fn fields(text: &str) -> Option<(i64, i64, i64, i64, i64, i64)> {
    let b = text.as_bytes();
    if b.len() < 16 || b[10] != b' ' || b[13] != b':' {
        return None;
    }
    let (y, m, d) = parse_date(text.get(..10)?)?;
    let num = |r: std::ops::Range<usize>| text.get(r)?.parse::<i64>().ok();
    let (h, mi) = (num(11..13)?, num(14..16)?);
    let sec = if b.len() >= 19 && b[16] == b':' { num(17..19)? } else { 0 };
    ((0..24).contains(&h) && (0..60).contains(&mi) && (0..62).contains(&sec)).then_some((y, m, d, h, mi, sec))
}

/// The local zone the proxy writes its stamps in, read once.
fn local() -> &'static Zone {
    static ZONE: OnceLock<Zone> = OnceLock::new();
    ZONE.get_or_init(Zone::local)
}

/// A local wall clock as its epoch second (gen3 `time.mktime`).
pub(crate) fn local_epoch(y: i64, m: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    local().wall_to_utc(days_from_civil(y, m, d) * 86_400 + h * 3600 + mi * 60 + s)
}

/// `%Y-%m-%d %H:%M:%S` of an epoch second in the local zone (the proxy's spelling).
pub(crate) fn local_stamp(t: i64) -> String {
    const MIN: i64 = -62_135_596_800;
    const MAX: i64 = 253_402_300_799;
    let clamped = t.clamp(MIN, MAX);
    let wall = clamped.saturating_add(local().offset_at(clamped)).clamp(MIN, MAX);
    let iso = UtcTimestamp::from_unix_parts(wall, 0).expect("clamped to 0001..=9999").format_utc_seconds();
    format!("{} {}", &iso[..10], &iso[11..19])
}

/// The epoch second of a proxy log stamp `[YYYY-mm-dd HH:MM:SS]` (local time), or None (gen3 `_proxy_second`).
pub(crate) fn second(stamp: &str) -> Option<f64> {
    let (y, m, d, h, mi, s) = fields(stamp.get(1..20)?)?;
    Some(local_epoch(y, m, d, h, mi, s) as f64)
}

/// The epoch minute of a proxy log stamp, or None (gen3 `_proxy_minute`).
pub(crate) fn minute(stamp: &str) -> Option<i64> {
    let (y, m, d, h, mi, _) = fields(stamp.get(1..17)?)?;
    Some(local_epoch(y, m, d, h, mi, 0).div_euclid(60))
}

/// The three-digit status just after `marker` (`gin_logger.go:177] 200 |`), or None (gen3 `_head_status`).
fn head_status(line: &str, marker: &str) -> Option<u16> {
    let rest = line.split_once(marker)?.1;
    let head: String = rest.chars().take(16).collect();
    head.replace(']', " ").split_whitespace()
        .find(|w| w.len() == 3 && w.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|w| w.parse().ok())
}

/// (kind, status, local) for one proxy log line, or None: the one classifier every count of this log is made of (gen3
/// `answer`). A conductor line carrying the gate's own answer is no attempt at all; only a non-2xx line is read for the
/// gate's label, so a success is never classified by text it relays.
pub(crate) fn answer(line: &str) -> Option<(Kind, Option<u16>, bool)> {
    let failed = |s: Option<u16>| s.is_some_and(|s| !(200..300).contains(&s));
    if line.contains("gin_logger.go") && model_request(line) {
        let status = head_status(line, "gin_logger.go");
        if failed(status) && fleetd_seats::health::gate(line).is_some() {
            return Some((Kind::Gate, status, true));
        }
        return Some((Kind::Final, status, LOCAL_MARKS.iter().any(|m| line.contains(m))));
    }
    if line.contains("conductor_execution.go") {
        let status = head_status(line, "conductor_execution.go");
        if failed(status) && fleetd_seats::health::gate(line).is_some() {
            return None;
        }
        return Some((Kind::Upstream, status, false));
    }
    None
}

/// OVERLOAD, MODEL_LIMIT or RATE_LIMIT for one upstream 429 line (gen3 `limit_kind`): a per-model limit's words
/// (`Limit: 24290 uncached input tokens/minute`, `... output tokens/minute`), the provider's overload words, else the key's
/// rate limit (an unknown 429 is judged as a limit, the safe default).
pub(crate) fn limit_kind(line: &str) -> &'static str {
    let low = line.to_ascii_lowercase();
    let model = low.match_indices("limit:").any(|(at, w)| {
        let rest = low[at + w.len()..].trim_start();
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 || !rest[digits..].starts_with(char::is_whitespace) {
            return false;
        }
        let words = rest[digits..].trim_start();
        words.starts_with("uncached input tokens/minute") || words.starts_with("output tokens/minute")
    });
    if model {
        return MODEL_LIMIT;
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let overloaded = low.match_indices("overloaded").any(|(at, w)| {
        !word(low[..at].chars().next_back()) && !word(low[at + w.len()..].chars().next())
    });
    if overloaded { OVERLOAD } else { RATE_LIMIT }
}

/// The model an upstream conductor line names (`model=...`, at a word start), or None (gen3 `model_of`).
pub(crate) fn model_of(line: &str) -> Option<String> {
    line.match_indices("model=").find_map(|(at, w)| {
        let before = line[..at].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            return None;
        }
        let value: String = line[at + w.len()..].chars().take_while(|c| !c.is_whitespace()).collect();
        (!value.is_empty()).then_some(value)
    })
}

/// Seconds of a gin/conductor line's duration column (`429 |   9.506s |`, `147ms`, `1m25s`), or None (gen3 `duration_s`). A
/// conductor line's duration runs from the attempt's start, the key gate's wait included.
pub(crate) fn duration_s(line: &str) -> Option<f64> {
    for (at, _) in line.match_indices(']') {
        let rest = line[at + 1..].trim_start();
        let Some(status) = rest.get(..3).filter(|s| s.bytes().all(|b| b.is_ascii_digit())) else { continue };
        let Some(after) = rest[status.len()..].trim_start().strip_prefix('|') else { continue };
        let mut cols = after.splitn(2, '|');
        let token = cols.next().unwrap_or("").trim();
        if cols.next().is_none() {
            continue;
        }
        return span(token);
    }
    None
}

/// `1m25s`, `9.506s`, `401ms`, `2h3m` as seconds; None for an empty or unread column.
fn span(token: &str) -> Option<f64> {
    if token.is_empty() {
        return None;
    }
    let (mut total, mut rest) = (0.0, token);
    while !rest.is_empty() {
        let n = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        if n == 0 {
            return None;
        }
        let value: f64 = rest[..n].parse().ok()?;
        rest = &rest[n..];
        let unit = ["ms", "µs", "us", "ns", "h", "m", "s"].into_iter().find(|u| rest.starts_with(*u))?;
        total += value * match unit { "h" => 3600.0, "m" => 60.0, "s" => 1.0, "ms" => 1e-3, "ns" => 1e-9, _ => 1e-6 };
        rest = &rest[unit.len()..];
    }
    total.is_finite().then_some(total)
}

/// (cred prefix, until epoch) of a key gate's key-wide hold line, or None (gen3 `key_hold`, its pattern
/// `keygate: cred:<8 hex> upstream <3 digits> Retry-After ... every proxy on this key holds until <ISO>Z`). A per-model hold
/// says "sends hold until" and holds one model group only, so it is not read here.
pub(crate) fn key_hold(line: &str) -> Option<(String, f64)> {
    const MARK: &str = "every proxy on this key holds until ";
    line.match_indices("keygate: cred:").find_map(|(at, w)| {
        let rest = &line[at + w.len()..];
        let prefix = rest.get(..8).filter(|p| p.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))?;
        let after = rest[8..].strip_prefix(" upstream ")?;
        let status = after.get(..3).filter(|s| s.bytes().all(|b| b.is_ascii_digit()))?;
        let tail = after[status.len()..].strip_prefix(" Retry-After ")?;
        let until = &tail[tail.rfind(MARK)? + MARK.len()..];
        let ts = &until[..=until.find('Z')?];
        (ts.len() >= 20 && ts.as_bytes()[10] == b'T')
            .then(|| UtcTimestamp::parse_rfc3339(ts))
            .flatten()
            .map(|u| (prefix.to_owned(), u.as_unix_f64()))
    })
}

// -- the bisection ------------------------------------------------------------------------------------------------------
/// The `YYYY-mm-dd HH:MM` bytes of the first stamped line that begins after `offset`, or None (gen3 `_key_after`).
fn key_after<R: BufRead + Seek>(fh: &mut R, offset: u64) -> Option<Vec<u8>> {
    fh.seek(SeekFrom::Start(offset)).ok()?;
    let mut line = Vec::new();
    if offset > 0 {
        fh.read_until(b'\n', &mut line).ok()?;
    }
    for _ in 0..64 {
        line.clear();
        if fh.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        if line.first() == Some(&b'[') && line.get(20) == Some(&b']') {
            return Some(line[1..17].to_vec());
        }
    }
    None
}

/// A byte offset in [start, size] at or before the first line stamped in minute `lo` or later: a bisection on the
/// append-ordered log by its own stamps, O(log size) short reads (gen3 `window_offset`).
pub(crate) fn window_offset<R: BufRead + Seek>(fh: &mut R, start: u64, size: u64, lo: i64, grain: u64) -> u64 {
    if start >= size {
        return size;
    }
    let stamp = local_stamp(lo.saturating_mul(60));
    let key = stamp.as_bytes()[..stamp.len().min(16)].to_vec();
    let grain = grain.max(1);
    let (mut low, mut high) = (start, size);
    while high - low > grain {
        let mid = low + (high - low) / 2;
        match key_after(fh, mid) {
            Some(got) if got < key => low = mid,
            _ => high = mid,
        }
    }
    low
}

// -- the proxy's config -------------------------------------------------------------------------------------------------
/// A YAML scalar as the proxy config renders it: quoted, or bare up to a ` #` comment.
fn scalar(text: &str) -> Option<String> {
    let text = text.trim();
    let first = text.chars().next()?;
    if text.len() >= 2 && (first == '"' || first == '\'') {
        let rest = &text[1..];
        return rest.find(first).map(|end| rest[..end].to_owned());
    }
    let cut = text.find(" #").map_or(text, |c| &text[..c]).trim();
    (!cut.is_empty()).then(|| cut.to_owned())
}

/// A top-level scalar of the config (`port:`, `auth-dir:`).
fn top_scalar(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(':')).and_then(scalar))
}

/// The one-way short name of a credential: sha256's first eight hex (gen3 `cred`). The secret is never kept.
pub(crate) fn cred(secret: &str) -> String {
    fleetd_infra::crypto::sha256_hex(secret.as_bytes())[..8].to_owned()
}

/// Every `api-key:` under the KEY_BLOCKS lists (an openai-compatibility entry's `api-key-entries` among them).
fn api_keys(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if !line.is_empty() && !line.starts_with([' ', '\t', '-', '#']) {
            inside = KEY_BLOCKS.iter().any(|b| line.strip_prefix(b).is_some_and(|r| r.trim_start().starts_with(':')));
            continue;
        }
        if inside {
            if let Some(rest) = line.trim().trim_start_matches("- ").trim_start().strip_prefix("api-key:") {
                out.extend(scalar(rest));
            }
        }
    }
    out
}

/// (ids, kind, why): each upstream credential a proxy's config holds as `sha256(key)[:8]` (gen3 `_credential_ids`). `kind`
/// is `key` with at least one, `none` when it read and holds none, `unread` when it did not read.
pub(crate) fn credential_ids(config: &Path) -> (Vec<String>, &'static str, Option<String>) {
    let text = match fleetd_infra::fs::read_no_follow(config, 1 << 20, false) {
        Ok((raw, _)) => String::from_utf8_lossy(&raw).into_owned(),
        Err(e) => return (Vec::new(), "unread", Some(format!("config {} did not read ({})", config.display(), io_kind(&e)))),
    };
    let ids: BTreeSet<String> = api_keys(&text).iter().filter(|k| !k.is_empty()).map(|k| cred(k)).collect();
    if ids.is_empty() { (Vec::new(), "none", None) } else { (ids.into_iter().collect(), "key", None) }
}

/// The login files an OAuth proxy spends (`auth-dir` in its config), each named by sha256(file name)[:8] (gen3 `_oauth_ids`).
pub(crate) fn oauth_ids(config: &Path) -> Vec<String> {
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(config, 1 << 20, false) else { return Vec::new() };
    let Some(dir) = top_scalar(&String::from_utf8_lossy(&raw), "auth-dir") else { return Vec::new() };
    let Ok(names) = std::fs::read_dir(expand(&dir)) else { return Vec::new() };
    let ids: BTreeSet<String> = names.flatten().filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json") && !n.starts_with('.')).map(|n| cred(&n)).collect();
    ids.into_iter().collect()
}

/// The port a proxy folder's config names (gen3 harnesses `proxy_port`: only the port line leaves it).
pub(crate) fn port(dir: &Path) -> Option<u16> {
    let (raw, _) = fleetd_infra::fs::read_no_follow(&dir.join(KEY_FILE), 1 << 20, false).ok()?;
    let text = String::from_utf8_lossy(&raw);
    text.lines().find_map(|l| l.strip_prefix("port:")).and_then(|r| r.split_whitespace().next())
        .and_then(|p| p.trim_matches('"').parse().ok())
}

/// Whether the proxy a folder's config names is listening on loopback now (gen3 proxyusagepass `_answers`).
pub(crate) fn answers(dir: &Path) -> bool {
    let Some(port) = port(dir) else { return false };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

/// `~` at the front of a path is this user's home (Python `os.path.expanduser`).
pub(crate) fn expand(path: &str) -> PathBuf {
    expand_path(path, None)
}

/// Python's exception class name for an io error, the word gen3's reasons carry.
pub(crate) fn io_kind(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

// -- the units and their journal -----------------------------------------------------------------------------------------
/// A finished external call: its exit code and stdout.
pub(crate) struct Done {
    pub code: i32,
    pub stdout: String,
}

/// How a call runs (the real one: a bounded child; a test's: a stand-in).
pub(crate) type Run = Arc<dyn Fn(&[String], Duration) -> Result<Done, String> + Send + Sync>;

/// The real runner: one bounded child, killed with its group at the deadline.
pub(crate) fn real_run() -> Run {
    Arc::new(|argv: &[String], timeout: Duration| {
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        let got = fleetd_infra::child::capped(&mut cmd, None, timeout, CALL_CAP)
            .map_err(|e| format!("{} did not run ({})", argv[0], io_kind(&e)))?;
        if !got.finished() {
            return Err(format!("{} did not answer within {}s", argv[0], timeout.as_secs()));
        }
        Ok(Done { code: got.code().unwrap_or(-1), stdout: got.out_text() })
    })
}

/// The `-config` path on a proxy's argv, or None (gen3 proxyaddr `config_of`).
fn config_of(argv: &[&str]) -> Option<String> {
    for (at, word) in argv.iter().enumerate() {
        if *word == "-config" {
            return argv.get(at + 1).map(|w| (*w).to_owned());
        }
        if let Some(rest) = word.strip_prefix("-config=") {
            return Some(rest.to_owned());
        }
    }
    None
}

/// A path with its symlinks resolved where it exists, else as written (Python `os.path.realpath`).
fn realpath(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The unit patterns a proxy may run as: each `proxyaddr.units` template's instances and the transient units (gen3
/// `_unit_patterns`).
pub(crate) fn unit_patterns(templates: &[String]) -> Vec<String> {
    let mut out: BTreeSet<String> = templates.iter()
        .filter(|t| t.matches("%s").count() == 1 && t.ends_with(".service"))
        .map(|t| t.replace("%s", "*")).collect();
    out.insert(TRANSIENT_UNITS.to_owned());
    out.into_iter().collect()
}

/// Each folder's unit as the user manager runs it, read by ONE `systemctl --user show` and held `UNITS_TTL_S` (gen3
/// `proxy_units`): the unit whose own ExecStart runs a proxy on `<folder>/config.yaml`.
pub(crate) struct Units {
    run: Run,
    patterns: Vec<String>,
    held: Mutex<Option<(f64, BTreeMap<PathBuf, String>)>>,
    hold: bool,
}

impl Units {
    /// `hold`: keep one answer `UNITS_TTL_S` (the resident's real runner; a test's stand-in is asked every time).
    pub(crate) fn new(run: Run, patterns: Vec<String>, hold: bool) -> Self {
        Self { run, patterns, held: Mutex::new(None), hold }
    }

    /// {folder: unit}: a folder no loaded unit runs is absent. Err when the user manager did not answer.
    pub(crate) fn of(&self, dirs: &[PathBuf], now: f64) -> Result<BTreeMap<PathBuf, String>, String> {
        let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        let by_config = match held.as_ref() {
            Some((at, map)) if self.hold && (0.0..UNITS_TTL_S).contains(&(now - at)) => map.clone(),
            _ => {
                let mut argv: Vec<String> = ["systemctl", "--user", "show", "--no-pager", "-p", "Id", "-p", "ExecStart"]
                    .iter().map(|s| (*s).to_owned()).collect();
                argv.extend(self.patterns.iter().cloned());
                let got = (self.run)(&argv, Duration::from_secs(10)).map_err(|w| format!("systemctl did not run ({w})"))?;
                if got.code != 0 {
                    return Err(format!("systemctl show exited {}", got.code));
                }
                let mut map = BTreeMap::new();
                for block in got.stdout.split("\n\n") {
                    let unit = block.lines().find_map(|l| l.strip_prefix("Id="));
                    for part in block.split("argv[]=").skip(1) {
                        let words: Vec<&str> = part.split(';').next().unwrap_or("").split_whitespace().collect();
                        if let (Some(unit), Some(config)) = (unit, config_of(&words)) {
                            map.insert(realpath(Path::new(&config)), unit.to_owned());
                        }
                    }
                }
                *held = Some((now, map.clone()));
                map
            }
        };
        Ok(dirs.iter().filter_map(|d| by_config.get(&realpath(&d.join(KEY_FILE))).map(|u| (d.clone(), u.clone()))).collect())
    }
}

/// `({unit: [line]}, cursor)` returned by [`journal_entries`].
pub(crate) type JournalEntries = (BTreeMap<String, Vec<String>>, Option<String>);

/// ({unit: [line]}, cursor): each unit's journal lines between `since` and `until` in ONE journalctl call, or with `after`
/// only what was written since that cursor (gen3 `journal_entries`). Err when journalctl did not answer, or refused the
/// cursor: the caller reads the window whole again.
pub(crate) fn journal_entries(run: &Run, units: &[String], since: f64, until: f64, after: Option<&str>)
    -> Result<JournalEntries, String> {
    let units: BTreeSet<&String> = units.iter().filter(|u| !u.is_empty()).collect();
    if units.is_empty() {
        return Ok((BTreeMap::new(), after.map(str::to_owned)));
    }
    let mut argv: Vec<String> = ["journalctl", "--user", "--no-pager", "-o", "json", "--output-fields=MESSAGE,_SYSTEMD_USER_UNIT"]
        .iter().map(|s| (*s).to_owned()).collect();
    match after {
        Some(cursor) => argv.extend(["--after-cursor".to_owned(), cursor.to_owned()]),
        None => argv.extend(["--since".to_owned(), format!("@{}", since as i64), "--until".to_owned(), format!("@{}", until as i64 + 1)]),
    }
    for u in &units {
        argv.extend(["-u".to_owned(), (*u).clone()]);
    }
    let got = run(&argv, Duration::from_secs(20)).map_err(|w| format!("journalctl did not run ({w})"))?;
    if !matches!(got.code, 0 | 1) || (after.is_some() && got.code != 0) {
        return Err(format!("journalctl exited {}", got.code));
    }
    let mut out: BTreeMap<String, Vec<String>> = units.iter().map(|u| ((*u).clone(), Vec::new())).collect();
    let mut cursor = after.map(str::to_owned);
    for raw in got.stdout.lines() {
        let Ok(row) = serde_json::from_str::<Value>(raw) else { continue };
        if let Some(c) = row["__CURSOR"].as_str() {
            cursor = Some(c.to_owned());
        }
        if let (Some(msg), Some(unit)) = (row["MESSAGE"].as_str(), row["_SYSTEMD_USER_UNIT"].as_str()) {
            if let Some(lines) = out.get_mut(unit) {
                lines.push(msg.to_owned());
            }
        }
    }
    Ok((out, cursor))
}

/// Read `[start, end)` of a file (bounded by the caller), or why it did not read.
pub(crate) fn read_range(path: &Path, start: u64, end: u64) -> Result<Vec<u8>, String> {
    let said = |e: std::io::Error| format!("{} did not read ({})", path.display(), io_kind(&e));
    let mut f = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(said)?;
    f.seek(SeekFrom::Start(start)).map_err(said)?;
    let mut buf = Vec::with_capacity(end.saturating_sub(start).min(1 << 24) as usize);
    f.take(end.saturating_sub(start)).read_to_end(&mut buf).map_err(said)?;
    Ok(buf)
}

/// A file opened for the bisection, buffered.
pub(crate) fn open_buffered(path: &Path) -> std::io::Result<BufReader<std::fs::File>> {
    Ok(BufReader::new(fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?))
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::io::Cursor;

    struct CountingCursor {
        inner: Cursor<Vec<u8>>,
        seeks: usize,
    }

    impl CountingCursor {
        fn new(bytes: Vec<u8>) -> Self {
            Self { inner: Cursor::new(bytes), seeks: 0 }
        }
    }

    impl Read for CountingCursor {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl BufRead for CountingCursor {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            self.inner.fill_buf()
        }

        fn consume(&mut self, amt: usize) {
            self.inner.consume(amt);
        }
    }

    impl Seek for CountingCursor {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.seeks += 1;
            assert!(self.seeks <= 64, "window_offset did not terminate");
            self.inner.seek(pos)
        }
    }

    #[test]
    fn window_offset_handles_inverted_range_zero_grain_and_extreme_lo() {
        let log = b"[2026-12-01 00:00:00] ok\n[2026-12-01 00:01:00] ok\n".to_vec();
        let len = log.len() as u64;

        let mut inverted = CountingCursor::new(log.clone());
        assert!(window_offset(&mut inverted, 100, 10, 29_950_000, 16) <= 10);

        let mut zero_grain = CountingCursor::new(log.clone());
        let off = window_offset(&mut zero_grain, 0, len, 35_000_000, 0);
        assert!(off <= len);

        let mut extreme_lo = CountingCursor::new(log);
        let off_max = window_offset(&mut extreme_lo, 0, len, i64::MAX, 16);
        assert!(off_max <= len);
    }

    #[test]
    fn fields_rejects_negative_time_parts_and_span_rejects_infinite_duration() {
        assert_eq!(fields("2026-12-10 -1:00:00"), None);
        assert_eq!(fields("2026-12-10 00:-1:00"), None);
        assert_eq!(fields("2026-12-10 00:00:-1"), None);
        assert!(fields("2026-12-10 12:34:56").is_some());

        let huge = format!("{}s", "9".repeat(310));
        assert_eq!(span(&huge), None);
        assert_eq!(span("1m30s"), Some(90.0));
    }
}
