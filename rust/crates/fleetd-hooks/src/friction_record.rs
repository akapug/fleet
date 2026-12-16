//! `fleet friction record <guard> [--reason TOKEN] [--lease] [--tip SHA]` (gen3 fleetd/hooks/friction.py
//! `command_record`, `repeat_bump`, `_refusal_key`, `_leased_skip`; land/pushhook/bnwlease.py `honour`): the git hooks'
//! refusal and skip counter, the line their EXIT trap runs (land/pushhook/leakhooks.py, commithooks.py).
//!
//! gen3's front answered this verb with an exec into its release's cold Python counter, because the count needs the
//! CALLER's session and working tree. `cli.run` carries both (the client's `session` and `cwd`), so gen5 counts here:
//! the row goes to gen3's file (`<global>/.state/friction.jsonl`) in gen3's shape and order, the session latch to gen3's
//! file (`<chat dir>/pturepeat.<sess>.<digest>`) in gen3's grammar, and the refusing rung's note
//! (`<git dir>/FAB_REFUSAL_WHY`) is consumed as gen3 consumes it. The answer is gen3's: rc 0 counted, 2 an argument
//! gen3's parser refuses, 3 not counted; the `RETRY STOP` line on stdout once the latch passes `friction.repeat_stop`.
//!
//! FLOORS, each the conservative side of gen3:
//! - the row's `why` is the note's line through [`why_text`], gen3's `whyscreen.why_text` for a line its credential
//!   grammar would leave alone (the host-path pass, the prefix, the character filter and the cap, byte for byte). A line
//!   that grammar WOULD touch (an address, a key or token shape, a credential word, a long key-shaped run) keeps no
//!   text at all, where gen3 keeps a redacted one: gen5 has no port of the redactor, and gen3's own rule is that a
//!   screen that cannot answer keeps nothing;
//! - `facts.push` (gen3 `push_attempt`, the recorder's ancestor `git push`) is not stamped: this front is no child of
//!   the caller's push, so no ancestry of its own names that push;
//! - the caller's `GIT_DIR` is not in the request, so the note is found from `cwd` as `git rev-parse --git-path` finds
//!   it from a worktree, and a tip the lease row names is read from that git dir's HEAD.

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

/// gen3 `friction.PUSH_REASON`.
const PUSH_REASON: &str = "pre-push";
/// gen3 `friction.BYPASS_PREFIX_DEFAULT`: the lease reads its switch past this spelling, whatever the setting says.
const BYPASS: &str = "bypass:";
/// gen3 bnwlease KEY, FIELDS, SKIPS_FIELD, SKIPS, EXAMPLE, SKIP_RUNG.
const LEASE_KEY: &str = "land.bnw_lease";
const LEASE_FIELDS: [&str; 4] = ["seat", "fix", "granted_by", "expires"];
const SKIPS_FIELD: &str = "skips";
const SKIPS: [&str; 6] = ["FAB_HOSTPATH_SKIP", "FAB_SECRET_SKIP", "FAB_CONFLICT_MARKER_SKIP", "FAB_NEVER_TRACK_SKIP", "FAB_IDENTITY_SKIP",
    "FLEET_REVERT_TREE_OVERRIDE"];
const EXAMPLE: &str = "seat=SEAT; fix=FIX; granted_by=WHO; expires=2026-11-21T08:00Z";
const SKIP_RUNG: &str = "[fleet bypass-lease]";
/// gen3's argparse usage for `native friction record`.
const USAGE: &str = "usage: native friction record [-h] [--reason REASON] [--lease] [--tip TIP] guard";

/// What one call brings: the fleet's dirs and settings, the proved caller's name, and the client's session and cwd.
pub struct Call<'a> {
    pub global_dir: &'a Path,
    pub chat_dir: &'a Path,
    pub settings: &'a BTreeMap<String, Value>,
    /// The proved caller's name (gen3 `home.chat_name()`, the caller's FLEET_CHAT_NAME).
    pub name: Option<&'a str>,
    /// The client's session (gen3 `home.session_id()`).
    pub session: Option<&'a str>,
    /// The client's working directory (gen3 `os.getcwd()` in the exec'd counter).
    pub cwd: Option<&'a str>,
    pub now: f64,
}

/// The parsed words: gen3 `command_record`'s argparse.
struct Args {
    guard: String,
    reason: Option<String>,
    lease: bool,
    tip: Option<String>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let (mut guard, mut reason, mut lease, mut tip) = (None, None, false, None);
    let mut rest = args.iter();
    while let Some(word) = rest.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (word.as_str(), None),
        };
        match flag {
            "--lease" if inline.is_none() => lease = true,
            "--reason" | "--tip" => {
                let value = match inline {
                    Some(v) => v,
                    None => rest.next().filter(|v| !v.starts_with('-') || v.len() == 1).cloned()
                        .ok_or_else(|| format!("argument {flag}: expected one argument"))?,
                };
                if flag == "--reason" { reason = Some(value) } else { tip = Some(value) }
            }
            _ if !word.starts_with('-') || word == "-" => match guard {
                None => guard = Some(word.clone()),
                Some(_) => return Err(format!("unrecognized arguments: {word}")),
            },
            _ => return Err(format!("unrecognized arguments: {word}")),
        }
    }
    let guard = guard.ok_or("the following arguments are required: guard")?;
    Ok(Args { guard, reason, lease, tip })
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
        why = key.as_deref().and_then(|k| why_text(k, number(call.settings, "friction.why_max_chars", 240.0) as i64));
        let rung = format!("{}:{}", args.guard, args.reason.as_deref().unwrap_or("-"));
        let (n, fp) = repeat_bump(call, session, &rung, key.as_deref());
        if let Some(fp) = fp {
            facts.push(("fp".into(), PyJson::Str(fp)));
        }
        if let Some(n) = n.filter(|n| *n >= 2) {
            facts.push(("repeat".into(), PyJson::Int(n.to_string())));
        }
        repeat = n;
    }
    let _ = PUSH_REASON; // facts.push: FLOOR (module doc), so a pre-push refusal is counted without it.
    let row = Counted { guard: &args.guard, reason: args.reason.as_deref(), session, seat: seat.as_deref(), rawcwd: call.cwd, facts, hit: Vec::new(), why };
    let rc = if try_append_counted(call.global_dir, row, call.now).is_ok() { 0 } else { 3 };
    let mut lines = Vec::new();
    if repeat.is_some_and(|n| n >= number(call.settings, "friction.repeat_stop", 3.0) as u64) {
        lines.push(format!("[fleet {}] RETRY STOP: this exact refusal already fired {} times this session \u{2014} retrying it \
                            unchanged cannot pass; the door is the one the refusal names.", args.guard, repeat.unwrap_or(0)));
    }
    CliAnswer::out(rc, lines)
}

/// gen3 `_seat`: the caller's declared name, else the one seat the chat roster binds its session to.
fn seat_of(call: &Call<'_>, session: Option<&str>) -> Option<String> {
    if let Some(name) = call.name.filter(|n| token(n)) {
        return Some(name.to_owned());
    }
    session.and_then(|s| crate::facts::seat::roster_seat(call.chat_dir, s)).filter(|s| token(s))
}

fn text<'a>(map: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn number(map: &BTreeMap<String, Value>, key: &str, default: f64) -> f64 {
    map.get(key).and_then(Value::as_f64).unwrap_or(default)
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

/// gen3 `_refusal_key`: consume this rung's fresh note, `<owner>\t<line>`; its line is the latch's digest input.
fn refusal_key(call: &Call<'_>, guard: &str) -> Option<String> {
    let (gitdir, _) = git_dirs(Path::new(call.cwd?))?;
    let note = gitdir.join("FAB_REFUSAL_WHY");
    let meta = fs::symlink_metadata(&note).ok()?;
    let mut data = Vec::new();
    if meta.is_file() {
        let max_chars = number(call.settings, "friction.why_max_chars", 240.0);
        let cap = if max_chars.is_finite() && max_chars > 0.0 {
            (max_chars.min(1_048_576.0) as usize).saturating_mul(4usize).saturating_add(128usize)
        } else {
            128usize
        };
        data = read_no_follow(&note, 1 << 20, false).ok()?.0;
        data.truncate(cap);
    }
    let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    let stale = call.now - mtime > number(call.settings, "friction.why_fresh_s", 120.0);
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

/// gen3 `repeat_bump`: this session's count of one refusal (session, rung, key), under the latch file's own lock;
/// (count, `blake2b:<digest>`), or (None, None) when it cannot count. The key itself is never stored.
fn repeat_bump(call: &Call<'_>, session: Option<&str>, rung: &str, key: Option<&str>) -> (Option<u64>, Option<String>) {
    let (Some(session), Some(key)) = (session.filter(|s| token(s)), key.filter(|k| !k.is_empty())) else {
        return (None, None);
    };
    let digest = blake2b_hex(format!("{session}\0{rung}\0{key}").as_bytes(), 16);
    let sess = blake2b_hex(session.as_bytes(), 8);
    let bumped = || -> Option<u64> {
        fleetd_infra::fs::create_private_dirs(call.chat_dir).ok()?;
        let path = call.chat_dir.join(format!("pturepeat.{sess}.{digest}"));
        let mut file = open_no_follow(&path, OpenOptions::new().read(true).write(true).create(true).mode_0600(), true).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return None;
        }
        // gen3's one locker (pk.flock_ex at friction.lock_wait_ms): the latch file's own lock, which gen3's recorder takes too.
        let wait_ms = number(call.settings, "friction.lock_wait_ms", 50.0);
        let wait = if wait_ms.is_finite() && wait_ms > 0.0 {
            fleetd_infra::time::safe_duration_secs((wait_ms / 1000.0).min(3600.0))
        } else {
            Duration::ZERO
        };
        let deadline = Instant::now().checked_add(wait).unwrap_or_else(Instant::now);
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

/// 0600 on create, as gen3's `os.open(..., 0o600)`.
trait Private {
    fn mode_0600(&mut self) -> &mut Self;
}

impl Private for OpenOptions {
    fn mode_0600(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::mode(self, 0o600)
    }
}

/// gen3 `_leased_skip`: is this skip honoured? rc 0 yes, and its one row is written; 1 no, and the rung runs. The one
/// line the hook prints goes to stdout either way.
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

/// gen3 `_head` (`git rev-parse --verify -q HEAD`), read from the git dir: HEAD's sha, through its branch's loose or
/// packed ref.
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
    let packed = read_text(&common.join("packed-refs"))?;
    packed
        .lines()
        .find_map(|l| l.split_once(' ').filter(|(sha, r)| *r == name && is_git_oid(sha)).map(|(sha, _)| sha.to_owned()))
}

/// A lease as gen3 bnwlease `parse` reads it.
struct Lease {
    seat: String,
    fix: String,
    granted_by: String,
    until: String,
    expires: f64,
    skips: Vec<String>,
}

/// gen3 bnwlease `parse`: (lease, why); (None, None) is no lease.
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

/// gen3 landrow `_SEAT`: `[A-Za-z0-9._-]{1,128}`.
fn seat_name(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// gen3 `datetime.fromisoformat` with a `Z` read as UTC, kept only with its zone: epoch seconds.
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

/// gen3 bnwlease `judge`: None when `seat` holds the live lease, else why not.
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

/// gen3 bnwlease `honour`: the live lease when the caller's seat holds one whose skips= names `switch`, and the one line.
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

/// gen3 `whyscreen.why_text` for the line its credential grammar leaves alone; None (no text) for any line that grammar
/// might touch, or a `cap` that is no usable bound.
pub fn why_text(text: &str, cap: i64) -> Option<String> {
    if cap < 8 || touches_credentials(text) {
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

/// gen3 `WHY_PREFIX` (`\[(?:fleet|fab) [a-z0-9-]+\] REFUSED:\s*`), stripped from the line's head.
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

/// gen3 `HOST_PATH`: an absolute host path (a POSIX root, a `~` home, a drive, a `file:` URL) not preceded by a word,
/// path or URL character becomes `[path]`; a repo-relative path and a `scheme://` link survive.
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
        } else if b[i] == b'/' {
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

/// gen3 `KEY_PREFIXES`.
const KEY_PREFIXES: [&str; 18] = ["sk-", "sk_", "xai-", "hf_", "ghp_", "gho_", "ghu_", "ghs_", "github_pat_", "pat_", "akia", "asia",
    "xoxb-", "xoxp-", "aiza", "glpat-", "dop_v1_", "shpat_"];
/// Words gen3's credential grammar keys on (`_CRED_WORD`, `_SECRET_KEY`, `_AUTH_VALUE`, `_AUTH_SCHEME`, mysql's `-p`), lowercased.
const CREDENTIAL_WORDS: [&str; 15] = ["bearer", "basic ", "authorization", "api key", "apikey", "secret", "password", "passwd",
    "token", "cookie", "recovery code", "jwt", "passphrase", "credential", "mysql"];

/// Whether gen3's redactor or `secret_reason` could touch this text: a superset, so a line it passes is one gen3 leaves
/// unredacted (an address or userinfo `@`, a JWT head, a provider key shape, a 32-character key-shaped run, a
/// credential word, or a `...key`/`dsn`/`auth` name assigned with `:` or `=`).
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
    fn repeat_bump_does_not_panic_on_huge_lock_wait_ms() {
        let dir = fresh_dir("lockwait");
        let chat = dir.join("chat");
        let mut settings = BTreeMap::new();
        settings.insert("friction.lock_wait_ms".into(), json!(1e30));
        let call = Call {
            global_dir: &dir,
            chat_dir: &chat,
            settings: &settings,
            name: Some("alpha"),
            session: Some("sess-1"),
            cwd: None,
            now: 1_700_000_000.0,
        };
        let (count, fp) = repeat_bump(&call, Some("sess-1"), "guard:reason", Some("why-key"));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(count, Some(1));
        assert!(fp.as_deref().is_some_and(|s| s.starts_with("blake2b:")));
    }

    #[test]
    fn refusal_key_does_not_overflow_on_huge_why_max_chars() {
        let dir = fresh_dir("whymax");
        let git = dir.join(".git");
        fs::create_dir_all(&git).unwrap();
        fs::write(git.join("FAB_REFUSAL_WHY"), b"guard\tsome reason\n").unwrap();
        let mut settings = BTreeMap::new();
        settings.insert("friction.why_max_chars".into(), json!(1e30));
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
}
