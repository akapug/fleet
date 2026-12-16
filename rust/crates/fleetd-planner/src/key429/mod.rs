//! Each upstream key's 429 rate over a sliding window, from every source on this host that sees the key's traffic (gen3
//! fleetd/key429.py), and its alarm on duty 5's clock (gen3 fleetd/bones/key429.py, `alarm`).
//!
//! THE DEFECT (11-23). Morph disabled the owner's Ultra key after a week of 15,423 upstream 429s in 52% of all minutes that
//! paged nobody. The owner's condition for resuming: "a live alarm that pages a named seat when any vendor key's upstream
//! 429 rate passes 1% of requests over 10 minutes ... it applies to every metered key, not only Morph".
//!
//! THE KEY, NEVER THE SEAT. One key is spent by several seats on several proxies and by harnesses that call the vendor
//! directly, so the rate is summed over every source that spends it. A key is named only by its sha256's first eight hex
//! (`cred:`); an OAuth proxy's logins by each login file's name. A source holding several credentials is one group named by
//! all of them.
//!
//! THE SOURCES (`sources`): a seat's proxy log (its folder by the meter's one sidecar rule; one attempt per non-local FINAL
//! answer that is not a 429, plus one per upstream 429; fleet's own key gate is `held`, never an attempt); a pi harness's
//! own ledger when it bypasses the seat's proxy; a Claude Code seat's own transcripts where it runs (`transcript`: a node seat
//! read on its node, a hub seat with a `vendor-key` in place), merged minute by minute with its proxy's log, never summed. A
//! seat whose harness runs none of these is UNSEEN by name, and so is a provider key card no read source spends.
//!
//! THE JUDGMENT (`verdict`): a key breaches past `bones.key429.min_attempts` attempts and `bones.key429.min_429` upstream
//! 429s over its provider's share line (`line`); fewer 429s is BELOW COUNT, not judged; a window over the line only on the
//! provider's overload, each sent after its Retry-After, is OVERLOAD. A source that did not read is UNKNOWN with its reason
//! and is never summed as 0.
//!
//! COST: one reader pass per source per tick, each INCREMENTAL. gen3 bisected each log to its window every pass; here each
//! proxy log, pi ledger and transcript is a fold held by the resident's `Reader`, read from where the last pass stopped
//! (O(change)), its first read from the window's start (the bisection) or the tail. The proxies' unit journals are one
//! journalctl call a pass from a cursor (`JournalFollower`); a node is asked once per `bones.key429.node_every` passes, in
//! one ssh call. `rates` with a fresh reader is the stateless reading gen3's tests drive; `replay` reads whole files.

pub(crate) mod alarm;
pub(crate) mod proxylog;
pub(crate) mod transcript;
pub(crate) mod walls;
#[cfg(test)]
mod tests;

use proxylog::{answer, cred as cred_of, credential_ids, expand, io_kind, key_hold, limit_kind, minute, model_of, oauth_ids, read_range, second,
               stamp, window_offset, Kind, Run, Units, KEY_FILE, OVERLOAD as OVERLOAD_KIND};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use transcript::{Asked, Ending, Folds, Minutes4, Nodes, Request, SeatAnswer, HUB};

pub(crate) const WINDOW_KEY: &str = "bones.key429.window_min";
pub(crate) const SHARE_KEY: &str = "bones.key429.share";
pub(crate) const FLOOR_KEY: &str = "bones.key429.min_attempts";
pub(crate) const COUNT_KEY: &str = "bones.key429.min_429";
pub(crate) const SUSTAIN_KEY: &str = "bones.key429.sustain_windows";
pub(crate) const TAIL_KEY: &str = "bones.key429.tail_bytes";
/// `verdict`'s answers. BELOW_COUNT and FEW are "not judged": too little evidence either way.
pub(crate) const BREACH: &str = "breach";
pub(crate) const UNDER: &str = "under";
pub(crate) const BELOW_COUNT: &str = "below count";
pub(crate) const FEW: &str = "few attempts";
pub(crate) const UNKNOWN: &str = "unknown";
pub(crate) const OVERLOAD: &str = "provider overload";
/// The resident's record of the last pass: what `fleet capacity board` prints, one small file under `<root>/.state`.
pub(crate) const MEMO: &str = "key429.json";
/// A pi harness's own ledger and models, in the seat's folder.
pub(crate) const PI_LEDGER: &str = "pi/pi-local-ledger.jsonl";
pub(crate) const PI_MODELS: &str = "pi/models.json";
/// The harness whose seats always run a proxy (gen3 proxy429 `PROXY_HARNESS`).
pub(crate) const PROXY_HARNESS: &str = "claude-proxy";
/// How far back a seat's cursor may widen a node's read (gen3 `CURSOR_LAG_S`): a day keeps a night's outage.
pub(crate) const CURSOR_LAG_S: f64 = 86_400.0;
/// The slack a cursor reads back past itself: the cursor is the hub's clock, a file's mtime the node's.
pub(crate) const CURSOR_SKEW_S: f64 = 120.0;

/// The one-way short name of a credential (sha256's first eight hex).
#[allow(dead_code)]
pub(crate) fn cred(secret: &str) -> String {
    cred_of(secret)
}

// -- the sources ----------------------------------------------------------------------------------------------------------
/// One file (or one seat's transcripts) that records one key's upstream traffic (gen3 `sources`' rows).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Source {
    pub kind: String,
    pub path: String,
    pub creds: Vec<String>,
    pub seats: Vec<String>,
    pub projects: Vec<String>,
    pub families: Vec<String>,
    pub models: Vec<String>,
    pub proxy: Option<String>,
    pub node: Option<String>,
    pub home: Option<String>,
    pub dir: Option<String>,
    pub provider: Option<String>,
}

/// A seat (or key card) no source on this host reads, with why.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Unseen {
    pub seat: String,
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cred: Option<String>,
}

/// `sources`' answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Found {
    pub sources: Vec<Source>,
    pub unseen: Vec<Unseen>,
    /// {cred: provider} of each provider key card.
    pub cards: BTreeMap<String, String>,
}

fn text(rec: &Value, key: &str) -> Option<String> {
    rec.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// [(seat, record)] over every record directory, the first's first: one seat once (gen3 `_records`).
pub(crate) fn records(dirs: &[PathBuf]) -> Vec<(String, Value)> {
    let (mut out, mut seen) = (Vec::new(), BTreeSet::new());
    for d in dirs {
        let Ok(entries) = std::fs::read_dir(d) else { continue };
        let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        names.sort();
        for name in names {
            let Some(seat) = name.strip_suffix(".json") else { continue };
            if seen.contains(&seat.to_lowercase()) {
                continue;
            }
            let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&d.join(&name), 1 << 20, false) else { continue };
            let Ok(rec) = serde_json::from_slice::<Value>(&raw) else { continue };
            if !rec.is_object() || !(["harness", "directory", "family"].iter().any(|k| rec.get(*k).is_some_and(|v| !v.is_null() && v != "" && v != false))) {
                continue;
            }
            seen.insert(seat.to_lowercase());
            out.push((text(&rec, "seat").unwrap_or_else(|| seat.to_owned()), rec));
        }
    }
    out
}

/// The seat's own folder: its record's `directory`, else `<seats_root>/<seat>` (gen3 proxyusagepass `seat_folder`). None
/// when the record names no directory and `seat` is no seat name (`..`, a `/`): that name names no folder under the
/// root, so it is never joined (fleetd_seats::record::seat_dir).
pub(crate) fn seat_folder(rec: &Value, seat: &str, seats_root: &Path) -> Option<PathBuf> {
    match text(rec, "directory") {
        Some(d) => Some(expand(&d)),
        None => fleetd_seats::record::seat_dir(seats_root, seat).ok(),
    }
}

/// The proxy directory a seat record's sidecar serves, or None: the folder (`proxy_dir`, else its own) holds a config.yaml,
/// and the record says the seat needs that proxy (harness claude-proxy, or a `proxy_dir`) or the proxy answers on its port
/// now (gen3 proxyusagepass `sidecar_directory`, the meter's one rule).
pub(crate) fn sidecar_directory(rec: &Value, seat: &str, seats_root: &Path) -> Option<PathBuf> {
    let dir = match text(rec, "proxy_dir") {
        Some(d) => expand(&d),
        None => seat_folder(rec, seat, seats_root)?,
    };
    if !dir.join(KEY_FILE).is_file() {
        return None;
    }
    let needs = text(rec, "harness").as_deref() == Some(PROXY_HARNESS) || text(rec, "proxy_dir").is_some();
    (needs || proxylog::answers(&dir)).then_some(dir)
}

/// Whether a client's base URL is the proxy `dir` serves: a loopback host on the port its config names (gen3 proxyusagepass
/// `through_sidecar`).
pub(crate) fn through_sidecar(base_url: Option<&str>, dir: Option<&Path>) -> bool {
    let (Some(url), Some(dir)) = (base_url, dir) else { return false };
    let url = url.trim();
    let Some(rest) = url.split_once("://").map(|(_, r)| r) else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let Some((h, after)) = v6.split_once(']') else { return false };
        (h.to_owned(), after.strip_prefix(':').map(str::to_owned))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_lowercase(), Some(p.to_owned())),
            None => (authority.to_lowercase(), None),
        }
    };
    let Some(port) = port.and_then(|p| p.parse::<u16>().ok()) else { return false };
    ["127.0.0.1", "localhost", "::1"].contains(&host.as_str()) && proxylog::port(dir) == Some(port)
}

/// The provider a pi harness sends with: the first in its models.json naming an `apiKey` (gen3 `_pi_provider`).
fn pi_provider(models: &Path) -> Result<Value, String> {
    let doc = fleetd_infra::fs::read_no_follow(models, 1 << 20, true)
        .map_err(|e| format!("pi models {} did not read ({})", models.display(), io_kind(&e)))
        .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).map_err(|_| format!("pi models {} did not read (ValueError)", models.display())))?;
    doc["providers"].as_object().into_iter().flatten().map(|(_, p)| p)
        .find(|p| p["apiKey"].as_str().is_some_and(|k| !k.trim().is_empty())).cloned()
        .ok_or_else(|| format!("pi models {} names no apiKey", models.display()))
}

/// POSIX shell words (gen3 `shlex.split`); None when a quote is left open.
fn shell_words(cmd: &str) -> Option<Vec<String>> {
    let (mut out, mut cur, mut any) = (Vec::new(), String::new(), false);
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => { any = true; loop { match chars.next()? { '\'' => break, x => cur.push(x) } } }
            '"' => {
                any = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => { let x = chars.next()?; if !matches!(x, '"' | '\\' | '$' | '`') { cur.push('\\'); } cur.push(x); }
                        x => cur.push(x),
                    }
                }
            }
            '\\' => { any = true; cur.push(chars.next()?); }
            c if c.is_whitespace() => { if any { out.push(std::mem::take(&mut cur)); any = false; } }
            c => { any = true; cur.push(c); }
        }
    }
    if any { out.push(cur); }
    Some(out)
}

/// The variable a `${NAME}` or `$NAME` api key names (gen3 `_ENV_REF`).
fn env_ref(key: &str) -> Option<&str> {
    let body = key.strip_prefix('$')?;
    let name = match body.strip_prefix('{') { Some(b) => b.strip_suffix('}')?, None => body };
    let mut cs = name.chars();
    let ok = cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && cs.all(|c| c.is_ascii_alphanumeric() || c == '_');
    ok.then_some(name)
}

/// The key a pi harness sends, from its models.json (`apiKey`, or the `NAME_FILE=` path the seat's launch command gives for
/// a `${NAME}` there), hashed where it is read (gen3 `_pi_key`).
fn pi_key(models: &Path, agent_cmd: Option<&str>, provider: &Value) -> Result<String, String> {
    let key = provider["apiKey"].as_str().unwrap_or("").trim().to_owned();
    let Some(name) = env_ref(&key) else {
        if key.starts_with('!') {
            return Err(format!("pi models {} sends the output of a command as its key; it is not read", models.display()));
        }
        return Ok(cred_of(&key));
    };
    for word in shell_words(agent_cmd.unwrap_or("")).unwrap_or_default() {
        if let Some(path) = word.strip_prefix(&format!("{name}_FILE=")) {
            return fleetd_infra::fs::read_no_follow(&expand(path), 65_536, true)
                .map(|(b, _)| cred_of(String::from_utf8_lossy(&b).trim()))
                .map_err(|e| format!("pi key file for {name} did not read ({})", io_kind(&e)));
        }
        if let Some(value) = word.strip_prefix(&format!("{name}=")).filter(|v| !v.is_empty()) {
            return Ok(cred_of(value));
        }
    }
    Err(format!("pi models {} names ${{{name}}}, and the seat's launch command gives no {name}_FILE", models.display()))
}

/// {cred: provider} for each provider key card (`<global>/providers/<provider>/key`).
fn cards(providers: Option<&Path>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(dir) = providers else { return out };
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort();
    for name in names {
        if let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&dir.join(&name).join("key"), 65_536, true) {
            let key = String::from_utf8_lossy(&raw);
            if !key.trim().is_empty() {
                out.insert(cred_of(key.trim()), name);
            }
        }
    }
    out
}

fn push_new(field: &mut Vec<String>, value: Option<String>) {
    if let Some(v) = value {
        if !field.contains(&v) {
            field.push(v);
        }
    }
}

/// Every file on this host that records one key's upstream traffic, and every seat whose traffic none of them sees (gen3
/// `sources`). `dirs` are the seat-record directories, `seats_root` the tree whose `<seat>/` folder is a seat's when its record
/// names none. One file is one source however many seats ride it.
pub(crate) fn sources(dirs: &[PathBuf], seats_root: &Path, log_name: &str, providers: Option<&Path>) -> Found {
    let mut by_path: BTreeMap<String, Source> = BTreeMap::new();
    let (mut unseen, mut transcripts) = (Vec::new(), Vec::new());
    let add = |by_path: &mut BTreeMap<String, Source>, kind: &str, path: String, creds: &[String], seat: &str, rec: &Value, proxy: Option<String>| {
        let src = by_path.entry(path.clone()).or_insert_with(|| Source { kind: kind.into(), path, creds: creds.to_vec(), proxy, ..Source::default() });
        push_new(&mut src.seats, Some(seat.to_owned()));
        push_new(&mut src.projects, text(rec, "project"));
        push_new(&mut src.families, text(rec, "family"));
        push_new(&mut src.models, text(rec, "upstream_model"));
    };
    for (seat, rec) in records(dirs) {
        let harness = text(&rec, "harness");
        let Some(home) = seat_folder(&rec, &seat, seats_root) else {
            unseen.push(Unseen { seat, why: "its name is no seat name, so it names no folder under the seats root".into(), cred: None });
            continue;
        };
        let node = fleetd_seats::census::remote_node(&rec);
        let mut seen = false;
        let proxy = sidecar_directory(&rec, &seat, seats_root);
        if proxy.is_none() && harness.as_deref() == Some(PROXY_HARNESS) && node.is_none() {
            unseen.push(Unseen { seat, why: format!("its record names a proxy, but no folder holding a {KEY_FILE} answers for it"), cred: None });
            continue;
        }
        if let Some(proxy) = &proxy {
            let config = proxy.join(KEY_FILE);
            let (mut ids, mut kind, why) = credential_ids(&config);
            if kind == "none" {
                (ids, kind) = (oauth_ids(&config), "oauth");
            }
            if !ids.is_empty() {
                add(&mut by_path, kind, proxy.join(log_name).to_string_lossy().into_owned(), &ids, &seat, &rec, Some(proxy.to_string_lossy().into_owned()));
                seen = true;
            } else if node.is_none() {
                unseen.push(Unseen { seat, why: why.unwrap_or_else(|| format!("its proxy config {} names no credential", config.display())), cred: None });
                continue;
            }
        }
        let ledger = home.join(PI_LEDGER);
        if ledger.is_file() {
            let provider = pi_provider(&home.join(PI_MODELS));
            let through = provider.as_ref().is_ok_and(|p| through_sidecar(p["baseUrl"].as_str(), proxy.as_deref()));
            if !through {
                // A client that bypasses its seat's proxy keeps its ledger; one sent through it is that proxy log's reading.
                match provider.and_then(|p| pi_key(&home.join(PI_MODELS), text(&rec, "agent_cmd").as_deref(), &p)) {
                    Ok(key) => {
                        add(&mut by_path, "pi", ledger.to_string_lossy().into_owned(), &[key], &seat, &rec, None);
                        seen = true;
                    }
                    Err(why) => {
                        unseen.push(Unseen { seat, why, cred: None });
                        continue;
                    }
                }
            }
        }
        let cfg = text(&rec, "config_home").map(|c| expand(&c)).unwrap_or_else(|| home.join("claude"));
        if harness.as_deref().is_some_and(|h| h.starts_with("claude")) && (node.is_some() || home.join(transcript::VENDOR_KEY).is_file()) {
            transcripts.push(Source { kind: "claude".into(), path: format!("{}:{}", node.as_deref().unwrap_or(HUB), cfg.display()),
                node: node.clone(), home: Some(cfg.to_string_lossy().into_owned()), dir: Some(home.to_string_lossy().into_owned()),
                seats: vec![seat.clone()], projects: text(&rec, "project").into_iter().collect(),
                families: text(&rec, "family").into_iter().collect(), provider: text(&rec, "provider"), ..Source::default() });
            continue;
        }
        if !seen && !matches!(harness.as_deref(), None | Some("claude-native") | Some(PROXY_HARNESS)) {
            unseen.push(Unseen { seat, why: format!("harness {} keeps its own transport; no proxy log or harness ledger on this host records its upstream answers",
                                                    harness.unwrap_or_default()), cred: None });
        }
    }
    let cards = cards(providers);
    for (ident, provider) in &cards {
        for src in by_path.values_mut() {
            if src.creds.contains(ident) && !src.families.contains(provider) {
                src.families.push(provider.clone());
            }
        }
    }
    Found { sources: by_path.into_values().chain(transcripts).collect(), unseen, cards }
}

// -- one source's minutes ---------------------------------------------------------------------------------------------------
/// One thing a proxy log minute saw: the key gate's key-wide hold, or one upstream 429 (gen3 cell `events`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
    /// (cred prefix, set epoch, until epoch).
    Hold(String, f64, f64),
    /// (start epoch or None, answer epoch, kind, model).
    Upstream429(Option<f64>, f64, &'static str, Option<String>),
}

/// A minute's cell (gen3 `[attempts, upstream 429s, unsure, held, overload 429s, per-model 429s, events]`); a pi ledger's or a
/// transcript's carries no kinds and no events.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Cell {
    pub attempts: u64,
    pub n429: u64,
    pub unsure: u64,
    pub held: u64,
    pub overload: u64,
    pub model: u64,
    pub events: Vec<Event>,
}

/// {epoch minute: cell}.
pub(crate) type Minutes = BTreeMap<i64, Cell>;

/// Count one proxy log line into `out` when its minute falls in [lo, hi]; -> its minute, in range or not (gen3 `_bucket`).
pub(crate) fn bucket(out: &mut Minutes, line: &str, lo: i64, hi: i64) -> Option<i64> {
    let stamp = stamp(line)?;
    let m = minute(stamp)?;
    if m < lo || m > hi {
        return Some(m);
    }
    if line.contains("keygate: cred:") {
        if let Some((prefix, until)) = key_hold(line) {
            if let Some(set) = second(stamp) {
                out.entry(m).or_default().events.push(Event::Hold(prefix, set, until));
            }
        }
        return Some(m);
    }
    let Some((kind, status, local)) = answer(line) else { return Some(m) };
    match kind {
        Kind::Gate => out.entry(m).or_default().held += 1,
        Kind::Final => {
            if !local && status != Some(429) {
                out.entry(m).or_default().attempts += 1;
            }
        }
        Kind::Upstream if status == Some(429) => {
            let cell = out.entry(m).or_default();
            cell.attempts += 1;
            cell.n429 += 1;
            let limit = limit_kind(line);
            if limit == OVERLOAD_KIND {
                cell.overload += 1;
            } else if limit == proxylog::MODEL_LIMIT {
                cell.model += 1;
            }
            if let Some(end) = second(stamp) {
                cell.events.push(Event::Upstream429(proxylog::duration_s(line).map(|d| end - d), end, limit, model_of(line)));
            }
        }
        Kind::Upstream => {}
    }
    Some(m)
}

/// The file's size and mtime, or why it did not read.
fn stat(path: &Path) -> Result<(u64, f64), String> {
    let m = std::fs::metadata(path).map_err(|e| format!("{} did not read ({})", path.display(), io_kind(&e)))?;
    let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    Ok((m.len(), mtime))
}

/// The bytes past a fragment line (when `skip`) up to the last whole line: (body, bytes skipped, body length).
fn whole_lines(bytes: &[u8], skip: bool) -> (&[u8], usize) {
    let n = if skip { bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |n| n + 1) } else { 0 };
    let body = &bytes[n..];
    let last = body.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    (&body[..last], n)
}

/// A proxy log read from its window's first minute (the bisection inside its last `tail_bytes`): (minutes from `lo` to `hi`,
/// the offset past its last whole line). Err when it does not read or the tail does not reach back to `since` (gen3
/// `proxy_minutes`' read).
fn proxy_window(path: &Path, size: u64, since: f64, hi: i64, tail_bytes: Option<u64>) -> Result<(Minutes, u64), String> {
    let lo = (since / 60.0).floor() as i64;
    let start = tail_bytes.map_or(0, |t| size.saturating_sub(t));
    let mut fh = proxylog::open_buffered(path).map_err(|e| format!("{} did not read ({})", path.display(), io_kind(&e)))?;
    let at = window_offset(&mut fh, start, size, lo, 65_536);
    let bytes = read_range(path, at, size)?;
    let (body, skipped) = whole_lines(&bytes, at > start);
    let (mut out, mut first) = (Minutes::new(), None);
    for raw in body.split(|b| *b == b'\n') {
        if raw.first() != Some(&b'[') {
            continue;
        }
        let got = bucket(&mut out, &String::from_utf8_lossy(raw), lo, hi);
        if first.is_none() {
            first = got;
        }
    }
    if start > 0 && at == start && first.is_none_or(|f| f > lo) {
        return Err(format!("{}: the last {} bytes begin after the window did; the window is not read", path.display(), tail_bytes.unwrap_or(0)));
    }
    Ok((out, at + (skipped + body.len()) as u64))
}

/// ({minute: cell}, why) from one proxy log between `since` and `until`, read at once (gen3 `proxy_minutes`): {} when the file
/// was last written before the window, Err when it does not read or a bounded tail misses the window's start.
#[allow(dead_code)]
pub(crate) fn proxy_minutes(path: &Path, since: f64, until: f64, tail_bytes: Option<u64>) -> Result<Minutes, String> {
    let (size, mtime) = stat(path)?;
    if mtime < since {
        return Ok(Minutes::new());
    }
    proxy_window(path, size, since, (until / 60.0).floor() as i64, tail_bytes).map(|(m, _)| m)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// One pi ledger line: (Some((epoch, a 429)) for a response, its epoch whatever it is).
fn pi_row(raw: &[u8]) -> (Option<(f64, bool)>, Option<f64>) {
    let Ok(row) = serde_json::from_slice::<Value>(raw) else { return (None, None) };
    let t = row["t"].as_f64();
    if row["ev"].as_str() != Some("response") {
        return (None, t);
    }
    let Some(t) = t else { return (None, None) };
    let err = match &row["error"] { Value::String(s) => s.clone(), Value::Null => String::new(), v => v.to_string() };
    (Some((t, err.trim_start().starts_with("429"))), Some(t))
}

/// A pi ledger read from its tail: (responses, offset past its last whole line). Err when it does not read or the tail
/// begins after `since` (gen3 `pi_minutes`' read).
fn pi_tail(path: &Path, size: u64, since: f64, tail_bytes: Option<u64>) -> Result<(Vec<(f64, bool)>, u64), String> {
    let start = tail_bytes.map_or(0, |t| size.saturating_sub(t));
    let bytes = read_range(path, start, size)?;
    let (body, skipped) = whole_lines(&bytes, start > 0);
    let (mut out, mut first) = (Vec::new(), None);
    for raw in body.split(|b| *b == b'\n') {
        if !contains(raw, b"\"t\"") {
            continue;
        }
        let (row, t) = pi_row(raw);
        if first.is_none() {
            first = t;
        }
        out.extend(row);
    }
    if start > 0 && first.is_none_or(|f| f > since) {
        return Err(format!("{}: the last {} bytes begin after the window did; the window is not read", path.display(), tail_bytes.unwrap_or(0)));
    }
    Ok((out, start + (skipped + body.len()) as u64))
}

fn pi_cut(rows: &[(f64, bool)], since: f64, until: f64) -> Minutes {
    let mut out = Minutes::new();
    for (t, is429) in rows.iter().filter(|(t, _)| *t >= since && *t <= until) {
        let cell = out.entry((t / 60.0).floor() as i64).or_default();
        cell.attempts += 1;
        cell.n429 += u64::from(*is429);
    }
    out
}

/// ({minute: cell}, why) from one pi ledger read at once: one attempt per `response` event, a 429 when its `error` begins
/// with 429 (gen3 `pi_minutes`).
#[allow(dead_code)]
pub(crate) fn pi_minutes(path: &Path, since: f64, until: f64, tail_bytes: Option<u64>) -> Result<Minutes, String> {
    let (size, mtime) = stat(path)?;
    if mtime < since {
        return Ok(Minutes::new());
    }
    pi_tail(path, size, since, tail_bytes).map(|(rows, _)| pi_cut(&rows, since, until))
}

/// Two readings of one seat's or proxy's minutes: the larger count each minute, never their sum (gen3 `_merge`).
pub(crate) fn merge(a: &Minutes, b: &Minutes) -> Minutes {
    let mut out = a.clone();
    for (m, c) in b {
        if out.get(m).is_none_or(|mine| c.attempts > mine.attempts) {
            out.insert(*m, c.clone());
        }
    }
    out
}

/// A transcript seat's minutes as cells (gen3 `_transcript_minutes`), cut to [lo, hi].
fn transcript_cells(minutes: &Minutes4, lo: i64, hi: i64) -> Minutes {
    minutes.range(lo..=hi).map(|(m, c)| (*m, Cell { attempts: c[0], n429: c[1], unsure: c[2], held: c[3], ..Cell::default() })).collect()
}

// -- the journal ----------------------------------------------------------------------------------------------------------
/// The proxies' unit journals by folder: `(folders, since, until) -> {folder: minutes}`.
pub(crate) trait Journal {
    fn read(&mut self, dirs: &[PathBuf], since: f64, until: f64) -> Result<BTreeMap<PathBuf, Minutes>, String>;
}

/// Each proxy's unit journal lines in [since, until], bucketed as a proxy log is: one systemctl and one journalctl call
/// (gen3 `journal_minutes`), stateless.
#[allow(dead_code)]
pub(crate) fn journal_minutes(run: &Run, templates: &[String], dirs: &[PathBuf], since: f64, until: f64) -> Result<BTreeMap<PathBuf, Minutes>, String> {
    let units = Units::new(run.clone(), proxylog::unit_patterns(templates), false).of(dirs, until)?;
    let names: Vec<String> = units.values().cloned().collect::<BTreeSet<_>>().into_iter().collect();
    let (got, _) = proxylog::journal_entries(run, &names, since, until, None)?;
    let (lo, hi) = ((since / 60.0).floor() as i64, (until / 60.0).floor() as i64);
    Ok(dirs.iter().map(|d| {
        let mut held = Minutes::new();
        for msg in units.get(d).and_then(|u| got.get(u)).into_iter().flatten() {
            bucket(&mut held, msg, lo, hi);
        }
        (d.clone(), held)
    }).collect())
}

/// `journal_minutes` read incrementally: each unit's minutes and the journal cursor of the last entry read, held across
/// passes (gen3 `JournalFollower`). A changed unit set, a refused cursor or a failed call starts it over with a whole-window
/// read; a failure is an Err, never an empty answer.
pub(crate) struct JournalFollower {
    run: Run,
    units: Units,
    names: Option<Vec<String>>,
    cursor: Option<String>,
    minutes: BTreeMap<String, Minutes>,
}

impl JournalFollower {
    pub(crate) fn new(run: Run, templates: &[String], hold_units: bool) -> Self {
        let units = Units::new(run.clone(), proxylog::unit_patterns(templates), hold_units);
        Self { run, units, names: None, cursor: None, minutes: BTreeMap::new() }
    }

    fn reset(&mut self) {
        (self.names, self.cursor) = (None, None);
        self.minutes.clear();
    }
}

impl Journal for JournalFollower {
    fn read(&mut self, dirs: &[PathBuf], since: f64, until: f64) -> Result<BTreeMap<PathBuf, Minutes>, String> {
        let dirs: Vec<PathBuf> = dirs.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect();
        let by_dir = match self.units.of(&dirs, until) {
            Ok(m) => m,
            Err(why) => {
                self.reset();
                return Err(why);
            }
        };
        let names: Vec<String> = by_dir.values().cloned().collect::<BTreeSet<_>>().into_iter().collect();
        let (lo, hi) = ((since / 60.0).floor() as i64, (until / 60.0).floor() as i64);
        // A whole-window read starts at the window's first MINUTE, as the follower keeps it and a log file is read.
        let since = (lo * 60) as f64;
        if self.names.as_ref() != Some(&names) {
            self.reset();
            self.names = Some(names.clone());
        }
        let mut got = proxylog::journal_entries(&self.run, &names, since, until, self.cursor.as_deref());
        if got.is_err() && self.cursor.is_some() {
            self.cursor = None;
            self.minutes.clear();
            got = proxylog::journal_entries(&self.run, &names, since, until, None);
        }
        let (lines, cursor) = match got {
            Ok(v) => v,
            Err(why) => {
                self.reset();
                return Err(why);
            }
        };
        if cursor.is_some() {
            self.cursor = cursor;
        }
        for (unit, msgs) in lines {
            let held = self.minutes.entry(unit).or_default();
            for msg in msgs {
                bucket(held, &msg, lo, i64::MAX);
            }
        }
        for unit in &names {
            self.minutes.entry(unit.clone()).or_default().retain(|m, _| *m >= lo);
        }
        Ok(dirs.into_iter().map(|d| {
            let cut = by_dir.get(&d).and_then(|u| self.minutes.get(u)).map(|h| h.range(..=hi).map(|(m, c)| (*m, c.clone())).collect()).unwrap_or_default();
            (d, cut)
        }).collect())
    }
}

/// The stateless journal reader (gen3 `journal_minutes` as `rates`' `journal` argument).
#[allow(dead_code)]
pub(crate) struct JournalOnce {
    pub run: Run,
    pub templates: Vec<String>,
}

impl Journal for JournalOnce {
    fn read(&mut self, dirs: &[PathBuf], since: f64, until: f64) -> Result<BTreeMap<PathBuf, Minutes>, String> {
        journal_minutes(&self.run, &self.templates, dirs, since, until)
    }
}

// -- the reading: one row per key -----------------------------------------------------------------------------------------
/// One key's window (gen3 `rates`' row): what its sources that read saw, and the judgment the alarm writes onto it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Row {
    pub cred: String,
    pub kind: String,
    pub attempts: Option<u64>,
    pub n429: Option<u64>,
    pub unsure: Option<u64>,
    pub held: Option<u64>,
    pub share: Option<f64>,
    pub share_max: Option<f64>,
    pub read: u64,
    pub of: u64,
    pub unread: Vec<String>,
    pub seats: Vec<String>,
    pub projects: Vec<String>,
    pub families: Vec<String>,
    pub by_project: BTreeMap<String, f64>,
    pub n429_rate: Option<u64>,
    pub n429_model: Option<u64>,
    pub n429_overload: Option<u64>,
    pub early: Option<u64>,
    pub early_overload: Option<u64>,
    pub overload_models: BTreeMap<String, u64>,
    pub overload_first: Option<f64>,
    pub overload_last: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_429: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
}

/// A transcript seat's held ending and the cursor it was read to (gen3 `held_endings`' rows, the memo's `endings`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Held {
    pub ending: Option<Ending>,
    pub read_until: Option<f64>,
    pub clean_at: Option<f64>,
    pub cred: Option<String>,
}

/// One ending a transcript seat sits at, with its seat, key, provider and family (gen3 `Rows.endings`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SeatEnding {
    pub seat: String,
    pub at: f64,
    pub status: Option<i64>,
    pub text: Option<String>,
    pub cred: Option<String>,
    pub provider: Option<String>,
    pub family: Option<String>,
}

/// `rates`' answer (gen3 `Rows`): the rows, the seats and key cards no source read this pass, the endings, and the cursor.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Rows {
    pub rows: Vec<Row>,
    pub unseen: Vec<Unseen>,
    pub endings: Vec<SeatEnding>,
    /// The transcript seats' ending cursor for the memo; None for a reading that holds none (gen3 ¤Rows.held = None¤).
    pub held: Option<BTreeMap<String, Held>>,
}

/// The read of each transcript seat: (answer, why, read_until) (gen3 `_read_transcripts`' rows).
pub(crate) type SeatReads = BTreeMap<String, (Option<SeatAnswer>, Option<String>, Option<f64>)>;

/// The resident's held reading: every source's fold, kept across passes so each reads only what changed.
#[derive(Default)]
pub(crate) struct Reader {
    logs: BTreeMap<String, (u64, Minutes)>,
    pis: BTreeMap<String, (u64, Vec<(f64, bool)>)>,
    folds: Folds,
    /// How long a node's answer is held before it is asked again (gen3 `node_cache` `every_s`); 0 asks every pass.
    pub node_every_s: f64,
}

/// Each transcript seat's ending as the last answer that read it left it, advanced from `held` by this pass's `answers`
/// (gen3 `held_endings`): only a CLEAN read names one, only a clean read that saw a main-chain record clears one, a read
/// with a reason moves the cursor but not `clean_at`, a seat nothing answered for keeps what it held.
pub(crate) fn held_endings(held: Option<&BTreeMap<String, Held>>, answers: &SeatReads) -> BTreeMap<String, Held> {
    let mut out = BTreeMap::new();
    for (seat, (got, why, until)) in answers {
        let before = held.and_then(|h| h.get(seat)).cloned();
        let (Some(got), Some(until)) = (got, until) else {
            if let Some(b) = before {
                out.insert(seat.clone(), b);
            }
            continue;
        };
        if let Some(b) = &before {
            if b.read_until.is_some_and(|r| r > *until) {
                out.insert(seat.clone(), b.clone());
                continue;
            }
        }
        let kept = before.as_ref().and_then(|b| b.ending.clone());
        let clean = why.is_none();
        let ending = if clean && got.ending.is_some() {
            got.ending.clone()
        } else if clean && got.newest_at.is_some() {
            None
        } else {
            kept
        };
        out.insert(seat.clone(), Held { ending, read_until: Some(*until),
            clean_at: if clean { Some(*until) } else { before.as_ref().and_then(|b| b.clean_at) },
            cred: got.cred.clone().or_else(|| before.as_ref().and_then(|b| b.cred.clone())) });
    }
    out
}

/// The upstream 429s sent inside an active key-wide Retry-After (gen3 `_early`): the attempt began after a hold was set
/// and was answered before it ran out. Stamps are whole seconds.
fn early<'a>(events: &'a [Event], creds: &[String]) -> Vec<&'a Event> {
    let holds: Vec<(f64, f64)> = events.iter().filter_map(|e| match e {
        Event::Hold(p, set, until) if creds.is_empty() || creds.iter().any(|c| c.starts_with(p.as_str())) => Some((*set, *until)),
        _ => None,
    }).collect();
    events.iter().filter(|e| match e {
        Event::Upstream429(Some(start), end, _, _) => holds.iter().any(|(set, until)| *start >= set + 1.0 && end + 1.0 <= *until),
        _ => false,
    }).collect()
}

/// The row's 429s by kind, the ones sent inside an active Retry-After, and the overloaded models and span (gen3 `_kinds`).
fn kinds(row: &mut Row, events: &[Event], creds: &[String]) {
    let Some(n429) = row.n429 else { return };
    let (over, model) = (row.n429_overload.unwrap_or(0), row.n429_model.unwrap_or(0));
    row.n429_overload = Some(over);
    row.n429_model = Some(model);
    row.n429_rate = Some(n429.saturating_sub(over + model));
    let early = early(events, creds);
    row.early = Some(early.len() as u64);
    row.early_overload = Some(early.iter().filter(|e| matches!(e, Event::Upstream429(_, _, k, _) if *k == OVERLOAD_KIND)).count() as u64);
    let mut models = BTreeMap::new();
    let (mut first, mut last): (Option<f64>, Option<f64>) = (None, None);
    for e in events {
        if let Event::Upstream429(_, end, k, m) = e {
            if *k == OVERLOAD_KIND {
                *models.entry(m.clone().unwrap_or_else(|| "?".into())).or_insert(0) += 1;
                first = Some(first.map_or(*end, |f| f.min(*end)));
                last = Some(last.map_or(*end, |l| l.max(*end)));
            }
        }
    }
    row.overload_models = models;
    row.overload_first = first;
    row.overload_last = last;
}

/// One row per key over the last `window_min` minutes, from a fresh reader (gen3 `rates`, stateless).
#[allow(dead_code)]
pub(crate) fn rates(found: &Found, now: f64, window_min: i64, tail_bytes: u64, journal: Option<&mut dyn Journal>,
             nodes: Option<&mut dyn Nodes>, held: Option<&BTreeMap<String, Held>>) -> Rows {
    Reader::default().rates(found, now, window_min, tail_bytes, journal, nodes, held)
}

fn follow_lines(path: &Path, off: &mut u64, size: u64, mut each: impl FnMut(&[u8])) -> Result<(), String> {
    let bytes = read_range(path, *off, size)?;
    let (body, _) = whole_lines(&bytes, false);
    for raw in body.split(|b| *b == b'\n') {
        each(raw);
    }
    *off += body.len() as u64;
    Ok(())
}

impl Reader {
    /// One proxy log's window, read from where the last pass stopped; a fresh, truncated or far-grown file reads from the
    /// window's start.
    fn proxy(&mut self, path: &str, since: f64, until: f64, tail_bytes: u64) -> Result<Minutes, String> {
        let p = Path::new(path);
        let (lo, hi) = ((since / 60.0).floor() as i64, (until / 60.0).floor() as i64);
        let (size, mtime) = stat(p).inspect_err(|_| { self.logs.remove(path); })?;
        if mtime < since {
            self.logs.remove(path);
            return Ok(Minutes::new());
        }
        let follow = self.logs.get(path).is_some_and(|(off, _)| size >= *off && size - off <= tail_bytes);
        if follow {
            let (off, held) = self.logs.get_mut(path).expect("held");
            follow_lines(p, off, size, |raw| {
                if raw.first() == Some(&b'[') {
                    bucket(held, &String::from_utf8_lossy(raw), lo, i64::MAX);
                }
            })?;
        } else {
            match proxy_window(p, size, since, i64::MAX, Some(tail_bytes)) {
                Ok((m, off)) => { self.logs.insert(path.to_owned(), (off, m)); }
                Err(why) => {
                    self.logs.remove(path);
                    return Err(why);
                }
            }
        }
        let (_, held) = self.logs.get_mut(path).expect("held");
        held.retain(|m, _| *m >= lo);
        Ok(held.range(..=hi).map(|(m, c)| (*m, c.clone())).collect())
    }

    /// One pi ledger's window, read from where the last pass stopped.
    fn pi(&mut self, path: &str, since: f64, until: f64, tail_bytes: u64) -> Result<Minutes, String> {
        let p = Path::new(path);
        let (size, mtime) = stat(p).inspect_err(|_| { self.pis.remove(path); })?;
        if mtime < since {
            self.pis.remove(path);
            return Ok(Minutes::new());
        }
        let follow = self.pis.get(path).is_some_and(|(off, _)| size >= *off && size - off <= tail_bytes);
        if follow {
            let (off, rows) = self.pis.get_mut(path).expect("held");
            follow_lines(p, off, size, |raw| rows.extend(pi_row(raw).0))?;
        } else {
            match pi_tail(p, size, since, Some(tail_bytes)) {
                Ok((rows, off)) => { self.pis.insert(path.to_owned(), (off, rows)); }
                Err(why) => {
                    self.pis.remove(path);
                    return Err(why);
                }
            }
        }
        let (_, rows) = self.pis.get_mut(path).expect("held");
        rows.retain(|(t, _)| *t >= since);
        Ok(pi_cut(rows, since, until))
    }

    /// Every transcript source's answer: the hub's read in place, each node's in one call from the oldest of its seats'
    /// cursors, a node's answer reused for `node_every_s` (gen3 `_read_transcripts`, `_cursor_since`, `node_cache`).
    pub(crate) fn transcripts(&mut self, found: &Found, since: f64, now: f64, tail_bytes: u64, mut nodes: Option<&mut dyn Nodes>,
                       cursors: &BTreeMap<String, f64>) -> SeatReads {
        let mut by_node: BTreeMap<Option<String>, Vec<&Source>> = BTreeMap::new();
        for src in found.sources.iter().filter(|s| s.kind == "claude") {
            by_node.entry(src.node.clone()).or_default().push(src);
        }
        let active: BTreeSet<(String, String)> = by_node.iter()
            .flat_map(|(n, srcs)| {
                let host = n.clone().unwrap_or_else(|| HUB.to_owned());
                srcs.iter().map(move |s| (host.clone(), s.seats[0].clone()))
            })
            .collect();
        self.folds.retain_seats(&active);
        let mut out = SeatReads::new();
        for (node, srcs) in by_node {
            let start = srcs.iter().filter_map(|s| cursors.get(&s.seats[0]).map(|c| c - CURSOR_SKEW_S)).fold(since, f64::min).max(now - CURSOR_LAG_S);
            let host = node.clone().unwrap_or_else(|| HUB.to_owned());
            let request = Request { since: start, until: now, tail_bytes, offsets: self.folds.offsets(&host),
                seats: srcs.iter().map(|s| Asked { seat: s.seats[0].clone(), home: s.home.clone().unwrap_or_default(), dir: s.dir.clone() }).collect() };
            let fresh = node.as_ref().is_none_or(|n| self.folds.asked(n).is_none_or(|at| !(0.0..self.node_every_s).contains(&(now - at))));
            let mut why: Option<String> = None;
            if fresh {
                match &node {
                    None => self.folds.apply(HUB, &transcript::local_answer(&request), now),
                    Some(n) => match nodes.as_deref_mut() {
                        None => why = Some("node transcript reads are off (bones.key429.nodes)".into()),
                        Some(reader) => match reader.read(n, &request) {
                            Ok(answer) => self.folds.apply(n, &answer, now),
                            Err(w) => {
                                self.folds.drop_node(n);
                                why = Some(w);
                            }
                        },
                    },
                }
            }
            for src in srcs {
                let seat = src.seats[0].clone();
                let held = if why.is_none() { self.folds.seat(&host, &seat, src.home.as_deref().unwrap_or(""), start, now, tail_bytes) } else { None };
                match held {
                    None => {
                        let w = why.clone().unwrap_or_else(|| "the host's answer names no such seat".into());
                        out.insert(seat, (None, Some(format!("{}: {w}", src.path)), None));
                    }
                    Some((answer, at)) => {
                        // An answer whose minutes did not read is that seat's reason; one that read is clean.
                        let w = answer.minutes.is_none().then(|| format!("{}: {}", src.path, answer.why.clone().unwrap_or_else(|| "its answer did not parse".into())));
                        out.insert(seat, (Some(answer), w, Some(at)));
                    }
                }
            }
        }
        out
    }

    /// One row per key over the last `window_min` minutes (gen3 `rates`), each source read from where this reader left it.
    /// `attempts`/`n429`/`unsure` sum only the sources that read; a key none of whose sources read has them None.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rates(&mut self, found: &Found, now: f64, window_min: i64, tail_bytes: u64, journal: Option<&mut dyn Journal>,
                 nodes: Option<&mut dyn Nodes>, held: Option<&BTreeMap<String, Held>>) -> Rows {
        let since = now - (window_min * 60) as f64;
        let (lo, hi) = ((since / 60.0).floor() as i64, (now / 60.0).floor() as i64);
        let units = journal.map(|j| {
            let dirs: Vec<PathBuf> = found.sources.iter().filter_map(|s| s.proxy.as_ref().map(PathBuf::from)).collect();
            j.read(&dirs, since, now)
        });
        let mut read: Vec<(Source, Option<Minutes>, Option<String>)> = Vec::new();
        for src in found.sources.iter().filter(|s| s.kind != "claude") {
            let got = if src.kind == "pi" { self.pi(&src.path, since, now, tail_bytes) } else { self.proxy(&src.path, since, now, tail_bytes) };
            let (mut minutes, mut why) = match got { Ok(m) => (Some(m), None), Err(w) => (None, Some(w)) };
            if let (Some(proxy), Some(units)) = (&src.proxy, &units) {
                match units {
                    Err(unit_why) => {
                        why = Some(format!("{}; and its unit's journal: {unit_why}", why.unwrap_or_else(|| "its log read".into())));
                        minutes = None;
                    }
                    Ok(by_dir) => {
                        let from_unit = by_dir.get(Path::new(proxy)).cloned().unwrap_or_default();
                        match &minutes {
                            Some(m) => minutes = Some(merge(m, &from_unit)),
                            None => (minutes, why) = (Some(from_unit), None),
                        }
                    }
                }
            }
            read.push((src.clone(), minutes, why));
        }
        let mut unseen = found.unseen.clone();
        let mut endings = Vec::new();
        let cursors: BTreeMap<String, f64> = held.into_iter().flatten().filter_map(|(s, h)| h.read_until.map(|r| (s.clone(), r))).collect();
        let answers = self.transcripts(found, since, now, tail_bytes, nodes, &cursors);
        let kept = held_endings(held, &answers);
        for (seat, (got, why, _)) in &answers {
            let Some(src) = found.sources.iter().find(|s| s.kind == "claude" && s.seats[0] == *seat) else { continue };
            let mut key = got.as_ref().and_then(|g| g.cred.clone());
            if let Some(h) = kept.get(seat) {
                if let Some(ending) = h.ending.clone() {
                    key = key.or_else(|| h.cred.clone());
                    let provider = key.as_ref().and_then(|k| found.cards.get(k).cloned()).or_else(|| src.provider.clone());
                    endings.push(SeatEnding { seat: seat.clone(), at: ending.at, status: ending.status, text: ending.text, cred: key.clone(),
                                              provider, family: src.families.first().cloned() });
                }
            }
            let sibling = read.iter().position(|(s, _, _)| s.seats.contains(seat) && key.as_ref().is_none_or(|k| s.creds.contains(k)));
            if let Some(why) = why {
                match sibling {
                    Some(i) => {
                        let mine = read[i].2.take();
                        read[i].2 = Some(mine.map_or_else(|| why.clone(), |m| format!("{m}; {why}")));
                    }
                    None => unseen.push(Unseen { seat: seat.clone(), why: why.clone(), cred: None }),
                }
                continue;
            }
            let minutes = transcript_cells(got.as_ref().and_then(|g| g.minutes.as_ref()).unwrap_or(&Minutes4::new()), lo, hi);
            if let Some(i) = sibling {
                read[i].1 = Some(match &read[i].1 { None => minutes, Some(m) => merge(m, &minutes) });
                continue;
            }
            let Some(key) = key else {
                unseen.push(Unseen { seat: seat.clone(), why: format!("{}: its transcripts read, but no vendor key is there and no proxy here names the key it sends", src.path), cred: None });
                continue;
            };
            read.push((Source { creds: vec![key], ..src.clone() }, Some(minutes), None));
        }
        let mut keys: BTreeMap<String, (Row, Vec<Event>)> = BTreeMap::new();
        for (src, minutes, why) in read {
            let ident = src.creds.join("+");
            let (row, events) = keys.entry(ident.clone()).or_insert_with(|| (Row { cred: ident.clone(), kind: src.kind.clone(), ..Row::default() }, Vec::new()));
            if row.kind != src.kind {
                row.kind = "mixed".into();
            }
            row.of += 1;
            for (mine, theirs) in [(&mut row.seats, &src.seats), (&mut row.projects, &src.projects), (&mut row.families, &src.families)] {
                let all: BTreeSet<String> = mine.iter().chain(theirs.iter()).cloned().collect();
                *mine = all.into_iter().collect();
            }
            let Some(minutes) = minutes else {
                row.unread.push(why.unwrap_or_default());
                continue;
            };
            if let Some(why) = why {
                row.unread.push(why);
            }
            row.read += 1;
            let sum = |f: fn(&Cell) -> u64| minutes.values().map(f).sum::<u64>();
            let att = sum(|c| c.attempts);
            row.attempts = Some(row.attempts.unwrap_or(0) + att);
            row.n429 = Some(row.n429.unwrap_or(0) + sum(|c| c.n429));
            row.unsure = Some(row.unsure.unwrap_or(0) + sum(|c| c.unsure));
            row.held = Some(row.held.unwrap_or(0) + sum(|c| c.held));
            row.n429_overload = Some(row.n429_overload.unwrap_or(0) + sum(|c| c.overload));
            row.n429_model = Some(row.n429_model.unwrap_or(0) + sum(|c| c.model));
            events.extend(minutes.values().flat_map(|c| c.events.iter().cloned()));
            if src.projects.is_empty() {
                *row.by_project.entry("(no project)".into()).or_insert(0.0) += att as f64;
            }
            for proj in &src.projects {
                *row.by_project.entry(proj.clone()).or_insert(0.0) += att as f64 / src.projects.len() as f64;
            }
        }
        for (ident, provider) in &found.cards {
            for (row, _) in keys.values_mut() {
                if row.cred.split('+').any(|c| c == ident) && !row.families.contains(provider) {
                    row.families.push(provider.clone());
                    row.families.sort();
                }
            }
            if !keys.values().any(|(row, _)| row.cred.split('+').any(|c| c == ident) && row.read > 0) {
                unseen.push(Unseen { seat: format!("providers/{provider}/key"), cred: Some(ident.clone()),
                                     why: format!("no source read this pass sends this key (cred:{ident})") });
            }
        }
        let mut rows = Vec::new();
        for (ident, (mut row, events)) in keys {
            let creds: Vec<String> = ident.split('+').map(str::to_owned).collect();
            if row.n429.is_none() {
                row.n429_overload = None;
                row.n429_model = None;
            }
            kinds(&mut row, &events, &creds);
            match row.attempts {
                Some(a) if a > 0 => {
                    row.share = Some(row.n429.unwrap_or(0) as f64 / a as f64);
                    row.share_max = Some((row.n429.unwrap_or(0) + row.unsure.unwrap_or(0)) as f64 / a as f64);
                }
                Some(_) => (row.share, row.share_max) = (Some(0.0), Some(0.0)),
                None => {}
            }
            rows.push(row);
        }
        Rows { rows, unseen, endings, held: Some(kept) }
    }
}

// -- the judgment ---------------------------------------------------------------------------------------------------------
/// The 429s the line judges: every upstream 429 but the provider's overload, plus any overload sent inside an active
/// Retry-After (gen3 `judged_429`).
pub(crate) fn judged_429(row: &Row) -> u64 {
    (row.n429.unwrap_or(0) + row.early_overload.unwrap_or(0)).saturating_sub(row.n429_overload.unwrap_or(0))
}

/// 'R rate limit, M per-model limit, O provider overload; E sent before an active Retry-After', or '' for a row read
/// before 429s had kinds (gen3 `split_text`).
pub(crate) fn split_text(row: &Row) -> String {
    let Some(rate) = row.n429_rate else { return String::new() };
    let early = row.early.unwrap_or(0);
    format!("{rate} rate limit, {} per-model limit, {} provider overload; {} sent before an active Retry-After",
            row.n429_model.unwrap_or(0), row.n429_overload.unwrap_or(0), if early == 0 { "none".to_owned() } else { early.to_string() })
}

/// A setting's number, a bool never one (gen3 `isinstance(got, (int, float)) and not isinstance(got, bool)`).
fn number(v: Option<Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// (share, provider): the line this key is judged against, `bones.key429.share.<provider>` for the strictest catalogued
/// provider named by the row's families or their dash-separated words, else (`bones.key429.share`, None) (gen3 `line`).
pub(crate) fn line(row: &Row, setting: &dyn Fn(&str) -> Option<Value>, default: f64) -> (f64, Option<String>) {
    let mut names: Vec<String> = row.families.iter().filter(|f| !f.is_empty()).cloned().collect();
    let words: Vec<String> = names.iter().flat_map(|f| f.split('-').filter(|w| !w.is_empty()).map(str::to_owned).collect::<Vec<_>>()).collect();
    names.extend(words);
    let mut seen = BTreeSet::new();
    let mut best: Option<(f64, String)> = None;
    for name in names {
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(got) = number(setting(&format!("bones.key429.share.{name}"))) {
            if best.as_ref().is_none_or(|b| got < b.0) {
                best = Some((got, name));
            }
        }
    }
    match best {
        Some((s, n)) => (s, Some(n)),
        None => (number(setting(SHARE_KEY)).unwrap_or(default), None),
    }
}

/// BREACH, UNDER, BELOW_COUNT, FEW or UNKNOWN for a key's window, or OVERLOAD when it breaches only on the provider's
/// overload sent after its Retry-After (gen3 `verdict`). `bound`: the failures no record gives a status count as 429s.
pub(crate) fn verdict(row: &Row, share: f64, floor: u64, min_429: u64, bound: bool) -> &'static str {
    let Some(attempts) = row.attempts else { return UNKNOWN };
    if attempts < floor || attempts == 0 {
        return FEW;
    }
    let extra = if bound { row.unsure.unwrap_or(0) } else { 0 };
    let (n, every) = (judged_429(row) + extra, row.n429.unwrap_or(0) + extra);
    let line = share * attempts as f64;
    if n >= min_429 && n as f64 > line {
        return BREACH;
    }
    if every >= min_429 && every as f64 > line {
        return OVERLOAD;
    }
    if n < min_429 { BELOW_COUNT } else { UNDER }
}

/// The project that sent the most of this key's attempts in the window, or None (gen3 `heaviest_project`).
pub(crate) fn heaviest_project(row: &Row) -> Option<String> {
    let mut got: Vec<(f64, &String)> = row.by_project.iter().filter(|(p, _)| *p != "(no project)").map(|(p, n)| (*n, p)).collect();
    got.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(a.1)));
    got.first().map(|(_, p)| (*p).clone()).or_else(|| row.projects.first().cloned())
}

// -- the replay -------------------------------------------------------------------------------------------------------------
/// One key's replay (gen3 `replay`'s value).
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Replay {
    pub minutes: i64,
    pub alarm_minutes: i64,
    pub episodes: Vec<(f64, f64, f64)>,
    pub attempts: u64,
    pub n429: u64,
    pub first: Option<f64>,
    pub unread: Vec<String>,
}

type ReplayAcc = (BTreeMap<i64, (u64, u64)>, Vec<String>);
type ReplayEpisode = (f64, f64, f64);

/// Each minute's trailing window over [start, end) judged as the resident would, from whole files: a proof run, never the
/// resident's clock (gen3 `replay`).
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn replay(found: &Found, start: f64, end: f64, window_min: i64, share: f64, floor: u64, only: Option<&BTreeSet<String>>, min_429: u64)
    -> BTreeMap<String, Replay> {
    let mut per: BTreeMap<String, ReplayAcc> = BTreeMap::new();
    for src in found.sources.iter().filter(|s| matches!(s.kind.as_str(), "key" | "oauth" | "pi")) {
        let ident = src.creds.join("+");
        if let Some(only) = only {
            if !only.contains(&ident) && !src.creds.iter().any(|c| only.contains(c)) {
                continue;
            }
        }
        let from = start - (window_min * 60) as f64;
        let got = if src.kind == "pi" { pi_minutes(Path::new(&src.path), from, end, None) } else { proxy_minutes(Path::new(&src.path), from, end, None) };
        let (acc, unread) = per.entry(ident).or_default();
        match got {
            Err(why) => unread.push(why),
            Ok(minutes) => {
                for (m, c) in minutes {
                    let cell = acc.entry(m).or_default();
                    cell.0 += c.attempts;
                    cell.1 += c.n429;
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    for (ident, (acc, unread)) in per {
        let (lo, hi) = ((start / 60.0).floor() as i64, (end / 60.0).floor() as i64);
        let (mut att, mut n4, mut win_a, mut win_n) = (0u64, 0u64, 0u64, 0u64);
        for m in lo - window_min..lo {
            if let Some(c) = acc.get(&m) {
                win_a += c.0;
                win_n += c.1;
            }
        }
        let mut alarm_minutes: i64 = 0;
        let mut episodes: Vec<ReplayEpisode> = Vec::new();
        let mut cur: Option<ReplayEpisode> = None;
        for m in lo..hi {
            if let Some(c) = acc.get(&m) {
                win_a += c.0;
                win_n += c.1;
                att += c.0;
                n4 += c.1;
            }
            if let Some(old) = acc.get(&(m - window_min)) {
                win_a -= old.0;
                win_n -= old.1;
            }
            let row = Row { attempts: Some(win_a), n429: Some(win_n), ..Row::default() };
            if verdict(&row, share, floor, min_429, false) == BREACH {
                alarm_minutes += 1;
                let s = win_n as f64 / win_a as f64;
                cur = Some(match cur { None => ((m * 60) as f64, (m * 60 + 60) as f64, s), Some(c) => (c.0, (m * 60 + 60) as f64, c.2.max(s)) });
            } else if let Some(c) = cur.take() {
                episodes.push(c);
            }
        }
        episodes.extend(cur);
        out.insert(ident, Replay { minutes: hi - lo, alarm_minutes, first: episodes.first().map(|e| e.0), episodes, attempts: att, n429: n4, unread });
    }
    out
}

// -- the memo and the board's line ------------------------------------------------------------------------------------------
/// `<root>/.state/key429.json`.
pub(crate) fn memo_path(root: &Path) -> PathBuf {
    root.join(".state").join(MEMO)
}

/// The resident's last pass, or why it did not read (gen3 `read_memo`).
pub(crate) fn read_memo(root: &Path) -> Result<Map<String, Value>, String> {
    let path = memo_path(root);
    match fleetd_infra::fs::read_no_follow(&path, 16 << 20, false) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!("no pass recorded yet ({})", path.display())),
        Err(e) => Err(format!("{} did not read ({})", path.display(), io_kind(&e))),
        Ok((raw, _)) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) => Err(format!("{} is not an object", path.display())),
            Err(_) => Err(format!("{} did not read (ValueError)", path.display())),
        },
    }
}

/// A seat's ending as the last pass held it: (Some ending, None) / (None, why) / (None, None) for no ending (gen3
/// `seat_ending`). Its read must be cleaner than `max_age_s` old.
#[allow(dead_code)]
pub(crate) fn seat_ending(memo: &Map<String, Value>, seat: &str, now: f64, max_age_s: f64) -> (Option<Value>, Option<String>) {
    let held = memo.get("endings").and_then(|e| e.get(seat)).cloned().unwrap_or(Value::Null);
    let Some(clean_at) = held["clean_at"].as_f64() else {
        return (None, Some(format!("no key429 pass has read {seat}'s transcripts cleanly")));
    };
    let age = now - clean_at;
    if age > max_age_s {
        return (None, Some(format!("{seat}'s transcripts were last read cleanly {}s ago, past {}s", age as i64, max_age_s as i64)));
    }
    let ending = &held["ending"];
    let Some(at) = ending["at"].as_f64() else { return (None, None) };
    (Some(json!({"uuid": format!("{seat}@{}", py_num(at)), "at": at, "status": ending["status"], "text": ending["text"].as_str().unwrap_or("")})), None)
}

/// A float as Python's `str` spells it (`1795480000.0`).
#[allow(dead_code)]
fn py_num(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e16 { format!("{x:.1}") } else { format!("{x}") }
}

/// A share as the board prints it (gen3 `_pct`).
#[allow(dead_code)]
pub(crate) fn pct(x: Option<f64>) -> String {
    match x {
        None => "UNKNOWN".into(),
        Some(x) if x >= 0.001 => format!("{:.1}%", 100.0 * x),
        Some(x) => format!("{:.2}%", 100.0 * x),
    }
}

/// `%m-%d %H:%MZ` of an epoch (gen3 `_hhmm`), `?` for none.
#[allow(dead_code)]
pub(crate) fn hhmm(t: Option<f64>) -> String {
    match t.filter(|t| *t != 0.0) {
        None => "?".into(),
        Some(t) => {
            let s = t.floor() as i64;
            let (_, m, d) = fleetd_infra::time::civil_from_days(s.div_euclid(86_400));
            let r = s.rem_euclid(86_400);
            format!("{m:02}-{d:02} {:02}:{:02}Z", r / 3600, r % 3600 / 60)
        }
    }
}

/// One key's board line: its window's upstream 429s of its attempts, the line it is judged against, and its alarm (gen3
/// `key_line`).
#[allow(dead_code)]
pub(crate) fn key_line(row: &Row, alarm: Option<&Value>) -> String {
    let who = format!("{} {}", row.kind, if row.families.is_empty() { row.seats.join(",") } else { row.families.join(",") });
    let mut state;
    match row.attempts {
        None => {
            let unread = if row.unread.is_empty() { "no source read".to_owned() } else { row.unread.join("; ") };
            state = format!("UNKNOWN ({unread})");
        }
        Some(attempts) => {
            let n429 = row.n429.unwrap_or(0);
            state = format!("{n429} upstream 429s of {attempts} attempts = {}", pct(row.share));
            let split = split_text(row);
            if n429 > 0 && !split.is_empty() {
                state += &format!(" ({split})");
            }
            if row.unsure.unwrap_or(0) > 0 {
                state += &format!(", and {} more failed attempts whose status the harness did not record (up to {} if all were 429s)",
                                  row.unsure.unwrap_or(0), pct(row.share_max));
            }
            if row.held.unwrap_or(0) > 0 {
                state += &format!("; limiter held {} (fleet's key gate answered, nothing reached the upstream)", row.held.unwrap_or(0));
            }
            if !row.unread.is_empty() {
                state += &format!("; {} of {} sources read ({})", row.read, row.of, row.unread.join("; "));
            }
            if let Some(l) = row.line {
                let name = row.provider.as_ref().map_or_else(|| SHARE_KEY.to_owned(), |p| format!("bones.key429.share.{p}"));
                state += &format!("; line {} ({name})", pct(Some(l)));
            }
            match row.verdict.as_deref() {
                Some(BELOW_COUNT) => state += &format!("; below count (fewer than {} upstream 429s), not judged",
                                                      row.min_429.map_or_else(|| "?".to_owned(), |m| m.to_string())),
                Some(OVERLOAD) => state += "; over the line only on the provider's overload, sent after its Retry-After: an FYI, no alarm",
                _ => {}
            }
        }
    }
    if let Some(alarm) = alarm.filter(|a| a.as_object().is_some_and(|o| !o.is_empty())) {
        state += &format!(" — ALARM since {}, paged @{}", hhmm(alarm["since"].as_f64()), alarm["seat"].as_str().filter(|s| !s.is_empty()).unwrap_or("?"));
        if let Some(at) = alarm["sustained_at"].as_f64().filter(|t| *t != 0.0) {
            state += &format!(", sustained since {} (pause advised)", hhmm(Some(at)));
        }
        if let Some(at) = alarm["owner_at"].as_f64().filter(|t| *t != 0.0) {
            state += &format!(", owner pushed {}", hhmm(Some(at)));
        }
    }
    format!("    cred:{} ({who}): {state}", row.cred)
}

/// The board's block: one line per key from the resident's last pass, and the seats no source sees (gen3 `lines`).
#[allow(dead_code)]
pub(crate) fn lines(memo: Result<&Map<String, Value>, &str>, now: f64, stale_s: f64) -> Vec<String> {
    let memo = match memo {
        Err(why) => return vec![format!("  key 429 alarm UNKNOWN: {why}")],
        Ok(m) => m,
    };
    let get = |k: &str| memo.get(k).cloned().unwrap_or(Value::Null);
    let age = now - get("at").as_f64().unwrap_or(0.0);
    let mut head = format!("  key 429 alarm (fleetd/key429.py): upstream 429s of upstream attempts per key, last {} min; alarm over each key's line (default {}) with at least {} attempts and {} upstream 429s; read {}s ago",
        get("window_min").as_i64().unwrap_or(0), pct(get("share").as_f64()), get("floor").as_i64().unwrap_or(0), get("min_429").as_i64().unwrap_or(0), age as i64);
    if age > stale_s {
        head += &format!(" — STALE (the resident's pass is older than {}s)", stale_s as i64);
    }
    let mut out = vec![head];
    let alarms = get("alarms");
    let rows: Vec<Row> = get("keys").as_array().into_iter().flatten().filter_map(|r| serde_json::from_value(r.clone()).ok()).collect();
    for row in &rows {
        let alarm = alarms.get(&row.cred).filter(|a| a.as_object().is_some_and(|o| !o.is_empty()));
        if row.attempts == Some(0) && alarm.is_none() && row.unread.is_empty() {
            continue;
        }
        out.push(key_line(row, alarm));
    }
    let quiet = rows.iter().filter(|r| r.attempts == Some(0) && r.unread.is_empty()).count();
    if quiet > 0 {
        out.push(format!("    {quiet} key{} sent nothing in the window", if quiet == 1 { "" } else { "s" }));
    }
    let mut unseen: Vec<String> = get("unseen").as_array().into_iter().flatten().filter_map(|u| u["seat"].as_str().map(str::to_owned)).collect();
    if !unseen.is_empty() {
        unseen.sort();
        out.push(format!("    UNSEEN, not counted (no source on this host records their upstream answers): {}", unseen.join(", ")));
    }
    out
}
