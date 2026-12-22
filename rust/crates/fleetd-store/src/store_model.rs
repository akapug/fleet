//! Typed store data model, flat YAML frontmatter parser/serializer, widest-first root merge,
//! CAS writer (fleetd-infra directory fence + durable replace), and `fleet note` store.

use crate::store_jit::FileSig;
use crate::time;
use fleetd_infra::crypto;
use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::wait::Waiter;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The 6 type directories a fleet store root nests (`adopted` roots are flat).
pub const SCAN_SUBDIRS: [&str; 6] = [
    "premises",
    "heuristics",
    "lexicon",
    "references",
    "priors",
    "constraints",
];

/// The 7 store entry types in canonical resolution order (bare gate ids resolve typed-first).
pub const TYPE_ORDER: [&str; 7] = [
    "prior",
    "heuristic",
    "reference",
    "lexicon",
    "constraint",
    "capability",
    "episodic",
];

/// Named default confidence of a row that states none.
pub const CONFIDENCE_DEFAULT: f64 = 0.85;

pub const STATUS_LIVE: &str = "live";
pub const STATUS_PROVISIONAL: &str = "provisional";
pub const STATUS_CANDIDATE: &str = "candidate";
pub const STATUS_RETIRED: &str = "retired";
pub const STATUS_RETRACTED: &str = "retracted";
pub const STATUS_DELETE_ELIGIBLE: &str = "delete_eligible";
pub const STATUS_SUPERSEDED: &str = "superseded";
pub const STATUS_REJECTED: &str = "rejected";

/// Built-in English generic keywords that alone cannot trigger a specific probe hit.
pub const ENGLISH_GENERIC_KEYWORDS: [&str; 174] = [
    "a",
    "about",
    "across",
    "add",
    "after",
    "again",
    "against",
    "agent",
    "all",
    "also",
    "although",
    "am",
    "an",
    "and",
    "another",
    "any",
    "anything",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "between",
    "both",
    "build",
    "but",
    "by",
    "can",
    "cannot",
    "change",
    "code",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "done",
    "down",
    "during",
    "each",
    "else",
    "even",
    "every",
    "everything",
    "few",
    "file",
    "fix",
    "for",
    "from",
    "get",
    "go",
    "had",
    "has",
    "have",
    "he",
    "her",
    "here",
    "hers",
    "him",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "just",
    "least",
    "less",
    "let",
    "make",
    "many",
    "may",
    "me",
    "might",
    "mine",
    "more",
    "most",
    "much",
    "must",
    "my",
    "myself",
    "never",
    "new",
    "no",
    "none",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "only",
    "onto",
    "or",
    "other",
    "ought",
    "our",
    "ours",
    "out",
    "over",
    "own",
    "per",
    "run",
    "same",
    "set",
    "shall",
    "she",
    "should",
    "since",
    "so",
    "some",
    "someone",
    "something",
    "still",
    "such",
    "task",
    "test",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "then",
    "there",
    "these",
    "they",
    "thing",
    "things",
    "this",
    "those",
    "though",
    "through",
    "to",
    "too",
    "under",
    "unless",
    "until",
    "up",
    "upon",
    "us",
    "use",
    "very",
    "via",
    "was",
    "way",
    "we",
    "were",
    "what",
    "when",
    "where",
    "whether",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "within",
    "without",
    "work",
    "would",
    "yet",
    "you",
    "your",
    "yours",
];

const HEURISTIC_EXTRA: [&str; 5] = ["move", "apply", "domain", "heuristic", "strategy"];

/// Canonical typed store entry across all 7 types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreEntry {
    pub entry_type: String,
    pub id: String,
    pub slug: String,
    pub legacy: bool,
    pub term_scope: String,
    pub status: String,
    pub statement: String,
    pub moves: String,
    pub gloss: String,
    pub keywords: String,
    pub alias_triggers: String,
    pub canonical: String,
    pub gates: String,
    pub gate_probes: String,
    pub confidence: f64,
    pub load_class: String,
    pub pin: bool,
    pub project: String,
    pub scope: String,
    pub source_root: String,
    pub path: PathBuf,
    pub valid_until: String,
    pub stated_ts: String,
    pub last_updated: String,
    pub evidence: Vec<String>,
    pub superseded_by: String,
    pub retracted_reason: String,
    pub owner_said: String,
    pub body: String,
    // CLI projection fields from the same parse as the ranked entry. Not part of typed JSON.
    #[serde(skip)]
    pub(crate) display: ResolveDisplay,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResolveDisplay {
    pub lexicon_kind: String,
    pub reference_url: String,
    pub retracted_ts: String,
    pub retracted_by: String,
    pub domain: String,
    pub source: String,
    pub supersedes: String,
    pub replaced_by: String,
    pub xrev_by: String,
    pub xrev_ts: String,
    pub retired_why: String,
    pub pending_revision_statement: String,
    pub pending_revision_ts: String,
    pub pending_revision_by: String,
}

fn cap_sum<const N: usize>(fields: [&String; N]) -> usize {
    fields.into_iter().map(String::capacity).sum()
}

impl ResolveDisplay {
    pub(crate) fn heap_bytes(&self) -> usize {
        cap_sum([
            &self.lexicon_kind,
            &self.reference_url,
            &self.retracted_ts,
            &self.retracted_by,
            &self.domain,
            &self.source,
            &self.supersedes,
            &self.replaced_by,
            &self.xrev_by,
            &self.xrev_ts,
            &self.retired_why,
            &self.pending_revision_statement,
            &self.pending_revision_ts,
            &self.pending_revision_by,
        ])
    }
}

impl StoreEntry {
    /// Approximate heap bytes owned by this entry's strings, path, and evidence list.
    pub fn heap_bytes(&self) -> usize {
        cap_sum([
            &self.entry_type,
            &self.id,
            &self.slug,
            &self.term_scope,
            &self.status,
            &self.statement,
            &self.moves,
            &self.gloss,
            &self.keywords,
            &self.alias_triggers,
            &self.canonical,
            &self.gates,
            &self.gate_probes,
            &self.load_class,
            &self.project,
            &self.scope,
            &self.source_root,
            &self.valid_until,
            &self.stated_ts,
            &self.last_updated,
            &self.superseded_by,
            &self.retracted_reason,
            &self.owner_said,
            &self.body,
        ]) + self.path.as_os_str().len()
            + self.evidence.capacity() * std::mem::size_of::<String>()
            + self.evidence.iter().map(String::capacity).sum::<usize>()
            + self.display.heap_bytes()
    }

    fn explicit_project(&self) -> Option<&str> {
        let own = self.project.trim();
        if !own.is_empty() {
            return Some(own);
        }
        self.scope
            .strip_prefix("project:")
            .filter(|p| !p.is_empty())
    }

    /// Whether this entry may be injected into `project` (respecting `scope_fence`).
    pub fn injects_into(&self, project: Option<&str>, scope_fence: bool) -> bool {
        if !scope_fence {
            return true;
        }
        let owner = self.project_owner();
        owner == "*" || project == Some(owner)
    }

    /// Authored owner wins over storage location. `*` is the every-project sentinel.
    pub fn project_owner(&self) -> &str {
        if let Some(own) = self.explicit_project() {
            return own;
        }
        if self.entry_type != "lexicon"
            && !matches!(self.source_root.as_str(), "adopted" | "culture")
            && crate::store_scope::names_fleet_artifact(&format!(
                "{} {}",
                self.statement, self.moves
            ))
        {
            return "fleet";
        }
        "*"
    }

    /// The record's own `source` field (the owner's words it was stated from, or where it was adopted).
    pub fn source(&self) -> &str {
        &self.display.source
    }

    /// Compact one-line summary for whisper/inject rendering.
    pub fn whisper_line(&self) -> String {
        let text = [self.gloss.as_str(), self.statement.as_str(), self.moves.as_str()]
            .into_iter()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or("");
        format!("[{}:{}] {text}", self.entry_type, self.id)
    }

    /// Canonical subdirectory name for this entry type.
    pub fn subdir(&self) -> &'static str {
        subdir_for_type(&self.entry_type)
    }

    pub(crate) fn scope_label(&self) -> String {
        self.explicit_project()
            .map(str::to_string)
            .unwrap_or_else(|| format!("{} (derived)", self.project_owner()))
    }

    pub(crate) fn entry_class(&self) -> &str {
        if self.entry_type == "prior" && self.confidence >= 1.0 {
            "certain"
        } else {
            self.entry_type.as_str()
        }
    }

    /// Canonical filename for this entry (`<prefix>-<slug>.md`).
    pub fn filename(&self) -> String {
        let prefix = match self.entry_type.as_str() {
            "prior" => "prior",
            "heuristic" => "heuristic",
            "reference" => "ref",
            "lexicon" => "lex",
            "constraint" => "cons",
            "capability" => "cap",
            "episodic" => "ep",
            _ => "prior",
        };
        format!("{prefix}-{}.md", slug(&self.id))
    }
}

pub fn subdir_for_type(entry_type: &str) -> &'static str {
    match entry_type {
        "prior" => "premises",
        "heuristic" => "heuristics",
        "reference" => "references",
        "lexicon" => "lexicon",
        "constraint" => "constraints",
        "capability" => "priors",
        "episodic" => "premises",
        _ => "premises",
    }
}

pub fn valid_type(entry_type: &str) -> bool {
    TYPE_ORDER.contains(&entry_type)
}

/// Normalize an identifier into a lowercase hyphenated slug.
pub fn slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for c in raw.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Generic-word sets for probe specificity filtering.
pub struct Generic {
    plain: HashSet<String>,
    heuristic: HashSet<String>,
}

impl Generic {
    pub fn new(host_words: &[String]) -> Self {
        let mut plain: HashSet<String> = ENGLISH_GENERIC_KEYWORDS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        plain.extend(host_words.iter().map(|w| w.to_lowercase()));
        let mut heuristic = plain.clone();
        heuristic.extend(HEURISTIC_EXTRA.iter().map(|s| (*s).to_string()));
        Self { plain, heuristic }
    }

    pub fn of(&self, heuristic: bool) -> &HashSet<String> {
        if heuristic {
            &self.heuristic
        } else {
            &self.plain
        }
    }
}

/// Read `<state_root>/local-names.json` -> `generic-keywords` array, failing closed on I/O, symlink, or corrupt JSON.
/// Genuine absence (`NotFound`) or a valid file without `"generic-keywords"` returns `Ok(Vec::new())`.
pub(crate) fn read_host_generic_words(state_root: &Path) -> Result<Vec<String>, WriteError> {
    let path = state_root.join("local-names.json");
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(WriteError::Io(format!("read {}: {e}", path.display()))),
    };
    let doc = serde_json::from_slice::<Value>(&bytes)
        .map_err(|e| WriteError::Io(format!("corrupt {}: {e}", path.display())))?;
    let Some(raw) = doc.get("generic-keywords") else {
        return Ok(Vec::new());
    };
    let Some(arr) = raw.as_array() else {
        return Err(WriteError::Io(format!(
            "corrupt {}: generic-keywords must be an array of non-empty strings",
            path.display()
        )));
    };
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        match v.as_str().map(str::trim) {
            Some(s) if !s.is_empty() => out.push(s.to_string()),
            _ => {
                return Err(WriteError::Io(format!(
                    "corrupt {}: generic-keywords must be an array of non-empty strings",
                    path.display()
                )));
            }
        }
    }
    Ok(out)
}

/// Read `<state_root>/local-names.json` -> `generic-keywords` array.
pub fn host_generic_words(state_root: &Path) -> Vec<String> {
    read_host_generic_words(state_root).unwrap_or_default()
}

/// Lowercased word-probe cells of a keyword CSV, excluding declaring cells (`route:`, `notice:`, `answer:`).
pub fn cells(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|k| k.trim().to_lowercase())
        .filter(|c| !c.is_empty() && !c.starts_with("route:") && !c.starts_with("notice:") && !c.starts_with("answer:"))
        .collect()
}

pub const SALAD_MIN_WORDS: usize = 4;

pub fn unfuse_keywords(raw: &str, generic: &HashSet<String>) -> Option<String> {
    let kw = raw.trim();
    if kw.contains(',') || kw.split_whitespace().count() < SALAD_MIN_WORDS {
        return None;
    }
    if kw.contains(" + ") || kw.chars().any(|c| ".;&|{}<>\"()".contains(c)) {
        return None;
    }
    let mut seen = HashSet::new();
    let toks: Vec<&str> = kw
        .split_whitespace()
        .filter(|t| {
            let low = t.to_lowercase();
            !generic.contains(&low) && seen.insert(low)
        })
        .collect();
    (!toks.is_empty()).then(|| toks.join(","))
}

pub fn answers(keywords: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in keywords.split(',') {
        let low = raw.trim().to_lowercase();
        if let Some(rest) = low.strip_prefix("answer:") {
            let marker = rest.trim().to_ascii_uppercase();
            if !marker.is_empty() && !out.contains(&marker) {
                out.push(marker);
            }
        }
    }
    out
}

/// Extract `route:` and `notice:` cells from a keyword CSV.
pub fn routes(keywords: &str) -> BTreeSet<String> {
    let low = keywords.to_lowercase();
    if !low.contains("route:") && !low.contains("notice:") {
        return BTreeSet::new();
    }
    keywords
        .split(',')
        .filter_map(|cell| {
            let c = cell.trim().to_lowercase();
            if let Some(route) = c.strip_prefix("route:") {
                if route.is_empty() {
                    return None;
                }
                return Some(if route.starts_with("act.") {
                    act_route(route)
                } else {
                    route.to_string()
                });
            }
            if let Some(kind) = c.strip_prefix("notice:") {
                return (!kind.is_empty()).then(|| format!("arrival.{kind}"));
            }
            None
        })
        .collect()
}

pub fn act_route(route: &str) -> String {
    let low = route.trim().to_lowercase();
    if let Some(tail) = low.strip_prefix("act.fab.") {
        let verb = tail.split('.').next().unwrap_or("");
        if verb.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && verb
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return format!("act.fleet.{tail}");
        }
    }
    low
}

pub fn gate_ids(gates: &str) -> Vec<&str> {
    gates
        .split(',')
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .collect()
}

/// `type:id` names its type when the head is a known store type (`premise` aliases `prior`).
pub fn split_gate(gid: &str) -> (Option<&'static str>, String) {
    if let Some((head, rest)) = gid.trim().split_once(':').filter(|(_, r)| !r.is_empty()) {
        let low = head.trim().to_lowercase();
        let key = if low == "premise" { "prior" } else { low.as_str() };
        if let Some(known) = TYPE_ORDER.into_iter().find(|x| *x == key) {
            return (Some(known), slug(rest));
        }
    }
    (None, slug(gid))
}

/// Parse timestamp recency for tie-breaking (epoch seconds, or 0.0 if absent/invalid).
pub fn recency(stamp: &str) -> f64 {
    let stamp = stamp.trim();
    if stamp.is_empty() { 0.0 } else { time::iso_epoch(stamp).unwrap_or(0.0) }
}

fn is_expired_until(until: &str, now: f64) -> bool {
    let until = until.trim();
    !until.is_empty() && time::iso_epoch(until).is_some_and(|ts| now >= ts)
}

/// Whether an entry's `valid_until` has passed at `now`.
pub fn expired(entry: &StoreEntry, now: f64) -> bool {
    is_expired_until(&entry.valid_until, now)
}

/// One physical store root, ordered widest-first:
/// `culture -> adopted -> fleet-global -> adopted-project -> project:<P>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StoreRoot {
    pub name: &'static str,
    pub scope: String,
    pub dir: PathBuf,
}

impl StoreRoot {
    fn new(name: &'static str, scope: impl Into<String>, dir: PathBuf) -> Self {
        Self { name, scope: scope.into(), dir }
    }

    /// The directories walked for this root (`adopted` roots are flat; fleet roots nest `SCAN_SUBDIRS`).
    pub fn dirs(&self) -> Vec<PathBuf> {
        if matches!(self.name, "adopted" | "adopted-project") {
            vec![self.dir.clone()]
        } else {
            SCAN_SUBDIRS.iter().map(|s| self.dir.join(s)).collect()
        }
    }
}

/// A discovered markdown file inside a store root with its stat signature.
#[derive(Clone, Debug)]
pub struct ScopedFile {
    pub root_idx: usize,
    pub sig: FileSig,
}

/// Build the widest-first root list for `(state_root, project)`:
/// `culture -> adopted -> fleet-global -> adopted-project -> project:<P>`.
pub fn scoped_roots(state_root: &Path, environ: &BTreeMap<String, String>, project: Option<&str>) -> Vec<StoreRoot> {
    scoped_roots_in_release(state_root, environ, project, None)
}

pub fn scoped_roots_in_release(state_root: &Path, environ: &BTreeMap<String, String>, project: Option<&str>, release_root: Option<&Path>) -> Vec<StoreRoot> {
    let mut roots = Vec::new();
    // 1. Culture shipped store (if configured via settings.json `fleet.culture` or `<state_root>/culture/store`).
    if let Some(culture_dir) = resolve_culture_store_dir(state_root, release_root) {
        roots.push(StoreRoot::new("culture", "global", culture_dir));
    }
    // 2. Adopted memory dir (`<state_root>/adopted` or the caller env's `FLEET_ADOPTED_DIR`).
    let adopted = environ
        .get("FLEET_ADOPTED_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| state_root.join("adopted"));
    if adopted.is_dir() {
        roots.push(StoreRoot::new("adopted", "global", adopted));
    }
    // 3. Fleet-global root (the state_root itself).
    roots.push(StoreRoot::new("fleet-global", "global", state_root.to_path_buf()));
    // 4. Project roots (if project is specified).
    if let Some(proj) = project {
        roots.extend(project_roots(state_root, proj));
    }
    roots
}

/// Project-specific store roots appended after the shared global roots by [`scoped_roots`].
/// Separating them lets callers sweeping all registered projects resolve the shared roots once per
/// round instead of once per project.
pub fn project_roots(state_root: &Path, project: &str) -> Vec<StoreRoot> {
    let mut roots = Vec::new();
    if crate::store_scope::valid_project(project) {
        let scope = format!("project:{project}");
        if let Some(fleet_home) = state_root.parent() {
            let proj_adopted = fleet_home.join(project).join("adopted");
            if proj_adopted.is_dir() {
                roots.push(StoreRoot::new("adopted-project", scope.clone(), proj_adopted));
            }
            roots.push(StoreRoot::new("project", scope, fleet_home.join(project)));
        }
    }
    roots
}

fn resolve_culture_store_dir(state_root: &Path, release_root: Option<&Path>) -> Option<PathBuf> {
    let doc = crate::settings::products::read_file_shared(&state_root.join("settings.json")).0;
    let name = crate::settings::catalog::select_culture_name(
        doc.as_deref().and_then(|d| d.get("fleet.culture")).and_then(crate::settings::val::Value::as_str),
    );
    if let Some(s) = crate::settings::products::resolve_culture_part(state_root, name, "store", release_root).filter(|p| p.is_dir()) {
        return Some(s);
    }
    let fallback = state_root.join("culture").join("store");
    fallback.is_dir().then_some(fallback)
}

/// One store input the walk could not read: the path and why. Absence is not unread — a root
/// that legitimately lacks a subdir is skipped silently; only an input that EXISTS and would not
/// open is reported, because a verdict over it would read as "nothing there".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadInput {
    pub path: PathBuf,
    pub why: String,
}

impl UnreadInput {
    fn new(path: impl Into<PathBuf>, why: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            why: why.into(),
        }
    }

    /// `path (why)`: the one rendering every verdict uses to name an input it did not read.
    pub fn named(&self) -> String {
        format!("{} ({})", self.path.display(), self.why)
    }
}

#[doc(hidden)]
#[path = "root_walk_oracle_tests.rs"]
pub mod root_walk_oracle;

const ROOT_WALK_CACHE_MAX: usize = 256;
const ROOT_WALK_DERIVATIONS_MAX: usize = 512;

#[derive(Default)]
struct DerivationCounts {
    clock: u64,
    map: BTreeMap<Vec<PathBuf>, (u64, u64)>,
}

fn walk_derivations() -> &'static Mutex<DerivationCounts> {
    static DERIVATIONS: OnceLock<Mutex<DerivationCounts>> = OnceLock::new();
    DERIVATIONS.get_or_init(|| Mutex::new(DerivationCounts::default()))
}

fn record_walk_derivation(dirs: Vec<PathBuf>) {
    let mut guard = walk_derivations()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tick = guard.clock.wrapping_add(1);
    guard.clock = tick;
    if guard.map.len() >= ROOT_WALK_DERIVATIONS_MAX && !guard.map.contains_key(&dirs) {
        let drop_n = (ROOT_WALK_DERIVATIONS_MAX / 4).max(1);
        let mut by_age: Vec<(u64, Vec<PathBuf>)> = guard
            .map
            .iter()
            .map(|(k, &(_, u))| (u, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(u, _)| *u);
        for (_, old_key) in by_age.into_iter().take(drop_n) {
            guard.map.remove(&old_key);
        }
    }
    let entry = guard.map.entry(dirs).or_insert((0, tick));
    entry.0 = entry.0.saturating_add(1);
    entry.1 = tick;
}

fn root_walk_state() -> &'static Mutex<RootWalkState> {
    static WALKS: OnceLock<Mutex<RootWalkState>> = OnceLock::new();
    WALKS.get_or_init(|| Mutex::new(RootWalkState::new()))
}

/// Non-blocking heap census reading for the bounded per-root store walk cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![fleetd_infra::heap::Reading::new(
        "store.model.root_walks",
        "store_model.rs:WALKS",
        "ROOT_WALK_CACHE_MAX",
    )
    .bound(ROOT_WALK_CACHE_MAX)
    .read(root_walk_state(), |r, state| r.entries(state.entries.len()))]
}

struct RootWalk {
    /// Which of the key's directories existed at walk time; a dir appearing or vanishing re-walks.
    present: BTreeSet<PathBuf>,
    /// The directories holding live kernel watches this entry vouches under.
    watched: BTreeSet<PathBuf>,
    files: Vec<FileSig>,
    unread: Vec<UnreadInput>,
    last_used: u64,
}

#[derive(Default)]
struct RootWalkState {
    waiter: Option<Waiter>,
    clock: u64,
    entries: HashMap<Vec<PathBuf>, RootWalk>,
    /// watched path -> the root dir-sets it vouches for.
    watchers: HashMap<PathBuf, HashSet<Vec<PathBuf>>>,
}

impl RootWalkState {
    fn new() -> Self {
        Self {
            waiter: Waiter::new(64 * 1024).ok(),
            ..Self::default()
        }
    }

    fn prune_empty_watchers(&mut self) {
        let mut empty = Vec::new();
        self.watchers.retain(|dir, set| {
            if set.is_empty() {
                empty.push(dir.clone());
                false
            } else {
                true
            }
        });
        if let Some(waiter) = self.waiter.as_mut() {
            for dir in empty {
                waiter.unwatch_dir(&dir);
            }
        }
    }

    /// Drop every cached root a kernel signal touches.
    fn drain(&mut self) {
        let Some(waiter) = self.waiter.as_mut() else {
            return;
        };
        let Ok(signals) = waiter.wait(Some(Duration::ZERO)) else {
            return;
        };
        for signal in signals {
            match signal {
                fleetd_infra::wait::Signal::Overflow => {
                    let dirs: Vec<PathBuf> = self.watchers.keys().cloned().collect();
                    self.entries.clear();
                    self.watchers.clear();
                    if let Some(w) = self.waiter.as_mut() {
                        for dir in dirs {
                            w.unwatch_dir(&dir);
                        }
                    }
                }
                fleetd_infra::wait::Signal::Dir { dir, .. } => {
                    let Some(keys) = self.watchers.get(&dir) else {
                        continue;
                    };
                    let keys: Vec<Vec<PathBuf>> = keys.iter().cloned().collect();
                    for key in keys {
                        self.drop_root(&key);
                    }
                }
                _ => {}
            }
        }
    }

    fn drop_root(&mut self, key: &[PathBuf]) {
        self.entries.remove(key);
        for set in self.watchers.values_mut() {
            set.remove(key);
        }
        self.prune_empty_watchers();
    }

    /// The cached walk for `dirs` while it still vouches: same present-directory set and every
    /// watch it was armed under still live. `None` means derive again.
    fn cached(
        &mut self,
        dirs: &[PathBuf],
        present: &BTreeSet<PathBuf>,
    ) -> Option<(Vec<FileSig>, Vec<UnreadInput>)> {
        let tick = self.clock.wrapping_add(1);
        self.clock = tick;
        let waiter = self.waiter.as_ref()?;
        let entry = self.entries.get_mut(dirs)?;
        if entry.present != *present {
            return None;
        }
        if !entry.watched.iter().all(|d| waiter.watching(d)) {
            return None;
        }
        entry.last_used = tick;
        Some((entry.files.clone(), entry.unread.clone()))
    }

    /// Arm a kernel watch on every present directory and record the mapping that lets [`Self::drain`]
    /// find this root on the next event. Returns false when any present dir cannot be watched (or
    /// inotify is unavailable): the root then walks every call, as an unwatched root must.
    fn arm(&mut self, key: &[PathBuf], present: &BTreeSet<PathBuf>) -> bool {
        if self.waiter.is_none() {
            return false;
        }
        // Refresh the key's watcher bookkeeping first: a changed present-set leaves stale paths.
        for set in self.watchers.values_mut() {
            set.remove(key);
        }
        self.prune_empty_watchers();
        for dir in present {
            let watched_ok = self
                .waiter
                .as_mut()
                .is_some_and(|w| w.watch_dir(dir).is_ok());
            if !watched_ok {
                for set in self.watchers.values_mut() {
                    set.remove(key);
                }
                self.prune_empty_watchers();
                return false;
            }
            self.watchers
                .entry(dir.clone())
                .or_default()
                .insert(key.to_vec());
        }
        true
    }

    /// Store a fresh walk under the watches `arm` just placed.
    fn store(
        &mut self,
        dirs: Vec<PathBuf>,
        present: BTreeSet<PathBuf>,
        watched: BTreeSet<PathBuf>,
        files: Vec<FileSig>,
        unread: Vec<UnreadInput>,
    ) {
        record_walk_derivation(dirs.clone());
        if self.entries.len() >= ROOT_WALK_CACHE_MAX && !self.entries.contains_key(&dirs) {
            let drop_n = (ROOT_WALK_CACHE_MAX / 4).max(1);
            let mut by_age: Vec<(u64, Vec<PathBuf>)> = self
                .entries
                .iter()
                .map(|(k, v)| (v.last_used, k.clone()))
                .collect();
            by_age.sort_unstable_by_key(|(u, _)| *u);
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                self.drop_root(&old_key);
            }
        }
        let tick = self.clock.wrapping_add(1);
        self.clock = tick;
        self.entries.insert(
            dirs,
            RootWalk {
                present,
                watched,
                files,
                unread,
                last_used: tick,
            },
        );
    }
}

fn walk_root(root: &StoreRoot) -> (Vec<FileSig>, Vec<UnreadInput>) {
    // Non-adopted roots only look under `SCAN_SUBDIRS` of `root.dir`; if `root.dir` itself does
    // not exist, none of its subdirs can exist and `walk_dirs` would return empty with zero unread.
    if !matches!(root.name, "adopted" | "adopted-project") {
        if let Err(e) = fs::metadata(&root.dir) {
            if e.kind() == std::io::ErrorKind::NotFound {
                return (Vec::new(), Vec::new());
            }
        }
    }
    let dirs = root.dirs();
    let mut present = BTreeSet::new();
    let mut any_non_notfound = false;
    for d in &dirs {
        match fs::metadata(d) {
            Ok(m) if m.is_dir() => {
                present.insert(d.clone());
                any_non_notfound = true;
            }
            Ok(_) => {
                // Exists as a non-directory: let `walk_dirs` record the unread error.
                any_non_notfound = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                // Permission or other metadata error: let `walk_dirs` record the unread error.
                any_non_notfound = true;
            }
        }
    }
    if !any_non_notfound {
        // Every scanned subdir is absent (`NotFound`): do not occupy a slot in `WALKS`, which
        // otherwise lets ~280 empty registered project roots evict the shared global roots past
        // `ROOT_WALK_CACHE_MAX` (256) on every door-index round.
        return (Vec::new(), Vec::new());
    }
    enum Plan {
        Hit(Vec<FileSig>, Vec<UnreadInput>),
        Walk { armed: bool },
    }
    let plan = {
        let mut state = root_walk_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.drain();
        match state.cached(&dirs, &present) {
            Some((files, unread)) => Plan::Hit(files, unread),
            None => Plan::Walk {
                armed: state.arm(&dirs, &present),
            },
        }
    };
    match plan {
        Plan::Hit(files, unread) => (files, unread),
        Plan::Walk { armed } => {
            let (files, unread) = walk_dirs(&dirs);
            if armed {
                let watched: BTreeSet<PathBuf> = present.clone();
                root_walk_state()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .store(dirs, present, watched, files.clone(), unread.clone());
            }
            (files, unread)
        }
    }
}

/// The raw directory walk behind [`walk_root`]: every `.md` file's `FileSig` and every input that
/// existed but would not read, in `dirs` order.
fn walk_dirs(dirs: &[PathBuf]) -> (Vec<FileSig>, Vec<UnreadInput>) {
    let mut out = Vec::new();
    let mut unread = Vec::new();
    for dir in dirs {
        let rd = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                unread.push(UnreadInput::new(dir, e.to_string()));
                continue;
            }
        };
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for item in rd {
            let entry = match item {
                Ok(entry) => entry,
                Err(e) => {
                    unread.push(UnreadInput::new(dir, e.to_string()));
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".md")
                && !name.starts_with('.')
                && name != "README.md"
                && name != "MEMORY.md"
            {
                entries.push((name, entry.path()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, path) in entries {
            match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => out.push(FileSig::of(path, &meta)),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => unread.push(UnreadInput::new(&path, e.to_string())),
            }
        }
    }
    (out, unread)
}

/// Walk all `.md` files across `roots` in deterministic sorted order, collecting `FileSig` per file
/// and every input that existed but would not read. A missing dir or file is absence, not unread.
pub fn scoped_walk(roots: &[StoreRoot]) -> (Vec<ScopedFile>, Vec<UnreadInput>) {
    let mut out = Vec::new();
    let mut unread = Vec::new();
    for (root_idx, root) in roots.iter().enumerate() {
        let (files, un) = walk_root(root);
        out.extend(files.into_iter().map(|sig| ScopedFile { root_idx, sig }));
        unread.extend(un);
    }
    (out, unread)
}

/// Walk all `.md` files across `roots` in deterministic sorted order, collecting `FileSig` per file.
/// A caller that must tell a real zero from an unexamined one takes [`scoped_walk`] instead.
pub fn scoped_files(roots: &[StoreRoot]) -> Vec<ScopedFile> {
    scoped_walk(roots).0
}

/// Parse flat YAML frontmatter (`key: value` lines between the first two `---` fences,
/// allowing nested `metadata:` indentation) and return `(fields, body)`.
pub fn parse_frontmatter(text: &str) -> (HashMap<String, String>, String) {
    let mut fields: HashMap<String, String> = HashMap::new();
    // Key order, so a wrapped scalar's continuation lines join the field they belong to.
    let mut fields_order: Vec<String> = Vec::new();
    let mut lines = text.lines();
    let mut in_fm = false;
    let mut body_lines: Vec<&str> = Vec::new();
    let mut saw_close = false;
    for line in &mut lines {
        if line.trim() == "---" {
            if !in_fm && !saw_close {
                in_fm = true;
                continue;
            }
            if in_fm {
                saw_close = true;
                break;
            }
        }
        if !in_fm {
            continue;
        }
        let rest = line.trim_start();
        if rest.is_empty() || rest.starts_with('#') {
            continue;
        }
        let key_end = rest
            .char_indices()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let is_key = rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && rest[key_end..].starts_with(':');
        if !is_key {
            // A continuation of the previous scalar (a wrapped quote inside `statement:` or `source:`), not a
            // new key: keep it, joined, so the record's own text is not cut at its first line.
            if let Some(last) = fields_order.last().cloned() {
                if let Some(prev) = fields.remove(&last) {
                    fields.insert(last, format!("{} {}", prev.trim_end(), rest.trim()));
                }
            }
            continue;
        }
        let key = rest[..key_end].to_ascii_lowercase();
        let raw_val = rest[key_end + 1..].trim();
        if key == "metadata" && raw_val.is_empty() {
            continue;
        }
        let val = unquote_yaml_scalar(raw_val);
        if !fields.contains_key(&key) {
            fields_order.push(key.clone());
        }
        fields.insert(key, val);
    }
    if saw_close {
        for line in lines {
            body_lines.push(line);
        }
    }
    let body = body_lines.join("\n").trim().to_string();
    (fields, body)
}

fn unquote_yaml_scalar(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

const ENTRY_PREFIXES: [(&str, &str, bool); 15] = [
    ("prior-", "prior", false),
    ("prem-", "prior", true),
    ("premise-", "prior", true),
    ("heur-", "heuristic", false),
    ("heuristic-", "heuristic", false),
    ("ref-", "reference", false),
    ("reference-", "reference", false),
    ("lex-", "lexicon", false),
    ("lexicon-", "lexicon", false),
    ("cons-", "constraint", false),
    ("constraint-", "constraint", false),
    ("cap-", "capability", false),
    ("capability-", "capability", false),
    ("ep-", "episodic", false),
    ("episodic-", "episodic", false),
];

fn infer_type_from_filename(name: &str) -> Option<(&'static str, bool)> {
    let low = name.to_ascii_lowercase();
    ENTRY_PREFIXES
        .iter()
        .find(|(prefix, _, _)| low.starts_with(prefix))
        .map(|&(_, ty, legacy)| (ty, legacy))
}

fn strip_prefix_and_ext(name: &str) -> String {
    let stem = name.strip_suffix(".md").unwrap_or(name);
    ENTRY_PREFIXES
        .iter()
        .find_map(|(prefix, _, _)| stem.strip_prefix(prefix))
        .unwrap_or(stem)
        .to_string()
}

fn fm_str(fm: &HashMap<String, String>, key: &str) -> String {
    fm.get(key).cloned().unwrap_or_default()
}

fn fm_any(fm: &HashMap<String, String>, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| fm.get(*k))
        .cloned()
        .unwrap_or_default()
}

/// Parse one markdown store file into a `StoreEntry`.
pub fn parse_entry(path: &Path, text: &str, root: &StoreRoot) -> Option<StoreEntry> {
    let (fm, body) = parse_frontmatter(text);
    if fm.is_empty() {
        return None;
    }
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let (fname_type, legacy) = infer_type_from_filename(fname).unwrap_or(("prior", false));
    let raw_type = fm.get("type").map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    let entry_type = match raw_type.as_str() {
        "" => fname_type,
        "premise" => "prior",
        other => TYPE_ORDER.into_iter().find(|t| *t == other)?,
    };

    let id = ["id", "term"]
        .into_iter()
        .find_map(|k| fm.get(k))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| strip_prefix_and_ext(fname));
    if id.is_empty() {
        return None;
    }

    let statement = fm_any(&fm, &["statement", "definition", "move", "summary", "description"]);
    let moves = if entry_type == "heuristic" {
        fm_any(&fm, &["move", "statement"])
    } else {
        String::new()
    };
    let mut keywords = if entry_type == "heuristic" {
        fm_any(&fm, &["trigger", "keywords"])
    } else {
        fm_str(&fm, "keywords")
    };
    let mut lexicon_kind = fm.get("kind").map(|k| k.trim().to_owned()).unwrap_or_default();
    // A historical lexicon format put comma-separated probes in `kind`.
    if entry_type == "lexicon" && keywords.trim().is_empty() && lexicon_kind.contains(',') {
        keywords = std::mem::replace(&mut lexicon_kind, "phrase".to_owned());
    }
    let status = fm
        .get("status")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| STATUS_LIVE.to_string());
    let default_conf = match entry_type {
        "heuristic" | "reference" | "lexicon" => 1.0,
        "prior" if legacy => 1.0,
        _ => CONFIDENCE_DEFAULT,
    };
    let confidence = fm
        .get("confidence")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|c| c.is_finite())
        .unwrap_or(default_conf)
        .clamp(0.0, 1.0);
    let lc_raw = fm.get("load_class").map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    let load_class = match lc_raw.as_str() {
        "always" | "jit" | "dormant" => lc_raw,
        _ => "jit".to_string(),
    };
    let pin = fm
        .get("pin")
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
    let term_scope = fm
        .get("scope")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "global".to_string());
    let evidence = fm
        .get("evidence")
        .map(|s| {
            s.split('|')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    Some(StoreEntry {
        entry_type: entry_type.to_string(),
        slug: slug(&id),
        id,
        legacy,
        term_scope,
        status,
        statement,
        moves,
        gloss: fm_str(&fm, "gloss"),
        keywords,
        alias_triggers: fm_str(&fm, "alias_triggers"),
        canonical: fm_str(&fm, "canonical"),
        gates: fm_str(&fm, "gates"),
        gate_probes: String::new(),
        confidence,
        load_class,
        pin,
        project: fm_str(&fm, "project"),
        scope: root.scope.clone(),
        source_root: root.name.to_string(),
        path: path.to_path_buf(),
        valid_until: fm_str(&fm, "valid_until"),
        stated_ts: fm_str(&fm, "stated_ts"),
        last_updated: fm_any(&fm, &["last_updated", "updated_ts"]),
        evidence,
        superseded_by: fm_any(&fm, &["superseded_by", "replaced_by"]),
        retracted_reason: fm_str(&fm, "retracted_reason"),
        owner_said: fm_any(&fm, &["owner_said", "retracted_owner_said"]),
        body,
        display: parse_display(&fm, lexicon_kind),
    })
}

fn parse_display(fm: &HashMap<String, String>, lexicon_kind: String) -> ResolveDisplay {
    let (mut p_stmt, mut p_ts, mut p_by) = (String::new(), String::new(), String::new());
    if let Some(Value::Object(map)) = fm
        .get("pending_revision")
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    {
        let jstr = |k: &str| map.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        (p_stmt, p_ts, p_by) = (jstr("statement"), jstr("ts"), jstr("by"));
    }
    if p_stmt.is_empty() {
        (p_stmt, p_ts, p_by) = (
            fm_str(fm, "pending_revision_statement"),
            fm_str(fm, "pending_revision_ts"),
            fm_str(fm, "pending_revision_by"),
        );
    }
    ResolveDisplay {
        lexicon_kind,
        reference_url: fm_str(fm, "url"),
        retracted_ts: fm_str(fm, "retracted_ts"),
        retracted_by: fm_str(fm, "retracted_by"),
        domain: fm_str(fm, "domain"),
        source: fm_str(fm, "source"),
        supersedes: fm_str(fm, "supersedes"),
        replaced_by: fm_any(fm, &["replaced_by", "superseded_by"]),
        xrev_by: fm_str(fm, "xrev_by"),
        xrev_ts: fm_str(fm, "xrev_ts"),
        retired_why: fm_str(fm, "retired_why"),
        pending_revision_statement: p_stmt,
        pending_revision_ts: p_ts,
        pending_revision_by: p_by,
    }
}

fn push_yaml(out: &mut String, key: &str, val: &str) {
    if !val.is_empty() {
        let _ = writeln!(out, "  {key}: {}", yaml_escape(val));
    }
}

fn push_line(out: &mut String, key: &str, val: &str) {
    if !val.is_empty() {
        let _ = writeln!(out, "  {key}: {}", single_line(val));
    }
}

/// Render a `StoreEntry` to canonical flat YAML frontmatter + markdown body.
pub fn render_entry(entry: &StoreEntry) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "---\nname: {}-{}\nmetadata:\n  type: {}\n  id: {}",
        entry.entry_type,
        entry.slug,
        entry.entry_type,
        single_line(&entry.id)
    );
    push_yaml(&mut out, "statement", &entry.statement);
    if entry.entry_type == "heuristic" {
        push_yaml(&mut out, "move", &entry.moves);
    }
    push_yaml(&mut out, "gloss", &entry.gloss);
    let _ = writeln!(
        out,
        "  confidence: {:.2}\n  load_class: {}\n  status: {}",
        entry.confidence, entry.load_class, entry.status
    );
    if entry.pin {
        out.push_str("  pin: true\n");
    }
    for (k, v) in [
        ("keywords", &entry.keywords),
        ("alias_triggers", &entry.alias_triggers),
        ("canonical", &entry.canonical),
        ("gates", &entry.gates),
    ] {
        push_yaml(&mut out, k, v);
    }
    if entry.term_scope != "global" {
        push_line(&mut out, "scope", &entry.term_scope);
    }
    for (k, v) in [
        ("project", &entry.project),
        ("valid_until", &entry.valid_until),
        ("stated_ts", &entry.stated_ts),
        ("last_updated", &entry.last_updated),
    ] {
        push_line(&mut out, k, v);
    }
    if !entry.evidence.is_empty() {
        let _ = writeln!(out, "  evidence: {}", yaml_escape(&entry.evidence.join(" | ")));
    }
    push_line(&mut out, "superseded_by", &entry.superseded_by);
    push_yaml(&mut out, "retracted_reason", &entry.retracted_reason);
    push_yaml(&mut out, "owner_said", &entry.owner_said);
    render_display_fields(&mut out, entry);
    out.push_str("---\n\n");
    let body = if !entry.body.is_empty() { &entry.body } else { &entry.statement };
    if !body.is_empty() {
        out.push_str(body.trim());
        out.push('\n');
    }
    out
}

fn render_display_fields(out: &mut String, entry: &StoreEntry) {
    let d = &entry.display;
    if entry.entry_type == "lexicon" {
        push_yaml(out, "kind", &d.lexicon_kind);
    }
    for (k, v) in [
        ("url", &d.reference_url),
        ("domain", &d.domain),
        ("source", &d.source),
        ("supersedes", &d.supersedes),
        ("replaced_by", &d.replaced_by),
        ("xrev_by", &d.xrev_by),
        ("xrev_ts", &d.xrev_ts),
        ("retired_why", &d.retired_why),
        ("retracted_ts", &d.retracted_ts),
        ("retracted_by", &d.retracted_by),
    ] {
        push_yaml(out, k, v);
    }
    if !d.pending_revision_statement.is_empty() {
        push_yaml(out, "pending_revision_statement", &d.pending_revision_statement);
        push_yaml(out, "pending_revision_ts", &d.pending_revision_ts);
        push_yaml(out, "pending_revision_by", &d.pending_revision_by);
    }
}

fn single_line(s: &str) -> String {
    s.replace('\n', " ").replace('\r', "")
}

fn yaml_escape(s: &str) -> String {
    let clean = s.replace('\n', " ").replace('\r', "");
    if clean.contains(':')
        || clean.contains('#')
        || clean.starts_with('"')
        || clean.starts_with('\'')
    {
        format!("\"{}\"", clean.replace('"', "'"))
    } else {
        clean
    }
}

fn scope_rank(scope: &str) -> u8 {
    if scope.starts_with("space:") {
        0
    } else if scope.starts_with("project:") {
        1
    } else {
        2
    }
}

fn merge_root_rows<T: Borrow<StoreEntry>>(per_root: Vec<Vec<T>>) -> Vec<T> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut merged: HashMap<(String, String), T> = HashMap::new();
    for root_rows in per_root {
        let mut rorder: Vec<(String, String)> = Vec::new();
        let mut rmap: HashMap<(String, String), T> = HashMap::new();
        for entry in root_rows {
            let e = entry.borrow();
            let key = (e.entry_type.clone(), e.slug.clone());
            match rmap.get(&key) {
                Some(cur) => {
                    let cur = cur.borrow();
                    let keep_existing = (e.entry_type == "prior" && e.legacy && !cur.legacy)
                        || (e.entry_type == "lexicon"
                            && scope_rank(&e.term_scope) >= scope_rank(&cur.term_scope));
                    if !keep_existing {
                        rmap.insert(key, entry);
                    }
                }
                None => {
                    rorder.push(key.clone());
                    rmap.insert(key, entry);
                }
            }
        }
        for key in rorder {
            if let Some(entry) = rmap.remove(&key) {
                if !merged.contains_key(&key) {
                    order.push(key.clone());
                }
                merged.insert(key, entry);
            }
        }
    }
    order.into_iter().filter_map(|k| merged.remove(&k)).collect()
}

/// Read, parse, widest-first merge, and gate-link all rows for `(roots, files)`, with the read's
/// own report: how many entry files were examined and which inputs existed but would not read.
pub fn rows_of_read(roots: &[StoreRoot], files: &[ScopedFile], now: f64) -> RowsRead {
    let mut per_root: Vec<Vec<StoreEntry>> = vec![Vec::new(); roots.len()];
    let mut unread: Vec<UnreadInput> = Vec::new();
    let mut examined = 0usize;
    for sf in files {
        match fs::read_to_string(sf.sig.path()) {
            Ok(raw) => {
                examined += 1;
                if let Some(entry) = parse_entry(sf.sig.path(), &raw, &roots[sf.root_idx]) {
                    per_root[sf.root_idx].push(entry);
                }
            }
            // Vanished between the walk and the read: absence now, not unread.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => unread.push(UnreadInput::new(sf.sig.path(), e.to_string())),
        }
    }

    let mut rows = merge_root_rows(per_root);
    crate::store_resolve::link_gates(&mut rows, now);
    RowsRead {
        rows,
        examined,
        unread,
    }
}

/// One shared-entry read of the store's rows: reuses settled `Arc<StoreEntry>` instances across
/// lenses and incremental 1-file rebuilds so unchanged files incur zero disk reads and zero deep clones.
pub struct SharedRowsRead {
    pub rows: Vec<std::sync::Arc<StoreEntry>>,
    pub examined: usize,
    pub parsed: usize,
    pub unread: Vec<UnreadInput>,
    /// True if any read file's opened descriptor identity mismatched its walk `FileSig` before or
    /// after reading (so callers must not cache the resulting lane under the stale walk signatures).
    pub unverified: bool,
}

fn read_file_verified(sig: &FileSig) -> std::io::Result<(String, bool)> {
    read_file_verified_with(sig, || {})
}

fn read_file_verified_with(
    sig: &FileSig,
    after_pre_stat: impl FnOnce(),
) -> std::io::Result<(String, bool)> {
    use std::io::Read;

    let mut file = fs::File::open(sig.path())?;
    let pre = file.metadata()?;
    let pre_ok = sig.matches_metadata(&pre);
    after_pre_stat();
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    let post = file.metadata()?;
    let post_ok = sig.matches_metadata(&post);
    let len_ok = raw.len() as u64 == pre.len() && raw.len() as u64 == post.len();
    Ok((raw, pre_ok && post_ok && len_ok))
}

/// Read, parse (reusing the stat-keyed settled-file cache), widest-first merge, and gate-link
/// shared `Arc<StoreEntry>` rows for `(roots, files)`.
pub fn rows_of_read_shared(
    state_root: &Path,
    roots: &[StoreRoot],
    files: &[ScopedFile],
    racy: f64,
    now: f64,
) -> SharedRowsRead {
    use std::sync::Arc;

    let mut per_root: Vec<Vec<Arc<StoreEntry>>> = vec![Vec::new(); roots.len()];
    let mut unread: Vec<UnreadInput> = Vec::new();
    let mut examined = 0usize;
    let mut parsed = 0usize;
    let mut unverified = false;
    let wall = crate::time::now();
    for sf in files {
        let root = &roots[sf.root_idx];
        if let Some(cached) = crate::store_jit::lookup_parsed_file(state_root, &sf.sig, root) {
            examined += 1;
            if let Some(entry) = cached {
                per_root[sf.root_idx].push(entry);
            }
            continue;
        }
        match read_file_verified(&sf.sig) {
            Ok((raw, verified)) => {
                examined += 1;
                parsed += 1;
                let entry = parse_entry(sf.sig.path(), &raw, root).map(Arc::new);
                if verified {
                    crate::store_jit::store_parsed_file(
                        state_root,
                        &sf.sig,
                        root,
                        entry.as_ref().map(Arc::clone),
                        wall,
                        racy,
                    );
                } else {
                    unverified = true;
                }
                if let Some(entry) = entry {
                    per_root[sf.root_idx].push(entry);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => unread.push(UnreadInput::new(sf.sig.path(), e.to_string())),
        }
    }

    let mut rows = merge_root_rows(per_root);
    crate::store_resolve::link_gates_shared(&mut rows, now);
    SharedRowsRead {
        rows,
        examined,
        parsed,
        unread,
        unverified,
    }
}

/// One read of the store's rows: the merged rows, how many entry files were examined, and every
/// input that existed but would not read. A caller that decides a verdict must report the last two,
/// so a real zero is distinguishable from an unexamined one.
pub struct RowsRead {
    pub rows: Vec<StoreEntry>,
    pub examined: usize,
    pub unread: Vec<UnreadInput>,
}

/// Read, parse, widest-first merge, and gate-link all rows for `(roots, files)`.
/// Widest-first: later roots shadow earlier roots on `(entry_type, slug)`.
/// Within a root: `prior-*` shadows `prem-*` (`legacy == true`), and narrower `term_scope` wins for `lexicon`.
/// `strict` yields no rows at all when any file would not read; a caller that must tell a real zero
/// from an unexamined one takes [`rows_of_read`].
pub fn rows_of(
    roots: &[StoreRoot],
    files: &[ScopedFile],
    strict: bool,
    now: f64,
) -> Vec<StoreEntry> {
    let read = rows_of_read(roots, files, now);
    if strict && !read.unread.is_empty() {
        return Vec::new();
    }
    read.rows
}

/// Shared-entry loader for all merged rows of `(state_root, project)` at `now`, reusing settled
/// parsed entries from `store_jit::PARSED_FILES` so steady-state callers (`map_index`, `reflex`,
/// `store_*`) incur zero disk reads and zero deep entry clones.
pub fn load_all_rows_shared(
    state_root: &Path,
    project: Option<&str>,
    now: f64,
) -> Vec<Arc<StoreEntry>> {
    let roots = scoped_roots(state_root, &BTreeMap::new(), project);
    let files = scoped_files(&roots);
    let racy = crate::store_jit::racy_s(state_root);
    rows_of_read_shared(state_root, &roots, &files, racy, now).rows
}

/// Convenience loader for all merged rows of `(state_root, project)` at `now`.
pub fn load_all_rows(state_root: &Path, project: Option<&str>, now: f64) -> Vec<StoreEntry> {
    load_all_rows_shared(state_root, project, now)
        .into_iter()
        .map(Arc::unwrap_or_clone)
        .collect()
}

/// Errors returned by CAS atomic store writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    LockContention(String),
    CasMismatch { expected: String, actual: String },
    OracleReparseFailed(String),
    Io(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LockContention(msg) => write!(f, "lock contention: {msg}"),
            Self::CasMismatch { expected, actual } => {
                write!(f, "CAS mismatch: expected {expected}, found {actual}")
            }
            Self::OracleReparseFailed(msg) => write!(f, "oracle re-parse failed: {msg}"),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for WriteError {}

pub const LOCK_WAIT_MS_DEFAULT: u64 = 30_000;
pub const LOCK_POLL_MS_DEFAULT: u64 = 10;
/// Named default for `store.file_mode`: the permission bits a published store or settings file gets.
pub const FILE_MODE_DEFAULT: u32 = 0o644;

/// How long a writer waits for its fence, read from `(state_root)/settings.json` with named defaults.
#[derive(Clone, Copy, Debug)]
pub struct Fence {
    pub wait: Duration,
    pub poll: Duration,
    pub mode: u32,
}

impl Fence {
    pub fn of(state_root: &Path) -> Self {
        let ms = |key: &str, default: u64| {
            crate::settings_ops::raw_setting_value(state_root, key)
                .and_then(|v| v.as_u64())
                .unwrap_or(default)
        };
        let mode = crate::settings_ops::raw_setting_value(state_root, "store.file_mode")
            .and_then(|v| v.as_u64())
            .and_then(|m| u32::try_from(m).ok())
            .filter(|m| m & !0o777 == 0)
            .unwrap_or(FILE_MODE_DEFAULT);
        Self {
            wait: Duration::from_millis(ms("store.lock_wait_ms", LOCK_WAIT_MS_DEFAULT)),
            poll: Duration::from_millis(ms("store.lock_poll_ms", LOCK_POLL_MS_DEFAULT).max(1)),
            mode,
        }
    }

    fn deadline(&self) -> Instant {
        Instant::now() + self.wait
    }
}

fn lock_error(what: &Path, err: std::io::Error) -> WriteError {
    if err.kind() == std::io::ErrorKind::TimedOut {
        WriteError::LockContention(format!("{} held past the fence wait", what.display()))
    } else {
        WriteError::Io(format!("{}: {err}", what.display()))
    }
}

pub fn lock_dir(dir: &Path, fence: Fence) -> Result<LockGuard, WriteError> {
    fs::create_dir_all(dir).map_err(|e| WriteError::Io(e.to_string()))?;
    LockGuard::dir_until(dir, fence.deadline(), fence.poll).map_err(|e| lock_error(dir, e))
}

pub fn lock_file(path: &Path, fence: Fence) -> Result<LockGuard, WriteError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| WriteError::Io(e.to_string()))?;
    }
    LockGuard::exclusive_until(path, fence.deadline(), fence.poll).map_err(|e| lock_error(path, e))
}

/// Durably replace `target` with `bytes` through fleetd-infra (temp, fsync, rename, parent fsync).
pub fn publish(target: &Path, bytes: &[u8], fence: Fence) -> Result<(), WriteError> {
    let parent = target
        .parent()
        .ok_or_else(|| WriteError::Io("target has no parent".into()))?;
    fs::create_dir_all(parent).map_err(|e| WriteError::Io(e.to_string()))?;
    replace_atomic(target, bytes, ReplaceOptions { mode: fence.mode })
        .map_err(|e| WriteError::Io(e.to_string()))
}

/// Render `entry`, prove the render parses back as the same entry, and publish it at `target`.
/// The caller holds `target`'s directory fence. Returns the published bytes' SHA-256 hex digest.
pub fn publish_entry(
    target: &Path,
    entry: &StoreEntry,
    root: &StoreRoot,
    fence: Fence,
) -> Result<String, WriteError> {
    let rendered = render_entry(entry);
    let reparsed = parse_entry(target, &rendered, root).ok_or_else(|| {
        WriteError::OracleReparseFailed(format!("failed to re-parse rendered entry {}", entry.id))
    })?;
    if reparsed.id != entry.id
        || reparsed.entry_type != entry.entry_type
        || reparsed.status != entry.status
    {
        return Err(WriteError::OracleReparseFailed(format!(
            "oracle mismatch for {}: got ({}, {}, {})",
            entry.id, reparsed.entry_type, reparsed.id, reparsed.status
        )));
    }
    publish(target, rendered.as_bytes(), fence)?;
    Ok(crypto::sha256_hex(rendered.as_bytes()))
}

/// Create-only write of a new `StoreEntry` under `target_dir/<subdir>/<filename>`: the directory fence is taken,
/// an existing file refuses (`CasMismatch`), then the entry is rendered, oracle re-parsed and published.
/// Returns the new file's path and SHA-256 hex digest.
pub fn write_entry_cas(
    target_dir: &Path,
    entry: &StoreEntry,
    expected_sha256: Option<&str>,
) -> Result<(PathBuf, String), WriteError> {
    let subdir = target_dir.join(entry.subdir());
    let fence = Fence::of(target_dir);
    let _lock = lock_dir(&subdir, fence)?;
    let target = subdir.join(entry.filename());

    if let Some(expected) = expected_sha256 {
        let actual = match fleetd_infra::fs::read_regular(&target) {
            Ok(bytes) => crypto::sha256_hex(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(WriteError::Io(format!("read {}: {e}", target.display()))),
        };
        if actual != expected {
            return Err(WriteError::CasMismatch {
                expected: expected.to_string(),
                actual,
            });
        }
    }

    let root = StoreRoot {
        name: "fleet-global",
        scope: entry.scope.clone(),
        dir: target_dir.to_path_buf(),
    };
    let digest = publish_entry(&target, entry, &root, fence)?;
    Ok((target, digest))
}

// ---------------------------------------------------------------------------
// `fleet note` store (`set`, `list`, `retire`, `restore`, `rm`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteEntry {
    pub id: String,
    pub text: String,
    pub status: String,
    pub created_ts: String,
    pub updated_ts: String,
    pub until: String,
}

#[derive(Default, Serialize, Deserialize)]
struct NotesDoc {
    notes: BTreeMap<String, NoteEntry>,
}

fn notes_path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join("notes.json")
}

fn load_notes_doc(state_root: &Path) -> Result<NotesDoc, WriteError> {
    let path = notes_path(state_root);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(NotesDoc::default()),
        Err(e) => return Err(WriteError::Io(format!("read {}: {e}", path.display()))),
    };
    fleetd_infra::json::decode::<NotesDoc>(&bytes)
        .map_err(|e| WriteError::Io(format!("corrupt {}: {e}", path.display())))
}

fn mutate_notes<T>(
    state_root: &Path,
    f: impl FnOnce(&mut NotesDoc) -> (bool, T),
) -> Result<T, WriteError> {
    let fence = Fence::of(state_root);
    let path = notes_path(state_root);
    let _lock = lock_file(&path.with_extension("json.lock"), fence)?;
    let mut doc = load_notes_doc(state_root)?;
    let (dirty, out) = f(&mut doc);
    if dirty {
        let bytes = fleetd_infra::json::encode(&doc).map_err(|e| WriteError::Io(e.to_string()))?;
        publish(&path, &bytes, fence)?;
    }
    Ok(out)
}

fn note_set_status(
    state_root: &Path,
    id: &str,
    status: &str,
    now: f64,
) -> Result<Option<NoteEntry>, WriteError> {
    mutate_notes(state_root, |doc| {
        let Some(note) = doc.notes.get_mut(&slug(id)) else {
            return (false, None);
        };
        note.status = status.to_string();
        note.updated_ts = time::iso_utc(now).unwrap_or_default();
        (true, Some(note.clone()))
    })
}

pub fn note_set(
    state_root: &Path,
    id: &str,
    text: &str,
    until: Option<&str>,
    now: f64,
) -> Result<NoteEntry, WriteError> {
    mutate_notes(state_root, |doc| {
        let ts = time::iso_utc(now).unwrap_or_default();
        let key = slug(id);
        let created_ts = doc
            .notes
            .get(&key)
            .map(|n| n.created_ts.clone())
            .unwrap_or_else(|| ts.clone());
        let note = NoteEntry {
            id: key.clone(),
            text: text.to_string(),
            status: STATUS_LIVE.to_string(),
            created_ts,
            updated_ts: ts,
            until: until.unwrap_or("").to_string(),
        };
        doc.notes.insert(key, note.clone());
        (true, note)
    })
}

pub fn note_list(
    state_root: &Path,
    include_retired: bool,
    now: f64,
) -> Result<Vec<NoteEntry>, WriteError> {
    Ok(load_notes_doc(state_root)?
        .notes
        .into_values()
        .filter(|n| include_retired || (n.status == STATUS_LIVE && !is_expired_until(&n.until, now)))
        .collect())
}

pub fn note_retire(state_root: &Path, id: &str, now: f64) -> Result<Option<NoteEntry>, WriteError> {
    note_set_status(state_root, id, STATUS_RETIRED, now)
}

pub fn note_restore(
    state_root: &Path,
    id: &str,
    now: f64,
) -> Result<Option<NoteEntry>, WriteError> {
    note_set_status(state_root, id, STATUS_LIVE, now)
}

pub fn note_rm(state_root: &Path, id: &str) -> Result<bool, WriteError> {
    mutate_notes(state_root, |doc| {
        let removed = doc.notes.remove(&slug(id)).is_some();
        (removed, removed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn r6_codex_6378_mismatched_descriptor_does_not_poison_parsed_file_cache() {
        let base = std::env::temp_dir().join(format!(
            "fleet-store-model-r6-6378-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&base);
        let state_root = base.join(".fleet").join("_global");
        let premises = state_root.join("premises");
        fs::create_dir_all(&premises).unwrap();

        let path = premises.join("prior-codex6378-stale.md");
        fs::write(
            &path,
            "---\nname: prior-codex6378-stale\nmetadata:\n  type: prior\n  id: codex6378-stale\n  statement: Original v1 statement.\n  confidence: 1.00\n  load_class: jit\n  status: live\n  keywords: codex6378v1\n  stated_ts: 2026-11-01T00:00:00Z\n---\n\nOriginal v1 statement.\n",
        )
        .unwrap();
        let settled_v1 = SystemTime::now() - Duration::from_secs(120);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(settled_v1)
            .unwrap();

        let roots = scoped_roots(&state_root, &BTreeMap::new(), None);
        let stale_sig = FileSig::of(path.clone(), &fs::metadata(&path).unwrap());

        // Replace the file on disk AFTER the walk stat'd `stale_sig` so the opened descriptor's
        // identity no longer matches `stale_sig`.
        let tmp = premises.join(".prior-codex6378-stale.tmp");
        fs::write(
            &tmp,
            "---\nname: prior-codex6378-stale\nmetadata:\n  type: prior\n  id: codex6378-stale\n  statement: Replaced v2 statement with different length.\n  confidence: 1.00\n  load_class: jit\n  status: live\n  keywords: codex6378v2\n  stated_ts: 2026-11-01T00:00:00Z\n---\n\nReplaced v2 statement with different length.\n",
        )
        .unwrap();
        let settled_v2 = SystemTime::now() - Duration::from_secs(60);
        fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(settled_v2)
            .unwrap();
        fs::rename(&tmp, &path).unwrap();

        let now = crate::time::now();
        let read = rows_of_read_shared(
            &state_root,
            &roots,
            &[ScopedFile {
                root_idx: 0,
                sig: stale_sig.clone(),
            }],
            2.0,
            now,
        );
        assert!(
            read.unverified,
            "mismatched descriptor read must mark SharedRowsRead::unverified"
        );

        let poisoned = crate::store_jit::lookup_parsed_file(&state_root, &stale_sig, &roots[0]);
        assert!(
            poisoned.is_none(),
            "rows_of_read_shared must not publish bytes from a mismatched descriptor into ParsedFileCache under stale_sig"
        );

        // Mid-read mutation: pre-read fstat matches live_sig, then the file mutates before reading
        // finishes so post-read fstat mismatches and verified MUST be false.
        let live_sig = FileSig::of(path.clone(), &fs::metadata(&path).unwrap());
        let (_raw, mid_verified) = read_file_verified_with(&live_sig, || {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"\nMutated mid-read.\n").unwrap();
        })
        .unwrap();
        assert!(
            !mid_verified,
            "post-read fstat mismatch after mid-read mutation must mark read unverified"
        );

        // Matching settled file MUST verify and populate ParsedFileCache.
        let settled_v3 = SystemTime::now() - Duration::from_secs(30);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(settled_v3)
            .unwrap();
        let matched_sig = FileSig::of(path.clone(), &fs::metadata(&path).unwrap());
        let clean = rows_of_read_shared(
            &state_root,
            &roots,
            &[ScopedFile {
                root_idx: 0,
                sig: matched_sig.clone(),
            }],
            2.0,
            now,
        );
        let cached = crate::store_jit::lookup_parsed_file(&state_root, &matched_sig, &roots[0]);
        let _ = fs::remove_dir_all(&base);
        assert!(!clean.unverified);
        assert!(
            cached.is_some(),
            "verified settled file must populate ParsedFileCache"
        );
    }

    #[test]
    fn a_wrapped_frontmatter_scalar_keeps_its_continuation_lines() {
        // The source quote is often wrapped over lines; a reader must get the whole quote, not its first line.
        let (fm, body) = parse_frontmatter(
            "---\nname: prior-wrap\nmetadata:\n  type: prior\n  id: wrap\n  statement: One line.\n  source: the policy: 'the quote starts here\n    and goes on across two lines'\n  gloss: Kept.\n---\n\nBody\n",
        );
        assert_eq!(fm.get("source").map(String::as_str), Some("the policy: 'the quote starts here and goes on across two lines'"));
        // The continuation joined its own field and did not swallow the next key.
        assert_eq!(fm.get("gloss").map(String::as_str), Some("Kept."));
        assert_eq!(body, "Body");
    }

    #[cfg(unix)]
    #[test]
    fn fail_open_write_entry_cas_refuses_symlink_target() {        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "fleet-store-cas-sym-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&base);
        let premises = base.join("premises");
        fs::create_dir_all(&premises).unwrap();

        let make_entry = |id: &str| StoreEntry {
            entry_type: "prior".into(),
            id: id.into(),
            slug: id.into(),
            legacy: false,
            term_scope: "global".into(),
            status: STATUS_LIVE.into(),
            statement: "Fail closed on symlink targets.".into(),
            moves: String::new(),
            gloss: String::new(),
            keywords: "cas,symlink".into(),
            alias_triggers: String::new(),
            canonical: String::new(),
            gates: String::new(),
            gate_probes: String::new(),
            confidence: 0.9,
            load_class: "jit".into(),
            pin: false,
            project: String::new(),
            scope: "global".into(),
            source_root: "fleet-global".into(),
            path: base.clone(),
            valid_until: String::new(),
            stated_ts: "2026-12-17T00:00:00Z".into(),
            last_updated: "2026-12-17T00:00:00Z".into(),
            evidence: Vec::new(),
            superseded_by: String::new(),
            retracted_reason: String::new(),
            owner_said: String::new(),
            body: String::new(),
            display: Default::default(),
        };

        // 1. Dangling symlink at target: create-only CAS (`Some("")`) MUST NOT treat ELOOP as absent.
        let dangling_entry = make_entry("cas-dangling");
        let dangling_target = premises.join(dangling_entry.filename());
        symlink(base.join("missing.md"), &dangling_target).unwrap();
        let res = write_entry_cas(&base, &dangling_entry, Some(""));
        assert!(
            matches!(res, Err(WriteError::Io(_))),
            "dangling symlink must fail with WriteError::Io, got: {res:?}"
        );
        assert!(
            fs::symlink_metadata(&dangling_target).unwrap().file_type().is_symlink(),
            "dangling symlink must not be clobbered"
        );

        // 2. Live symlink at target: matching target's SHA MUST still refuse symlink.
        let live_entry = make_entry("cas-live");
        let live_target = premises.join(live_entry.filename());
        let outside = base.join("outside.md");
        fs::write(&outside, b"outside bytes").unwrap();
        let outside_sha = crypto::sha256_hex(b"outside bytes");
        symlink(&outside, &live_target).unwrap();
        let res_live = write_entry_cas(&base, &live_entry, Some(&outside_sha));
        let _ = fs::remove_dir_all(&base);
        assert!(
            matches!(res_live, Err(WriteError::Io(_))),
            "live symlink must fail with WriteError::Io, got: {res_live:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fail_open_note_set_refuses_corrupt_and_symlink_notes_json() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "fleet-store-notes-corrupt-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&base);
        let state = base.join(".state");
        fs::create_dir_all(&state).unwrap();
        let notes_file = state.join("notes.json");

        // 1. Corrupt JSON must return Err(WriteError::Io) and NEVER clobber existing bytes.
        let corrupt = b"{not valid json";
        fs::write(&notes_file, corrupt).unwrap();
        let res = note_set(&base, "new-note", "should not wipe", None, 1_700_000_000.0);
        assert!(
            matches!(res, Err(WriteError::Io(_))),
            "corrupt notes.json must return WriteError::Io, got: {res:?}"
        );
        assert!(
            matches!(note_list(&base, true, 1_700_000_000.0), Err(WriteError::Io(_))),
            "corrupt notes.json must fail note_list with WriteError::Io"
        );
        assert_eq!(
            fs::read(&notes_file).unwrap(),
            corrupt,
            "corrupt notes.json must not be overwritten"
        );

        // 2. Symlink at notes.json must return Err(WriteError::Io).
        fs::remove_file(&notes_file).unwrap();
        assert_eq!(note_list(&base, true, 1_700_000_000.0).unwrap().len(), 0);
        let outside = base.join("outside-notes.json");
        fs::write(&outside, b"{\"notes\":{}}\n").unwrap();
        symlink(&outside, &notes_file).unwrap();
        let res_sym = note_set(&base, "new-note", "should not follow symlink", None, 1_700_000_000.0);
        let res_list_sym = note_list(&base, true, 1_700_000_000.0);
        let _ = fs::remove_dir_all(&base);
        assert!(
            matches!(res_sym, Err(WriteError::Io(_))),
            "symlinked notes.json must return WriteError::Io, got: {res_sym:?}"
        );
        assert!(
            matches!(res_list_sym, Err(WriteError::Io(_))),
            "symlinked notes.json must fail note_list with WriteError::Io, got: {res_list_sym:?}"
        );
    }

    #[test]
    fn resident_root_walk_state_unwatches_dropped_and_evicted_dirs() {
        let base = std::env::temp_dir().join(format!(
            "fleet-store-model-watch-bound-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mut state = RootWalkState::new();
        // 1. drop_root must unwatch dirs no longer referenced by any cached root.
        let one = base.join("single");
        fs::create_dir_all(&one).unwrap();
        let present_one: BTreeSet<PathBuf> = [one.clone()].into_iter().collect();
        if state.arm(std::slice::from_ref(&one), &present_one) {
            state.store(
                vec![one.clone()],
                present_one.clone(),
                present_one,
                Vec::new(),
                Vec::new(),
            );
            state.drop_root(std::slice::from_ref(&one));
            let watch_count = state.waiter.as_ref().map_or(0, Waiter::watch_count);
            assert_eq!(
                watch_count, 0,
                "drop_root must release kernel inotify watches for unreferenced dirs"
            );
        }

        // 2. Storing > 256 distinct roots must bound entries, watchers, and kernel watches.
        for i in 0..300usize {
            let dir = base.join(format!("w{i}"));
            fs::create_dir_all(&dir).unwrap();
            let present: BTreeSet<PathBuf> = [dir.clone()].into_iter().collect();
            if state.arm(std::slice::from_ref(&dir), &present) {
                state.store(
                    vec![dir],
                    present.clone(),
                    present,
                    Vec::new(),
                    Vec::new(),
                );
            }
        }
        let entries_len = state.entries.len();
        let watchers_len = state.watchers.len();
        let watch_count = state.waiter.as_ref().map_or(0, Waiter::watch_count);
        let _ = fs::remove_dir_all(&base);
        assert!(
            entries_len <= 256,
            "RootWalkState.entries leaked past 256 cap: {entries_len}"
        );
        assert!(
            watchers_len <= 256,
            "RootWalkState.watchers leaked past 256 cap: {watchers_len}"
        );
        assert!(
            watch_count <= 256,
            "RootWalkState kernel inotify watches leaked past 256 cap: {watch_count}"
        );
    }

    #[test]
    fn absent_project_roots_do_not_evict_cached_shared_roots() {
        if Waiter::new(4096).is_err() {
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "store-model-absent-roots-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let global = base.join("_global");
        fs::create_dir_all(global.join("premises")).unwrap();
        fs::write(
            global.join("premises").join("prior-one.md"),
            "---\nname: prior-one\nmetadata:\n  type: prior\n  id: one\n  statement: holds.\n  status: live\n---\n",
        )
        .unwrap();
        let global_root = StoreRoot::new("fleet-global", "global", global.clone());
        let global_dirs = global_root.dirs();

        let (files_before, unread_before) = scoped_walk(std::slice::from_ref(&global_root));
        assert_eq!(files_before.len(), 1);
        assert!(unread_before.is_empty());
        let deriv_before = root_walk_oracle::root_walk_derivations()
            .get(&global_dirs)
            .copied()
            .unwrap_or(0);

        // Sweep 300 registered projects with no store subdirs (half with existing project dirs,
        // half absent): none may occupy `WALKS` or evict the cached global root.
        for i in 0..300usize {
            let proj = format!("empty-proj-{i}");
            if i < 150 {
                fs::create_dir_all(base.join(&proj)).unwrap();
            }
            let proj_roots = project_roots(&global, &proj);
            let (extra, unread) = scoped_walk(&proj_roots);
            assert!(extra.is_empty());
            assert!(unread.is_empty());
        }

        let (files_after, unread_after) = scoped_walk(std::slice::from_ref(&global_root));
        assert_eq!(files_after.len(), 1);
        assert!(unread_after.is_empty());
        let deriv_after = root_walk_oracle::root_walk_derivations()
            .get(&global_dirs)
            .copied()
            .unwrap_or(0);
        let _ = fs::remove_dir_all(&base);
        assert_eq!(
            deriv_after, deriv_before,
            "absent project roots must not evict cached shared global root"
        );
    }

    fn thread_rchar() -> u64 {
        let raw = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("rchar:") {
                if let Ok(v) = rest.trim().parse::<u64>() {
                    return v;
                }
            }
        }
        0
    }

    #[test]
    fn load_all_rows_reuses_store_jit_cache_and_reloads_on_edit_and_delete() {
        use std::fs::FileTimes;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "store-model-load-all-rchar-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let prem_dir = base.join("premises");
        fs::create_dir_all(&prem_dir).unwrap();

        // 100 settled premise files (~12 KB each = ~1.2 MB total) to mirror live _global/premises.
        let past = SystemTime::now() - Duration::from_secs(30);
        let pad = "x".repeat(12_000);
        for i in 0..100usize {
            let p = prem_dir.join(format!("prem-item-{i:03}.md"));
            let body = format!(
                "---\nname: prem-item-{i:03}\nmetadata:\n  type: premise\n  id: item-{i:03}\n  statement: statement-{i:03}\n  status: live\n---\n{pad}\n"
            );
            fs::write(&p, body).unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_times(FileTimes::new().set_modified(past))
                .unwrap();
        }

        let now = crate::time::now();
        // Cold load populates store_jit::PARSED_FILES.
        let cold = load_all_rows(&base, None, now);
        assert_eq!(cold.len(), 100);

        // 5 warm load_all_rows calls must hit store_jit::PARSED_FILES (< 256 KB), not re-read ~6 MB.
        let b0 = thread_rchar();
        for _ in 0..5 {
            let warm = load_all_rows(&base, None, now);
            assert_eq!(warm.len(), 100);
        }
        let warm_rchar = thread_rchar().saturating_sub(b0);
        assert!(
            warm_rchar < 256_000,
            "5 warm load_all_rows calls must reuse store_jit cache (< 256 KB), got {warm_rchar} B"
        );

        // Editing one premise file invalidates immediately.
        let edited = prem_dir.join("prem-item-000.md");
        fs::write(
            &edited,
            format!(
                "---\nname: prem-item-000\nmetadata:\n  type: premise\n  id: item-000\n  statement: updated-statement-000\n  status: live\n---\n{pad}\n"
            ),
        )
        .unwrap();
        let after_edit = load_all_rows(&base, None, now);
        let got0 = after_edit
            .iter()
            .find(|e| e.slug == "item-000")
            .expect("item-000 present");
        assert_eq!(got0.statement, "updated-statement-000");

        // Deleting one premise file removes it on the next load.
        fs::remove_file(&edited).unwrap();
        let after_del = load_all_rows(&base, None, now);
        assert_eq!(after_del.len(), 99);
        assert!(!after_del.iter().any(|e| e.slug == "item-000"));

        let _ = fs::remove_dir_all(&base);
    }
}
