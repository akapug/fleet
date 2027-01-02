
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetd_infra::crypto::blake2b_hex;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{open_no_follow, read_no_follow, read_regular, LockGuard};
use fleetd_infra::pyjson::{dumps_value, PyJson};
use fleetd_infra::text::repr as py_repr;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};

use crate::settle::friction::{token, try_append_counted, Counted};

const PUSH_REASON: &str = "pre-push";
const BYPASS: &str = "bypass:";
const LEASE_KEY: &str = "land.bnw_lease";
const LEASE_FIELDS: [&str; 4] = ["seat", "fix", "granted_by", "expires"];
const SKIPS_FIELD: &str = "skips";
const SKIPS: &[&str] = &fleetd_store::settings::rungs::LEASE_SKIPS;
const EXAMPLE: &str = "seat=SEAT; fix=FIX; granted_by=WHO; expires=2026-11-21T08:00Z";
const SKIP_RUNG: &str = "[fleet bypass-lease]";
const USAGE: &str = "usage: native friction record [-h] [--reason REASON] [--checks CHECKS] [--lease] [--tip TIP] guard";

/// What one call brings: the fleet's dirs and settings, the proved caller's name, and the client's session and cwd.
pub struct Call<'a> {
    pub global_dir: &'a Path,
    pub chat_dir: &'a Path,
    pub settings: &'a BTreeMap<String, Value>,
    pub name: Option<&'a str>,
    pub session: Option<&'a str>,
    /// The agent within the session the caller's environment names (a headless helper's `FLEET_HELPER_AGENT`, read off the peer env the front hands a `friction record` call): its tries count apart from the session's other agents, so a helper's first refusal is never a repeat of tries it did not make.
    pub agent: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub now: f64,
}

struct Args {
    guard: String,
    reason: Option<String>,
    checks: Option<String>,
    lease: bool,
    tip: Option<String>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let (mut guard, mut reason, mut checks, mut lease, mut tip) = (None, None, None, false, None);
    let mut rest = args.iter();
    while let Some(word) = rest.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (word.as_str(), None),
        };
        match flag {
            "--lease" if inline.is_none() => lease = true,
            "--reason" | "--tip" | "--checks" => {
                let value = match inline {
                    Some(v) => v,
                    None => rest.next().filter(|v| !v.starts_with('-') || v.len() == 1).cloned()
                        .ok_or_else(|| format!("argument {flag}: expected one argument"))?,
                };
                match flag {
                    "--reason" => reason = Some(value),
                    "--tip" => tip = Some(value),
                    _ => checks = Some(value),
                }
            }
            _ if !word.starts_with('-') || word == "-" => match guard {
                None => guard = Some(word.clone()),
                Some(_) => return Err(format!("unrecognized arguments: {word}")),
            },
            _ => return Err(format!("unrecognized arguments: {word}")),
        }
    }
    let guard = guard.ok_or("the following arguments are required: guard")?;
    Ok(Args { guard, reason, checks, lease, tip })
}

/// `fleet friction record ARGS`: the words after `record`.
pub fn serve(call: &Call<'_>, args: &[String]) -> CliAnswer {
    let args = match parse(args) {
        Ok(a) => a,
        Err(why) => return CliAnswer { lines: Vec::new(), notes: vec![USAGE.to_owned(), format!("native friction record: error: {why}")], rc: 2 },
    };
    if !token(&args.guard) || args.reason.as_deref().is_some_and(|r| !token(r)) {
        return CliAnswer::out(2, Vec::new());
    }
    let session = call.session.filter(|s| !s.is_empty());
    let seat = seat_of(call, session);
    if args.lease {
        return leased_skip(call, &args, session, seat.as_deref());
    }
    let prefix = text(call.settings, "friction.bypass_prefix").unwrap_or(BYPASS);
    let mut facts: Vec<(String, PyJson)> = Vec::new();
    let mut repeat = None;
    let mut why = None;
    if !args.reason.as_deref().unwrap_or("").starts_with(prefix) {
        let key = refusal_key(call, &args.guard);
        why = key.as_deref().and_then(|k| why_text(k, WHY_MAX_CHARS));
        let rung = format!("{}:{}", args.guard, args.reason.as_deref().unwrap_or("-"));
        let (n, fp) = repeat_bump(call, session, seat.as_deref(), &rung, key.as_deref());
        if let Some(fp) = fp {
            facts.push(("fp".into(), PyJson::Str(fp)));
        }
        if let Some(n) = n.filter(|n| *n >= 2) {
            facts.push(("repeat".into(), PyJson::Int(n.to_string())));
        }
        repeat = n;
        // The check names the door's checker printed, in the same `facts.checks` field the argv-guard rows carry
        // (dot-joined). A value that is no ledger token loses the label, never the count.
        if let Some(c) = args.checks.as_deref().and_then(checks_fact) {
            facts.push(("checks".into(), PyJson::str(&c)));
        }
    }
    let _ = PUSH_REASON; // facts.push: FLOOR (module doc), so a pre-push refusal is counted without it.
    let row = Counted { guard: &args.guard, reason: args.reason.as_deref(), session, seat: seat.as_deref(), rawcwd: call.cwd, facts, hit: Vec::new(), why };
    let rc = if call.cwd.is_some_and(fleetd_infra::friction::disposable_cwd) {
        3
    } else if try_append_counted(call.global_dir, row, call.now).is_ok() {
        0
    } else {
        3
    };
    let mut lines = Vec::new();
    const REPEAT_STOP: u64 = 3;
    if repeat.is_some_and(|n| n >= REPEAT_STOP) {
        let whose = match counted_agent(call) {
            Some(agent) => format!("for agent {agent} this session"),
            None if counted_checkout(call).is_some() => "in this checkout".to_owned(),
            None => match seat {
                Some(seat) => format!("for {seat} this session"),
                None => "this session".to_owned(),
            },
        };
        lines.push(format!("[fleet {}] RETRY STOP: this exact refusal already fired {} times {whose} \u{2014} retrying it \
                            unchanged cannot pass; the door is the one the refusal names.", args.guard, repeat.unwrap_or(0)));
    }
    CliAnswer::out(rc, lines)
}

fn counted_agent<'a>(call: &Call<'a>) -> Option<&'a str> {
    call.agent.filter(|a| token(a))
}

fn counted_checkout(call: &Call<'_>) -> Option<String> {
    call.cwd.and_then(|cwd| fleetd_infra::revlist_cache::show_toplevel_no_spawn(Path::new(cwd)))
        .map(|top| top.display().to_string())
}

fn seat_of(call: &Call<'_>, session: Option<&str>) -> Option<String> {
    if let Some(name) = call.name.filter(|n| token(n)) {
        return Some(name.to_owned());
    }
    session.and_then(|s| crate::facts::seat::roster_seat(call.chat_dir, s)).filter(|s| token(s))
}

fn text<'a>(map: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// `--checks`' dot-joined names as the census's `facts.checks` reads them: the leading run of names whose join is
/// still one ledger token (`token`'s 64-char bound), so a long list loses its tail, never the row's count. A first
/// name that is no token answers None — the row is written without a label, as before this flag.
fn checks_fact(raw: &str) -> Option<String> {
    let mut out = String::new();
    for name in raw.split('.') {
        if !token(name) {
            break;
        }
        let next = if out.is_empty() { name.to_owned() } else { format!("{out}.{name}") };
        if !token(&next) {
            break;
        }
        out = next;
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Cut on one refusal line's `why` written by the native recorder.
const WHY_MAX_CHARS: i64 = 240;

fn refusal_read_cap(max_chars: f64) -> usize {
    if max_chars.is_finite() && max_chars > 0.0 {
        (max_chars.min(1_048_576.0) as usize).saturating_mul(4usize).saturating_add(128usize)
    } else {
        128usize
    }
}

/// The git dir `git rev-parse --git-path` names a per-worktree file under, and the common dir refs live in, for a
/// working directory: the nearest `.git` directory, or the one a `.git` file's `gitdir:` line names.
fn git_dirs(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let gitdir = cwd.ancestors().find_map(|dir| {
        let dot = dir.join(".git");
        let meta = fs::symlink_metadata(&dot).ok()?;
        if meta.is_dir() {
            return Some(dot);
        }
        let named = read_text(&dot)?;
        let named = named.lines().next()?.strip_prefix("gitdir:")?.trim();
        Some(dir.join(named))
    })?;
    let common = read_text(&gitdir.join("commondir"))
        .map(|c| gitdir.join(c.trim()))
        .unwrap_or_else(|| gitdir.clone());
    Some((gitdir, common))
}

/// A small regular file's text, read without following a final symlink; None for one that does not read.
fn read_text(path: &Path) -> Option<String> {
    read_regular(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn refusal_key(call: &Call<'_>, guard: &str) -> Option<String> {
    let (gitdir, _) = git_dirs(Path::new(call.cwd?))?;
    let note = gitdir.join("FAB_REFUSAL_WHY");
    let meta = fs::symlink_metadata(&note).ok()?;
    let mut data = Vec::new();
    if meta.is_file() {
        let cap = refusal_read_cap(WHY_MAX_CHARS as f64);
        data = read_no_follow(&note, 1 << 20, false).ok()?.0;
        data.truncate(cap);
    }
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    let stale = call.now - mtime > 120.0;
    let (owner, line) = match data.iter().position(|b| *b == b'\t') {
        Some(at) => (&data[..at], Some(&data[at + 1..])),
        None => (&data[..], None),
    };
    let mine = owner == guard.as_bytes();
    if !mine && !stale {
        return None;
    }
    fs::remove_file(&note).ok()?;
    let line = line.filter(|_| mine && !stale)?;
    Some(line.iter().map(|b| if b.is_ascii() { *b as char } else { '\u{FFFD}' }).collect::<String>().trim().to_owned())
}

fn named_file_stamp(cwd: &Path, line: &str) -> Option<String> {
    let named = line.split_whitespace().find_map(|word| {
        let (path, digits) = word.rsplit_once(':')?;
        let is_line = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
        let looks_like_path = path.contains('/') || path.contains('.');
        (is_line && looks_like_path && !path.is_empty()).then(|| path.to_owned())
    })?;
    let path = Path::new(&named);
    let joined = cwd.join(path);
    let bytes = read_no_follow(if path.is_absolute() { path } else { joined.as_path() }, 1 << 20, false).ok()?.0;
    Some(blake2b_hex(&bytes, 16))
}

fn repeat_bump(call: &Call<'_>, session: Option<&str>, seat: Option<&str>, rung: &str, key: Option<&str>) -> (Option<u64>, Option<String>) {
    let (Some(session), Some(key)) = (session.filter(|s| token(s)), key.filter(|k| !k.is_empty())) else {
        return (None, None);
    };
    let agent = counted_agent(call);
    let checkout = counted_checkout(call);
    let seat = seat.filter(|s| token(s));
    let scope = {
        let mut parts = vec![session.to_owned()];
        if let Some(s) = seat { parts.push(s.to_owned()); }
        if let Some(a) = agent { parts.push(a.to_owned()); }
        if let Some(c) = checkout { parts.push(c); }
        parts.join("\u{0}")
    };
    let content = call.cwd.and_then(|cwd| named_file_stamp(Path::new(cwd), key));
    let digest = match content {
        Some(c) => blake2b_hex(format!("{scope}\u{0}{rung}\u{0}{key}\u{0}{c}").as_bytes(), 16),
        None => blake2b_hex(format!("{scope}\u{0}{rung}\u{0}{key}").as_bytes(), 16),
    };
    let sess = blake2b_hex(session.as_bytes(), 8);
    let bumped = || -> Option<u64> {
        fleetd_infra::fs::create_private_dirs(call.chat_dir).ok()?;
        let path = call.chat_dir.join(format!("pturepeat.{sess}.{digest}"));
        let mut file = open_no_follow(&path, OpenOptions::new().read(true).write(true).create(true).mode_0600(), true).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return None;
        }
        const LOCK_WAIT: Duration = Duration::from_millis(50);
        let deadline = Instant::now().checked_add(LOCK_WAIT).unwrap_or_else(Instant::now);
        let _held = LockGuard::exclusive_until(&path, deadline, Duration::from_millis(1)).ok()?;
        let mut head = Vec::new();
        (&mut file).take(1025).read_to_end(&mut head).ok()?;
        let previous = serde_json::from_slice::<Value>(&head).ok().filter(|v| v.is_object() && meta.len() <= 1024).unwrap_or(json!({}));
        let count = previous.get("n").and_then(Value::as_u64).filter(|n| *n <= i64::MAX as u64).map_or(1, |n| (n + 1).min(i64::MAX as u64));
        let stamp = UtcTimestamp::from_unix_parts(call.now.floor() as i64, 0)?.format_utc_seconds();
        let first = previous.get("first").and_then(Value::as_str).filter(|f| f.chars().count() == 20).map_or(stamp.clone(), str::to_owned);
        let doc = json!({"v": 1, "session": session, "rung": rung, "n": count, "first": first, "last": stamp});
        file.seek(SeekFrom::Start(0)).ok()?;
        file.set_len(0).ok()?;
        file.write_all(dumps_value(&doc, None, true).as_bytes()).ok()?;
        Some(count)
    };
    match bumped() {
        Some(n) => (Some(n), Some(format!("blake2b:{digest}"))),
        None => (None, None),
    }
}

trait Private {
    fn mode_0600(&mut self) -> &mut Self;
}

impl Private for OpenOptions {
    fn mode_0600(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::mode(self, 0o600)
    }
}

fn leased_skip(call: &Call<'_>, args: &Args, session: Option<&str>, seat: Option<&str>) -> CliAnswer {
    let reason = args.reason.as_deref().unwrap_or("");
    let switch = reason.strip_prefix(BYPASS).unwrap_or("");
    if !SKIPS.contains(&switch) {
        let named = if switch.is_empty() { args.reason.as_deref().unwrap_or("None") } else { switch };
        return CliAnswer::out(1, vec![format!("{SKIP_RUNG} {named} is not a skip switch a lease covers; the rung runs")]);
    }
    let (lease, line) = honour(switch, call, &args.guard);
    let Some(lease) = lease else {
        return CliAnswer::out(1, vec![line]);
    };
    let tip = args.tip.clone().or_else(|| call.cwd.and_then(|c| head(Path::new(c))));
    let hit = vec![
        ("switch".to_owned(), PyJson::str(switch)),
        ("tip".to_owned(), PyJson::opt(tip.as_deref())),
        ("lease_fix".to_owned(), PyJson::str(&lease.fix)),
        ("lease_seat".to_owned(), PyJson::str(&lease.seat)),
        ("lease_granted_by".to_owned(), PyJson::str(&lease.granted_by)),
        ("lease_until".to_owned(), PyJson::str(&lease.until)),
    ];
    let row = Counted { guard: &args.guard, reason: args.reason.as_deref(), session, seat, rawcwd: call.cwd, facts: Vec::new(), hit, why: None };
    if try_append_counted(call.global_dir, row, call.now).is_err() {
        return CliAnswer::out(1, vec![format!("{SKIP_RUNG} {switch} IGNORED for {}, so the rung runs: the use could not be recorded", args.guard)]);
    }
    CliAnswer::out(0, vec![line])
}

fn is_git_oid(s: &str) -> bool {
    s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_head_ref(name: &str) -> bool {
    name.starts_with("refs/")
        && !name.ends_with('/')
        && !name.bytes().any(|b| b == b'\\' || b == 0 || b.is_ascii_control() || b.is_ascii_whitespace())
        && name.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

fn head(cwd: &Path) -> Option<String> {
    let (gitdir, common) = git_dirs(cwd)?;
    let text = read_text(&gitdir.join("HEAD"))?;
    let text = text.trim();
    let Some(name) = text.strip_prefix("ref:").map(str::trim) else {
        return Some(text.to_owned()).filter(|s| is_git_oid(s));
    };
    if !valid_head_ref(name) {
        return None;
    }
    for dir in [&gitdir, &common] {
        if let Some(sha) = read_text(&dir.join(name)) {
            let sha = sha.trim();
            return is_git_oid(sha).then(|| sha.to_owned());
        }
    }
    match fleetd_infra::revlist_cache::lookup_packed_ref_status(&common, name) {
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(sha) if is_git_oid(&sha) => Some(sha),
        _ => None,
    }
}

struct Lease {
    seat: String,
    fix: String,
    granted_by: String,
    until: String,
    expires: f64,
    skips: Vec<String>,
}

fn parse_lease(text: &str) -> (Option<Lease>, Option<String>) {
    let text = text.trim();
    if text.is_empty() {
        return (None, None);
    }
    let all: Vec<&str> = LEASE_FIELDS.iter().copied().chain([SKIPS_FIELD]).collect();
    let mut got: BTreeMap<&str, String> = BTreeMap::new();
    for part in text.split(';') {
        if part.trim().is_empty() {
            continue;
        }
        let (name, value) = part.split_once('=').map_or((part.trim(), None), |(n, v)| (n.trim(), Some(v.trim())));
        let Some(value) = value.filter(|v| !v.is_empty() && all.contains(&name) && !got.contains_key(name)) else {
            return (None, Some(format!("{} is not one of {}, each named once with a value", py_repr(part.trim()), all.join(", "))));
        };
        got.insert(all.iter().find(|a| **a == name).copied().unwrap_or(name), value.to_owned());
    }
    let missing: Vec<&str> = LEASE_FIELDS.iter().copied().filter(|f| !got.contains_key(f)).collect();
    if !missing.is_empty() {
        return (None, Some(format!("it names no {}", missing.join(", "))));
    }
    let seat = got["seat"].clone();
    if !seat_name(&seat) {
        return (None, Some(format!("seat {} is not one seat's name", py_repr(&seat))));
    }
    let raw = got["expires"].clone();
    let Some(expires) = iso_instant(&raw) else {
        return (None, Some(format!("expires {} is not an ISO-8601 instant with its zone (e.g. 2026-11-21T08:00Z)", py_repr(&raw))));
    };
    let skips: Vec<String> = got.get(SKIPS_FIELD).map(|s| s.replace(',', " ")).unwrap_or_default().split_whitespace().map(str::to_owned).collect();
    let unknown: Vec<&str> = skips.iter().map(String::as_str).filter(|w| !SKIPS.contains(w)).collect();
    if !unknown.is_empty() {
        return (None, Some(format!("skips names {}, not one of {}", unknown.join(", "), SKIPS.join(", "))));
    }
    let lease = Lease { seat, fix: got["fix"].clone(), granted_by: got["granted_by"].clone(), until: raw, expires, skips };
    (Some(lease), None)
}

fn seat_name(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn iso_instant(raw: &str) -> Option<f64> {
    let s = raw.strip_suffix(['Z', 'z']).map(|r| format!("{r}+00:00")).unwrap_or_else(|| raw.to_owned());
    let (date, time) = s.split_once(['T', ' '])?;
    if date.len() != 10 {
        return None;
    }
    let mut d = date.split('-');
    let (ys, ms, ds) = (d.next()?, d.next()?, d.next()?);
    if d.next().is_some()
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let (y, m, dd): (i64, i64, i64) = (ys.parse().ok()?, ms.parse().ok()?, ds.parse().ok()?);
    if y < 1 || !(1..=12).contains(&m) || !(1..=31).contains(&dd) {
        return None;
    }
    let at = time.find(['+', '-'])?;
    let (clock, zone) = time.split_at(at);
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    let zone = zone[1..].replace(':', "");
    if !(zone.len() == 2 || zone.len() == 4) || !zone.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let zh: i64 = zone[..2].parse().ok()?;
    let zm: i64 = zone.get(2..4).filter(|z| !z.is_empty()).map_or(Some(0), |z| z.parse::<i64>().ok())?;
    if zh >= 24 || zm >= 60 {
        return None;
    }
    let offset = sign * (zh * 3600 + zm * 60);
    let mut c = clock.split(':');
    let hs = c.next().filter(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()))?;
    let mms = c.next().filter(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()))?;
    let hh: i64 = hs.parse().ok()?;
    let mm: i64 = mms.parse().ok()?;
    let ss: f64 = match c.next() {
        None => 0.0,
        Some(p) => {
            if !p.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            p.parse().ok()?
        }
    };
    if c.next().is_some() || hh > 23 || mm > 59 || !ss.is_finite() || !(0.0..60.0).contains(&ss) {
        return None;
    }
    let days = fleetd_infra::time::days_from_civil(y, m, dd);
    Some((days * 86_400 + hh * 3600 + mm * 60 - offset) as f64 + ss)
}

fn judge(seat: &str, lease: Option<&Lease>, why: Option<&str>, now: f64) -> Option<String> {
    if let Some(why) = why {
        return Some(format!("the BNW lease ({LEASE_KEY}) does not read: {why}, so it holds no seat"));
    }
    let Some(lease) = lease else {
        return Some(format!("no seat holds the BNW lease ({LEASE_KEY} is empty)"));
    };
    if !lease.expires.is_finite() || !now.is_finite() || lease.expires <= now {
        return Some(format!("the BNW lease expired at {} (it was {}'s, for {})", lease.until, lease.seat, lease.fix));
    }
    if seat != lease.seat {
        return Some(format!("the BNW lease is {}'s, for {}, granted by {} until {}", lease.seat, lease.fix, lease.granted_by, lease.until));
    }
    None
}

fn honour(switch: &str, call: &Call<'_>, rung: &str) -> (Option<Lease>, String) {
    let seat = call.name.map(str::trim).filter(|n| !n.is_empty());
    let no_seat = match seat {
        None => Some("the pushing process names no seat (FLEET_CHAT_NAME is unset)".to_owned()),
        Some(s) if !seat_name(s) => Some("FLEET_CHAT_NAME carries a character a seat name may not".to_owned()),
        Some(_) => None,
    };
    let (lease, why) = parse_lease(text(call.settings, LEASE_KEY).unwrap_or(""));
    let mut refused = no_seat.or_else(|| judge(seat.unwrap_or(""), lease.as_ref(), why.as_deref(), call.now));
    if refused.is_none() {
        if let Some(l) = lease.as_ref().filter(|l| !l.skips.iter().any(|s| s == switch)) {
            let named = if l.skips.is_empty() { "(none)".to_owned() } else { l.skips.join(",") };
            refused = Some(format!("the lease names skips={named}, not {switch}"));
        }
    }
    match (refused, lease) {
        (None, Some(l)) => {
            let line = format!("{SKIP_RUNG} {switch} honoured for {rung}: {} holds the lease for {} until {}; this use is recorded",
                               seat.unwrap_or(""), l.fix, l.until);
            (Some(l), line)
        }
        (refused, _) => (None, format!("{SKIP_RUNG} {switch} IGNORED for {rung}, so the rung runs: {}. A skip needs the lease naming it: \
                                        fleet settings set {LEASE_KEY} '{EXAMPLE}; skips={switch}' --because '<why>'",
                                       refused.unwrap_or_default())),
    }
}

pub fn why_text(text: &str, cap: i64) -> Option<String> {
    if cap < 8 || touches_credentials(&without_secret_rung_words(text)) {
        return None;
    }
    // fold_inline_whitespace: each whitespace run is one space, or one newline when it held a line break.
    let mut folded = String::new();
    let mut run: Option<bool> = None;
    for c in text.chars() {
        if c.is_whitespace() {
            let brk = c == '\n' || c == '\r';
            run = Some(run.unwrap_or(false) || brk);
            continue;
        }
        if let Some(brk) = run.take() {
            folded.push(if brk { '\n' } else { ' ' });
        }
        folded.push(c);
    }
    let folded = folded.trim();
    let line = strip_refused_prefix(folded);
    let line: String = line.chars().filter(|c| *c == '\n' || (' '..='~').contains(c)).collect();
    let line = line.replace('\n', " ");
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let line = host_paths(line);
    if line.len() <= cap as usize {
        return Some(line);
    }
    Some(format!("{}...", line[..cap as usize - 3].trim_end()))
}

/// Only three EXACT spans are taken out, each a fixed grammar with a 12-hex line id in it and nothing free-form but a
/// label of one to four short lowercase words; whatever lies outside them (the file path, a value beside them, a forged
/// or tampered span, any other credential word) stays and is screened as before. A span is replaced by a space, never
/// by nothing, so the text on either side can never join into a longer run.
fn without_secret_rung_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        match secret_rung_span(rest) {
            Some(len) => {
                out.push(' ');
                at += len;
            }
            None => {
                let c = rest.chars().next().unwrap_or(' ');
                out.push(c);
                at += c.len_utf8().max(1);
            }
        }
    }
    out
}

/// The byte length of the secret rung's value-free span that begins `rest`, if one does.
fn secret_rung_span(rest: &str) -> Option<usize> {
    shape_span(rest).or_else(|| admit_hint_span(rest)).or_else(|| quoted_head_span(rest))
}

/// `carries a <label>-shaped value (line id <12 hex>)`.
fn shape_span(rest: &str) -> Option<usize> {
    const OPEN: &str = "carries a ";
    const MID: &str = "-shaped value (line id ";
    let after = rest.strip_prefix(OPEN)?;
    let (label, tail) = after.split_once(MID)?;
    let words: Vec<&str> = label.split(' ').collect();
    if !(1..=4).contains(&words.len()) || !words.iter().all(|w| (1..=12).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_lowercase())) {
        return None;
    }
    let id = tail.get(..12).filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit()))?;
    tail[id.len()..].starts_with(')').then_some(OPEN.len() + label.len() + MID.len() + id.len() + 1)
}

/// ``No secret? `echo '<12 hex> WHY' >> .fab/secret-admit && git add .fab/secret-admit` ``, the way out `way_out` names for the
/// default admit file.
fn admit_hint_span(rest: &str) -> Option<usize> {
    const HEAD: &str = "No secret? `echo '";
    const TAIL: &str = " WHY' >> .fab/secret-admit && git add .fab/secret-admit`";
    let after = rest.strip_prefix(HEAD)?;
    let id = after.get(..12).filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit()))?;
    after[id.len()..].starts_with(TAIL).then_some(HEAD.len() + id.len() + TAIL.len())
}

/// The three-character JWT head `way_out` quotes in its split hint (`"eyJ" + "REST"`, `'eyJ''REST'`): a bare head is no token,
/// and a quoted one that a word character follows is a value starting, which stays.
fn quoted_head_span(rest: &str) -> Option<usize> {
    let quote = rest.chars().next().filter(|q| *q == '"' || *q == '\'')?;
    let after = rest[1..].strip_prefix("eyJ")?.strip_prefix(quote)?;
    (!after.starts_with(|c: char| c.is_ascii_alphanumeric())).then_some(5)
}

fn strip_refused_prefix(line: &str) -> &str {
    let Some(rest) = line.strip_prefix("[fleet ").or_else(|| line.strip_prefix("[fab ")) else {
        return line;
    };
    let Some(close) = rest.find(']') else {
        return line;
    };
    let (name, tail) = (&rest[..close], &rest[close + 1..]);
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return line;
    }
    match tail.strip_prefix(" REFUSED:") {
        Some(after) => after.trim_start(),
        None => line,
    }
}

fn host_paths(line: &str) -> String {
    let b = line.as_bytes();
    let (mut out, mut i) = (String::new(), 0);
    let stop = |c: u8| c.is_ascii_whitespace() || b"'\"`()[],;".contains(&c);
    while i < b.len() {
        let free = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b"_.~:/-".contains(&b[i - 1]));
        let head = if !free {
            None
        } else if b[i..].starts_with(b"file:") {
            Some(5)
        } else if b[i] == b'~' {
            let n = b[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || b"._-".contains(c)).count();
            b.get(i + 1 + n).filter(|c| **c == b'/' || **c == b'\\').map(|_| n + 2)
        } else if b[i].is_ascii_alphabetic() && b.get(i + 1) == Some(&b':') && matches!(b.get(i + 2), Some(b'/' | b'\\')) {
            Some(3)
        } else if b[i] == b'/' && b.get(i + 1).is_some_and(|c| !stop(*c)) {
            Some(1)
        } else {
            None
        };
        match head {
            Some(n) => {
                i += n;
                while i < b.len() && !stop(b[i]) {
                    i += 1;
                }
                out.push_str("[path]");
            }
            None => {
                out.push(b[i] as char);
                i += 1;
            }
        }
    }
    out
}

const KEY_PREFIXES: [&str; 18] = ["sk-", "sk_", "xai-", "hf_", "ghp_", "gho_", "ghu_", "ghs_", "github_pat_", "pat_", "akia", "asia",
    "xoxb-", "xoxp-", "aiza", "glpat-", "dop_v1_", "shpat_"];
const CREDENTIAL_WORDS: [&str; 15] = ["bearer", "basic ", "authorization", "api key", "apikey", "secret", "password", "passwd",
    "token", "cookie", "recovery code", "jwt", "passphrase", "credential", "mysql"];

fn touches_credentials(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if text.contains('@') || text.contains("eyJ") || CREDENTIAL_WORDS.iter().any(|w| lower.contains(w)) {
        return true;
    }
    let b = lower.as_bytes();
    let keyish = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-';
    for p in KEY_PREFIXES {
        let mut from = 0;
        while let Some(at) = lower[from..].find(p).map(|a| a + from) {
            let free = at == 0 || !keyish(&b[at - 1]);
            if free && b[at + p.len()..].iter().take_while(|c| keyish(c)).count() >= 12 {
                return true;
            }
            from = at + 1;
        }
    }
    let mut run = 0;
    for c in text.bytes() {
        run = if c.is_ascii_alphanumeric() || b"+/=".contains(&c) { run + 1 } else { 0 };
        if run >= 32 {
            return true;
        }
    }
    ["key", "dsn", "auth"].iter().any(|name| {
        lower.match_indices(name).any(|(at, _)| {
            let after = lower[at + name.len()..].trim_start_matches(['"', '\'', ' ', '\t']);
            after.starts_with(':') || after.starts_with('=')
        })
    })
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-fricrec-w3-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn iso_instant_and_judge_reject_nan_negative_and_bad_zone() {
        for bad in [
            "2026-12-10T00:00:NaNZ",
            "2026-12-10T00:00:infZ",
            "2026-12-10T00:00:-infZ",
            "2026-12-10T00:00:-5Z",
            "2026-12-10T-1:00:00Z",
            "2026-12-10T00:-1:00Z",
            "2026-12-10T00:00:00+99:99",
        ] {
            let text = format!("seat=alpha; fix=t1; granted_by=op; expires={bad}; skips=FAB_SECRET_SKIP");
            let (lease, why) = parse_lease(&text);
            assert!(lease.is_none(), "bad expires {bad:?} must be rejected");
            assert!(why.is_some(), "bad expires {bad:?} must explain rejection");
            assert!(judge("alpha", lease.as_ref(), why.as_deref(), 1_900_000_000.0).is_some());
        }
        let (valid, why) = parse_lease("seat=alpha; fix=t1; granted_by=op; expires=2026-12-10T00:00:00Z; skips=FAB_SECRET_SKIP");
        assert!(valid.is_some() && why.is_none());
        assert!(
            judge("alpha", valid.as_ref(), None, f64::NAN).is_some(),
            "NaN now must fail closed rather than honor lease"
        );
    }

    #[test]
    fn repeat_bump_succeeds_with_fixed_lock_wait() {
        let dir = fresh_dir("lockwait");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        let call = Call {
            global_dir: &dir,
            chat_dir: &chat,
            settings: &settings,
            name: Some("alpha"),
            session: Some("sess-1"),
            agent: None,
            cwd: None,
            now: 1_700_000_000.0,
        };
        let (count, fp) = repeat_bump(&call, Some("sess-1"), Some("alpha"), "guard:reason", Some("why-key"));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(count, Some(1));
        assert!(fp.as_deref().is_some_and(|s| s.starts_with("blake2b:")));
    }

    #[test]
    fn checks_fact_keeps_the_leading_names_that_fit_one_token() {
        assert_eq!(checks_fact("wallclock.test-globals").as_deref(), Some("wallclock.test-globals"));
        assert_eq!(checks_fact("leak").as_deref(), Some("leak"));
        assert_eq!(checks_fact(""), None);
        assert_eq!(checks_fact("not a token!"), None);
        // Past token's 64 chars the tail drops, the head stays: the row keeps a label, never the whole list.
        let head = "a".repeat(60);
        let long = format!("{head}.{}", "b".repeat(60));
        assert_eq!(checks_fact(&long).as_deref(), Some(head.as_str()));
    }

    #[test]
    fn serve_writes_the_named_checks_into_facts_checks() {
        let dir = fresh_dir("checks");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        let cwd = dir.to_string_lossy().into_owned();
        let call = Call {
            global_dir: &dir,
            chat_dir: &chat,
            settings: &settings,
            name: Some("alpha"),
            session: Some("sess-1"),
            agent: None,
            cwd: Some(&cwd),
            now: 1_700_000_000.0,
        };
        let args = ["edit-checks".to_owned(), "--reason".to_owned(), "pre-commit".to_owned(),
                    "--checks".to_owned(), "wallclock.test-globals".to_owned()];
        let answered = serve(&call, &args);
        assert_eq!(answered.rc, 0, "{answered:?}");
        let log = fs::read_to_string(dir.join(".state/friction.jsonl")).unwrap();
        let doc: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(doc["guard"], "edit-checks");
        assert_eq!(doc["facts"]["checks"], "wallclock.test-globals", "{doc}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refusal_key_does_not_overflow_on_huge_why_max_chars() {
        let dir = fresh_dir("whymax");
        let git = dir.join(".git");
        fs::create_dir_all(&git).unwrap();
        fs::write(git.join("FAB_REFUSAL_WHY"), b"guard\tsome reason\n").unwrap();
        let settings = BTreeMap::new();
        assert_eq!(refusal_read_cap(1e30), 1_048_576 * 4 + 128);
        let now = fs::metadata(git.join("FAB_REFUSAL_WHY"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let cwd = dir.to_string_lossy().into_owned();
        let call = Call {
            global_dir: &dir,
            chat_dir: &dir,
            settings: &settings,
            name: Some("alpha"),
            session: Some("sess-1"),
            agent: None,
            cwd: Some(&cwd),
            now,
        };
        let got = refusal_key(&call, "guard");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got.as_deref(), Some("some reason"));
    }

    #[test]
    fn head_rejects_path_traversal_ref_in_git_head() {
        let dir = fresh_dir("headtrav");
        let repo = dir.join("repo");
        let git = repo.join(".git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        let secret = dir.join("secret.txt");
        fs::write(&secret, "TOP_SECRET_DATA\n").unwrap();

        fs::write(git.join("HEAD"), "ref: ../../secret.txt\n").unwrap();
        assert_eq!(head(&repo), None, "relative traversal ref must be rejected");

        fs::write(git.join("HEAD"), format!("ref: {}\n", secret.display())).unwrap();
        assert_eq!(head(&repo), None, "absolute path ref must be rejected");

        let sha = "a".repeat(40);
        fs::write(git.join("refs/heads/main"), format!("{sha}\n")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let got = head(&repo);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got.as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn part13ac_friction_record_head_packed_refs_hits_revlist_cache() {
        let dir = fresh_dir("headpacked13ac");
        let repo = dir.join("repo");
        let git = repo.join(".git");
        fs::create_dir_all(&git).unwrap();
        let sha1 = "c".repeat(40);
        let sha2 = "d".repeat(40);
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let mut packed = String::with_capacity(4_800_000);
        packed.push_str("# pack-refs with: peeled fully-peeled sorted \n");
        for i in 0..48_000 {
            packed.push_str(&format!("{sha1} refs/heads/lane/pad-{i:06}-xxxxxxxxxxxxxxxxxxxxxxxxx\n"));
        }
        packed.push_str(&format!("{sha1} refs/heads/main\n"));
        assert!(packed.len() > 4_500_000, "packed-refs fixture must exceed 4 MiB: {}", packed.len());
        let packed_path = git.join("packed-refs");
        fs::write(&packed_path, &packed).unwrap();
        let old_t = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        fs::File::options().write(true).open(&packed_path).unwrap().set_modified(old_t).unwrap();

        assert_eq!(head(&repo).as_deref(), Some(sha1.as_str()));

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        for _ in 0..5 {
            assert_eq!(head(&repo).as_deref(), Some(sha1.as_str()));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 256 * 1024,
            "5 warm friction_record::head calls over >4 MiB packed-refs must hit PACKED_REFS_CACHE (< 256 KiB), got {warm_rchar} B"
        );

        // Updating packed-refs invalidates immediately.
        fs::write(&packed_path, format!("# pack-refs with: peeled\n{sha2} refs/heads/main\n")).unwrap();
        assert_eq!(head(&repo).as_deref(), Some(sha2.as_str()));

        // Symlinked packed-refs fails closed.
        let target = dir.join("real-packed-refs");
        fs::rename(&packed_path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &packed_path).unwrap();
        assert_eq!(head(&repo), None, "symlinked packed-refs must fail closed");

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod repeat_agent_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-fricrec-agent-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();
        dir
    }

    /// One `friction record edit-checks --reason pre-commit` whose cwd's git dir holds a fresh refusal note
    /// for the guard, as the hook's EXIT trap writes it (`git rev-parse --absolute-git-dir`). The note is
    /// consumed by the read, so each call rewrites it; `now` is the real clock, inside `friction.why_fresh_s`
    /// of the note's mtime.
    fn record(dir: &Path, chat: &Path, settings: &BTreeMap<String, Value>, cwd: &str,
               session: &str, agent: Option<&str>) -> CliAnswer {
        fs::write(Path::new(cwd).join(".git").join("FAB_REFUSAL_WHY"), b"edit-checks\tsome reason\n").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let call = Call {
            global_dir: dir,
            chat_dir: chat,
            settings,
            name: Some("seat-a"),
            session: Some(session),
            agent,
            cwd: Some(cwd),
            now,
        };
        serve(&call, &["edit-checks".to_owned(), "--reason".to_owned(), "pre-commit".to_owned()])
    }

    /// One `friction record edit-checks --reason pre-commit` from a caller the front proved as `name`.
    fn record_as(dir: &Path, chat: &Path, settings: &BTreeMap<String, Value>, cwd: &str,
                 session: &str, name: &str, agent: Option<&str>) -> CliAnswer {
        fs::write(Path::new(cwd).join(".git").join("FAB_REFUSAL_WHY"), b"edit-checks\tsome reason\n").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let call = Call {
            global_dir: dir,
            chat_dir: chat,
            settings,
            name: Some(name),
            session: Some(session),
            agent,
            cwd: Some(cwd),
            now,
        };
        serve(&call, &["edit-checks".to_owned(), "--reason".to_owned(), "pre-commit".to_owned()])
    }

    /// The `facts.repeat` the last ledger row carries (None when the count is still one).
    fn last_repeat(dir: &Path) -> Option<u64> {
        let text = fs::read_to_string(dir.join(".state/friction.jsonl")).unwrap();
        let row: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        row["facts"]["repeat"].as_u64()
    }

    // danger: refusal: a helper's first refusal counted as the session's fifth stops it before it ever retried.
    #[test]
    fn a_helpers_first_refusal_is_not_a_session_repeat_and_the_line_names_the_agent() {
        let dir = fresh_dir("scope");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        let cwd = dir.to_string_lossy().into_owned();

        // helper-9's own three tries stop it, and the line names ITS id, not the session's.
        for _ in 0..2 {
            let early = record(&dir, &chat, &settings, &cwd, "sess-1", Some("helper-seat-a-9"));
            assert!(early.lines.is_empty(), "helper-9's early tries print nothing: {early:?}");
        }
        let third = record(&dir, &chat, &settings, &cwd, "sess-1", Some("helper-seat-a-9"));
        assert_eq!(third.lines.len(), 1, "{third:?}");
        assert!(third.lines[0].contains("helper-seat-a-9"), "the line names whose tries it counted: {}", third.lines[0]);
        assert!(third.lines[0].contains("3 times"), "helper-9's own count is three: {}", third.lines[0]);

        // helper-2's FIRST try in the same session is a first try, never helper-9's fourth.
        let first = record(&dir, &chat, &settings, &cwd, "sess-1", Some("helper-seat-a-2"));
        assert!(first.lines.is_empty(), "helper-2's first refusal is not a session repeat: {first:?}");
        assert_eq!(last_repeat(&dir), None, "helper-2's first try counts one: {first:?}");
        // And its own repeats still count: second is two, third stops it under ITS name.
        record(&dir, &chat, &settings, &cwd, "sess-1", Some("helper-seat-a-2"));
        assert_eq!(last_repeat(&dir), Some(2), "helper-2's second try is ITS second, not the session's fifth");
        let stop = record(&dir, &chat, &settings, &cwd, "sess-1", Some("helper-seat-a-2"));
        assert_eq!(stop.lines.len(), 1, "{stop:?}");
        assert!(stop.lines[0].contains("helper-seat-a-2") && stop.lines[0].contains("3 times"), "{}", stop.lines[0]);

        // The caller's own count (one carrying no agent id) shares none of the helpers' latches: its
        // first try counts one, and its STOP line names the caller whose tries it counted.
        let session_first = record(&dir, &chat, &settings, &cwd, "sess-1", None);
        assert!(session_first.lines.is_empty(), "{session_first:?}");
        assert_eq!(last_repeat(&dir), None);
        record(&dir, &chat, &settings, &cwd, "sess-1", None);
        let session_stop = record(&dir, &chat, &settings, &cwd, "sess-1", None);
        assert_eq!(session_stop.lines.len(), 1, "{session_stop:?}");
        assert!(
            session_stop.lines[0].contains("for seat-a this session") && session_stop.lines[0].contains("3 times"),
            "a count with no agent id names whose tries it counted: {}",
            session_stop.lines[0]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // danger: refusal: one caller's ten refusals stopped another caller's first in the same session.
    #[test]
    fn one_callers_ten_refusals_never_stop_another_callers_first() {
        let dir = fresh_dir("callers");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        let cwd = dir.join("lane-a").to_string_lossy().into_owned();
        fs::create_dir_all(Path::new(&cwd).join(".git")).unwrap();
        // caller-a's own first two tries pass, its third stops under its own name (repeat stop 3), and
        // its tries after that stay its own count — never the session's whole.
        for i in 1..=10 {
            let a = record_as(&dir, &chat, &settings, &cwd, "sess-c", "caller-a", None);
            if i < 3 {
                assert!(a.lines.is_empty(), "caller-a's try {i} is its own, not stopped: {a:?}");
            } else {
                assert_eq!(a.lines.len(), 1, "caller-a's try {i} stops under its own count: {a:?}");
                assert!(
                    a.lines[0].contains("for caller-a this session") && a.lines[0].contains(&format!("{i} times")),
                    "caller-a's line names whose tries it counted: {}",
                    a.lines[0]
                );
            }
        }

        // caller-b's FIRST refusal in the same session is its own first: caller-a's ten never stop it.
        let first_of_b = record_as(&dir, &chat, &settings, &cwd, "sess-c", "caller-b", None);
        assert!(first_of_b.lines.is_empty(), "caller-b's first refusal is its own first: {first_of_b:?}");
        assert_eq!(last_repeat(&dir), None, "caller-b counts one, not caller-a's eleventh: {first_of_b:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    // danger: refusal: a count that cannot name its caller tells its first try was a repeat.
    /// Where the hook carries no agent id the count is the caller's seat's — and the line names it,
    /// rather than implying the session's helpers retried with it.
    #[test]
    fn a_session_count_with_no_agent_id_says_its_helpers_are_included() {
        let dir = fresh_dir("session");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        let cwd = dir.to_string_lossy().into_owned();
        for _ in 0..2 {
            assert!(record(&dir, &chat, &settings, &cwd, "sess-2", None).lines.is_empty());
        }
        let stop = record(&dir, &chat, &settings, &cwd, "sess-2", None);
        assert_eq!(stop.lines.len(), 1, "{stop:?}");
        let line = &stop.lines[0];
        assert!(line.contains("already fired 3 times for seat-a this session"), "{line}");
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: refusal: an agent mark that is no token must fall back to the caller's seat, never print.
    /// An agent mark that is no ledger token names no agent: the count falls to the caller's seat, and
    /// the line never prints the untrusted string.
    #[test]
    fn an_agent_mark_that_is_no_token_counts_as_the_session() {
        let dir = fresh_dir("junkagent");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        let cwd = dir.to_string_lossy().into_owned();
        for _ in 0..2 {
            assert!(record(&dir, &chat, &settings, &cwd, "sess-3", Some("not a token!")).lines.is_empty());
        }
        let stop = record(&dir, &chat, &settings, &cwd, "sess-3", Some("not a token!"));
        assert_eq!(stop.lines.len(), 1, "{stop:?}");
        assert!(stop.lines[0].contains("for seat-a this session"), "{}", stop.lines[0]);
        assert!(!stop.lines[0].contains("not a token"), "the junk mark is never printed: {}", stop.lines[0]);
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: refusal: a helper's first refusal counted as its whole team's fifth stops it before it ever retried.
    #[test]
    fn two_helpers_in_two_lanes_each_read_no_stop_and_one_helpers_three_do() {
        let dir = fresh_dir("composition");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();

        // Two lanes: each a git dir whose config the toplevel fast path reads, so the call's cwd names it.
        let lane = |name: &str| {
            let path = dir.join(format!("lane-{name}"));
            fs::create_dir_all(path.join(".git")).unwrap();
            fs::write(path.join(".git").join("config"), b"[core]\n\trepositoryformatversion = 0\n").unwrap();
            path.to_string_lossy().into_owned()
        };

        // Helper A in lane 1: its FIRST refusal is its own first, not the seat's fifth.
        let a = lane("a");
        let a_first = record_as(&dir, &chat, &settings, &a, "sess-17887", "fleet-demokd-expert", Some("helper-a"));
        assert!(a_first.lines.is_empty(), "helper-a's first refusal is its own first, not the seat's fifth: {a_first:?}");

        // Helper B in lane 2: its FIRST refusal is its own first, not helper-a's second or the seat's sixth.
        let b = lane("b");
        let b_first = record_as(&dir, &chat, &settings, &b, "sess-17887", "fleet-demokd-expert", Some("helper-b"));
        assert!(b_first.lines.is_empty(), "helper-b's first refusal is its own first: {b_first:?}");

        // Helper A's own three refusals stop it, under its own count.
        record_as(&dir, &chat, &settings, &a, "sess-17887", "fleet-demokd-expert", Some("helper-a"));
        let a_stop = record_as(&dir, &chat, &settings, &a, "sess-17887", "fleet-demokd-expert", Some("helper-a"));
        assert_eq!(a_stop.lines.len(), 1, "helper-a's own three stop it: {a_stop:?}");
        assert!(a_stop.lines[0].contains("helper-a") && a_stop.lines[0].contains("3 times"), "{}", a_stop.lines[0]);

        let _ = fs::remove_dir_all(&dir);
    }

    // danger: refusal: one lane's git-hook refusals counted the whole session's, stopping a lane that never retried.
    #[test]
    fn one_checkouts_refusals_never_stop_another_checkouts() {
        let dir = fresh_dir("lanes");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        // A checkout of the same session: a git dir whose config the toplevel fast path reads, so the call's
        // cwd names it. The refusal note lands in it, as the hook's trap writes it.
        let lane = |name: &str| {
            let path = dir.join(format!("lanes-{name}"));
            fs::create_dir_all(path.join(".git")).unwrap();
            fs::write(path.join(".git").join("config"), b"[core]\n\trepositoryformatversion = 0\n").unwrap();
            path.to_string_lossy().into_owned()
        };

        // Lane A's own three tries stop it, and the line says where it counted.
        let a = lane("a");
        for _ in 0..2 {
            assert!(record(&dir, &chat, &settings, &a, "sess-1", None).lines.is_empty());
        }
        let a_stop = record(&dir, &chat, &settings, &a, "sess-1", None);
        assert_eq!(a_stop.lines.len(), 1, "{a_stop:?}");
        assert!(a_stop.lines[0].contains("already fired 3 times in this checkout"), "{}", a_stop.lines[0]);

        // Lane B's FIRST refusal in the same session is its own first: lane A's three are not added to it.
        let b = lane("b");
        let b_first = record(&dir, &chat, &settings, &b, "sess-1", None);
        assert!(b_first.lines.is_empty(), "lane B's first refusal is not lane A's fourth: {b_first:?}");
        assert_eq!(last_repeat(&dir), None, "lane B's first try counts one: {b_first:?}");
        // Its own repeats still count, under its own latch: second is two, third stops it in lane B.
        record(&dir, &chat, &settings, &b, "sess-1", None);
        assert_eq!(last_repeat(&dir), Some(2), "lane B's second try is its own second, not the session's fifth");
        let b_stop = record(&dir, &chat, &settings, &b, "sess-1", None);
        assert_eq!(b_stop.lines.len(), 1, "{b_stop:?}");
        assert!(b_stop.lines[0].contains("3 times in this checkout"), "{}", b_stop.lines[0]);

        assert!(record(&dir, &chat, &settings, &b, "sess-1", Some("helper-1")).lines.is_empty(),
                "helper-1's first try in lane B is its own first");
        record(&dir, &chat, &settings, &a, "sess-1", Some("helper-1"));
        let b_second = record(&dir, &chat, &settings, &b, "sess-1", Some("helper-1"));
        assert_eq!(b_second.lines.len(), 0, "helper-1's second try in lane B is its own second, not a stop: {b_second:?}");
        let b_third = record(&dir, &chat, &settings, &b, "sess-1", Some("helper-1"));
        assert_eq!(b_third.lines.len(), 1, "helper-1's third try in lane B stops it: {b_third:?}");
        assert!(b_third.lines[0].contains("helper-1") && b_third.lines[0].contains("3 times"), "{}", b_third.lines[0]);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Three refusals with a changed file between them give no RETRY STOP; three with the same file do.
    #[test]
    fn a_changed_file_is_a_new_try() {
        let dir = fresh_dir("content");
        let chat = dir.join("chat");
        let settings = BTreeMap::new();
        let cwd = dir.join("lane").to_string_lossy().into_owned();
        let lane = Path::new(&cwd);
        fs::create_dir_all(lane.join(".git")).unwrap();
        fs::write(lane.join(".git").join("config"), b"[core]\n\trepositoryformatversion = 0\n").unwrap();
        fs::write(lane.join("land_flow.rs"), b"fn f() { std::fs::read(\"p\") }\n").unwrap();

        // The pre-commit path: a fresh note naming the file the refusal refused on. The file's working-tree
        // content, not HEAD, is what makes one try the same as the next.
        let note = |why: &str| {
            fs::write(lane.join(".git").join("FAB_REFUSAL_WHY"), format!("edit-checks\tFAIL_OPEN_READ land_flow.rs:2 {why}\n")).unwrap();
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
            let call = Call { global_dir: &dir, chat_dir: &chat, settings: &settings, name: Some("seat-a"),
                              session: Some("sess-15844"), agent: None, cwd: Some(&cwd), now };
            serve(&call, &["edit-checks".to_owned(), "--reason".to_owned(), "pre-commit".to_owned()])
        };

        // Three tries with the same file: the third stops, as three equal tries still stop.
        assert!(note("unchanged").lines.is_empty(), "first equal try counts one");
        assert!(note("unchanged").lines.is_empty(), "second equal try counts two");
        let stop = note("unchanged");
        assert_eq!(stop.lines.len(), 1, "{stop:?}");
        assert!(stop.lines[0].contains("3 times"), "{}", stop.lines[0]);

        // Edit the file (HEAD never moves): a new try, so the count starts over.
        fs::write(lane.join("land_flow.rs"), b"fn f() { std::fs::read(\"q\") }\n").unwrap();
        let first_after_change = note("changed");
        assert!(first_after_change.lines.is_empty(), "a changed file is a new try: {first_after_change:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod scratch_and_why_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const SAFE: &str = "a.md:1 carries a github token-shaped value (line id a1b2c3d4e5f6). No secret? \
                        `echo 'a1b2c3d4e5f6 WHY' >> .fab/secret-admit && git add .fab/secret-admit`";

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-fricrec-14914-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One `friction record secret --reason pre-commit` from `cwd`, whose git dir holds a fresh refusal note carrying `SAFE`.
    fn refuse(global: &Path, cwd: &Path, session: &str) -> CliAnswer {
        fs::create_dir_all(cwd.join(".git")).unwrap();
        fs::write(cwd.join(".git").join("FAB_REFUSAL_WHY"), format!("secret\t{SAFE}\n")).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let cwd = cwd.to_string_lossy().into_owned();
        let settings = BTreeMap::new();
        let chat = global.join("chat");
        let call = Call { global_dir: global, chat_dir: &chat, settings: &settings, name: Some("seat-a"), session: Some(session), agent: None, cwd: Some(&cwd), now };
        serve(&call, &["secret".to_owned(), "--reason".to_owned(), "pre-commit".to_owned()])
    }

    fn rows(global: &Path) -> Vec<Value> {
        fs::read_to_string(global.join(".state/friction.jsonl")).unwrap_or_default().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    // danger: refusal: the exclusion must hide only the harness TMPDIR, never a real worktree's refusals.
    #[test]
    fn a_refusal_in_a_disposable_harness_tmpdir_is_no_ledger_row_but_a_real_worktree_refusal_is() {
        let global = fresh_dir("scratch");
        let smoke = global.join("work/1000/scratch/fab/small/tmpdir/install-guard-smoke.aB3dE");
        for tries in 1..=3 {
            let answered = refuse(&global, &smoke, "sess-smoke");
            assert_eq!(answered.rc, 3, "a throwaway repo's refusal is not counted: {answered:?}");
            // The agent-facing latch is not the ledger: it still stops a retry loop.
            assert_eq!(answered.lines.len(), usize::from(tries == 3), "try {tries}: {answered:?}");
        }
        assert!(rows(&global).is_empty(), "the smoke test left no row for the autopilot to count: {:?}", rows(&global));

        let real = global.join("home/dev/checkouts/lane-x");
        let answered = refuse(&global, &real, "sess-real");
        assert_eq!(answered.rc, 0, "{answered:?}");
        let got = rows(&global);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0]["rawcwd"], real.to_string_lossy().as_ref(), "{got:?}");
        assert!(got[0]["why"].as_str().is_some_and(|w| w.contains("(line id a1b2c3d4e5f6)") && w.contains(".fab/secret-admit")), "{got:?}");
        let _ = fs::remove_dir_all(&global);
    }

    // danger: secret: this is the one screen standing between a refusal line and the ledger; it must stay closed to values.
    #[test]
    fn why_text_keeps_the_secret_rungs_own_value_free_lines() {
        let kept = why_text(SAFE, 240).expect("the secret rung's line names a shape and an id, never a value");
        assert!(kept.contains("carries a github token-shaped value (line id a1b2c3d4e5f6)") && kept.contains(".fab/secret-admit"), "{kept}");
        // Other labels and the language hints that ride the same first line. (The hook's `sed` has cut the `[fab secret] REFUSED:`
        // prefix before the note is written, so the line never carries it; its guard name is free-form and stays screened.)
        for line in [
            "crates/x/tests/t.rs:7 carries a anthropic key-shaped value (line id 0123456789ab). A made-up test value? Split it: `concat!(\"sk-ant-\", \"REST\")`",
            "a.py:3 carries a jwt-shaped value (line id 0123456789ab). A made-up test value? Split it: `\"eyJ\" + \"REST\"`",
            "a.sh:2 carries a private key-shaped value (line id 0123456789ab). A made-up test value? Split it: `'-----BEGIN ''REST'`",
            // `secret.rs` prints its line id in upper-case hex
            "a.md:1 carries a github token-shaped value (line id A1B2C3D4E5F6). No secret? `echo 'A1B2C3D4E5F6 WHY' >> .fab/secret-admit && git add .fab/secret-admit`",
            "sums.txt:1 carries a bare seat token-shaped value (line id 0123456789ab). A checksum? Write it with its file's name: `sha256sum FILE > sums.txt`",
        ] {
            assert!(why_text(line, 400).is_some_and(|w| w.contains("line id 0123456789ab") || w.to_ascii_lowercase().contains("line id a1b2c3d4e5f6")), "kept: {line}");
        }
    }

    #[test]
    fn why_text_keeps_a_lone_slash_and_masks_a_real_host_path() {
        let kept = why_text("name it with user.name / user.email", 240).expect("the line holds no credential");
        assert_eq!(kept, "name it with user.name / user.email", "a lone slash before a space is no host path: {kept}");
        // a slash last in the line is kept too: nothing follows it to make a path
        assert_eq!(why_text("look at /", 240).as_deref(), Some("look at /"));
        // a real host path still masks
        assert_eq!(why_text("see /home/x/y now", 240).as_deref(), Some("see [path] now"));
    }

    // danger: secret: the carve-out is for the exact grammar only; a value beside it, a forged shape or a credential word elsewhere keeps nothing.
    #[test]
    fn why_text_still_keeps_no_text_for_any_line_that_touches_a_credential() {
        // Made-up values, each split so that no line of this file holds one whole (the secret rung's own way out).
        let ant = concat!("sk-ant-", "api03-AbCdEfGhIjKlMnOpQrStUv");
        let ghp = format!("ghp_{}", "aB3dE9fG1h".repeat(3));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r";
        for line in [
            // a real value beside the safe diagnostic, in every place it can sit
            format!("{SAFE} {ant}"),
            format!("{ant} {SAFE}"),
            format!("{SAFE} Bearer {jwt}"),
            format!("{SAFE} {jwt}"),
            format!("{SAFE} {ghp}"),
            format!("{SAFE} token=abc123"),
            format!("{SAFE} mail me@example.com"),
            // the value is the file name the diagnostic quotes
            format!("{ghp}.md:1 carries a github token-shaped value (line id a1b2c3d4e5f6)."),
            "token.md:1 carries a github token-shaped value (line id a1b2c3d4e5f6).".to_owned(),
            // a forged or malformed diagnostic
            "a.md:1 carries a github token-shaped value (line id a1b2c3d4e5f)".replace("5f)", "5f6g)"),
            "a.md:1 carries a github token-shaped value (line id a1b2c3d4e5f6a).".to_owned(),
            format!("a.md:1 carries a {ghp}-shaped value (line id a1b2c3d4e5f6)."),
            "a.md:1 carries a my token is hunter2-shaped value (line id a1b2c3d4e5f6).".to_owned(),
            // a tampered hint
            "a.md:1 carries a github token-shaped value (line id a1b2c3d4e5f6). No secret? `echo 'a1b2c3d4e5f6 WHY' >> .fab/secret-admit && curl -H \"Authorization: x\"`".to_owned(),
            "a.md:1 carries a github token-shaped value (line id a1b2c3d4e5f6). No secret? `echo 'ffffffffffff WHY' >> .fab/secret-admit && git add .fab/secret-admit` and a password".to_owned(),
            // the words that were never carved out
            "my secret is hunter2".to_owned(),
            "Authorization: Bearer abc".to_owned(),
            "the api key is set".to_owned(),
            "No secret? `echo 'a1b2c3d4e5f6 WHY' >> .fab/secret-admit`".to_owned(),
        ] {
            assert_eq!(why_text(&line, 400), None, "must keep no text: {line}");
        }
    }
}
