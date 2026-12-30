//! ```text
//! fleet ship mode --project P [--json]
//!     {"because", "carveouts", "effective", "expires_at", "mode", "project", "set_at", "set_by", "source"}
//! fleet ship mode set --project P fast|gated [--hours N] --because TEXT
//! ```
//!
//! STORAGE IS THE SETTINGS HOME, keyed by project: one word per project in `ship.mode_by_project`,
//! `<project>=<gated|fast>:expires_at=<ISO|none>:set_by=<who>:set_at=<ISO>:because=<text>`, `because` last so its text
//! may carry anything. A write goes through the product's own writer (`Product::set_key`: the override's lock, the
//! catalog's law and the settings-changes.jsonl row), so there is no second store and no second ledger. Carveouts default
//! from `ship.fast_carveouts`; a project's `<project>=<glob>` words in `ship.carveouts_by_project` replace them.
//!
//! EXPIRY LIVES ONLY HERE: a fast word past its expires_at reads effective gated. FAIL CLOSED: an unregistered project, an
//! override that does not read or that the catalog refuses, a word that does not parse, two words for one project, or any
//! other doubt prints effective "gated" and exits 2, so a caller reads any nonzero exit as gated.

use std::collections::BTreeSet;
use std::path::Path;

use fleetd_infra::duty::CliAnswer as Answer;
use fleetd_infra::fs::LockGuard;
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::text::repr;
use serde_json::{json, Map, Value as Json};

use super::catalog;
use super::products::{self, Product};
use super::products_write::{SetOpts, WriteResult};
use super::val::{self, Value};

pub const MODE_KEY: &str = "ship.mode_by_project";
pub const CARVE_KEY: &str = "ship.carveouts_by_project";
pub const DEFAULT_CARVE_KEY: &str = "ship.fast_carveouts";
pub const HOURS_KEY: &str = "ship.fast_default_hours";
/// Maximum duration in hours allowed for `fleet ship mode set ... fast --hours N`.
pub const FAST_HOURS_MAX: f64 = 8760.0;
pub const FAIL_RC: i32 = 2;
pub const LOCK: &str = "ship-mode.lock";
const MODES: [&str; 2] = ["gated", "fast"];
/// The clauses after the mode, in the order a word is written; `because` is last and takes the rest of the word.
const FIELDS: [&str; 3] = ["expires_at", "set_by", "set_at"];

pub const USAGE: &str = "usage: fleet ship mode --project P [--json]\n       fleet ship mode set --project P fast|gated [--hours N] --because TEXT";

/// The registered project names, or why the registry did not read.
pub type Names<'a> = &'a dyn Fn() -> Result<BTreeSet<String>, String>;

/// `registry.registered_names` over the two registry sources: each project's `name`, else its key. Strict, because this
/// is an authority question and not a listing.
pub fn registered_names(projection: &Path, authored: &Path) -> Result<BTreeSet<String>, String> {
    let registry = crate::registry_read::Registry::new(projection, authored).map_err(|e| format!("ValueError: {e}"))?;
    let fold = registry.fold().map_err(|e| format!("RegistryUnknown: {e}"))?;
    let mut names = BTreeSet::new();
    if let fleetd_infra::pyjson::PyJson::Object(pairs) = &fold.projects {
        for (key, rec) in pairs {
            let name = rec.get("name").and_then(|n| n.as_str()).filter(|n| !n.is_empty()).unwrap_or(key);
            names.insert(name.to_string());
        }
    }
    Ok(names)
}

fn iso(ts: f64) -> String {
    UtcTimestamp::from_unix_parts(ts.floor() as i64, 0).map_or_else(String::new, UtcTimestamp::format_utc_seconds)
}

fn parse_iso(text: &str) -> Option<f64> {
    UtcTimestamp::parse_iso_utc(text).map(UtcTimestamp::as_unix_f64)
}

fn project_of(word: &str) -> &str {
    word.split_once('=').map_or(word, |(p, _)| p)
}

fn is_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// One parsed mode word.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub mode: String,
    pub expires_at: Option<String>,
    pub set_by: Option<String>,
    pub set_at: Option<String>,
    pub because: Option<String>,
}

/// `parse_word`: one mode word, or what does not parse.
pub fn parse_word(word: &str) -> Result<Word, String> {
    let Some((project, rest)) = word.split_once('=').filter(|(p, _)| !p.is_empty()) else {
        return Err(format!("word {} has no <project>=", repr(word)));
    };
    let (head, because) = rest.split_once(":because=").map_or((rest, ""), |(h, b)| (h, b));
    // `:(?=(?:expires_at|set_by|set_at)=)`: a colon splits only where a known clause follows it.
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, _) in head.match_indices(':') {
        if FIELDS.iter().any(|f| head[i + 1..].starts_with(&format!("{f}="))) {
            parts.push(&head[start..i]);
            start = i + 1;
        }
    }
    parts.push(&head[start..]);
    let mode = parts[0];
    if !MODES.contains(&mode) {
        return Err(format!("word for {project}: mode {} is not gated|fast", repr(mode)));
    }
    let mut clauses: Vec<(&str, Option<String>)> = Vec::new();
    for clause in &parts[1..] {
        let (name, value) = clause.split_once('=').unwrap_or((clause, ""));
        if clauses.iter().any(|(n, _)| *n == name) {
            return Err(format!("word for {project} repeats {name}"));
        }
        clauses.push((name, (!value.is_empty() && value != "none").then(|| value.to_string())));
    }
    let field = |n: &str| clauses.iter().find(|(c, _)| *c == n).and_then(|(_, v)| v.clone());
    let word = Word {
        mode: mode.to_string(),
        expires_at: field("expires_at"),
        set_by: field("set_by"),
        set_at: field("set_at"),
        because: (!because.is_empty()).then(|| because.to_string()),
    };
    if let Some(exp) = &word.expires_at {
        if parse_iso(exp).is_none() {
            return Err(format!("word for {project}: expires_at {} is no ISO8601 instant", repr(exp)));
        }
    }
    if word.mode == "fast" && word.expires_at.is_none() {
        return Err(format!("word for {project}: fast carries no expires_at"));
    }
    Ok(word)
}

pub fn make_word(project: &str, mode: &str, expires_at: Option<&str>, set_by: &str, set_at: &str, because: &str) -> String {
    format!("{project}={mode}:expires_at={}:set_by={set_by}:set_at={set_at}:because={because}", expires_at.unwrap_or("none"))
}

/// The fail-closed record: effective gated, with the reason.
pub fn closed(project: Option<&str>, why: &str) -> Map<String, Json> {
    let mut rec = base(project, Vec::new());
    rec.insert("error".into(), Json::from(why));
    rec
}

fn base(project: Option<&str>, carveouts: Vec<String>) -> Map<String, Json> {
    let Json::Object(rec) = json!({"project": project, "mode": "gated", "effective": "gated", "expires_at": null,
        "carveouts": carveouts, "source": "default", "set_by": null, "set_at": null, "because": null}) else { unreachable!() };
    rec
}

/// The one reader over the fleet settings product. With no `names`, the registry is not asked.
pub struct Reader<'a> {
    pub product: &'a Product,
    pub names: Option<Names<'a>>,
    pub now: f64,
}

impl Reader<'_> {
    /// The words `key` reads now. A key this release does not ship, a source other than the override or the default, an
    /// override file that does not read, or an override value the catalog refuses is an error, never the empty default.
    pub fn words(&self, key: &str) -> Result<Vec<String>, String> {
        let value = self.trusted(key)?;
        Ok(val::as_list(&value).map(|ws| ws.iter().map(val::str_py).collect()).unwrap_or_default())
    }

    fn trusted(&self, key: &str) -> Result<Value, String> {
        let Some((value, src)) = self.product.lookup_at(key, None, self.now) else {
            return Err(format!("{key} is not a settings key this release ships"));
        };
        if src != "override" && src != "default" {
            return Err(format!("{key}: {src}"));
        }
        if src == "default" {
            let (doc, why) = products::read_file(&self.product.own_path);
            if let Some(why) = why {
                return Err(format!("{key}: override file {why}"));
            }
            let held = doc.as_ref().and_then(|d| d.get(key));
            if let (Some(held), Some(entry)) = (held, self.product.cat.entry(key)) {
                if let Some(why) = catalog::value_error(key, held, entry, Some(&self.product.state_root)) {
                    return Err(format!("{key}: override refused: {why}"));
                }
            }
        }
        Ok(value)
    }

    fn number(&self, key: &str) -> Result<f64, String> {
        val::as_f64(&self.trusted(key)?).ok_or_else(|| format!("{key} is not a number"))
    }

    /// None when `project` may carry a mode word, else why not.
    pub fn known(&self, project: &str) -> Option<String> {
        if !is_name(project) {
            return Some(format!("{} is not a project name", repr(project)));
        }
        // Reads judge expiry and writes stamp the word, even without a registry.
        if !self.now.is_finite() {
            return Some("ship mode clock is not finite".into());
        }
        let names = self.names?;
        match names() {
            Err(why) => Some(format!("the project registry did not read ({why})")),
            Ok(names) if !names.contains(project) => Some(format!("{project} is not a registered project (fleet projects)")),
            Ok(_) => None,
        }
    }

    /// The carveout globs for `project`: its own words, else the default.
    pub fn carveouts(&self, project: &str) -> Result<Vec<String>, String> {
        let own: Vec<String> = self.words(CARVE_KEY)?.into_iter().filter(|w| project_of(w) == project)
            .map(|w| w.split_once('=').map(|(_, g)| g.to_string()).unwrap_or_default()).collect();
        let globs = if own.is_empty() { self.words(DEFAULT_CARVE_KEY)? } else { own };
        Ok(globs.into_iter().filter(|g| !g.trim().is_empty()).collect())
    }

    /// (rc, record): rc 0 for a trusted read, FAIL_RC with effective "gated" and an "error" for anything else.
    pub fn read(&self, project: &str) -> (i32, Map<String, Json>) {
        if let Some(why) = self.known(project) {
            return (FAIL_RC, closed(Some(project), &why));
        }
        match self.read_known(project) {
            Ok(Ok(rec)) => (0, rec),
            Ok(Err(why)) => (FAIL_RC, closed(Some(project), &why)),
            Err(why) => (FAIL_RC, closed(Some(project), &format!("ShipModeError: {why}"))),
        }
    }

    fn read_known(&self, project: &str) -> Result<Result<Map<String, Json>, String>, String> {
        let mine: Vec<String> = self.words(MODE_KEY)?.into_iter().filter(|w| project_of(w) == project).collect();
        if mine.len() > 1 {
            return Ok(Err(format!("{} mode words for {project}", mine.len())));
        }
        let mut rec = base(Some(project), self.carveouts(project)?);
        if let Some(word) = mine.first() {
            let w = parse_word(word)?;
            let mut effective = w.mode.clone();
            if effective == "fast" && w.expires_at.as_deref().and_then(parse_iso).is_some_and(|at| at <= self.now) {
                effective = "gated".into();
            }
            for (k, v) in [("mode", Some(w.mode)), ("expires_at", w.expires_at), ("set_by", w.set_by), ("set_at", w.set_at),
                           ("because", w.because), ("source", Some("override".into())), ("effective", Some(effective))] {
                rec.insert(k.into(), v.map_or(Json::Null, Json::from));
            }
        }
        Ok(Ok(rec))
    }
}

/// The record's one text line.
pub fn line(rec: &Map<String, Json>) -> String {
    let s = |k: &str| rec.get(k).and_then(Json::as_str);
    let mut out = format!("{}: {}", s("project").unwrap_or("None"), s("effective").unwrap_or("gated"));
    if let Some(err) = s("error") {
        return format!("{out} (fail closed: {err})");
    }
    if s("mode") != s("effective") {
        out += &format!(" (fast expired {})", s("expires_at").unwrap_or("None"));
    } else if let Some(at) = s("expires_at") {
        out += &format!(" until {at}");
    }
    out += &format!(" [{}]", s("source").unwrap_or("default"));
    if let Some(by) = s("set_by") {
        out += &format!(" set by {by} at {}: {}", s("set_at").unwrap_or("None"), s("because").unwrap_or("None"));
    }
    let globs: Vec<&str> = rec.get("carveouts").and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_str).collect();
    if !globs.is_empty() {
        out += &format!("; carveouts {}", globs.join(", "));
    }
    out
}

fn dumps(rec: Map<String, Json>) -> String {
    fleetd_infra::pyjson::dumps_value(&Json::Object(rec), None, true)
}

/// `set_mode`: write `project`'s word through the settings writer. Other projects' words ride through untouched; the
/// project's old word (or words) is replaced by exactly one. `admit(key)` is the caller's authority.
pub fn set_mode(reader: &Reader<'_>, project: &str, mode: &str, because: Option<&str>, hours: Option<f64>, who: Option<&str>,
                admit: &dyn Fn(&str) -> Result<(), String>) -> (i32, Vec<String>) {
    let head = "fleet ship mode set";
    let refused = |rc: i32, why: String| (rc, vec![format!("{head}: REFUSED; nothing written: {why}")]);
    if !MODES.contains(&mode) {
        return (2, vec![format!("{head}: mode must be gated or fast, not {}", repr(mode))]);
    }
    let because = because.unwrap_or("");
    if because.trim().is_empty() {
        return (2, vec![format!("{head}: say why with --because")]);
    }
    if mode == "gated" && hours.is_some() {
        return (2, vec![format!("{head}: --hours applies to fast only")]);
    }
    if let Some(why) = reader.known(project) {
        return refused(2, why);
    }
    let mut expires = None;
    if mode == "fast" {
        let hours = match hours.map_or_else(|| reader.number(HOURS_KEY), Ok) {
            Ok(h) => h,
            Err(why) => return refused(1, why),
        };
        let upper = FAST_HOURS_MAX;
        if !(hours.is_finite() && hours > 0.0 && hours <= upper) {
            return (2, vec![format!("{head}: --hours must be a positive number <= {}, not {}", upper as i64,
                                    val::repr_py(&Value::Float(hours)))]);
        }
        expires = Some(iso(reader.now + hours * 3600.0));
    }
    // `:` separates the word's clauses; a writer's name never carries one.
    let who = who.filter(|w| !w.is_empty()).unwrap_or("unknown").replace(':', "-");
    let because = because.split_whitespace().collect::<Vec<_>>().join(" ");
    let word = make_word(project, mode, expires.as_deref(), &who, &iso(reader.now), &because);
    if let Err(why) = parse_word(&word) {
        return refused(2, why);
    }
    let lock_dir = reader.product.own_path.parent().unwrap_or(&reader.product.state_root);
    let _ = std::fs::create_dir_all(lock_dir);
    let _held = match LockGuard::try_exclusive(&lock_dir.join(LOCK)) {
        Ok(held) => held,
        Err(e) => return refused(1, format!("another ship mode writer holds the lock: {e}")),
    };
    let mut kept: Vec<Value> = match reader.words(MODE_KEY) {
        Ok(words) => words.into_iter().filter(|w| project_of(w) != project).map(Value::Str).collect(),
        Err(why) => return refused(1, why),
    };
    kept.push(Value::Str(word));
    let why = format!("ship mode {project} {mode}: {because}");
    // A ship-mode word carries its own expiry, so its reason is not held to settings.temporary_words.
    let opts = SetOpts { because: &why, ends_elsewhere: true, ..SetOpts::default() };
    let said = |why: String| (1, vec![format!("fleet settings set: REFUSED; nothing written: {why}")]);
    let out = match reader.product.set_key(MODE_KEY, Value::Array(kept), &who, &opts, admit) {
        WriteResult::Wrote { rc: 0, mut out, err, .. } => { out.extend(err); out }
        WriteResult::Wrote { rc, mut out, err, .. } => { out.extend(err); return (rc as i32, out); }
        WriteResult::Unchanged(line) => vec![line],
        WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => return said(why),
        WriteResult::VersionConflict => return said("version conflict".into()),
        WriteResult::UnknownKey(key) => return said(format!("{key} is not a settings key")),
    };
    let until = expires.map_or_else(String::new, |at| format!(" until {at}"));
    let mut lines = vec![format!("{head}: {project} is {mode}{until}")];
    lines.extend(out.into_iter().map(|l| format!("  {l}")));
    (0, lines)
}

/// Each flag given, with its value when it takes one.
type Got<'a> = Vec<(&'a str, Option<&'a str>)>;

pub(super) fn flags<'a>(args: &'a [String], valued: &[&str], bare: &[&str]) -> Result<(Got<'a>, Vec<&'a str>), String> {
    let (mut got, mut pos): (Got<'a>, Vec<&str>) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let seen = got.iter().any(|(f, _)| *f == a);
        if valued.contains(&a) || bare.contains(&a) {
            if seen {
                return Err(format!("duplicate {a}"));
            }
            if valued.contains(&a) {
                let Some(v) = args.get(i + 1) else { return Err(format!("{a} wants a value")) };
                got.push((a, Some(v.as_str())));
                i += 2;
                continue;
            }
            got.push((a, None));
        } else if a.starts_with('-') {
            return Err(format!("unknown arg {}", repr(a)));
        } else {
            pos.push(a);
        }
        i += 1;
    }
    Ok((got, pos))
}

pub(super) fn flag<'a>(got: &[(&str, Option<&'a str>)], name: &str) -> Option<&'a str> {
    got.iter().find(|(f, _)| *f == name).and_then(|(_, v)| *v)
}

use fleetd_infra::argv::asks_help;

fn usage() -> Vec<String> {
    USAGE.split('\n').map(String::from).collect()
}

/// Whether `fleet ship ...` words write: only `ship mode set`, and not when it asks for help.
pub fn writes(words: &[String]) -> bool {
    words.len() >= 3 && words[..3] == ["ship", "mode", "set"] && !asks_help(&words[3..])
}

/// `fleet ship <args>` (the words after `ship`).
pub fn serve(args: &[String], reader: &Reader<'_>, who: Option<&str>, admit: &dyn Fn(&str) -> Result<(), String>) -> Answer {
    let answer = |lines: Vec<String>, notes: Vec<String>, rc: i32| Answer { lines, notes, rc };
    if args.first().map(String::as_str) != Some("mode") {
        if args.first().is_some_and(|a| a == "-h" || a == "--help") {
            return answer(usage(), Vec::new(), 0);
        }
        let mut notes = vec!["fleet ship: only `fleet ship mode` is a ship verb".to_string()];
        notes.extend(usage());
        return answer(Vec::new(), notes, 2);
    }
    let args = &args[1..];
    if asks_help(args) {
        return answer(usage(), Vec::new(), 0);
    }
    if args.first().map(String::as_str) == Some("set") {
        let parsed = flags(&args[1..], &["--project", "--hours", "--because"], &[]);
        let (got, pos) = match parsed {
            Ok((got, pos)) if pos.len() == 1 && flag(&got, "--project").is_some() => (got, pos),
            other => {
                let why = other.err().unwrap_or_else(|| "wants --project P and one of gated|fast".into());
                let mut notes = vec![format!("fleet ship mode set: {why}")];
                notes.extend(usage());
                return answer(Vec::new(), notes, 2);
            }
        };
        let hours = match flag(&got, "--hours") {
            None => None,
            Some(raw) => match raw.trim().parse::<f64>() {
                Ok(h) => Some(h),
                Err(_) => return answer(Vec::new(), vec![format!("fleet ship mode set: --hours {} is not a number", repr(raw))], 2),
            },
        };
        let project = flag(&got, "--project").unwrap_or("");
        let (rc, lines) = set_mode(reader, project, pos[0], flag(&got, "--because"), hours, who, admit);
        return if rc == 0 { answer(lines, Vec::new(), 0) } else { answer(Vec::new(), lines, rc) };
    }
    let as_json = args.iter().any(|a| a == "--json");
    let (project, why) = match flags(args, &["--project"], &["--json"]) {
        Ok((got, pos)) => match flag(&got, "--project") {
            Some(p) if pos.is_empty() => (Some(p), None),
            p => (p, Some("wants --project P".to_string())),
        },
        Err(why) => (None, Some(why)),
    };
    if let Some(why) = why {
        // A malformed read still answers gated, so a caller that parses the JSON it asked for never reads a mode out of a
        // usage error.
        if as_json {
            return answer(vec![dumps(closed(project, &why))], Vec::new(), FAIL_RC);
        }
        let mut notes = vec![format!("fleet ship mode: {why}")];
        notes.extend(usage());
        return answer(Vec::new(), notes, FAIL_RC);
    }
    let (rc, rec) = reader.read(project.unwrap_or(""));
    answer(vec![if as_json { dumps(rec) } else { line(&rec) }], Vec::new(), rc)
}

pub fn serve_caller(args: &[String], product: &Product, projection: &Path, authored: &Path, caller: Option<&Json>) -> Answer {
    let names = || registered_names(projection, authored);
    let reader = Reader { product, names: Some(&names), now: Product::now_secs() };
    let admit = caller_admit(product, caller);
    serve(args, &reader, caller.and_then(|c| c.get("name")).and_then(Json::as_str), &admit)
}

/// The proved `caller`'s authority over one key, as `fleet settings set` admits it: the key's catalog authority `write` capability, or `*`.
pub(super) fn caller_admit<'a>(product: &'a Product, caller: Option<&'a Json>) -> impl Fn(&str) -> Result<(), String> + 'a {
    let caps: Vec<&str> = caller.and_then(|c| c.get("capabilities")).and_then(Json::as_array)
        .map(|a| a.iter().filter_map(Json::as_str).collect()).unwrap_or_default();
    move |key: &str| -> Result<(), String> {
        let grant = product.cat.authority_of(key).and_then(|a| a.get("write")).and_then(|w| w.as_str()).unwrap_or("");
        if grant.is_empty() || caps.iter().any(|c| *c == "*" || *c == grant) {
            return Ok(());
        }
        Err(format!("{key} needs the {grant} grant (its catalog entry's authority)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_parses_with_colons_in_because_and_bad_words_are_refused() {
        let w = make_word("alpha", "fast", Some("2026-11-20T00:00:00Z"), "seat-a", "2026-11-19T22:00:00Z", "owner said: go: now");
        let parsed = parse_word(&w).unwrap();
        assert_eq!((parsed.mode.as_str(), parsed.set_by.as_deref(), parsed.because.as_deref()),
                   ("fast", Some("seat-a"), Some("owner said: go: now")));
        for bad in ["no-equals", "=fast", "alpha=turbo:expires_at=none", "alpha=fast:expires_at=none",
                    "alpha=gated:set_by=a:set_by=b", "alpha=fast:expires_at=tomorrow"] {
            assert!(parse_word(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn non_finite_clock_neither_trusts_nor_replaces_a_fast_override() {
        let dir = std::env::temp_dir().join(format!("ship-mode-clock-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let expiry = "2026-11-20T00:00:00Z";
        let word = make_word("alpha", "fast", Some(expiry), "seat-a", "2026-11-19T22:00:00Z", "test");
        let config = dir.join(products::CONFIG);
        let original = json!({ MODE_KEY: [word] }).to_string();
        std::fs::write(&config, &original).unwrap();
        let product = Product::fleet(&dir, None, catalog::Catalog::shipped_fleet());
        let reader = |now| Reader { product: &product, names: None, now };
        let end = parse_iso(expiry).unwrap();
        for (now, expected) in [(end - 1.0, "fast"), (end, "gated")] {
            let (rc, rec) = reader(now).read("alpha");
            assert_eq!(rc, 0, "{rec:?}");
            assert_eq!(rec["effective"], expected);
        }
        for now in [f64::NAN, f64::NEG_INFINITY, f64::INFINITY] {
            let (rc, rec) = reader(now).read("alpha");
            assert_eq!(rc, FAIL_RC, "{now}: {rec:?}");
            assert_eq!(rec["effective"], "gated");
            assert!(rec["error"].as_str().unwrap().contains("clock"));
            let (rc, lines) = set_mode(&reader(now), "alpha", "fast", Some("extend"), Some(1.0), None, &|_| Ok(()));
            assert_eq!(rc, FAIL_RC, "{lines:?}");
            assert!(lines[0].contains("clock"));
            assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_set_writes() {
        let w = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(writes(&w(&["ship", "mode", "set", "--project", "a", "fast", "--because", "b"])));
        for words in [&["ship", "mode", "--project", "a", "--json"][..], &["ship", "mode", "set", "--help"], &["ship"]] {
            assert!(!writes(&w(words)), "{words:?}");
        }
    }

    #[test]
    fn names_follow_shipmode_pattern() {
        assert!(is_name("fleet-worker_2.x"));
        for bad in ["", "-a", ".a", "a/b", "../x", &"a".repeat(129)] {
            assert!(!is_name(bad), "{bad}");
        }
    }
}
