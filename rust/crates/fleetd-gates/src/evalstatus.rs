//! `eval.cmd`: `lab eval status`, the read-only campaign-seal status op. gen3 fleetd/evalstatus.py is the spec; its
//! Rust port (gen3 7a3d727531 rust/crates/fleetd-seats/src/evalstatus.rs and fleetd-bin/src/evalcmd.rs) is re-cut here onto
//! gen5's types: `serde_json` settings, `fleetd_infra::pyjson` for the seal, `fleetd_infra::fs::HeldDirectory` for the walk.
//!
//! One authenticated read-only op, no provider, process, writer or second index. It reads
//! `<fleet home>/<eval.runs_dir>/<campaign>/seal.json` through a held walk from `/` that follows no symlink (gen3
//! healthfiles.open_regular), under `eval.status_max_bytes`, refuses a duplicate key or a non-finite constant, checks the
//! `arms` object, and answers the Counter lines and `json.dumps(seal, indent=1, sort_keys=True)` as gen3's
//! `{lines, notes, rc}`. An unchanged file (same dev, inode, size, mtime, ctime and bound) is served from a bounded cache.
//!
//! NAMED RESIDUALS (gen3 answers where this differs, all pathological): a seal whose bytes carry a lone surrogate decodes
//! in Python (surrogatepass) and refuses here as UnicodeDecodeError; nesting past 512 refuses as JSONDecodeError where
//! CPython parses deeper; a junk argv word's non-Latin-1 non-printable characters print raw in its repr.

use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::text::repr as py_repr;
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// gen3 `USAGE`, verbatim.
pub const USAGE: &str = "usage: lab eval status --campaign NAME [--json]\n       lab eval reviewer-month status --campaign NAME [--json]\nRead an existing campaign seal; never run, score or unseal an eval.";
/// gen3 `NOT_YET`: an earlier fleet's other eval words, each answered as not in fleet 0.1 yet.
const NOT_YET: [&str; 8] = ["arms", "register", "seed", "run", "board", "ax", "ax-panel", "smoothness"];
/// The shipped defaults of `eval.runs_dir`, `eval.status_max_bytes` and `eval.status_cache_entries`.
const RUNS_DIR: &str = "fleet/evals/runs";
const MAX_BYTES: i64 = 262_144;
const CACHE_ENTRIES: i64 = 32;
/// gen3 build's `invalid(...)` detail for args that are not a list of strings.
pub const ARGS_DETAIL: &str = "lab eval args must be a list of strings";

/// One setting as the fleet settings fold resolves it, or None for a key it does not know (gen3 `lookup(key)`).
pub type Lookup = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

/// gen3 `_signature(info, bound)`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Sig {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    bound: i64,
}

/// A parsed seal's two renderings: the Counter lines and the sorted indent-1 dump.
#[derive(Clone)]
struct Record {
    lines: Vec<String>,
    json: Vec<String>,
}

/// Why a read refused: the "no seal.json" arm, or the exception class gen3 prints as `record UNREADABLE (<name>)`.
enum Fail {
    NotFound,
    Exc(&'static str),
}

#[derive(Default)]
struct Cache {
    /// Oldest first; a hit moves to the back (gen3's OrderedDict pop and re-set), the front is evicted.
    entries: VecDeque<(PathBuf, Sig, Record)>,
    loads: usize,
}

/// One campaign shelf: one-file reads, never a directory scan; cache invalidation is file identity.
pub struct Campaigns {
    home: PathBuf,
    lookup: Lookup,
    cache: Mutex<Cache>,
}

impl Campaigns {
    /// gen3 `Campaigns(home, lookup)`: the home must be absolute (`explicit_path`).
    pub fn new(home: &Path, lookup: Lookup) -> Result<Campaigns, String> {
        if !home.is_absolute() {
            return Err(format!("eval.cmd: the fleet home {} is not an absolute path", home.display()));
        }
        Ok(Campaigns { home: home.to_path_buf(), lookup, cache: Mutex::new(Cache::default()) })
    }

    fn setting(&self, key: &str, default: Value) -> Value {
        (self.lookup)(key).unwrap_or(default)
    }

    /// A positive whole-number setting (gen3 `type(v) is not int or v <= 0` refuses a bool, a float or text too).
    fn bound(&self, key: &str, default: i64) -> Result<i64, Fail> {
        match self.setting(key, Value::from(default)) {
            Value::Number(n) if n.is_i64() && n.as_i64().is_some_and(|v| v > 0) => Ok(n.as_i64().unwrap_or(default)),
            _ => Err(Fail::Exc("ValueError")),
        }
    }

    /// gen3 `_record(campaign)`.
    fn record(&self, campaign: &str) -> Result<Record, Fail> {
        if !plain_name(campaign) {
            return Err(Fail::Exc("ValueError"));
        }
        let Value::String(relative) = self.setting("eval.runs_dir", Value::from(RUNS_DIR)) else { return Err(Fail::Exc("ValueError")) };
        if relative.starts_with('/') || relative.split('/').any(|p| matches!(p, "" | "." | "..")) {
            return Err(Fail::Exc("ValueError"));
        }
        let (bound, entries) = (self.bound("eval.status_max_bytes", MAX_BYTES)?, self.bound("eval.status_cache_entries", CACHE_ENTRIES)?);
        let path = self.home.join(&relative).join(campaign).join("seal.json");
        // The whole open, stat, read, parse and insert runs under the one lock, as gen3's `with self.lock` does.
        let mut cache = self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let file = open_regular(&path)?;
        let signature = sig(&file, bound)?;
        if signature.size > bound as u64 {
            return Err(Fail::Exc("ValueError"));
        }
        // The entry leaves before the read, so a refused re-parse leaves it out, as gen3's `cache.pop` does.
        let cached = cache.entries.iter().position(|(p, _, _)| *p == path).and_then(|at| cache.entries.remove(at));
        let record = match cached {
            Some((_, was, record)) if was == signature => record,
            _ => {
                let mut raw = Vec::new();
                (&file).take(bound as u64 + 1).read_to_end(&mut raw).map_err(|e| io_fail(&e))?;
                if raw.len() as u64 > bound as u64 || sig(&file, bound)? != signature {
                    return Err(Fail::Exc("ValueError"));
                }
                let record = render(&raw, campaign)?;
                cache.loads += 1;
                record
            }
        };
        cache.entries.push_back((path, signature, record.clone()));
        while cache.entries.len() as i64 > entries {
            cache.entries.pop_front();
        }
        Ok(record)
    }

    /// gen3 `Campaigns.command(args)`: the whole `lab eval` argv surface, answered as stdout lines, stderr notes and rc.
    pub fn command(&self, args: &[String]) -> CliAnswer {
        let (mut out, mut err) = (String::new(), String::new());
        let rc = self.run(args, &mut out, &mut err);
        CliAnswer { lines: splitlines(&out), notes: splitlines(&err), rc }
    }

    fn run(&self, args: &[String], out: &mut String, err: &mut String) -> i32 {
        let mut tail = args.strip_prefix(&["reviewer-month".to_owned()]).unwrap_or(args);
        if let Some(first) = tail.first().filter(|w| NOT_YET.contains(&w.as_str())) {
            err.push_str(&format!("lab eval {first}: not in fleet 0.1 yet; fleetd reads a campaign's seal: lab eval status --campaign NAME\n"));
            return 1;
        }
        if tail.first().map(String::as_str) != Some("status") {
            let help = tail.len() == 1 && matches!(tail[0].as_str(), "--help" | "-h");
            (if help { out } else { err }).push_str(&format!("{USAGE}\n"));
            return if help { 0 } else { 2 };
        }
        tail = &tail[1..];
        if let Some(rc) = guard_tail(tail, out, err) {
            return rc;
        }
        let Some(at) = tail.iter().position(|a| a == "--campaign") else {
            err.push_str("reviewer-month status: --campaign required\n");
            return 2;
        };
        let campaign = tail[at + 1].as_str();
        if !plain_name(campaign) {
            err.push_str("lab eval status: campaign must be one plain name\n");
            return 2;
        }
        match self.record(campaign) {
            Err(Fail::NotFound) => {
                err.push_str(&format!("lab eval status: no seal.json for campaign {campaign}\n"));
                1
            }
            Err(Fail::Exc(name)) => {
                err.push_str(&format!("lab eval status: record UNREADABLE ({name})\n"));
                1
            }
            Ok(record) => {
                let json = if tail.iter().any(|a| a == "--json") { &record.json[..] } else { &[] };
                for line in record.lines.iter().chain(json) {
                    out.push_str(line);
                    out.push('\n');
                }
                0
            }
        }
    }
}

/// gen3 `_CAMPAIGN.fullmatch`: `[A-Za-z0-9][A-Za-z0-9._-]*` (so neither `.` nor `..`).
fn plain_name(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_alphanumeric()) && word.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// gen3 fleetd/argv.py `guard_tail("lab eval status", tail, flags=("--json",), valued=("--campaign",), usage=USAGE)`: None
/// to proceed, else the exit code, its words already written.
fn guard_tail(args: &[String], out: &mut String, err: &mut String) -> Option<i32> {
    const PROG: &str = "lab eval status";
    let (mut junk, mut want_help, mut seen_campaign, mut i) = (None, false, false, 0);
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => want_help = true,
            "--campaign" => {
                if seen_campaign {
                    err.push_str(&format!("{PROG}: duplicate --campaign\n"));
                    return Some(2);
                }
                seen_campaign = true;
                if args.get(i + 1).is_none_or(|v| v.starts_with('-')) {
                    err.push_str(&format!("{PROG}: --campaign wants a value\n"));
                    return Some(2);
                }
                i += 1;
            }
            "--json" => {}
            other if junk.is_none() => junk = Some(other),
            _ => {}
        }
        i += 1;
    }
    if let Some(word) = junk {
        let near = fleetd_infra::argv::flag::suggest(word, &["--json", "--campaign"]);
        err.push_str(&format!("{PROG}: unknown arg {}{near} ({USAGE})\n", py_repr(word)));
        return Some(2);
    }
    want_help.then(|| {
        out.push_str(&format!("{USAGE}\n"));
        0
    })
}

/// Python `str.splitlines()`: every boundary CPython splits on, `\r\n` as one, no trailing empty line.
fn splitlines(text: &str) -> Vec<String> {
    let (mut lines, mut cur, mut chars) = (Vec::new(), String::new(), text.chars().peekable());
    while let Some(c) = chars.next() {
        if matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            lines.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// gen3 healthfiles.open_regular: the parent walked from `/` and held, no component followed; the leaf opened without
/// following or blocking, and only a regular file read.
fn open_regular(path: &Path) -> Result<File, Fail> {
    let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else { return Err(Fail::Exc("ValueError")) };
    let dir = fleetd_infra::fs::HeldDirectory::open(parent).map_err(|e| io_fail(&e))?;
    let file = dir.open_read(leaf).map_err(|e| io_fail(&e))?;
    if !file.metadata().map_err(|e| io_fail(&e))?.is_file() {
        return Err(Fail::Exc("ValueError"));
    }
    Ok(file)
}

fn sig(file: &File, bound: i64) -> Result<Sig, Fail> {
    let m = file.metadata().map_err(|e| io_fail(&e))?;
    let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
    Ok(Sig { dev: m.dev(), ino: m.ino(), size: m.size(), mtime_ns: ns(m.mtime(), m.mtime_nsec()), ctime_ns: ns(m.ctime(), m.ctime_nsec()), bound })
}

/// An OS error as gen3 meets it: ENOENT is the "no seal.json" arm, the rest print CPython's OSError subclass name (a
/// path shape the held walk refuses before any call is gen3's ValueError).
fn io_fail(e: &std::io::Error) -> Fail {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::NotFound => Fail::NotFound,
        K::PermissionDenied => Fail::Exc("PermissionError"),
        K::NotADirectory => Fail::Exc("NotADirectoryError"),
        K::IsADirectory => Fail::Exc("IsADirectoryError"),
        K::InvalidInput if e.raw_os_error().is_none() => Fail::Exc("ValueError"),
        _ => Fail::Exc("OSError"),
    }
}

/// `json.loads(bytes)`'s decode: `json.detect_encoding` (a BOM, else the zero-byte pattern of the first four bytes) and a strict
/// decode; a bad unit is UnicodeDecodeError.
fn decode(b: &[u8]) -> Result<String, Fail> {
    let bad = || Fail::Exc("UnicodeDecodeError");
    let utf16 = |b: &[u8], le: bool| {
        let (pairs, []) = b.as_chunks::<2>() else { return Err(bad()) };
        let units = pairs.iter().map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) });
        char::decode_utf16(units).collect::<Result<String, _>>().map_err(|_| bad())
    };
    let utf32 = |b: &[u8], le: bool| {
        let (quads, []) = b.as_chunks::<4>() else { return Err(bad()) };
        quads.iter().map(|&c| char::from_u32(if le { u32::from_le_bytes(c) } else { u32::from_be_bytes(c) })).collect::<Option<String>>().ok_or_else(bad)
    };
    let utf8 = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| bad());
    match b {
        [0, 0, 0xfe, 0xff, rest @ ..] => utf32(rest, false),
        [0xff, 0xfe, 0, 0, rest @ ..] => utf32(rest, true),
        [0xfe, 0xff, rest @ ..] => utf16(rest, false),
        [0xff, 0xfe, rest @ ..] => utf16(rest, true),
        [0xef, 0xbb, 0xbf, rest @ ..] => utf8(rest),
        [0, 0, _, _, ..] => utf32(b, false),
        [0, _, _, _, ..] => utf16(b, false),
        [_, 0, 0, 0, ..] => utf32(b, true),
        [_, 0, _, _, ..] => utf16(b, true),
        [0, _] => utf16(b, false),
        [_, 0] => utf16(b, true),
        _ => utf8(b),
    }
}

/// The seal parsed (`object_pairs_hook=_unique` and the non-finite refusal raise ValueError; any other parse failure is
/// JSONDecodeError), checked (a non-empty object whose `arms` is an object of objects, each with a non-empty text `status`)
/// and rendered.
fn render(raw: &[u8], campaign: &str) -> Result<Record, Fail> {
    let text = decode(raw)?;
    let seal = match pyjson::loads_strict(&text) {
        Some(seal) => seal,
        None if pyjson::loads(&text).is_some() => return Err(Fail::Exc("ValueError")),
        None => return Err(Fail::Exc("JSONDecodeError")),
    };
    let Some(PyJson::Object(arms)) = seal.get("arms").filter(|_| matches!(&seal, PyJson::Object(p) if !p.is_empty())) else {
        return Err(Fail::Exc("ValueError"));
    };
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for (_, arm) in arms {
        let Some(status) = arm.get("status").and_then(PyJson::as_str).filter(|s| !s.is_empty()) else { return Err(Fail::Exc("ValueError")) };
        match counts.iter_mut().find(|(s, _)| *s == status) {
            Some(slot) => slot.1 += 1,
            None => counts.push((status, 1)),
        }
    }
    // `Counter.most_common()`: count descending, ties in first-seen order (a stable sort).
    counts.sort_by_key(|c| std::cmp::Reverse(c.1));
    let mut lines = vec![format!("campaign {campaign}: {} arms", arms.len())];
    lines.extend(counts.iter().map(|(status, n)| format!("  {status}: {n}")));
    let json = pyjson::dumps_indented(&sorted(&seal), 1).split('\n').map(str::to_owned).collect();
    Ok(Record { lines, json })
}

/// `sort_keys=True`: every object's keys in code-point order, which is UTF-8 byte order.
fn sorted(value: &PyJson) -> PyJson {
    match value {
        PyJson::Object(pairs) => {
            let mut pairs: Vec<(String, PyJson)> = pairs.iter().map(|(k, v)| (k.clone(), sorted(v))).collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            PyJson::Object(pairs)
        }
        PyJson::Array(items) => PyJson::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// `eval.cmd` as duty 4 answers it (gen3 build's handler): `args` must be a list of strings, the answer is
/// `Campaigns::command`'s. One shelf per front, so its cache lives as long as the front.
pub struct EvalDuty {
    campaigns: Campaigns,
}

impl EvalDuty {
    /// The op over the fleet home the front's global dir names (land::duty::homes, gen3 compose.homes).
    pub fn new(global: &Path, lookup: Lookup) -> Result<EvalDuty, String> {
        Campaigns::new(&crate::land::duty::homes(global).0, lookup).map(|campaigns| EvalDuty { campaigns })
    }
}

impl Duty for EvalDuty {
    fn number(&self) -> u8 {
        4
    }

    fn ops(&self) -> &[&'static str] {
        &["eval.cmd"]
    }

    fn writes(&self, _op: &str) -> Option<Writes> {
        None
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let args = call.request.get("args").and_then(Value::as_array).and_then(|a| a.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<String>>>());
        let Some(args) = args else { return Err(Refusal::with("invalid_request", ARGS_DETAIL)) };
        Ok(self.campaigns.command(&args).to_value())
    }
}

#[cfg(test)]
mod tests {
    use super::{Campaigns, CliAnswer};
    use serde_json::json;
    use std::sync::Arc;

    /// An unchanged seal (same dev, inode, size, mtime, ctime and bound) is served from the cache; a changed one, or one
    /// evicted past `eval.status_cache_entries`, is parsed again.
    #[test]
    fn an_unchanged_seal_is_served_from_the_cache_and_a_changed_one_is_read_again() {
        let home = std::env::temp_dir().join(format!("g5evalcache{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let seal = |campaign: &str, bytes: &[u8]| {
            let shelf = home.join("fleet/evals/runs").join(campaign);
            std::fs::create_dir_all(&shelf).unwrap();
            std::fs::write(shelf.join("seal.json"), bytes).unwrap();
        };
        seal("camp", br#"{"arms": {"a": {"status": "ok"}}}"#);
        seal("other", br#"{"arms": {"a": {"status": "x"}}}"#);
        let settings = json!({"eval.status_cache_entries": 1});
        let c = Campaigns::new(&std::fs::canonicalize(&home).unwrap(), Arc::new(move |k: &str| settings.get(k).cloned())).unwrap();
        let ask = |campaign: &str| c.command(&["status".to_owned(), "--campaign".to_owned(), campaign.to_owned()]);
        let loads = || c.cache.lock().unwrap().loads;
        ask("camp");
        ask("camp");
        assert_eq!(loads(), 1);
        seal("camp", br#"{"arms": {"a": {"status": "ok"}, "b": {"status": "ok"}}}"#);
        let two = CliAnswer { lines: vec!["campaign camp: 2 arms".into(), "  ok: 2".into()], notes: vec![], rc: 0 };
        assert_eq!(ask("camp"), two);
        assert_eq!(loads(), 2);
        ask("other");
        ask("camp");
        assert_eq!(loads(), 4);
        let _ = std::fs::remove_dir_all(&home);
    }
}
