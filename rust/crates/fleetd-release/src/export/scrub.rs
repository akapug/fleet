//! Scans kept paths, blob lines (exact `path:line`), export commit identity, root licence,
//! and target bare-repo history residue. Private names and needles are masked in every
//! refusal line so refusal output never echoes sensitive values.

use fleetd_infra::account::{self, Account};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use fleetd_infra::regex::{self, Regex};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub const NAMES_FILE: &str = "local-names.json";
pub const NEEDLES_FILE: &str = "private-needles.txt";
pub const SECRET_ADMIT: &str = ".fab/secret-admit";
pub const ADMIT_ID_LEN: usize = 12;

pub const NAMES_KEYS: [&str; 2] = ["private-names", "export-private-names"];
pub const APPROVED_NAME_SPANS_KEY: &str = "export-reviewed-name-spans-sha256";
pub const CLIENT_NAMES_KEY: &str = "client-names";
pub const ESTATE_NAMES_KEYS: [&str; 14] = [
    "cred-steward-seat", "friction-steward-seat", "tick-steward-seat", "local-operator-seat",
    "builder-seats", "gate-hosts", "fab-pins", "fab-node", "qwen27-provider", "predecessor",
    "deploy-project", "constitution-project-domain", "extra-not-projects", "credential-config-dirs",
];
pub const LICENCES: [&str; 3] = ["LICENSE", "LICENCE", "COPYING"];

const HOSTNAME_CODE_LABELS: [&str; 14] = [
    "threading", "self", "call", "settings", "config", "env", "rec",
    "forge", "rater", "events", "claude", "memory", "fab", "cliproxy-live-swap",
];
const PRIVATE_TLDS: [&str; 5] = [".local", ".internal", ".lan", ".corp", ".home.arpa"];

/// Default synthetic tailnet fixture addresses allowed in exported docs/tests.
pub fn default_tailnet_fixtures() -> BTreeSet<String> {
    [(100, 64, 0, 0), (100, 64, 0, 1), (100, 64, 0, 2), (100, 100, 1, 2)]
        .into_iter()
        .map(|(a, b, c, d)| format!("{a}.{b}.{c}.{d}"))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ScrubClass {
    Undecided, StaleRule, ReplaceShipsSource, PrivateNamesUnknown, PrivateNeedlesUnknown,
    PrivateName, EstateName, ClientName, PrivateNeedle, OwnerPath, TailnetAddress,
    Hostname, Secret, AiAuthoring, TooBig, NotAFile, PictureWords, LicenceMissing, DanglingRef,
    DanglingImport, DanglingPatch, HistoryUnmarked, SourceOnlyUnread, HistoryResidue,
    ReachDeclarationMissing, GraphDeclarationMissing, GateDrift, UnprovenGatedImport, ReachAdded, ReachUnavailable,
    PublicCopyInvalid,
}

impl ScrubClass {
    pub fn code(self) -> &'static str {
        match self {
            Self::Undecided => "UNDECIDED",
            Self::StaleRule => "STALE_RULE",
            Self::ReplaceShipsSource => "REPLACE_SHIPS_SOURCE",
            Self::PrivateNamesUnknown => "PRIVATE_NAMES_UNKNOWN",
            Self::PrivateNeedlesUnknown => "PRIVATE_NEEDLES_UNKNOWN",
            Self::PrivateName => "PRIVATE_NAME",
            Self::EstateName => "ESTATE_NAME",
            Self::ClientName => "CLIENT_NAME",
            Self::PrivateNeedle => "PRIVATE_NEEDLE",
            Self::OwnerPath => "OWNER_PATH",
            Self::TailnetAddress => "TAILNET_ADDRESS",
            Self::Hostname => "HOSTNAME",
            Self::Secret => "SECRET",
            Self::AiAuthoring => "AI_AUTHORING",
            Self::TooBig => "TOO_BIG",
            Self::NotAFile => "NOT_A_FILE",
            Self::PictureWords => "PICTURE_WORDS",
            Self::LicenceMissing => "LICENCE_MISSING",
            Self::DanglingRef => "DANGLING_REF",
            Self::DanglingImport => "DANGLING_IMPORT",
            Self::DanglingPatch => "DANGLING_PATCH",
            Self::HistoryUnmarked => "HISTORY_UNMARKED",
            Self::SourceOnlyUnread => "SOURCE_ONLY_UNREAD",
            Self::HistoryResidue => "HISTORY_RESIDUE",
            Self::ReachDeclarationMissing => "REACH_DECLARATION_MISSING",
            Self::GraphDeclarationMissing => "GRAPH_DECLARATION_MISSING",
            Self::GateDrift => "GATE_DRIFT",
            Self::UnprovenGatedImport => "UNPROVEN_GATED_IMPORT",
            Self::ReachAdded => "REACH_ADDED",
            Self::ReachUnavailable => "REACH_UNAVAILABLE",
            Self::PublicCopyInvalid => "PUBLIC_COPY_INVALID",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "UNDECIDED" => Some(Self::Undecided),
            "STALE_RULE" => Some(Self::StaleRule),
            "REPLACE_SHIPS_SOURCE" => Some(Self::ReplaceShipsSource),
            "PRIVATE_NAMES_UNKNOWN" => Some(Self::PrivateNamesUnknown),
            "PRIVATE_NEEDLES_UNKNOWN" => Some(Self::PrivateNeedlesUnknown),
            "PRIVATE_NAME" => Some(Self::PrivateName),
            "ESTATE_NAME" => Some(Self::EstateName),
            "CLIENT_NAME" => Some(Self::ClientName),
            "PRIVATE_NEEDLE" => Some(Self::PrivateNeedle),
            "OWNER_PATH" => Some(Self::OwnerPath),
            "TAILNET_ADDRESS" => Some(Self::TailnetAddress),
            "HOSTNAME" => Some(Self::Hostname),
            "SECRET" => Some(Self::Secret),
            "AI_AUTHORING" => Some(Self::AiAuthoring),
            "TOO_BIG" => Some(Self::TooBig),
            "NOT_A_FILE" => Some(Self::NotAFile),
            "PICTURE_WORDS" => Some(Self::PictureWords),
            "LICENCE_MISSING" => Some(Self::LicenceMissing),
            "DANGLING_REF" => Some(Self::DanglingRef),
            "DANGLING_IMPORT" => Some(Self::DanglingImport),
            "DANGLING_PATCH" => Some(Self::DanglingPatch),
            "HISTORY_UNMARKED" => Some(Self::HistoryUnmarked),
            "SOURCE_ONLY_UNREAD" => Some(Self::SourceOnlyUnread),
            "HISTORY_RESIDUE" => Some(Self::HistoryResidue),
            "REACH_DECLARATION_MISSING" => Some(Self::ReachDeclarationMissing),
            "GRAPH_DECLARATION_MISSING" => Some(Self::GraphDeclarationMissing),
            "GATE_DRIFT" => Some(Self::GateDrift),
            "UNPROVEN_GATED_IMPORT" => Some(Self::UnprovenGatedImport),
            "REACH_ADDED" => Some(Self::ReachAdded),
            "REACH_UNAVAILABLE" => Some(Self::ReachUnavailable),
            "PUBLIC_COPY_INVALID" => Some(Self::PublicCopyInvalid),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrubFinding {
    pub class: ScrubClass,
    pub location: String,
    pub detail: String,
}

impl ScrubFinding {
    pub fn new(class: ScrubClass, location: impl Into<String>, detail: impl Into<String>) -> Self {
        Self { class, location: location.into(), detail: detail.into() }
    }
}

impl fmt::Display for ScrubFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.class.code(), self.location, self.detail)
    }
}

/// Needle form: `(entry_number, lowercased_bytes, shape)`.
pub type NeedleForm = (usize, Vec<u8>, &'static str);

/// Loaded operator lists, secret patterns, and host/owner path forms.
pub struct ScrubLists {
    pub names: Result<Vec<String>, String>,
    pub estate: Vec<String>,
    pub clients: Vec<String>,
    pub needles: Result<Vec<NeedleForm>, String>,
    pub needles_empty: bool,
    pub patterns: Vec<(String, Regex)>,
    pub owner_needles: Vec<Vec<u8>>,
    approved_name_spans_sha256: Option<String>,
}

/// Export, follow and approval use the same estate-first selection. Resolve the
/// two files independently: a local names table need not have local needles.
pub(crate) fn resolve_list_file(global: Option<&Path>, filename: &str) -> PathBuf {
    if let Some(local) = global.map(|root| root.join(filename)).filter(|p| p.is_file()) {
        return local;
    }
    let (names, needles) = ScrubLists::default_paths(global);
    match filename {
        NAMES_FILE => names,
        NEEDLES_FILE => needles,
        _ => unreachable!("unknown export list"),
    }
}

/// Raw bytes and SHA-256 digests of the operator name and needle list files, read once per export
/// check so cache keys and `ScrubLists::from_raw` consume identical bytes (zero TOCTOU).
pub struct LoadedListRaw {
    pub names_raw: Option<Vec<u8>>,
    pub needles_raw: Option<Vec<u8>>,
    pub names_sha256: Option<String>,
    pub needles_sha256: Option<String>,
}

impl LoadedListRaw {
    pub fn read(names_path: &Path, needles_path: &Path) -> Self {
        let names_raw = read_regular(names_path).ok();
        let needles_raw = read_regular(needles_path).ok();
        let names_sha256 = names_raw.as_deref().map(sha256_hex);
        let needles_sha256 = needles_raw.as_deref().map(sha256_hex);
        Self { names_raw, needles_raw, names_sha256, needles_sha256 }
    }

    pub fn both_readable(&self) -> bool {
        self.names_sha256.is_some() && self.needles_sha256.is_some()
    }
}

impl ScrubLists {
    pub fn default_paths(global_fallback: Option<&Path>) -> (PathBuf, PathBuf) {
        let base = account_fleet_global()
            .or_else(|| global_fallback.map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from(".fleet/_global"));
        (base.join(NAMES_FILE), base.join(NEEDLES_FILE))
    }

    pub fn load(names_path: &Path, needles_path: &Path, author_email: &str, patterns_setting: Option<&str>) -> Self {
        let raw = LoadedListRaw::read(names_path, needles_path);
        Self::from_raw(
            names_path,
            raw.names_raw.as_deref(),
            needles_path,
            raw.needles_raw.as_deref(),
            author_email,
            patterns_setting,
        )
    }

    pub fn from_raw(
        names_path: &Path,
        names_raw: Option<&[u8]>,
        needles_path: &Path,
        needles_raw: Option<&[u8]>,
        author_email: &str,
        patterns_setting: Option<&str>,
    ) -> Self {
        let (names, estate, clients, approved_name_spans_sha256) = match names_raw {
            Some(raw) => {
                let p = parse_names_table(raw);
                let n = if p.private.is_empty() {
                    Err(format!("{} lists no private-names under {}; a scan with no list is not clean", names_path.display(), NAMES_KEYS.join(" or ")))
                } else {
                    Ok(p.private)
                };
                (n, p.estate, p.clients, p.approved_name_spans_sha256)
            }
            None => (Err(format!("{} cannot be read; a scan with no private-names list is not clean", names_path.display())), Vec::new(), Vec::new(), None),
        };
        let own = author_email.trim().to_ascii_lowercase();
        let (needles, needles_empty) = match needles_raw {
            Some(raw) => {
                let text = String::from_utf8_lossy(raw);
                let forms = parse_needle_forms(&text, &own);
                let empty = text.lines().map(str::trim).all(|l| l.is_empty() || l.starts_with('#'));
                (Ok(forms), empty)
            }
            None => (Err(format!("{} cannot be read; an empty file is the documented opt-out, an absent one is not", needles_path.display())), false),
        };
        let patterns = match patterns_setting.filter(|s| !s.trim().is_empty()).map(regex::secret_patterns) {
            Some(Ok(p)) => p,
            _ => regex::secret_patterns_default(),
        };
        Self { names, estate, clients, needles, needles_empty, patterns, owner_needles: collect_owner_needles(), approved_name_spans_sha256 }
    }

    // The operator approves all typed rows in declaration order, including their reasons.
    // A changed or unapproved policy leaves the ordinary name scan intact.
    pub(crate) fn approved_spans<'a>(&self, rows: &'a [super::ReviewedNameSpan]) -> &'a [super::ReviewedNameSpan] {
        let Some(expected) = self.approved_name_spans_sha256.as_deref() else { return &[] };
        if rows.is_empty() || !rows.iter().all(super::ReviewedNameSpan::valid) { return &[]; }
        let Ok(encoded) = serde_json::to_vec(rows) else { return &[] };
        if sha256_hex(&encoded) == expected { rows } else { &[] }
    }

    pub fn names_slice(&self) -> &[String] { self.names.as_deref().unwrap_or(&[]) }
    pub fn needles_slice(&self) -> &[NeedleForm] { self.needles.as_deref().unwrap_or(&[]) }

    pub fn list_refusals(&self) -> Vec<ScrubFinding> {
        let mut out = Vec::new();
        if let Err(why) = &self.names {
            out.push(ScrubFinding::new(ScrubClass::PrivateNamesUnknown, NAMES_FILE, why.clone()));
        }
        if let Err(why) = &self.needles {
            out.push(ScrubFinding::new(ScrubClass::PrivateNeedlesUnknown, NEEDLES_FILE, why.clone()));
        }
        out
    }
}

#[derive(Default)]
struct ParsedNames {
    private: Vec<String>, estate: Vec<String>, clients: Vec<String>,
    approved_name_spans_sha256: Option<String>,
}

fn push_unique_lower(dst: &mut Vec<String>, val: &str) {
    let norm = val.trim().to_ascii_lowercase();
    if !norm.is_empty() && !dst.contains(&norm) { dst.push(norm); }
}

fn collect_words(v: Option<&Value>, dst: &mut Vec<String>) {
    match v {
        Some(Value::Array(arr)) => for item in arr { if let Some(s) = item.as_str() { push_unique_lower(dst, s); } },
        Some(Value::String(s)) => push_unique_lower(dst, s),
        _ => {}
    }
}

fn parse_names_table(raw: &[u8]) -> ParsedNames {
    let mut out = ParsedNames::default();
    let Ok(Value::Object(table)) = serde_json::from_slice::<Value>(raw) else { return out };
    out.approved_name_spans_sha256 = table.get(APPROVED_NAME_SPANS_KEY)
        .and_then(Value::as_str).filter(|s| super::is_lower_sha256(s)).map(str::to_owned);
    for key in NAMES_KEYS { collect_words(table.get(key), &mut out.private); }
    for key in ESTATE_NAMES_KEYS { collect_words(table.get(key), &mut out.estate); }
    collect_words(table.get(CLIENT_NAMES_KEY), &mut out.clients);
    out
}

pub fn account_fleet_global() -> Option<PathBuf> {
    let uid = fleetd_infra::peer::effective_uid();
    if let Ok(Some(home)) = account::home(Account::Uid(uid)) {
        if !home.is_empty() { return Some(PathBuf::from(home).join(".fleet").join("_global")); }
    }
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(".fleet").join("_global"))
}

fn dash_encode(s: &str) -> String {
    s.trim_start_matches('~').chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn collect_owner_needles() -> Vec<Vec<u8>> {
    let mut candidates = BTreeSet::new();
    let uid = fleetd_infra::peer::effective_uid();
    if let Ok(Some(home)) = account::home(Account::Uid(uid)) {
        let h = home.to_string_lossy().trim_end_matches('/').to_owned();
        if h.len() > 1 { candidates.insert(h.to_ascii_lowercase()); }
    }
    if let Ok(home) = std::env::var("HOME") {
        let h = home.trim_end_matches('/').to_owned();
        if h.len() > 1 && h != "/root" && h != "/tmp" { candidates.insert(h.to_ascii_lowercase()); }
    }
    let mut out = Vec::new();
    for h in candidates {
        out.push(h.as_bytes().to_vec());
        let dashed = dash_encode(&h);
        if !dashed.trim_matches('-').is_empty() && dashed != h { out.push(dashed.into_bytes()); }
    }
    out
}

fn needle_shape(needle: &str) -> &'static str {
    if needle.contains('@') { "address" } else if needle.contains('/') || needle.starts_with('~') { "path" } else { "word" }
}

fn parse_needle_forms(text: &str, own_email: &str) -> Vec<NeedleForm> {
    let mut out = Vec::new();
    for (idx, needle) in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).enumerate() {
        let number = idx + 1;
        let low = needle.to_ascii_lowercase();
        if !own_email.is_empty() && low == own_email { continue; }
        let shape = needle_shape(needle);
        out.push((number, low.as_bytes().to_vec(), shape));
        if shape == "path" {
            let dashed = dash_encode(&low);
            if !dashed.trim_matches('-').is_empty() && dashed != low { out.push((number, dashed.into_bytes(), shape)); }
        }
    }
    out
}

/// Pre-indexed ASCII word/hyphenated name matcher for O(1) lookup without per-word allocations.
struct NameIndex<'a> {
    map: HashMap<&'a str, usize>,
    multi_first: HashSet<&'a str>,
}

impl<'a> NameIndex<'a> {
    fn new(names: &'a [String]) -> Self {
        let mut map = HashMap::with_capacity(names.len());
        let mut multi_first = HashSet::new();
        for (i, n) in names.iter().enumerate() {
            map.entry(n.as_str()).or_insert(i + 1);
            if let Some((first, _)) = n.split_once('-') {
                multi_first.insert(first);
            }
        }
        Self { map, multi_first }
    }

    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn visit_matches(
        &self,
        folded: &str,
        words: &[(usize, usize)],
        joined: &mut String,
        mut on_match: impl FnMut(usize, usize, usize),
    ) {
        if self.map.is_empty() || words.is_empty() { return; }
        let b = folded.as_bytes();
        for (k, &(start, end)) in words.iter().enumerate() {
            let word = &folded[start..end];
            if let Some(&n) = self.map.get(word) { on_match(start, end, n); }
            if !self.multi_first.contains(word) { continue; }
            joined.clear();
            joined.push_str(word);
            let mut cur_end = end;
            for &(nstart, nend) in words.iter().skip(k + 1).take(3) {
                if nstart == cur_end + 1 && matches!(b[cur_end], b'-' | b'.' | b'_') {
                    joined.push('-');
                    joined.push_str(&folded[nstart..nend]);
                    cur_end = nend;
                    if let Some(&n) = self.map.get(joined.as_str()) { on_match(start, cur_end, n); }
                } else {
                    break;
                }
            }
        }
    }

    fn spans_into(&self, folded: &str, words: &[(usize, usize)], joined: &mut String, out: &mut Vec<(usize, usize, usize)>) {
        out.clear();
        self.visit_matches(folded, words, joined, |s, e, n| out.push((s, e, n)));
    }

    fn hits_into(&self, folded: &str, words: &[(usize, usize)], joined: &mut String, out: &mut Vec<usize>) {
        out.clear();
        self.visit_matches(folded, words, joined, |_, _, n| out.push(n));
        if out.len() > 1 { out.sort_unstable(); out.dedup(); }
    }
}

fn fill_ascii_words(b: &[u8], out: &mut Vec<(usize, usize)>) {
    out.clear();
    let mut i = 0usize;
    while i < b.len() {
        if b[i].is_ascii_alphanumeric() {
            let s = i;
            i += 1;
            while i < b.len() && b[i].is_ascii_alphanumeric() {
                i += 1;
            }
            out.push((s, i));
        } else {
            i += 1;
        }
    }
}

/// Find `(start, end, entry_number)` spans of whole-word or hyphen/dot/underscore-joined names in `line`.
pub fn name_spans(line: &str, names: &[String]) -> Vec<(usize, usize, usize)> {
    if names.is_empty() {
        return Vec::new();
    }
    let folded = line.to_ascii_lowercase();
    let mut words = Vec::new();
    fill_ascii_words(folded.as_bytes(), &mut words);
    let idx = NameIndex::new(names);
    let mut joined = String::new();
    let mut found = Vec::new();
    idx.spans_into(&folded, &words, &mut joined, &mut found);
    found
}

/// The names table's entries under `keys`, in key order, each trimmed, lower-cased and kept once: the land measure's list
/// (export/land.rs), read by this module's loader from the same file the export reads, the keys named by the base's
/// checks/settings.json (`leak.names_keys`). Err when the file does not read or lists nothing under those keys.
/// Parses directly from already-read raw bytes so cache digesting and parsing share one exact read with zero TOCTOU window.
pub(crate) fn names_for_keys_from_bytes(raw: &[u8], keys: &[String]) -> Result<Vec<String>, String> {
    let Ok(Value::Object(table)) = serde_json::from_slice::<Value>(raw) else {
        return Err("the names table is not a JSON object".to_owned());
    };
    let mut out = Vec::new();
    for key in keys { collect_words(table.get(key.as_str()), &mut out); }
    if out.is_empty() { return Err("the names table lists no name under the policy's keys".to_owned()); }
    Ok(out)
}

pub fn name_parts(names: &[String]) -> Vec<Vec<String>> {
    names.iter().map(|n| ascii_words(n.as_bytes()).into_iter().map(|(s, e)| String::from_utf8_lossy(&n.as_bytes()[s..e]).to_ascii_lowercase()).collect()).collect()
}

fn ascii_words(b: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphanumeric() {
            let s = i;
            while i < b.len() && b[i].is_ascii_alphanumeric() { i += 1; }
            out.push((s, i));
        } else {
            i += 1;
        }
    }
    out
}

/// `(start, end, entry)` of each name in `line`: its words in order, each joined to the next by exactly one "-", "." or
/// "_" (checks' nameSpansWith: any number of words). `parts` is name_parts of the list; entry numbers start at 1.
pub fn word_name_spans(line: &[u8], parts: &[Vec<String>]) -> Vec<(usize, usize, usize)> {
    let locs = ascii_words(line);
    let words: Vec<String> = locs.iter().map(|&(s, e)| String::from_utf8_lossy(&line[s..e]).to_ascii_lowercase()).collect();
    let mut out = Vec::new();
    for i in 0..locs.len() {
        for (n, name) in parts.iter().enumerate() {
            if name.is_empty() || i + name.len() > locs.len() { continue; }
            let hit = name.iter().enumerate().all(|(j, part)| {
                words[i + j] == *part
                    && (j == 0 || (locs[i + j].0 == locs[i + j - 1].1 + 1 && matches!(line[locs[i + j - 1].1], b'-' | b'.' | b'_')))
            });
            if hit { out.push((locs[i].0, locs[i + name.len() - 1].1, n + 1)); }
        }
    }
    out
}

/// A path as a finding may print it: each name in it written as its entry number, never its value.
pub fn mask_name_spans(path: &str, parts: &[Vec<String>]) -> String {
    let mut spans = word_name_spans(path.as_bytes(), parts);
    if spans.is_empty() { return path.to_owned(); }
    spans.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    let (mut out, mut at) = (String::new(), 0usize);
    for (s, e, n) in spans {
        if s < at { at = at.max(e); continue; }   // overlapping: the masked span grows, never prints the rest
        out.push_str(&path[at..s]);
        out.push_str(&format!("<private-name entry {n}>"));
        at = e;
    }
    out.push_str(&path[at..]);
    out
}

pub fn name_hits(line: &str, names: &[String]) -> Vec<usize> {
    distinct_entries(name_spans(line, names))
}

fn distinct_entries(spans: Vec<(usize, usize, usize)>) -> Vec<usize> {
    let mut hits: Vec<usize> = spans.into_iter().map(|(_, _, n)| n).collect();
    hits.sort_unstable();
    hits.dedup();
    hits
}

pub fn needle_hits(folded: &[u8], needles: &[NeedleForm]) -> Vec<(usize, &'static str)> {
    let mut hits: Vec<(usize, &'static str)> = needles
        .iter()
        .filter(|(_, n, _)| !n.is_empty() && folded.windows(n.len()).any(|w| w == n.as_slice()))
        .map(|(num, _, shape)| (*num, *shape))
        .collect();
    hits.sort_unstable();
    hits.dedup();
    hits
}

/// Mask any private name or needle inside `text` so refusal messages never print raw values.
pub fn mask_sensitive(text: &str, names: &[String], needles: &[NeedleForm]) -> String {
    // Collect all spans against the original text in one pass so placeholders (`<private-name N>`,
    // `<needle N>`) are never re-scanned (preventing infinite loops on needles like `"needle"` or
    // `"1"`). ASCII-only lowercasing preserves 1-to-1 UTF-8 byte offsets even across case-expanding
    // characters like `İ` (`U+0130`).
    let mut spans: Vec<(usize, usize, bool, usize)> = name_spans(text, names)
        .into_iter()
        .map(|(start, end, n)| (start, end, false, n))
        .collect();
    if !needles.is_empty() {
        let low = text.to_ascii_lowercase();
        debug_assert_eq!(low.len(), text.len());
        for (number, needle, _) in needles {
            let pat = String::from_utf8_lossy(needle).to_ascii_lowercase();
            if pat.is_empty() { continue; }
            let mut cursor = 0usize;
            while let Some(rel) = low[cursor..].find(&pat) {
                let start = cursor + rel;
                let end = start + pat.len();
                spans.push((start, end, true, *number));
                cursor = end;
            }
        }
    }
    if spans.is_empty() { return text.to_owned(); }
    spans.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)).then_with(|| a.3.cmp(&b.3)));
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end, is_needle, n) in spans {
        if start < cursor { continue; }
        out.push_str(&text[cursor..start]);
        let tag = if is_needle { format!("<needle {n}>") } else { format!("<private-name {n}>") };
        out.push_str(&tag);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

pub fn line_id(line: &[u8]) -> String {
    let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
    sha256_hex(trimmed)[..ADMIT_ID_LEN].to_ascii_uppercase()
}

pub fn parse_secret_admissions(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for row in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some((id, why)) = row.split_once([' ', '\t']) {
            let why = why.trim();
            if id.len() == ADMIT_ID_LEN && id.bytes().all(|b| b.is_ascii_hexdigit()) && !why.is_empty() {
                out.insert(id.to_ascii_uppercase(), why.to_owned());
            }
        }
    }
    out
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return false;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let last = haystack.len() - needle.len();
    let mut i = 0usize;
    while i <= last {
        let Some(off) = haystack[i..=last].iter().position(|&b| b == first) else {
            return false;
        };
        let pos = i + off;
        if haystack[pos + 1..pos + needle.len()] == *rest {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// Detect tailnet CGNAT IPv4 (`100.64.0.0/10`), Tailscale IPv6 (an `fd7a:` prefix), or the tailnet suffix built below.
pub fn has_tailnet_hit(line: &str, fixtures: &BTreeSet<String>) -> bool {
    has_tailnet_hit_folded(&line.to_ascii_lowercase(), fixtures)
}

fn has_tailnet_hit_folded(low: &str, fixtures: &BTreeSet<String>) -> bool {
    if low.contains(concat!(".ts", ".net")) {
        return true;
    }
    let bytes = low.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = low[pos..].find("100.") {
        let i = pos + rel;
        pos = i + 4;
        if i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'.') {
            continue;
        }
        let mut end = i + 4;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
            end += 1;
        }
        let tok = low[i..end].trim_end_matches('.');
        let mut parts = tok.split('.');
        let valid = match (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(a), Some(b), Some(c), Some(d), None) => matches!(
                (a.parse::<u8>(), b.parse::<u8>(), c.parse::<u8>(), d.parse::<u8>()),
                (Ok(100), Ok(64..=127), Ok(_), Ok(_))
            ),
            _ => false,
        };
        if valid && !fixtures.contains(tok) {
            return true;
        }
    }
    pos = 0;
    while let Some(rel) = low[pos..].find("fd7a:115c:a1e0:") {
        let i = pos + rel;
        pos = i + "fd7a:115c:a1e0:".len();
        if i > 0 && (bytes[i - 1].is_ascii_hexdigit() || bytes[i - 1] == b':') {
            continue;
        }
        let mut end = pos;
        while end < bytes.len() && (bytes[end].is_ascii_hexdigit() || bytes[end] == b':') {
            end += 1;
        }
        let tok = &low[i..end];
        let host_part = tok.as_bytes().get("fd7a:115c:a1e0:".len()).is_some_and(u8::is_ascii_hexdigit);
        if host_part && !fixtures.contains(tok) {
            return true;
        }
    }
    false
}

/// Detect private-use hostnames (`*.local`, `*.internal`, `*.lan`, `*.corp`, `*.home.arpa`).
pub fn has_private_hostname_hit(line: &str, fixtures: &BTreeSet<String>) -> bool {
    has_private_hostname_hit_folded(&line.to_ascii_lowercase(), fixtures)
}

fn has_private_hostname_hit_folded(low: &str, fixtures: &BTreeSet<String>) -> bool {
    let b = low.as_bytes();
    if !b.contains(&b'.') {
        return false;
    }
    for tld in PRIVATE_TLDS {
        let mut offset = 0usize;
        while let Some(pos) = low[offset..].find(tld) {
            let (abs, after) = (offset + pos, offset + pos + tld.len());
            offset = after;
            if after < b.len() && (b[after].is_ascii_alphanumeric() || matches!(b[after], b'_' | b'.' | b'-')) {
                continue;
            }
            let mut start = abs;
            while start > 0 && (b[start - 1].is_ascii_alphanumeric() || matches!(b[start - 1], b'_' | b'-')) {
                start -= 1;
            }
            if start == abs || !b[start].is_ascii_alphanumeric() {
                continue;
            }
            if start > 0 && matches!(b[start - 1], b'.' | b'_' | b'\\' | b'-') {
                continue;
            }
            let (label, host) = (&low[start..abs], &low[start..after]);
            if HOSTNAME_CODE_LABELS.contains(&label) || fixtures.contains(host) {
                continue;
            }
            return true;
        }
    }
    false
}

/// Exact-sound prefilter for the shipped `SECRET_PATTERNS_DEFAULT` shapes so lines that cannot
/// possibly match skip `regex_lite`'s PikeVM; custom patterns always evaluate unconditionally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PatternPrefilter {
    Always,
    Bytes(&'static [u8]),
    Bytes2(&'static [u8], &'static [u8]),
    Hex64Line,
}

impl PatternPrefilter {
    fn for_regex(rx: &Regex) -> Self {
        use std::sync::OnceLock;
        static DEFAULTS: OnceLock<Vec<(String, PatternPrefilter)>> = OnceLock::new();
        let table = DEFAULTS.get_or_init(|| {
            const PREFILTERS: [(&str, PatternPrefilter); 11] = [
                ("anthropic key", PatternPrefilter::Bytes(b"sk-ant-")),
                ("api key", PatternPrefilter::Bytes(b"sk-")),
                ("github token", PatternPrefilter::Bytes2(b"gh", b"_")),
                ("github pat", PatternPrefilter::Bytes(b"github_pat_")),
                ("aws access key", PatternPrefilter::Bytes(b"AKIA")),
                ("slack token", PatternPrefilter::Bytes2(b"xox", b"-")),
                ("private key", PatternPrefilter::Bytes(b"PRIVATE KEY-----")),
                ("jwt", PatternPrefilter::Bytes(b"eyJ")),
                ("bearer header", PatternPrefilter::Bytes2(b"Bearer", b"uthorization")),
                ("seat token env", PatternPrefilter::Bytes(b"ANTHROPIC_AUTH_TOKEN")),
                ("bare seat token", PatternPrefilter::Hex64Line),
            ];
            fleetd_infra::regex::SECRET_PATTERNS_DEFAULT
                .iter()
                .filter_map(|(label, raw)| {
                    let compiled = fleetd_infra::regex::python(raw).ok()?;
                    let pre = PREFILTERS.iter().find(|(l, _)| l == label).map_or(PatternPrefilter::Always, |(_, p)| *p);
                    Some((compiled.as_str().to_owned(), pre))
                })
                .collect()
        });
        table.iter().find(|(pat, _)| pat == rx.as_str()).map_or(Self::Always, |(_, pre)| *pre)
    }

    fn may_match(self, line: &str) -> bool {
        let b = line.as_bytes();
        match self {
            Self::Always => true,
            Self::Bytes(needle) => contains_bytes(b, needle),
            Self::Bytes2(a, c) => contains_bytes(b, a) && contains_bytes(b, c),
            Self::Hex64Line => {
                if b.len() < 64 {
                    return false;
                }
                let s = line.trim();
                s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            }
        }
    }
}

struct ScrubPlan<'a> {
    cfg: &'a ScrubConfig<'a>,
    names: NameIndex<'a>,
    estate: NameIndex<'a>,
    clients: NameIndex<'a>,
    patterns: Vec<(&'a str, &'a Regex, PatternPrefilter)>,
}

impl<'a> ScrubPlan<'a> {
    fn new(cfg: &'a ScrubConfig<'a>) -> Self {
        Self {
            cfg,
            names: NameIndex::new(cfg.lists.names_slice()),
            estate: NameIndex::new(&cfg.lists.estate),
            clients: NameIndex::new(&cfg.lists.clients),
            patterns: cfg
                .lists
                .patterns
                .iter()
                .map(|(label, rx)| (label.as_str(), rx, PatternPrefilter::for_regex(rx)))
                .collect(),
        }
    }

    fn first_secret_match(&self, text: &str) -> Option<&'a str> {
        self.patterns
            .iter()
            .find(|(_, rx, pre)| pre.may_match(text) && rx.is_match(text))
            .map(|(label, _, _)| *label)
    }
}

#[derive(Debug, Clone)]
pub struct TreeEntry { pub mode: String, pub kind: String, pub oid: String }

pub struct ScrubConfig<'a> {
    pub lists: &'a ScrubLists,
    pub admitted_secrets: &'a BTreeMap<String, String>,
    pub max_file_bytes: usize,
    pub tailnet_fixtures: &'a BTreeSet<String>,
    pub hostname_fixtures: &'a BTreeSet<String>,
    pub estate_allowed: &'a BTreeSet<String>,
    pub reviewed_name_spans: &'a [super::ReviewedNameSpan],
    pub require_licence: bool,
}

pub struct ScrubReport { pub refusals: Vec<ScrubFinding>, pub warnings: Vec<String> }

/// Per-blob content scrub verdict cached across exports under a complete policy digest.
/// Stores only the blob's byte length and its content findings/warnings (never raw blob bytes).
/// Serialize/Deserialize let `verdictdisk` persist the same verdict under the fleet global state
/// dir; the disk record re-checks the full key digest before serving it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CachedScrubVerdict {
    pub blob_len: usize,
    pub refusals: Vec<ScrubFinding>,
    pub warnings: Vec<String>,
}

pub(crate) type NewlyComputedVerdict = (String, String, String, CachedScrubVerdict);

pub fn scrub_tree(kept: &BTreeMap<String, TreeEntry>, blobs: &BTreeMap<String, Vec<u8>>, cfg: &ScrubConfig<'_>) -> ScrubReport {
    scrub_tree_with_verdicts(kept, blobs, cfg, &std::collections::HashMap::new()).0
}

pub(crate) fn scrub_tree_with_verdicts(
    kept: &BTreeMap<String, TreeEntry>,
    blobs: &BTreeMap<String, Vec<u8>>,
    cfg: &ScrubConfig<'_>,
    cached_verdicts: &std::collections::HashMap<String, CachedScrubVerdict>,
) -> (ScrubReport, Vec<NewlyComputedVerdict>) {
    let (names, needles) = (cfg.lists.names_slice(), cfg.lists.needles_slice());
    let approved = cfg.lists.approved_spans(cfg.reviewed_name_spans);
    let plan = ScrubPlan::new(cfg);

    enum SlotAction<'a> {
        Cached(&'a CachedScrubVerdict),
        Pending {
            path: &'a String,
            seen: String,
            entry: &'a TreeEntry,
            body: &'a [u8],
        },
        Done,
    }
    struct Slot<'a> {
        path_refusals: Vec<ScrubFinding>,
        action: SlotAction<'a>,
    }

    let mut slots: Vec<Slot<'_>> = Vec::with_capacity(kept.len());
    let mut pending_indices: Vec<usize> = Vec::new();
    let mut words = Vec::new();
    let mut joined = String::new();
    let mut hits = Vec::new();

    for (path, entry) in kept {
        let mut path_refusals = Vec::new();
        let seen = mask_sensitive(path, names, needles);
        let folded_path = path.to_ascii_lowercase();
        fill_ascii_words(folded_path.as_bytes(), &mut words);
        plan.names.hits_into(&folded_path, &words, &mut joined, &mut hits);
        for &num in &hits {
            path_refusals.push(ScrubFinding::new(ScrubClass::PrivateName, &seen, format!("the path names private-name entry {num}")));
        }
        for (num, shape) in needle_hits(folded_path.as_bytes(), needles) {
            path_refusals.push(ScrubFinding::new(ScrubClass::PrivateNeedle, &seen, format!("the path carries needle {num} ({shape})")));
        }
        plan.estate.hits_into(&folded_path, &words, &mut joined, &mut hits);
        for &num in &hits {
            if !cfg.estate_allowed.contains(&cfg.lists.estate[num - 1]) {
                path_refusals.push(ScrubFinding::new(ScrubClass::EstateName, &seen, format!("the path names estate-name entry {num}")));
            }
        }
        plan.clients.hits_into(&folded_path, &words, &mut joined, &mut hits);
        for &num in &hits {
            path_refusals.push(ScrubFinding::new(ScrubClass::ClientName, &seen, format!("the path names client-name entry {num}")));
        }
        scrub_path_shapes(&seen, path, &folded_path, cfg, &plan, &mut path_refusals);

        let action = if entry.kind != "blob" {
            path_refusals.push(ScrubFinding::new(ScrubClass::NotAFile, &seen, format!("is a {} (mode {}), not a file", entry.kind, entry.mode)));
            SlotAction::Done
        } else if let Some(verdict) = cached_verdicts.get(path) {
            SlotAction::Cached(verdict)
        } else if let Some(body) = blobs.get(&entry.oid) {
            pending_indices.push(slots.len());
            SlotAction::Pending { path, seen, entry, body }
        } else {
            path_refusals.push(ScrubFinding::new(ScrubClass::NotAFile, &seen, format!("blob {} could not be read", entry.oid)));
            SlotAction::Done
        };
        slots.push(Slot { path_refusals, action });
    }

    let scrub_one = |slot_idx: usize| -> (usize, CachedScrubVerdict) {
        let SlotAction::Pending { path, seen, entry, body } = &slots[slot_idx].action else {
            unreachable!()
        };
        let (mut file_refusals, mut file_warnings) = (Vec::new(), Vec::new());
        if body.len() > cfg.max_file_bytes {
            file_refusals.push(ScrubFinding::new(ScrubClass::TooBig, seen, format!("is {} bytes, over max_file_bytes {}", body.len(), cfg.max_file_bytes)));
        }
        // Only a real projected tree entry proves the path and mode. Never match a
        // display label from history, an identity, or a redacted path instead.
        let mut digest = None;
        let sites: Vec<_> = approved.iter()
            .filter(|r| entry.mode == "100644" && r.mode == entry.mode && r.path == **path)
            .filter(|r| digest.get_or_insert_with(|| sha256_hex(body)) == &r.sha256)
            .map(|r| (r.line, r.start, r.end))
            .collect();
        scrub_content_with_plan(seen, &entry.mode, body, &plan, &mut file_refusals, &mut file_warnings, &sites);
        (
            slot_idx,
            CachedScrubVerdict {
                blob_len: body.len(),
                refusals: file_refusals,
                warnings: file_warnings,
            },
        )
    };

    let mut fresh: Vec<Option<CachedScrubVerdict>> = (0..slots.len()).map(|_| None).collect();
    let workers = if pending_indices.len() >= 16 {
        std::thread::available_parallelism().map_or(1, usize::from).min(8).min(pending_indices.len())
    } else {
        1
    };
    if workers > 1 {
        let cursor = AtomicUsize::new(0);
        let parts: Vec<Vec<(usize, CachedScrubVerdict)>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    s.spawn(|| fleetd_infra::dutyio::fold("export-scrub", || {
                        let mut local = Vec::new();
                        loop {
                            let idx = cursor.fetch_add(1, Ordering::Relaxed);
                            let Some(&slot_idx) = pending_indices.get(idx) else {
                                break;
                            };
                            local.push(scrub_one(slot_idx));
                        }
                        local
                    }))
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("scrub worker")).collect()
        });
        for part in parts {
            for (slot_idx, verdict) in part {
                fresh[slot_idx] = Some(verdict);
            }
        }
    } else {
        for &slot_idx in &pending_indices {
            let (idx, verdict) = scrub_one(slot_idx);
            fresh[idx] = Some(verdict);
        }
    }

    let (mut refusals, mut warnings, mut computed) = (Vec::new(), Vec::new(), Vec::new());
    for (slot, verdict_opt) in slots.into_iter().zip(fresh) {
        refusals.extend(slot.path_refusals);
        match slot.action {
            SlotAction::Done => {}
            SlotAction::Cached(verdict) => {
                refusals.extend(verdict.refusals.iter().cloned());
                warnings.extend(verdict.warnings.iter().cloned());
            }
            SlotAction::Pending { path, entry, .. } => {
                let verdict = verdict_opt.expect("pending blob scrubbed");
                refusals.extend(verdict.refusals.iter().cloned());
                warnings.extend(verdict.warnings.iter().cloned());
                computed.push((path.clone(), entry.mode.clone(), entry.oid.clone(), verdict));
            }
        }
    }
    if cfg.require_licence {
        let has_lic = kept.keys().any(|p| !p.contains('/') && LICENCES.iter().any(|l| p.split('.').next().unwrap_or("").eq_ignore_ascii_case(l)));
        if !has_lic {
            refusals.push(ScrubFinding::new(ScrubClass::LicenceMissing, "(root)", "no LICENSE, LICENCE or COPYING at the root of what ships"));
        }
    }
    (ScrubReport { refusals, warnings }, computed)
}

/// The shape classes a kept path can carry beyond the named lists: an owner path (a dash-encoded one is how a transcript
/// folder is named), a tailnet address or name, a private-use hostname, a secret shape.
fn scrub_path_shapes(seen: &str, path: &str, folded: &str, cfg: &ScrubConfig<'_>, plan: &ScrubPlan<'_>, refusals: &mut Vec<ScrubFinding>) {
    if cfg.lists.owner_needles.iter().any(|on| contains_bytes(folded.as_bytes(), on)) {
        refusals.push(ScrubFinding::new(ScrubClass::OwnerPath, seen, "the path names this account's home path"));
    }
    if has_tailnet_hit(path, cfg.tailnet_fixtures) {
        refusals.push(ScrubFinding::new(ScrubClass::TailnetAddress, seen, "the path carries a tailnet address"));
    }
    if has_private_hostname_hit(path, cfg.hostname_fixtures) {
        refusals.push(ScrubFinding::new(ScrubClass::Hostname, seen, "the path carries a private-use hostname"));
    }
    if let Some(label) = plan.first_secret_match(path) {
        refusals.push(ScrubFinding::new(ScrubClass::Secret, seen, format!("the path matches {label:?}")));
    }
}

pub fn scrub_bytes(seen: &str, mode: &str, body: &[u8], cfg: &ScrubConfig<'_>, refusals: &mut Vec<ScrubFinding>, warnings: &mut Vec<String>) {
    let plan = ScrubPlan::new(cfg);
    scrub_content_with_plan(seen, mode, body, &plan, refusals, warnings, &[]);
}

/// Scan `body` honoring caller-verified operator-approved `sites` (used by `audit_target_history`
/// only after proving every tree entry referencing the blob matches the approved path, mode, and SHA-256).
pub(crate) fn scrub_bytes_with_sites(
    seen: &str,
    mode: &str,
    body: &[u8],
    cfg: &ScrubConfig<'_>,
    sites: &[(usize, usize, usize)],
    refusals: &mut Vec<ScrubFinding>,
    warnings: &mut Vec<String>,
) {
    let plan = ScrubPlan::new(cfg);
    scrub_content_with_plan(seen, mode, body, &plan, refusals, warnings, sites);
}

fn scrub_content_with_plan(
    seen: &str, mode: &str, body: &[u8], plan: &ScrubPlan<'_>, refusals: &mut Vec<ScrubFinding>,
    warnings: &mut Vec<String>, sites: &[(usize, usize, usize)],
) {
    let cfg = plan.cfg;
    let needles = cfg.lists.needles_slice();
    let picture = if mode == "120000" { None } else { super::picture::readable(body) };
    // A refused picture is scanned whole, so what it carries is named as well.
    let body = match &picture {
        None => body,
        Some(Err(why)) => {
            refusals.push(ScrubFinding::new(ScrubClass::PictureWords, seen, *why));
            body
        }
        Some(Ok(readable)) => {
            warnings.push(format!("PICTURE: {seen}: a person must look at it; this check cannot read what its pixels show"));
            readable.as_slice()
        }
    };
    let need_words = !plan.names.is_empty() || !plan.estate.is_empty() || !plan.clients.is_empty();
    let mut folded_raw = Vec::new();
    let mut folded_fallback = String::new();
    let mut words = Vec::new();
    let mut joined = String::new();
    let mut spans = Vec::new();
    let mut hits = Vec::new();
    let mut needle_matches: Vec<(usize, &'static str)> = Vec::new();
    let fmt_loc = |idx: usize| -> String {
        if mode == "120000" {
            format!("{seen} (link target)")
        } else {
            format!("{seen}:{}", idx + 1)
        }
    };

    for (idx, raw_line) in body.split(|b| *b == b'\n').enumerate() {
        folded_raw.clear();
        folded_raw.extend(raw_line.iter().map(u8::to_ascii_lowercase));
        let lossy_owned;
        let (trimmed, folded_trimmed): (&str, &str) = match std::str::from_utf8(raw_line) {
            Ok(s) => {
                let t = s.strip_suffix('\r').unwrap_or(s);
                let ft = std::str::from_utf8(folded_raw.strip_suffix(b"\r").unwrap_or(&folded_raw)).unwrap_or("");
                (t, ft)
            }
            Err(_) => {
                lossy_owned = String::from_utf8_lossy(raw_line);
                let t = lossy_owned.strip_suffix('\r').unwrap_or(&lossy_owned);
                folded_fallback.clear();
                folded_fallback.push_str(t);
                folded_fallback.make_ascii_lowercase();
                (t, folded_fallback.as_str())
            }
        };
        let mut loc_cache: Option<String> = None;
        let line_loc = |cache: &mut Option<String>| -> String { cache.get_or_insert_with(|| fmt_loc(idx)).clone() };

        if need_words {
            fill_ascii_words(folded_trimmed.as_bytes(), &mut words);
            if !plan.names.is_empty() {
                plan.names.spans_into(folded_trimmed, &words, &mut joined, &mut spans);
                if !spans.is_empty() {
                    if !sites.is_empty() {
                        spans.retain(|&(start, end, _)| {
                            if sites.contains(&(idx + 1, start, end)) {
                                let loc = line_loc(&mut loc_cache);
                                warnings.push(format!("PRIVATE_NAME collision: {loc} (reviewed source span)"));
                                return false;
                            }
                            true
                        });
                    }
                    hits.clear();
                    hits.extend(spans.iter().map(|&(_, _, n)| n));
                    if hits.len() > 1 {
                        hits.sort_unstable();
                        hits.dedup();
                    }
                    for &num in &hits {
                        let loc = line_loc(&mut loc_cache);
                        refusals.push(ScrubFinding::new(ScrubClass::PrivateName, loc, format!("names private-name entry {num}")));
                    }
                }
            }
            if !plan.estate.is_empty() {
                plan.estate.hits_into(folded_trimmed, &words, &mut joined, &mut hits);
                for &num in &hits {
                    let loc = line_loc(&mut loc_cache);
                    if cfg.estate_allowed.contains(&cfg.lists.estate[num - 1]) {
                        warnings.push(format!("ESTATE_NAME admitted: {loc} names estate-name entry {num}"));
                    } else {
                        refusals.push(ScrubFinding::new(ScrubClass::EstateName, loc, format!("names estate-name entry {num}")));
                    }
                }
            }
            if !plan.clients.is_empty() {
                plan.clients.hits_into(folded_trimmed, &words, &mut joined, &mut hits);
                for &num in &hits {
                    let loc = line_loc(&mut loc_cache);
                    refusals.push(ScrubFinding::new(ScrubClass::ClientName, loc, format!("names client-name entry {num}")));
                }
            }
        }
        if !needles.is_empty() {
            needle_matches.clear();
            for (num, needle, shape) in needles {
                if contains_bytes(&folded_raw, needle) {
                    needle_matches.push((*num, *shape));
                }
            }
            if !needle_matches.is_empty() {
                if needle_matches.len() > 1 {
                    needle_matches.sort_unstable();
                    needle_matches.dedup();
                }
                for &(num, shape) in &needle_matches {
                    let loc = line_loc(&mut loc_cache);
                    refusals.push(ScrubFinding::new(ScrubClass::PrivateNeedle, loc, format!("carries needle {num} ({shape})")));
                }
            }
        }
        if cfg.lists.owner_needles.iter().any(|on| contains_bytes(&folded_raw, on)) {
            let loc = line_loc(&mut loc_cache);
            refusals.push(ScrubFinding::new(ScrubClass::OwnerPath, loc, "names this account's home path"));
        }
        if has_tailnet_hit_folded(folded_trimmed, cfg.tailnet_fixtures) {
            let loc = line_loc(&mut loc_cache);
            refusals.push(ScrubFinding::new(ScrubClass::TailnetAddress, loc, "carries a tailnet address not in tailnet_fixture_addresses"));
        }
        if has_private_hostname_hit_folded(folded_trimmed, cfg.hostname_fixtures) {
            let loc = line_loc(&mut loc_cache);
            refusals.push(ScrubFinding::new(ScrubClass::Hostname, loc, "carries a private-use hostname not in hostname_fixtures"));
        }
        if let Some(label) = plan.first_secret_match(trimmed) {
            let loc = line_loc(&mut loc_cache);
            let lid = line_id(raw_line);
            if let Some(why) = cfg.admitted_secrets.get(&lid) {
                warnings.push(format!("SECRET admitted: {loc} {label} id {lid} ({SECRET_ADMIT}: {why})"));
            } else {
                refusals.push(ScrubFinding::new(ScrubClass::Secret, loc, format!("matches {label:?}, line id {lid}")));
            }
        }
    }
    for line_no in super::checks::authorship_hits(body) {
        refusals.push(ScrubFinding::new(
            ScrubClass::AiAuthoring,
            format!("{seen}:{line_no}"),
            "is an AI authoring line; remove it",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{mask_sensitive, NeedleForm};

    fn mask_with_timeout(text: &str, names: &[String], needles: &[NeedleForm]) -> String {
        let text = text.to_owned();
        let names = names.to_vec();
        let needles = needles.to_vec();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let masked = mask_sensitive(&text, &names, &needles);
            let _ = tx.send(masked);
        });
        let masked = rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("mask_sensitive did not terminate within 1s (infinite loop)");
        handle.join().expect("mask_sensitive thread panicked");
        masked
    }

    #[test]
    fn mask_sensitive_terminates_when_needle_matches_placeholder() {
        let needle = [(1, b"needle".to_vec(), "word")];
        assert_eq!(mask_with_timeout("a/needle/NEEDLE", &[], &needle), "a/<needle 1>/<needle 1>");

        let digit = [(1, b"1".to_vec(), "word")];
        assert_eq!(
            mask_with_timeout("acme/1/item", &["acme".to_owned()], &digit),
            "<private-name 1>/<needle 1>/item"
        );

        let both = [(1, b"secret".to_vec(), "word"), (2, b"needle".to_vec(), "word")];
        assert_eq!(
            mask_with_timeout("secret and needle", &[], &both),
            "<needle 1> and <needle 2>"
        );

        let upper = [(1, b"Token".to_vec(), "word")];
        assert_eq!(
            mask_with_timeout("my token and TOKEN", &[], &upper),
            "my <needle 1> and <needle 1>"
        );
    }

    #[test]
    fn mask_sensitive_preserves_utf8_boundaries_with_case_expanding_chars() {
        let needles = [(1, b"needle".to_vec(), "word"), (2, b"secret".to_vec(), "word")];
        assert_eq!(
            mask_with_timeout("\u{0130}/acme/NEEDLE/\u{00df}/secret", &["acme".to_owned()], &needles),
            "\u{0130}/<private-name 1>/<needle 1>/\u{00df}/<needle 2>"
        );

        let secret = [(1, b"secret".to_vec(), "word")];
        assert_eq!(
            mask_sensitive("\u{0130}-\u{1e9e}-SECRET-end", &[], &secret),
            "\u{0130}-\u{1e9e}-<needle 1>-end"
        );
    }

    #[test]
    fn default_secret_pattern_prefilters_are_exact() {
        let patterns = fleetd_infra::regex::secret_patterns_default();
        for (label, rx) in &patterns {
            let pre = super::PatternPrefilter::for_regex(rx);
            assert_ne!(pre, super::PatternPrefilter::Always, "default pattern {label:?} should have a prefilter");
        }
        let hex64 = "0123456789abcdef".repeat(4);
        let samples = [
            concat!("sk-ant-", "12345678"),
            concat!("token sk-", "12345678901234567890"),
            concat!("ghp_", "12345678901234567890"),
            concat!("github_pat_", "12345678901234567890"),
            concat!("AKIA", "1234567890ABCDEF"),
            concat!("xoxb-", "1234567890"),
            concat!("-----BEGIN ", "RSA PRIVATE KEY-----"),
            concat!("eyJ", "aaaaaaaaaaaaaaaaaaaa", ".eyJ", "bbbbbbbbbbbbbbbbbbbb"),
            concat!("Authorization: Bearer ", "1234567890abcdef"),
            concat!("ANTHROPIC_AUTH_TOKEN=", "1234567890abcdef"),
            hex64.as_str(),
            "ordinary line of Rust code with no secrets",
        ];
        for line in samples {
            for (label, rx) in &patterns {
                let pre = super::PatternPrefilter::for_regex(rx);
                if rx.is_match(line) {
                    assert!(pre.may_match(line), "prefilter missed match for {label:?} on {line:?}");
                }
            }
        }
    }
}
