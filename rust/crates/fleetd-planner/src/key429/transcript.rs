//! A Claude Code seat's upstream attempts and failures per minute, read from its own transcripts where the seat runs (gen3
//! fleetd/transcript429.py), and the node reads that carry them (gen3 key429 `node_reader`, `node_cache`).
//!
//! WHAT A TRANSCRIPT RECORDS (Claude Code 2.1.331, gen3's measurement): one `api-request` line per HTTP attempt (a retry
//! repeats its `requestDigest`); an `assistant` line naming its attempt by `requestRef` per answered attempt; a final failure
//! as an `assistant` line with `isApiErrorMessage` and `apiErrorStatus`. A retried attempt's status is written nowhere, so it
//! is a failed attempt of UNRECORDED status (`unsure`), never a 429 and never 0. A final error that is one of fleet's own
//! gates is `held` and the attempt it answered is no attempt; a provider's typed content refusal answered every unanswered
//! attempt back to the last answer (known 400s, never unsure). A file whose bounded tail begins after the window is UNKNOWN.
//!
//! INCREMENTAL, NOT A WINDOW RE-READ. gen3 re-read each written file's last `tail_bytes` every pass. Here each file is a
//! `FileFold` held across passes: the first read takes the tail, every later one only the bytes appended since (O(change)),
//! and what falls before the window is dropped. A truncated or replaced file, or one that grew past the tail between two
//! reads, starts over from its tail.
//!
//! ONE PARSER, TWO HOSTS. A hub seat's files are read in place; a node's travel as bytes: ONE ssh call per node a pass runs
//! `NODE_SCRIPT` (POSIX sh: list the files written since the read's start, hash the seat's `vendor-key` there, and send each
//! file's new bytes from the offset the hub holds), and the hub folds them with the same `FileFold`. gen3 shipped its Python
//! reader's source to the node instead; gen5 keeps one Rust reader and installs nothing there. The key never leaves its host:
//! the node sends only its sha256's first eight hex.

use super::proxylog::{expand, read_range, Run};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The seat dir's DIRECT vendor key file (gen3 `VENDOR_KEY`).
pub(crate) const VENDOR_KEY: &str = "vendor-key";
/// The characters of an ending's text an answer carries (gen3 `ENDING_CHARS`).
pub(crate) const ENDING_CHARS: usize = 400;
/// The hub's own host key in the folds.
pub(crate) const HUB: &str = "hub";

/// {minute: [attempts, known 429s, unsure, held]}.
pub(crate) type Minutes4 = BTreeMap<i64, [u64; 4]>;

/// A seat's turn ending: the vendor's final error it sits at (gen3 `{at, status, text}`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Ending {
    pub at: f64,
    pub status: Option<i64>,
    pub text: Option<String>,
}

/// The newest main-chain assistant record of a file: a vendor's final error or not.
#[derive(Clone, Debug, PartialEq)]
struct Record {
    at: f64,
    error: bool,
    status: Option<i64>,
    text: Option<String>,
}

#[derive(Clone, Debug)]
struct Attempt {
    t: f64,
    id: Option<String>,
    digest: Option<String>,
    gated: bool,
    refused: bool,
}

/// One transcript file folded across passes.
#[derive(Clone, Debug, Default)]
pub(crate) struct FileFold {
    offset: u64,
    tail_start: u64,
    first: Option<f64>,
    attempts: Vec<Attempt>,
    answered: HashSet<String>,
    finals: Vec<(f64, Option<i64>)>,
    held: Vec<f64>,
    newest: Option<Record>,
}

/// A transcript timestamp (UTC, its first 19 characters) -> epoch seconds (gen3 `_utc`).
fn utc(stamp: &Value) -> Option<f64> {
    let s = stamp.as_str()?.get(..19)?;
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(&format!("{s}Z")).map(|t| t.as_unix_f64())
}

/// The words of a final API error line: its message's text parts (gen3 `_error_text`).
fn error_text(row: &Value) -> String {
    match &row["message"]["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter(|p| p.is_object())
            .map(|p| match &p["text"] { Value::String(s) => s.clone(), Value::Null => String::new(), v => v.to_string() })
            .collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

impl FileFold {
    /// A fold whose first read begins at `start` (0: the whole file).
    pub(crate) fn at(start: u64) -> Self {
        Self { offset: start, tail_start: start, ..Self::default() }
    }

    /// The next byte this fold reads from.
    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }

    /// Fold the bytes read from `offset`: complete lines only (a partial last line waits for its newline). The first
    /// line of a tail read is a fragment and is skipped.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        let mut body = bytes;
        if self.tail_start > 0 && self.offset == self.tail_start {
            let Some(n) = body.iter().position(|b| *b == b'\n') else { return };
            self.offset = self.offset.saturating_add(n as u64).saturating_add(1u64);
            body = &body[n + 1..];
        }
        let Some(last) = body.iter().rposition(|b| *b == b'\n') else { return };
        for raw in body[..=last].split(|b| *b == b'\n') {
            if !raw.is_empty() {
                self.line(raw);
            }
        }
        self.offset = self.offset.saturating_add(last as u64).saturating_add(1u64);
    }

    fn line(&mut self, raw: &[u8]) {
        if !contains(raw, b"\"api-request\"") && !contains(raw, b"\"assistant\"") {
            if self.first.is_none() && contains(raw, b"\"timestamp\"") {
                self.first = serde_json::from_slice::<Value>(raw).ok().and_then(|v| utc(&v["timestamp"]));
            }
            return;
        }
        let Ok(row) = serde_json::from_slice::<Value>(raw) else { return };
        if !row.is_object() {
            return;
        }
        let t = utc(&row["timestamp"]);
        if self.first.is_none() {
            self.first = t;
        }
        let text_of = |v: &Value| v.as_str().map(str::to_owned);
        match row["type"].as_str() {
            Some("api-request") => {
                if let Some(t) = t {
                    self.attempts.push(Attempt { t, id: text_of(&row["id"]), digest: text_of(&row["requestDigest"]), gated: false, refused: false });
                }
            }
            Some("assistant") => {
                if let Some(r) = row["requestRef"].as_str().filter(|r| !r.is_empty()) {
                    self.answered.insert(r.to_owned());
                }
                let Some(t) = t else { return };
                let is_error = row["isApiErrorMessage"].as_bool().unwrap_or(false);
                let words = error_text(&row);
                let gate = is_error && fleetd_seats::health::gate(&words).is_some();
                if !row["isSidechain"].as_bool().unwrap_or(false) {
                    let vendor = is_error && !gate;
                    let text: String = words.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(ENDING_CHARS).collect();
                    self.newest = Some(Record { at: t, error: vendor, status: if vendor { row["apiErrorStatus"].as_i64() } else { None },
                                                text: vendor.then_some(text) });
                }
                if !is_error {
                    return;
                }
                if gate {
                    self.held.push(t);
                    // The attempt it answered is the newest one nothing answered yet: it never left the proxy.
                    let answered = &self.answered;
                    if let Some(a) = self.attempts.iter_mut().rev().find(|a| !a.gated && !a.id.as_ref().is_some_and(|i| answered.contains(i))) {
                        a.gated = true;
                    }
                } else {
                    self.finals.push((t, row["apiErrorStatus"].as_i64()));
                    if fleetd_seats::health::refusal_code(&words).is_some() {
                        // Every attempt nothing answered since the last answer was the same refused context: a known 400 each.
                        for a in self.attempts.iter_mut().rev() {
                            if a.id.as_ref().is_some_and(|i| self.answered.contains(i)) {
                                break;
                            }
                            a.refused = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether this fold saw the window's whole start: read from byte 0, or its first record is at or before `since`.
    pub(crate) fn covers(&self, since: f64) -> bool {
        self.tail_start == 0 || self.first.is_some_and(|f| f <= since)
    }

    /// The window's minutes: an attempt the harness retried (no answer, not refused, a later attempt repeating its
    /// digest) is `unsure`; a final 429 is a known 429; a gate's answer is `held` (gen3 `_scan`'s count).
    pub(crate) fn minutes(&self, since: f64, until: f64) -> Minutes4 {
        let mut later: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, a) in self.attempts.iter().enumerate() {
            if let Some(d) = a.digest.as_deref() {
                later.insert(d, i);
            }
        }
        let mut out = Minutes4::new();
        let minute = |t: f64| (t / 60.0).floor() as i64;
        for (i, a) in self.attempts.iter().enumerate() {
            if a.t < since || a.t > until || a.gated {
                continue;
            }
            let cell = out.entry(minute(a.t)).or_default();
            cell[0] += 1;
            let answered = a.id.as_ref().is_some_and(|id| self.answered.contains(id));
            let retried = a.digest.as_deref().filter(|d| !d.is_empty()).is_some_and(|d| later.get(d).is_some_and(|l| *l > i));
            if !answered && !a.refused && retried {
                cell[2] += 1;
            }
        }
        for (t, status) in &self.finals {
            if since <= *t && *t <= until && *status == Some(429) {
                out.entry(minute(*t)).or_default()[1] += 1;
            }
        }
        for t in &self.held {
            if since <= *t && *t <= until {
                out.entry(minute(*t)).or_default()[3] += 1;
            }
        }
        out
    }

    /// Drop what fell before `before`: the window never reaches back past it again (bounded memory).
    pub(crate) fn prune(&mut self, before: f64) {
        self.attempts.retain(|a| a.t >= before);
        let ids: HashSet<String> = self.attempts.iter().filter_map(|a| a.id.clone()).collect();
        self.answered.retain(|r| ids.contains(r));
        self.finals.retain(|(t, _)| *t >= before);
        self.held.retain(|t| *t >= before);
    }
}

/// One seat's answer (gen3 `seat_minutes`): its minutes summed over its files, its vendor key's short name, its ENDING (the
/// vendor's final error when its newest main-chain record across the files read is one), and `newest_at`, that record's
/// time whatever it is (None when the files read hold no main-chain assistant record: a subagent's or prompts alone).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SeatAnswer {
    pub cred: Option<String>,
    pub minutes: Option<Minutes4>,
    pub files: usize,
    pub why: Option<String>,
    pub ending: Option<Ending>,
    pub newest_at: Option<f64>,
}

/// One seat asked of a host: its name, harness home and seat dir (where `vendor-key` lives).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Asked {
    pub seat: String,
    pub home: String,
    pub dir: Option<String>,
}

/// One host's read: the files written since `since`, each from the offset the hub holds (`offsets` {path: offset}).
#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub since: f64,
    #[allow(dead_code)]
    pub until: f64,
    pub tail_bytes: u64,
    pub seats: Vec<Asked>,
    pub offsets: BTreeMap<String, u64>,
}

/// One file's new bytes as the host read them: its size then, and where the bytes begin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub path: String,
    pub size: u64,
    pub start: u64,
    pub bytes: Vec<u8>,
}

/// One seat as its host answered: the hashed vendor key, whether its harness home is there, and its listed files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Read {
    pub cred: Option<String>,
    pub home: bool,
    pub files: Vec<Chunk>,
}

/// A host's whole answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Answer {
    pub host: String,
    pub seats: BTreeMap<String, Read>,
}

/// How a node is read: ONE call per node a pass (the real one through its ssh alias; a test's runs the script here).
pub(crate) trait Nodes {
    fn read(&mut self, node: &str, request: &Request) -> Result<Answer, String>;
}

/// The script a node runs (POSIX sh, coreutils): `$1` the read's start (epoch), `$2` the tail cap, `$3` the `<offset> <path>`
/// lines the hub holds for this host, then three words a seat: name, harness home, seat dir. It prints `@@H <host>`, then
/// per seat `@@S <cred|-> <seat> <home 0|1>`, and per file written since the start `@@F <size> <start> <path>` with its
/// bytes from `start` (the hub's offset, or the tail) as one base64 line.
pub(crate) const NODE_SCRIPT: &str = r#"since=$1; cap=$2; offs=$3; shift 3
host=$(hostname 2>/dev/null || uname -n)
printf '@@H %s\n' "$host"
while [ "$#" -ge 3 ]; do
  seat=$1; home=$2; dir=$3; shift 3
  case $home in "~"|"~/"*) home=$HOME${home#"~"};; esac
  case $dir in "~"|"~/"*) dir=$HOME${dir#"~"};; esac
  cred=-
  if [ -n "$dir" ] && [ -f "$dir/vendor-key" ]; then
    secret=$(sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' "$dir/vendor-key" 2>/dev/null)
    if [ -n "$secret" ]; then cred=$(printf %s "$secret" | sha256sum | cut -c1-8); fi
  fi
  if [ -z "$home" ] || [ ! -d "$home" ]; then printf '@@S %s %s 0\n' "$cred" "$seat"; continue; fi
  printf '@@S %s %s 1\n' "$cred" "$seat"
  for f in "$home"/projects/*/*.jsonl "$home"/projects/*/*/subagents/*.jsonl; do
    [ -f "$f" ] || continue
    mt=$(stat -c %Y "$f" 2>/dev/null) || continue
    [ "$mt" -ge "$since" ] || continue
    sz=$(stat -c %s "$f" 2>/dev/null) || continue
    off=$(printf '%s\n' "$offs" | awk -v p="$f" '{ i = index($0, " "); if (i && substr($0, i + 1) == p) { print substr($0, 1, i - 1); exit } }')
    start=$((sz > cap ? sz - cap : 0))
    if [ -n "$off" ] && [ "$off" -le "$sz" ] && [ $((sz - off)) -le "$cap" ]; then start=$off; fi
    printf '@@F %s %s %s\n' "$sz" "$start" "$f"
    tail -c +$((start + 1)) "$f" 2>/dev/null | head -c $((sz - start)) | base64 -w0
    printf '\n'
  done
done
"#;

/// The script's words after `sh -c NODE_SCRIPT sh` for one request.
pub(crate) fn script_args(request: &Request) -> Vec<String> {
    let offs: Vec<String> = request
        .offsets
        .iter()
        .filter(|(p, _)| !p.contains(['\n', '\r', '\0']))
        .map(|(p, o)| format!("{o} {p}"))
        .collect();
    let mut out = vec![format!("{}", request.since.floor() as i64), request.tail_bytes.to_string(), offs.join("\n")];
    for s in &request.seats {
        out.extend([s.seat.clone(), s.home.clone(), s.dir.clone().unwrap_or_default()]);
    }
    out
}

/// The base64 a node's script prints, decoded (standard alphabet, padded).
fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\r' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// A node script's output, read back. Err when it is not the script's shape.
pub(crate) fn parse_answer(text: &str) -> Result<Answer, String> {
    let mut out = Answer::default();
    let mut lines = text.lines();
    let mut seat: Option<String> = None;
    while let Some(line) = lines.next() {
        if let Some(host) = line.strip_prefix("@@H ") {
            out.host = host.to_owned();
        } else if let Some(rest) = line.strip_prefix("@@S ") {
            let w: Vec<&str> = rest.splitn(3, ' ').collect();
            let [cred, name, home] = w[..] else { return Err("a seat line did not parse".into()) };
            out.seats.insert(name.to_owned(), Read { cred: (cred != "-").then(|| cred.to_owned()), home: home == "1", files: Vec::new() });
            seat = Some(name.to_owned());
        } else if let Some(rest) = line.strip_prefix("@@F ") {
            let w: Vec<&str> = rest.splitn(3, ' ').collect();
            let [size, start, path] = w[..] else { return Err("a file line did not parse".into()) };
            let (Ok(size), Ok(start)) = (size.parse(), start.parse()) else { return Err("a file line did not parse".into()) };
            let bytes = unbase64(lines.next().unwrap_or("")).ok_or("a file's bytes did not decode")?;
            let read = seat.as_ref().and_then(|s| out.seats.get_mut(s)).ok_or("a file line before its seat")?;
            read.files.push(Chunk { path: path.to_owned(), size, start, bytes });
        } else if !line.is_empty() {
            return Err("the answer is not the script's".into());
        }
    }
    if out.host.is_empty() {
        return Err("the answer names no host".into());
    }
    Ok(out)
}

/// A node read through its ssh alias (gen3 `node_reader`, fabd/transport.py `alias_argv`): `ssh -T -o BatchMode=yes -o
/// StrictHostKeyChecking=yes -- <alias> '<one quoted command>'`, bounded by `timeout`.
pub(crate) struct NodeReader {
    pub ssh: String,
    pub timeout: Duration,
    pub run: Run,
}

/// An ssh alias, never options or shell text (gen3 fabd/transport.py `alias_argv`).
fn valid_alias(node: &str) -> bool {
    !node.is_empty() && !node.starts_with('-') && node.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
}

/// One shell word, single-quoted unless it needs none (Python `shlex.quote`).
fn quote(w: &str) -> String {
    if !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        return w.to_owned();
    }
    format!("'{}'", w.replace('\'', "'\"'\"'"))
}

/// The words a node runs for `request`: `sh -c NODE_SCRIPT sh <args>`.
pub(crate) fn script_words(request: &Request) -> Vec<String> {
    let mut words = vec!["sh".to_owned(), "-c".to_owned(), NODE_SCRIPT.to_owned(), "sh".to_owned()];
    words.extend(script_args(request));
    words
}

impl Nodes for NodeReader {
    fn read(&mut self, node: &str, request: &Request) -> Result<Answer, String> {
        if !valid_alias(node) {
            return Err(format!("{node}: node must be an SSH host alias, not options or shell text"));
        }
        let joined = script_words(request).iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
        let argv: Vec<String> = [self.ssh.as_str(), "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "--", node, &joined]
            .iter().map(|s| (*s).to_owned()).collect();
        let done = (self.run)(&argv, self.timeout).map_err(|w| format!("{node} did not answer ({w})"))?;
        if done.code != 0 {
            return Err(format!("{node}'s transcript read exited {}", done.code));
        }
        parse_answer(&done.stdout).map_err(|w| format!("{node}'s transcript read did not parse ({w})"))
    }
}

/// The host's name (gen3 `socket.gethostname`).
fn hostname() -> String {
    fleetd_infra::fs::read_no_follow(Path::new("/proc/sys/kernel/hostname"), 4096, true)
        .map(|(b, _)| String::from_utf8_lossy(&b).trim().to_owned())
        .unwrap_or_else(|_| HUB.into())
}

fn hidden(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))
}

/// The seat's transcript files: `<home>/projects/*/*.jsonl` and their subagents' (gen3 `files`), sorted, with (size, mtime).
fn transcript_files(home: &Path) -> Vec<(PathBuf, u64, f64)> {
    let mut out = Vec::new();
    let mut take = |p: PathBuf| {
        if p.extension().is_some_and(|e| e == "jsonl") && !hidden(&p) {
            if let Ok(m) = std::fs::metadata(&p) {
                if m.is_file() {
                    let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
                    out.push((p, m.len(), mtime));
                }
            }
        }
    };
    for project in std::fs::read_dir(home.join("projects")).into_iter().flatten().flatten() {
        let ppath = project.path();
        if !ppath.is_dir() || hidden(&ppath) {
            continue;
        }
        for entry in std::fs::read_dir(&ppath).into_iter().flatten().flatten() {
            let p = entry.path();
            if hidden(&p) {
                continue;
            }
            if p.is_dir() {
                for sub in std::fs::read_dir(p.join("subagents")).into_iter().flatten().flatten() {
                    take(sub.path());
                }
            } else {
                take(p);
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The answer a hub read gives for `request`, in place (the same shape a node's script prints).
pub(crate) fn local_answer(request: &Request) -> Answer {
    let mut out = Answer { host: hostname(), seats: BTreeMap::new() };
    for s in &request.seats {
        let cred = s.dir.as_deref().filter(|d| !d.is_empty())
            .and_then(|d| fleetd_infra::fs::read_no_follow(&expand(d).join(VENDOR_KEY), 65_536, true).ok())
            .map(|(b, _)| String::from_utf8_lossy(&b).trim().to_owned()).filter(|k| !k.is_empty()).map(|k| super::proxylog::cred(&k));
        let home = expand(&s.home);
        if s.home.is_empty() || !home.is_dir() {
            out.seats.insert(s.seat.clone(), Read { cred, home: false, files: Vec::new() });
            continue;
        }
        let mut files = Vec::new();
        for (path, size, mtime) in transcript_files(&home) {
            if mtime.floor() < request.since.floor() {
                continue;
            }
            let key = path.to_string_lossy().into_owned();
            let tail = size.saturating_sub(request.tail_bytes);
            let start = request.offsets.get(&key).copied().filter(|o| *o <= size && size - *o <= request.tail_bytes).unwrap_or(tail);
            let bytes = read_range(&path, start, size).unwrap_or_default();
            files.push(Chunk { path: key, size, start, bytes });
        }
        out.seats.insert(s.seat.clone(), Read { cred, home: true, files });
    }
    out
}

type SeatListing = (Vec<String>, Option<String>, bool, f64);
const MAX_LISTED: usize = 512;

/// Every transcript file's fold and each host's last listing, held across passes.
#[derive(Default)]
pub(crate) struct Folds {
    files: BTreeMap<(String, String), FileFold>,
    /// {(host, seat): (the read's listing, cred, home, the instant it read)}.
    listed: BTreeMap<(String, String), SeatListing>,
    /// {node: the instant its last answer read it}.
    asked: BTreeMap<String, f64>,
}

impl Folds {
    /// The offsets held for a host's files.
    pub(crate) fn offsets(&self, host: &str) -> BTreeMap<String, u64> {
        self.files.iter().filter(|((h, _), _)| h == host).map(|((_, p), f)| (p.clone(), f.offset())).collect()
    }

    /// When a node's last answer read it, if any.
    pub(crate) fn asked(&self, node: &str) -> Option<f64> {
        self.asked.get(node).copied()
    }

    /// Forget a node's held answer: the next pass asks it again.
    pub(crate) fn drop_node(&mut self, node: &str) {
        self.asked.remove(node);
    }

    /// Fold one host's answer in, read at `now`.
    pub(crate) fn apply(&mut self, host: &str, answer: &Answer, now: f64) {
        if host != HUB {
            self.asked.insert(host.to_owned(), now);
        }
        self.listed.retain(|(h, s), (_, _, _, at)| {
            if h == host { answer.seats.contains_key(s) } else { now - *at <= super::CURSOR_LAG_S }
        });
        for (seat, read) in &answer.seats {
            let mut listed = Vec::new();
            for c in &read.files {
                let fold = self.files.entry((host.to_owned(), c.path.clone())).or_insert_with(|| FileFold::at(c.start));
                if fold.offset() != c.start {
                    *fold = FileFold::at(c.start);
                }
                fold.feed(&c.bytes);
                listed.push(c.path.clone());
            }
            listed.sort();
            self.listed.insert((host.to_owned(), seat.clone()), (listed, read.cred.clone(), read.home, now));
        }
        if self.listed.len() > MAX_LISTED {
            let mut by_age: Vec<(f64, (String, String))> = self.listed.iter().map(|(k, (_, _, _, at))| (*at, k.clone())).collect();
            by_age.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (_, k) in by_age.into_iter().take(self.listed.len() - MAX_LISTED) {
                self.listed.remove(&k);
            }
        }
        self.gc_files();
    }

    /// Drop retired seats and hosts no longer present in the current source set.
    pub(crate) fn retain_seats(&mut self, active: &BTreeSet<(String, String)>) {
        self.listed.retain(|k, _| active.contains(k));
        self.gc_files();
    }

    fn gc_files(&mut self) {
        let keep: BTreeSet<(String, String)> = self.listed.iter()
            .flat_map(|((h, _), (paths, ..))| paths.iter().map(move |p| (h.clone(), p.clone()))).collect();
        self.files.retain(|k, _| keep.contains(k));
        self.asked.retain(|h, _| self.listed.keys().any(|(lh, _)| lh == h));
    }

    /// One seat's answer from what is held, its minutes cut to [since, until] (gen3 `seat_minutes`, `_transcript_minutes`),
    /// with the instant its read was taken. None when no read of the seat is held.
    pub(crate) fn seat(&mut self, host: &str, seat: &str, home: &str, since: f64, until: f64, tail_bytes: u64) -> Option<(SeatAnswer, f64)> {
        let (listed, cred, home_ok, at) = self.listed.get(&(host.to_owned(), seat.to_owned()))?.clone();
        if !home_ok {
            let on = if host == HUB { hostname() } else { host.to_owned() };
            return Some((SeatAnswer { cred, why: Some(format!("no harness home {home} on {on}")), ..SeatAnswer::default() }, at));
        }
        let mut minutes = Minutes4::new();
        let mut newest: Option<Record> = None;
        let mut uncovered: Option<String> = None;
        for path in &listed {
            let Some(fold) = self.files.get_mut(&(host.to_owned(), path.clone())) else { continue };
            if uncovered.is_none() {
                if !fold.covers(since) {
                    uncovered = Some(format!("{path}: the last {tail_bytes} bytes begin after the window did; the window is not read"));
                } else {
                    // The newest record across files; at the same second a reply beats an error (the seat answered after it).
                    if let Some(r) = &fold.newest {
                        if newest.as_ref().is_none_or(|n| r.at > n.at || (r.at == n.at && !r.error)) {
                            newest = Some(r.clone());
                        }
                    }
                    for (m, c) in fold.minutes(since, until) {
                        let cell = minutes.entry(m).or_default();
                        for j in 0..4 {
                            cell[j] += c[j];
                        }
                    }
                }
            }
            fold.prune(since);
        }
        if let Some(why) = uncovered {
            return Some((SeatAnswer { cred, files: listed.len(), why: Some(why), ..SeatAnswer::default() }, at));
        }
        let ending = newest.as_ref().filter(|r| r.error).map(|r| Ending { at: r.at, status: r.status, text: r.text.clone() });
        Some((SeatAnswer { cred, minutes: Some(minutes), files: listed.len(), why: None, ending, newest_at: newest.map(|r| r.at) }, at))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::proxylog::io_kind;
    use super::*;

    /// gen3 `file_minutes`: one file read whole (or its last `tail_bytes`) at once.
    pub(crate) fn file_minutes(path: &Path, since: f64, until: f64, tail_bytes: Option<u64>) -> Result<Minutes4, String> {
        let size = std::fs::metadata(path).map_err(|e| format!("{} did not read ({})", path.display(), io_kind(&e)))?.len();
        let start = tail_bytes.map_or(0, |t| size.saturating_sub(t));
        let mut fold = FileFold::at(start);
        fold.feed(&read_range(path, start, size)?);
        if !fold.covers(since) {
            return Err(format!("{}: the last {} bytes begin after the window did; the window is not read", path.display(), tail_bytes.unwrap_or(0)));
        }
        Ok(fold.minutes(since, until))
    }

    /// gen3 `seat_minutes`: one seat read in place at once (its files written since `since`, each whole or its tail).
    pub(crate) fn seat_minutes(home: &Path, seat_dir: Option<&Path>, since: f64, until: f64, tail_bytes: Option<u64>) -> SeatAnswer {
        let tail = tail_bytes.unwrap_or(u64::MAX / 4);
        let request = Request { since, until, tail_bytes: tail, offsets: BTreeMap::new(),
            seats: vec![Asked { seat: "seat".into(), home: home.to_string_lossy().into_owned(), dir: seat_dir.map(|d| d.to_string_lossy().into_owned()) }] };
        let mut folds = Folds::default();
        folds.apply(HUB, &local_answer(&request), until);
        folds.seat(HUB, "seat", &home.to_string_lossy(), since, until, tail).map(|(a, _)| a).unwrap_or_default()
    }

    fn req_line(t: f64, id: &str) -> String {
        let ts = fleetd_infra::time::UtcTimestamp::from_unix_parts(t as i64, 0).unwrap().format_utc_seconds();
        serde_json::json!({"type": "api-request", "timestamp": ts, "id": id}).to_string()
    }

    /// gen3 `Key429DoesNotCountIt` (task/13602): the harness's retries of a refused context are known 400s,
    /// never unsure. The fixture is the 11-25 incident's own transcript: the answered attempt and four
    /// refused sends reached the upstream, and not one is a 429 or a failure of unrecorded status.
    #[test]
    fn the_harness_retries_of_a_refused_context_are_known_400s_not_unsure() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/content-refusal-transcript.jsonl");
        let got = file_minutes(&path, 0.0, 4_000_000_000.0, None).expect("the fixture reads whole");
        let cells: Vec<[u64; 4]> = got.values().copied().collect();
        assert_eq!(cells.iter().map(|c| c[0]).sum::<u64>(), 5, "the answered attempt and four refused sends reached the upstream");
        assert_eq!(cells.iter().map(|c| c[1]).sum::<u64>(), 0, "no known 429");
        assert_eq!(cells.iter().map(|c| c[2]).sum::<u64>(), 0, "no refused send is a failure of unrecorded status");
    }

    #[test]
    fn seat_prunes_remaining_folds_on_early_return_and_evicts_retired_entries() {
        let since = 1_800_000_600.0;
        let until = 1_800_001_200.0;
        let mut folds = Folds::default();
        // a.jsonl starts at offset 100 with first timestamp AFTER since -> !covers(since) triggers early return.
        // b.jsonl starts at offset 0 with an old attempt BEFORE since and a recent attempt AFTER since.
        let a_bytes = format!("cut-head\n{}\n", req_line(since + 60.0, "a1")).into_bytes();
        let b_bytes = format!("{}\n{}\n", req_line(since - 300.0, "b-old"), req_line(since + 60.0, "b-new")).into_bytes();
        let mut seats = BTreeMap::new();
        seats.insert(
            "s1".to_owned(),
            Read {
                cred: Some("cred1".into()),
                home: true,
                files: vec![
                    Chunk { path: "/h/a.jsonl".into(), size: 100 + a_bytes.len() as u64, start: 100, bytes: a_bytes },
                    Chunk { path: "/h/b.jsonl".into(), size: b_bytes.len() as u64, start: 0, bytes: b_bytes },
                ],
            },
        );
        seats.insert("s2".to_owned(), Read { cred: Some("cred2".into()), home: true, files: Vec::new() });
        folds.apply(HUB, &Answer { host: HUB.into(), seats }, until);

        let (ans, _) = folds.seat(HUB, "s1", "/h", since, until, 1000).unwrap();
        assert!(ans.why.is_some(), "uncovered file must still report why");
        let b_fold = folds.files.get(&(HUB.to_owned(), "/h/b.jsonl".to_owned())).unwrap();
        assert!(
            b_fold.attempts.iter().all(|a| a.t >= since),
            "early return skipped fold.prune(since) for b.jsonl: {:?}",
            b_fold.attempts
        );

        // Next apply for HUB omits retired seat s1 -> s1 and its files must be evicted from listed/files.
        let mut next_seats = BTreeMap::new();
        next_seats.insert("s2".to_owned(), Read { cred: Some("cred2".into()), home: true, files: Vec::new() });
        folds.apply(HUB, &Answer { host: HUB.into(), seats: next_seats }, until + 10.0);
        assert!(!folds.listed.contains_key(&(HUB.to_owned(), "s1".to_owned())), "retired seat s1 remained in Folds::listed");
        assert!(!folds.files.contains_key(&(HUB.to_owned(), "/h/b.jsonl".to_owned())), "retired seat's file remained in Folds::files");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn file_fold_feed_saturates_offset_at_u64_max() {
        let mut fold = FileFold::at(u64::MAX);
        let payload = format!("fragment\n{}\n", serde_json::json!({"type": "api-request"}));
        fold.feed(payload.as_bytes());
        assert_eq!(fold.offset(), u64::MAX);
    }

    #[test]
    fn script_args_drops_newline_injected_offset_paths() {
        let mut offsets = BTreeMap::new();
        offsets.insert("/safe/a.jsonl".into(), 42u64);
        offsets.insert("/bad/a.jsonl\n0 /victim/b.jsonl".into(), 10u64);
        let req = Request {
            since: 1_700_000_000.0,
            until: 1_700_000_600.0,
            tail_bytes: 1024,
            seats: vec![],
            offsets,
        };
        let args = script_args(&req);
        assert!(!args[2].contains("/victim/b.jsonl"), "newline-injected offset must be excluded: {:?}", args[2]);
        assert_eq!(args[2], "42 /safe/a.jsonl");
    }
}
