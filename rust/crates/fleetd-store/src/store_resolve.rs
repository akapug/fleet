//! Keyword probe lane: the law `fleet store resolve` answers with and `fleet store coverage`
//! scores a clause by, over the rows the store's own reader loads:
//!   - `link_gates`: the gate fold (each live entry naming a gate trades its id + keywords with it);
//!   - `Lane::new`: JIT candidates + `_probes` + `_df_map`;
//!   - `Lane::resolve`: `_probe_hits` (word-boundary, inflection-tolerant `_probe_re`, heuristic token
//!     floor, specificity guard), `multi` (`distinct_support`), lone-word census hold (`LONE_COMMON`
//!     over `promptcensus`), `RANK_MULTI`, confidence x sum(1/df), recency, cap.

use crate::store_cmd_read::parse_typed_id;
use crate::store_model::{
    cells, expired, gate_ids, recency, slug, split_gate, Generic, StoreEntry, STATUS_LIVE,
    STATUS_PROVISIONAL, STATUS_RETRACTED, TYPE_ORDER,
};
use std::borrow::Borrow;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

/// `resolve._LONE_COMMON`: a lone-word match is held when its word reaches more than this share of recent turns.
const LONE_COMMON: f64 = 0.04;
/// `promptcensus.MIN_TURNS`: the census holds nothing until it has seen this many turns.
const CENSUS_MIN_TURNS: i64 = 400;
/// `_common._MIN_HEURISTIC_TOKEN`.
const MIN_HEURISTIC_TOKEN: usize = 3;
/// `resolve._INFLECT_MIN`.
const INFLECT_MIN: usize = 4;
/// `resolve._INFLECT` (`(?:e?s|ed|ing)?`) in the order the regex tries its alternatives.
const INFLECT: [&str; 5] = ["es", "s", "ed", "ing", ""];
/// `_common._JIT_TYPES`.
pub const JIT_TYPES: [&str; 5] = ["prior", "heuristic", "lexicon", "reference", "capability"];

/// One read of `promptcensus`: `turns` and `df` (form -> turns it reached).
#[derive(Default, Clone, Debug)]
pub struct Census {
    pub turns: i64,
    pub df: HashMap<String, i64>,
}

const CENSUS_CACHE_CAP: usize = 8;

#[derive(serde::Deserialize)]
struct RawCensus {
    turns: i64,
    df: HashMap<String, i64>,
}

struct HeldCensus {
    path: std::path::PathBuf,
    sig: crate::store_jit::FileSig,
    val: std::sync::Arc<Census>,
}

fn read_prompt_census(path: &Path) -> Option<Census> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(_) => return None, // fail-open-allow: prompt census treats missing/unreadable census as empty
    };
    let Ok(raw) = serde_json::from_slice::<RawCensus>(&bytes) else {
        return None;
    };
    if raw.turns < 0 {
        return None;
    }
    Some(Census { turns: raw.turns, df: raw.df })
}

impl Census {
    /// Stat-cached shared read of `<global>/.state/prompt-census.json` (zero disk read / JSON parse / HashMap clone
    /// while the file signature stands outside `racy_s`).
    pub fn load_cached(state_root: &Path) -> std::sync::Arc<Self> {
        use std::sync::{Arc, Mutex, OnceLock};
        static CACHE: OnceLock<Mutex<Vec<HeldCensus>>> = OnceLock::new();
        let path = state_root.join(".state").join("prompt-census.json");
        let sig = match std::fs::symlink_metadata(&path) {
            Ok(m) => crate::store_jit::FileSig::of(path.clone(), &m),
            Err(_) => return Arc::new(Self::default()),
        };
        let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
        {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|h| h.path == path && h.sig == sig) {
                let val = Arc::clone(&held[pos].val);
                fleetd_infra::filecache::touch(&mut held, pos);
                return val;
            }
        }
        let Some(parsed) = read_prompt_census(&path) else {
            return Arc::new(Self::default());
        };
        let val = Arc::new(parsed);
        let wall = crate::time::now();
        let racy = crate::store_jit::racy_s(state_root);
        let stable = std::fs::symlink_metadata(&path)
            .ok()
            .map(|m| crate::store_jit::FileSig::of(path.clone(), &m))
            .as_ref()
            == Some(&sig);
        if wall - sig.changed_s() >= racy && stable {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            fleetd_infra::filecache::hold_newest(&mut held, CENSUS_CACHE_CAP, HeldCensus { path, sig, val: Arc::clone(&val) }, |a, b| a.path == b.path);
        }
        val
    }

    /// `<global>/.state/prompt-census.json`, or an empty census for anything not its own shape.
    pub fn load(state_root: &Path) -> Self {
        (*Self::load_cached(state_root)).clone()
    }

    pub(crate) fn measured(&self) -> bool {
        self.turns >= CENSUS_MIN_TURNS
    }

    pub(crate) fn frac(&self, word: &str) -> f64 {
        if self.turns == 0 {
            return 0.0;
        }
        let count = if word.bytes().all(|b| !b.is_ascii_uppercase() && b.is_ascii()) {
            self.df.get(word).copied().unwrap_or(0)
        } else {
            self.df.get(&word.to_lowercase()).copied().unwrap_or(0)
        };
        count as f64 / self.turns as f64
    }
}

#[cfg(test)]
mod census_cache_tests {
    use super::Census;
    use std::fs::{self, File};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-store-r4-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).expect("create .state");
        dir
    }

    fn write_settled(path: &std::path::Path, contents: &str) {
        fs::write(path, contents).expect("write file");
        let past = SystemTime::now()
            .checked_sub(Duration::from_secs(15))
            .expect("past timestamp");
        let file = File::options().write(true).open(path).expect("open for mtime");
        file.set_modified(past).expect("backdate mtime");
    }

    #[test]
    fn r4_census_load_caches_prompt_census_and_invalidates_on_change() {
        let dir = scratch("census-cache");
        let mut df = serde_json::Map::new();
        for i in 0..5500 {
            df.insert(format!("token_{i:04}"), serde_json::json!(i % 70 + 1));
        }
        df.insert("rareword".into(), serde_json::json!(2));
        let raw = serde_json::json!({ "turns": 3835, "df": df }).to_string();
        assert!(raw.len() > 80_000);
        let path = dir.join(".state/prompt-census.json");
        write_settled(&path, &raw);

        // The cache contract is IDENTITY, not a byte count. An unchanged settled census must
        // come back as the SAME held Arc (served from the stat cache, zero re-read); a changed
        // census must come back as a NEW Arc carrying the new content. The previous vehicle
        // measured an rchar delta around resolve_prompt_scored_at, which also walks the store
        // lane; that lane lives in a process-wide HELD map a sibling test of the same lib
        // binary can evict mid-test, so the delta measured the lane re-walk instead of the
        // census (gate job_b8769bc08bca6ce7f0db195e, exit 17: "second resolve read 6882 bytes
        // ... instead of serving from stat cache", green alone / red beside neighbours). Asserting
        // on the Arc itself is deterministic and immune to that eviction.
        let first = Census::load_cached(&dir);
        assert_eq!(first.turns, 3835);
        let second = Census::load_cached(&dir);
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "an unchanged census must be served from the stat cache as the same held copy, got a fresh Arc"
        );

        // Mutating prompt-census.json must invalidate the cache immediately: a new Arc, new content.
        fs::write(&path, serde_json::json!({ "turns": 4000, "df": { "rareword": 99 } }).to_string())
            .expect("rewrite census");
        let updated = Census::load_cached(&dir);
        assert!(
            !std::sync::Arc::ptr_eq(&first, &updated),
            "a changed census must not be served from the stale cache"
        );
        assert_eq!(updated.turns, 4000);
        assert_eq!(updated.df.get("rareword"), Some(&99));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r4_cure4_census_load_cached_does_not_retain_transient_read_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("census-read-err");
        let path = dir.join(".state/prompt-census.json");
        write_settled(
            &path,
            &serde_json::json!({ "turns": 3835, "df": { "rareword": 42 } }).to_string(),
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        if fs::read(&path).is_err() {
            let unread = Census::load(&dir);
            assert_eq!(unread.turns, 0);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
            let recovered = Census::load(&dir);
            assert_eq!(
                recovered.turns, 3835,
                "Census::load_cached retained transient read error for unchanged FileSig"
            );
            assert_eq!(recovered.df.get("rareword"), Some(&42));
        } else {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        }
        // Deleting a cached census file must immediately return empty census.
        fs::remove_file(&path).expect("remove census");
        assert_eq!(Census::load(&dir).turns, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Whether multi-word matches rank above single-word matches in store resolution (shared by store and hooks).
pub const RANK_MULTI: bool = true;

/// Whether multi-word matches rank above single-word matches in store resolution.
pub fn rank_multi(_state_root: &Path) -> bool {
    RANK_MULTI
}

/// Tail characters of the final reply the Stop guard's reply resolve scans (shared by store and hooks).
pub const REPLY_MAX_CHARS: usize = 8000;

/// Tail characters of the final reply scanned by stop-guard reply resolve.
pub fn reply_max_chars(_state_root: &Path) -> usize {
    REPLY_MAX_CHARS
}

fn injectable(e: &StoreEntry) -> bool {
    matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
}

/// Whether `e` explicitly names a successor in `superseded_by` or `replaced_by`.
pub fn entry_is_self_superseded(e: &StoreEntry) -> bool {
    !e.superseded_by.trim().is_empty() || !e.display.replaced_by.trim().is_empty()
}

/// Parse clean entry-id references from a `supersedes` CSV field (`id`, `type:id`, or `a, b`).
/// Legacy prose-shaped `supersedes` values containing internal whitespace are ignored so they
/// never cause false or self suppression.
pub fn parse_supersedes_refs(raw: &str) -> Vec<(Option<&'static str>, String)> {
    let mut out = Vec::new();
    for tok in raw.split(',') {
        let trimmed = tok.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            continue;
        }
        let (want_type, target_slug) = parse_typed_id(trimmed);
        if !target_slug.is_empty() {
            out.push((want_type, target_slug));
        }
    }
    out
}

/// Split a versioned slug `<base>-v<N>` (`N >= 1`) into `(base, N)`.
pub fn versioned_stem(slug_str: &str) -> Option<(&str, u32)> {
    let (base, num_str) = slug_str.rsplit_once("-v")?;
    if base.is_empty() || num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ver = num_str.parse::<u32>().ok().filter(|&v| v >= 1)?;
    Some((base, ver))
}

/// Whether superseding `old` with `new_entry` should tombstone `old` on disk, or leave `old`
/// intact and shadow it via `new_entry.display.supersedes`:
/// - read-only `culture` entries are never mutated on disk;
/// - a project-scoped entry (`owner != "*"`) overriding a fleet-global or sibling-project rule
///   shadows it in its own project lens rather than tombstoning the shared rule for other projects.
pub fn should_tombstone_target(new_entry: &StoreEntry, old: &StoreEntry) -> bool {
    if old.source_root == "culture" {
        return false;
    }
    let new_owner = new_entry.project_owner();
    new_owner == "*" || old.project_owner() == new_owner
}

/// Find an active, non-superseded versioned sibling (`<base>` vs `<base>-vN` or `<base>-vM`)
/// that would conflict with adding `(entry_type, new_slug)` in `project`'s lens at `now`.
pub fn find_versioned_conflict<'a>(
    rows: &'a [StoreEntry],
    entry_type: &str,
    new_slug: &str,
    excluded: &HashSet<(String, String)>,
    project: Option<&str>,
    now: f64,
) -> Option<&'a StoreEntry> {
    let already_superseded = superseded_row_indices(rows, project, now);
    let new_base = versioned_stem(new_slug).map(|(b, _)| b);
    rows.iter()
        .enumerate()
        .find(|(i, e)| {
            if already_superseded.contains(i)
                || e.entry_type != entry_type
                || !injectable(e)
                || expired(e, now)
                || !e.injects_into(project, true)
                || excluded.contains(&(e.entry_type.clone(), e.slug.clone()))
            {
                return false;
            }
            let e_base = versioned_stem(&e.slug).map(|(b, _)| b);
            match (new_base, e_base) {
                (Some(nb), Some(eb)) => nb == eb && e.slug != new_slug,
                (Some(nb), None) => e.slug == nb,
                (None, Some(eb)) => new_slug == eb,
                (None, None) => false,
            }
        })
        .map(|(_, e)| e)
}

/// Indices in `rows` that are superseded in `project`'s lens at `now`:
/// - any row carrying non-empty `superseded_by` / `replaced_by`;
/// - any row targeted (directly or transitively) by an active, unexpired, visible row's
///   `supersedes` field, never allowing a row to supersede itself.
pub fn superseded_row_indices<T: Borrow<StoreEntry>>(
    rows: &[T],
    project: Option<&str>,
    now: f64,
) -> HashSet<usize> {
    let mut superseded: HashSet<usize> = HashSet::new();
    let mut by_slug: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut visited: HashSet<usize> = HashSet::new();

    for (i, row) in rows.iter().enumerate() {
        let e = row.borrow();
        by_slug.entry(e.slug.as_str()).or_default().push(i);
        if entry_is_self_superseded(e) {
            superseded.insert(i);
            continue;
        }
        if injectable(e)
            && !expired(e, now)
            && project.is_none_or(|p| e.injects_into(Some(p), true))
            && !e.display.supersedes.trim().is_empty()
            && visited.insert(i)
        {
            queue.push_back(i);
        }
    }

    while let Some(src_idx) = queue.pop_front() {
        let src = rows[src_idx].borrow();
        let src_owner = src.project_owner();
        for (want_type, target_slug) in parse_supersedes_refs(&src.display.supersedes) {
            let Some(candidates) = by_slug.get(target_slug.as_str()) else {
                continue;
            };
            for &dst_idx in candidates {
                if dst_idx == src_idx {
                    continue;
                }
                let dst = rows[dst_idx].borrow();
                if want_type.is_some_and(|t| dst.entry_type != t) {
                    continue;
                }
                // When project-agnostic (project == None), a project-scoped rule only suppresses
                // rows within its own project, not global `"*"` rules read by sibling projects.
                if project.is_none() && src_owner != "*" && dst.project_owner() != src_owner {
                    continue;
                }
                superseded.insert(dst_idx);
                if !dst.display.supersedes.trim().is_empty() && visited.insert(dst_idx) {
                    queue.push_back(dst_idx);
                }
            }
        }
    }

    superseded
}

/// The row-local part of `_jit_candidates`; callers supply their own scope and expiry proof.
pub fn jit_candidate(e: &StoreEntry) -> bool {
    JIT_TYPES.contains(&e.entry_type.as_str())
        && injectable(e)
        && !entry_is_self_superseded(e)
        && !matches!(e.load_class.as_str(), "always" | "dormant")
        && !(e.entry_type == "lexicon" && !e.canonical.trim().is_empty())
}

/// `load.link_gates` over the merged rows in load order: each injectable, unexpired entry naming gates,
/// and each gate it resolves (injectable, unexpired, typed-first), gain `gate_probes` — the other side's
/// id plus keywords as one CSV. Every other row's `gate_probes` is cleared.
pub fn link_gates(rows: &mut [StoreEntry], now: f64) {
    fold_gates(rows, now, |row| row);
}

/// Keep the shared rows zero-copy unless the final probe string differs.
pub fn link_gates_shared(rows: &mut [Arc<StoreEntry>], now: f64) {
    fold_gates(rows, now, Arc::make_mut);
}

fn fold_gates<T: Borrow<StoreEntry>>(
    rows: &mut [T],
    now: f64,
    write: impl Fn(&mut T) -> &mut StoreEntry,
) {
    let mut donors: HashMap<usize, Vec<usize>> = HashMap::new();
    if rows.iter().any(|e| !gate_ids(&e.borrow().gates).is_empty()) {
        let superseded = superseded_row_indices(rows, None, now);
        let live: Vec<bool> = rows
            .iter()
            .enumerate()
            .map(|(i, e)| injectable(e.borrow()) && !expired(e.borrow(), now) && !superseded.contains(&i))
            .collect();
        let mut by_slug: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, e) in rows.iter().enumerate() {
            if live[i] {
                by_slug.entry(slug(&e.borrow().id)).or_default().push(i);
            }
        }
        for i in 0..rows.len() {
            if !live[i] {
                continue;
            }
            for gid in gate_ids(&rows[i].borrow().gates) {
                let (want, target_slug) = split_gate(gid);
                let Some(g) = by_slug
                    .get(&target_slug)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&j| want.is_none_or(|t| rows[j].borrow().entry_type == t))
                    .min_by_key(|&j| {
                        TYPE_ORDER
                            .iter()
                            .position(|t| *t == rows[j].borrow().entry_type)
                            .unwrap_or(TYPE_ORDER.len())
                    })
                else {
                    continue;
                };
                if g == i {
                    continue;
                }
                for (a, b) in [(i, g), (g, i)] {
                    let list = donors.entry(a).or_default();
                    if !list.contains(&b) {
                        list.push(b);
                    }
                }
            }
        }
    }
    // Donors supply only id and keywords, never their own borrowed probes. Updating in place
    // cannot change a later donor and does not need a second index of updated rows.
    for (i, row) in rows.iter_mut().enumerate() {
        if !T::borrow(row).gate_probes.is_empty() && !donors.contains_key(&i) {
            write(row).gate_probes.clear();
        }
    }
    for (i, ds) in donors {
        let mut probes: Vec<String> = Vec::new();
        for d in ds {
            let donor = rows[d].borrow();
            for p in std::iter::once(donor.id.as_str()).chain(donor.keywords.split(',')) {
                let p = p.trim();
                if !p.is_empty() && !probes.iter().any(|q| q == p) {
                    probes.push(p.to_string());
                }
            }
        }
        let joined = probes.join(",");
        if rows[i].borrow().gate_probes != joined {
            write(&mut rows[i]).gate_probes = joined;
        }
    }
}

/// `_probes(e)`: the entry's own probes (id + keyword cells, + a lexicon's alias triggers; a capability's
/// keywords only) and the ones it borrows through the gate fold, each with its generic flag. `own` alone feeds df.
///
/// Every project's index holds its own set of these for thousands of entries, so a set is one string and its ends, not a tree
/// of strings.
pub struct Probes {
    pub own: Cells,
    gate: Cells,
}

/// Sorted probes with their generic flags, end to end in one string.
pub struct Cells {
    text: Box<str>,
    ends: Box<[(u32, bool)]>,
}

impl Cells {
    fn of(set: BTreeSet<(String, bool)>) -> Self {
        let (mut text, mut ends) = (String::with_capacity(set.iter().map(|(p, _)| p.len()).sum()), Vec::with_capacity(set.len()));
        for (p, generic) in set {
            text.push_str(&p);
            ends.push((text.len() as u32, generic));
        }
        Self { text: text.into_boxed_str(), ends: ends.into_boxed_slice() }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, bool)> {
        let mut from = 0;
        self.ends.iter().map(move |&(end, generic)| {
            let to = end as usize;
            (&self.text[std::mem::replace(&mut from, to)..to], generic)
        })
    }

    fn heap_bytes(&self) -> usize {
        self.text.len() + std::mem::size_of_val(&*self.ends)
    }
}

impl Probes {
    pub fn of(e: &StoreEntry, generic: &Generic) -> Self {
        let words = generic.of(e.entry_type == "heuristic");
        let flag = |k: String| {
            let g = words.contains(&k);
            (k, g)
        };
        let mut own: BTreeSet<(String, bool)> = cells(&e.keywords).into_iter().map(flag).collect();
        if e.entry_type != "capability" {
            if e.entry_type == "lexicon" {
                for t in e.alias_triggers.split(',') {
                    let t = t.trim().to_lowercase();
                    if !t.is_empty() {
                        own.insert(flag(t));
                    }
                }
            }
            own.insert((e.id.to_lowercase(), false));
        }
        let have: BTreeSet<&str> = own.iter().map(|(p, _)| p.as_str()).collect();
        let gate = cells(&e.gate_probes)
            .into_iter()
            .filter(|k| !have.contains(k.as_str()))
            .map(flag)
            .collect();
        Self { own: Cells::of(own), gate: Cells::of(gate) }
    }

    pub fn all(&self) -> impl Iterator<Item = (&str, bool)> {
        self.own.iter().chain(self.gate.iter())
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.own.heap_bytes() + self.gate.heap_bytes()
    }
}

fn word_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

/// `len(p) >= _INFLECT_MIN and p.isalpha()`: the probe takes an inflection on its right edge.
fn inflects(p: &str) -> bool {
    p.chars().count() >= INFLECT_MIN && p.chars().all(char::is_alphabetic)
}

/// `_probe_search(p, low)`: the first match of `_probe_re(p)` in `low` as a byte span — no `[a-z0-9]`
/// before it, the probe, an inflection when it takes one, and no `[a-z0-9]` after.
pub fn probe_find(p: &str, low: &str) -> Option<(usize, usize)> {
    if p.is_empty() {
        return None;
    }
    let bytes = low.as_bytes();
    let suffixes: &[&str] = if inflects(p) { &INFLECT } else { &[""] };
    let mut start = 0;
    while let Some(off) = low.get(start..).and_then(|s| s.find(p)) {
        let at = start + off;
        if at == 0 || !word_byte(bytes[at - 1]) {
            let base = at + p.len();
            for suf in suffixes {
                if low[base..].starts_with(suf) {
                    let end = base + suf.len();
                    if end == bytes.len() || !word_byte(bytes[end]) {
                        return Some((at, end));
                    }
                }
            }
        }
        start = at + low[at..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// `_inflection_alias(p, q)`: one probe is the other under the inflection allowance (rate/rates/rated).
fn inflection_alias(p: &str, q: &str) -> bool {
    let (short, other) = if q.chars().count() < p.chars().count() {
        (q, p)
    } else {
        (p, q)
    };
    let Some(rest) = other.strip_prefix(short) else {
        return false;
    };
    if inflects(short) {
        INFLECT.contains(&rest)
    } else {
        rest.is_empty()
    }
}

/// `_distinct_support(spans)`: two matched probes on disjoint spans that are not inflection aliases of each other.
fn distinct_support(spans: &[(&str, (usize, usize))]) -> bool {
    spans.iter().enumerate().any(|(i, (p, (a, b)))| {
        spans[i + 1..]
            .iter()
            .any(|(q, (c, d))| (b <= c || d <= a) && !inflection_alias(p, q))
    })
}

/// A prompt's lowered text with the word index [`probe_hits`] consults before it scans.
pub struct Text<'a> {
    low: &'a str,
    words: HashSet<&'a str>,
}

impl<'a> Text<'a> {
    pub fn new(low: &'a str) -> Self {
        let mut words = HashSet::new();
        for word in low
            .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
            .filter(|w| !w.is_empty())
        {
            words.insert(word);
            for suf in &INFLECT[..4] {
                if let Some(stem) = word.strip_suffix(suf) {
                    words.insert(stem);
                }
            }
        }
        Self { low, words }
    }

    fn may_hold(&self, p: &str) -> bool {
        let lead = p.bytes().take_while(|b| word_byte(*b)).count();
        lead == 0 || self.words.contains(&p[..lead])
    }
}

/// What `probe_hits` answers: whether a specific probe matched, the matched probes sorted, and their spans.
type ProbeHits<'p> = (bool, Vec<&'p str>, Vec<(&'p str, (usize, usize))>);

/// `_probe_hits(e, low)`: (specific, matched probes sorted, their spans).
fn probe_hits<'p>(e: &StoreEntry, probes: &'p Probes, text: &Text) -> ProbeHits<'p> {
    let low = text.low;
    let min_len = if e.entry_type == "heuristic" {
        MIN_HEURISTIC_TOKEN
    } else {
        1
    };
    let mut specific = false;
    let mut matched: Vec<&str> = Vec::new();
    let mut spans = Vec::new();
    for (p, generic) in probes.all() {
        if p.is_empty()
            || !text.may_hold(p)
            || (min_len > 1 && p.chars().count() < min_len)
            || !low.contains(p)
        {
            continue;
        }
        if let Some(span) = probe_find(p, low) {
            matched.push(p);
            spans.push((p, span));
            if !generic {
                specific = true;
            }
        }
    }
    matched.sort_unstable();
    (specific, matched, spans)
}

fn lone_common(matched: &[&str], multi: bool, census: &Census) -> Option<f64> {
    if multi || !census.measured() {
        return None;
    }
    let frac = matched
        .iter()
        .map(|p| census.frac(p))
        .fold(f64::MIN, f64::max);
    (frac > LONE_COMMON).then_some(frac)
}

/// Probe evidence for a proposed entry even when it was not ranked.
pub fn capture_probes(
    e: &StoreEntry,
    generic: &Generic,
    text: &str,
    census: &Census,
) -> (bool, Vec<String>, Option<(String, f64)>) {
    let probes = Probes::of(e, generic);
    let low = text.to_lowercase();
    let (specific, matched, spans) = probe_hits(e, &probes, &Text::new(&low));
    let multi =
        matched.iter().any(|p| p.contains(' ')) || (matched.len() > 1 && distinct_support(&spans));
    let held = matched
        .first()
        .zip(lone_common(&matched, multi, census))
        .map(|(p, frac)| ((*p).to_string(), frac));
    (
        specific,
        matched.into_iter().map(str::to_string).collect(),
        held,
    )
}

/// One lens's JIT candidates and their probe index, built once.
pub struct Lane {
    cand: Vec<Arc<StoreEntry>>,
    probes: Vec<Probes>,
    df: HashMap<String, usize>,
    withdrawn: Vec<(Arc<StoreEntry>, Probes)>,
    pub(crate) scope_counts: ScopeCounts,
}

#[derive(Default)]
pub(crate) struct ScopeCounts {
    pub(crate) shared: usize,
    pub(crate) own: usize,
    pub(crate) held: usize,
    pub(crate) derived: usize,
}

impl Lane {
    /// Build a JIT lane over merged `rows` (gates linked), scoped to `project` at `now`.
    pub fn new(rows: &[StoreEntry], project: Option<&str>, generic: &Generic, now: f64) -> Self {
        let shared: Vec<Arc<StoreEntry>> = rows.iter().cloned().map(Arc::new).collect();
        Self::from_shared(&shared, project, generic, now)
    }

    /// Build a JIT lane sharing `Arc<StoreEntry>` handles across lenses (zero deep-clone of global rows).
    pub fn from_shared(
        rows: &[Arc<StoreEntry>],
        project: Option<&str>,
        generic: &Generic,
        now: f64,
    ) -> Self {
        let superseded = superseded_row_indices(rows, project, now);
        let mut cand: Vec<Arc<StoreEntry>> = rows
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                !superseded.contains(i)
                    && jit_candidate(e)
                    && project.is_none_or(|p| e.injects_into(Some(p), true))
                    && !expired(e, now)
            })
            .map(|(_, e)| Arc::clone(e))
            .collect();
        cand.shrink_to_fit();
        let mut probes: Vec<Probes> = cand.iter().map(|e| Probes::of(e, generic)).collect();
        probes.shrink_to_fit();
        let mut df = probe_frequencies(&probes);
        df.shrink_to_fit();
        let mut withdrawn: Vec<(Arc<StoreEntry>, Probes)> = rows
            .iter()
            .filter(|e| {
                retracted_candidate(e) && project.is_none_or(|p| e.injects_into(Some(p), true))
            })
            .map(|e| (Arc::clone(e), Probes::of(e, generic)))
            .collect();
        withdrawn.shrink_to_fit();
        let mut scope_counts = ScopeCounts::default();
        if let Some(project) = project {
            for (i, row) in rows.iter().enumerate() {
                if superseded.contains(&i) || !injectable(row) || expired(row, now) {
                    continue;
                }
                match row.project_owner() {
                    "*" => scope_counts.shared += 1,
                    _ if row.project.trim().is_empty() && !row.scope.starts_with("project:") => {
                        scope_counts.derived += 1
                    }
                    owner if owner == project => scope_counts.own += 1,
                    _ => scope_counts.held += 1,
                }
            }
        }
        Self {
            cand,
            probes,
            df,
            withdrawn,
            scope_counts,
        }
    }

    /// Withdrawn matches in the same snapshot as the ranked candidates.
    pub(crate) fn withdrawn_matches(&self, prompt: &str) -> Vec<&StoreEntry> {
        let low = prompt.to_lowercase();
        let text = Text::new(&low);
        self.withdrawn
            .iter()
            .filter_map(|(e, probes)| (!probe_hits(e, probes, &text).1.is_empty()).then_some(e.as_ref()))
            .collect()
    }

    /// `resolve_prompt(text, cap=cap)`: admitted entries with their DF scores, in rank order.
    pub fn resolve(
        &self,
        text: &str,
        census: &Census,
        rank_multi: bool,
        cap: usize,
    ) -> Vec<(&StoreEntry, f64)> {
        self.resolve_with_df(text, census, rank_multi, cap, &self.df)
    }

    pub(crate) fn resolve_with_df(
        &self,
        text: &str,
        census: &Census,
        rank_multi: bool,
        cap: usize,
        df: &HashMap<String, usize>,
    ) -> Vec<(&StoreEntry, f64)> {
        let low = text.to_lowercase();
        if low.trim().is_empty() {
            return Vec::new();
        }
        let candidates = self.cand.iter().map(Arc::as_ref).zip(&self.probes);
        ranked_hits(candidates, &Text::new(&low), census, rank_multi, df, |_| true)
            .into_iter()
            .take(cap)
            .map(|(_, s, _, e)| (e, s))
            .collect()
    }

    /// Matched probes for one of this lane's own candidates.
    pub fn matched(&self, e: &StoreEntry, low: &str) -> Vec<String> {
        self.cand
            .iter()
            .position(|c| std::ptr::eq(c.as_ref(), e))
            .map(|at| {
                probe_hits(e, &self.probes[at], &Text::new(low))
                    .1
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Specific hit check for an entry outside the candidate set (e.g., pinned rows).
    pub fn hits_specifically(e: &StoreEntry, generic: &Generic, low: &str) -> bool {
        let probes = Probes::of(e, generic);
        let (specific, matched, _) = probe_hits(e, &probes, &Text::new(low));
        !matched.is_empty() && specific
    }

    pub fn candidates(&self) -> &[Arc<StoreEntry>] {
        &self.cand
    }

    /// Heap bytes owned by this lane, deduplicating shared `Arc<StoreEntry>` allocations across lenses.
    pub(crate) fn shared_heap_bytes(&self, seen: &mut HashSet<*const StoreEntry>) -> usize {
        let mut entry_bytes = 0usize;
        for e in &self.cand {
            if seen.insert(Arc::as_ptr(e)) {
                entry_bytes += std::mem::size_of::<StoreEntry>() + e.heap_bytes();
            }
        }
        for (e, _) in &self.withdrawn {
            if seen.insert(Arc::as_ptr(e)) {
                entry_bytes += std::mem::size_of::<StoreEntry>() + e.heap_bytes();
            }
        }
        entry_bytes
            + self.cand.capacity() * std::mem::size_of::<Arc<StoreEntry>>()
            + self.probes.capacity() * std::mem::size_of::<Probes>()
            + self.probes.iter().map(Probes::heap_bytes).sum::<usize>()
            + self.df.capacity() * (std::mem::size_of::<(String, usize)>() + 1)
            + self.df.keys().map(String::capacity).sum::<usize>()
            + self.withdrawn.capacity() * std::mem::size_of::<(Arc<StoreEntry>, Probes)>()
            + self.withdrawn.iter().map(|(_, p)| p.heap_bytes()).sum::<usize>()
    }

    /// Heap bytes owned by this lane (candidates, probe indexes, df map, and withdrawn entries).
    pub fn heap_bytes(&self) -> usize {
        let mut seen = HashSet::new();
        self.shared_heap_bytes(&mut seen)
    }
}

/// `_df_map(entries)`: probe -> document frequency over the candidate set — own probes count once
/// per entry; a borrowed (gate) probe only ensures a denominator of 1.
pub(crate) fn df_map(entries: &[StoreEntry], generic: &Generic) -> HashMap<String, usize> {
    let probes: Vec<Probes> = entries.iter().map(|e| Probes::of(e, generic)).collect();
    probe_frequencies(&probes)
}

fn probe_frequencies(probes: &[Probes]) -> HashMap<String, usize> {
    let mut df = HashMap::new();
    for ps in probes {
        let own: BTreeSet<&str> = ps.own.iter().map(|(p, _)| p).collect();
        for p in own {
            *df.entry(p.to_string()).or_insert(0) += 1;
        }
    }
    for ps in probes {
        for (p, _) in ps.gate.iter() {
            df.entry(p.to_owned()).or_insert(1);
        }
    }
    df
}

/// `replyresolve._carries`: `marker` as a word of its own, no ASCII letter or digit on either side.
fn carries_marker(text: &str, marker: &str) -> bool {
    if marker.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let step = marker.chars().next().map_or(1, char::len_utf8);
    let mut start = 0;
    while let Some(rel) = text[start..].find(marker) {
        let pos = start + rel;
        let end = pos + marker.len();
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = pos + step;
    }
    false
}

/// `replyresolve._report`: more than one line holding anything other than spaces, tabs, and carriage returns.
fn is_report(text: &str) -> bool {
    let mut full = 0usize;
    for line in text.split('\n') {
        if line.bytes().any(|b| !matches!(b, b' ' | b'\t' | b'\r')) {
            full += 1;
            if full > 1 {
                return true;
            }
        }
    }
    false
}

/// Whether an `arrival.reply` rule with `answers` owes a hold on `text` (`rules/stop_clean.ts:owed`).
fn reply_owed(answers: &[String], text: &str) -> bool {
    if answers.is_empty() {
        return true;
    }
    if !is_report(text) {
        return false;
    }
    answers.iter().any(|m| !carries_marker(text, m))
}

/// Resolve `text` against `route:arrival.reply` (non-`route:sensor.*`) entries, mirroring live
/// `lane_stop.rs::build_reply_index_v2` + `rules/stop_clean.ts::resolveReply`: tail-sliced to `max_chars`
/// Unicode scalar values, `df` computed only over reply entries, `is_report` + uppercase word-boundary
/// `answer:<marker>` checks on the full reply, and cap = 1 single top winner.
#[allow(clippy::too_many_arguments)]
pub fn resolve_arrival_reply<'a>(
    rows: &'a [StoreEntry],
    project: Option<&str>,
    generic: &Generic,
    census: &Census,
    rank_multi: bool,
    max_chars: usize,
    now: f64,
    text: &str,
) -> Option<&'a StoreEntry> {
    if text.trim().is_empty() {
        return None;
    }
    let superseded = superseded_row_indices(rows, project, now);
    let mut opted: Vec<&StoreEntry> = rows
        .iter()
        .enumerate()
        .filter(|(i, e)| {
            if superseded.contains(i)
                || !jit_candidate(e)
                || expired(e, now)
                || !e.injects_into(project, true)
            {
                return false;
            }
            let rs = crate::store_model::routes(&e.keywords);
            rs.contains("arrival.reply") && !rs.iter().any(|r| r.starts_with("sensor."))
        })
        .map(|(_, e)| e)
        .collect();
    if opted.is_empty() {
        return None;
    }
    opted.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| recency(stamp_of(b)).total_cmp(&recency(stamp_of(a))))
            .then_with(|| a.id.cmp(&b.id))
    });
    let probes: Vec<Probes> = opted.iter().map(|e| Probes::of(e, generic)).collect();
    let df = probe_frequencies(&probes);
    let limit = if max_chars > 0 { max_chars } else { 8000 };
    let tail = match text.char_indices().rev().nth(limit - 1) {
        Some((idx, _)) => &text[idx..],
        None => text,
    };
    let tail_low = tail.to_lowercase();
    let candidates = opted.into_iter().zip(&probes);
    ranked_hits(candidates, &Text::new(&tail_low), census, rank_multi, &df, |e| {
        reply_owed(&crate::store_model::answers(&e.keywords), text)
    }).into_iter().next().map(|(_, _, _, e)| e)
}

fn stamp_of(e: &StoreEntry) -> &str {
    if e.last_updated.is_empty() { &e.stated_ts } else { &e.last_updated }
}

/// Prompt and reply rank the same way. A reply additionally checks the full text for an answer
/// after matching the tail; that filter must not change the document frequencies.
fn ranked_hits<'a, 'p>(
    candidates: impl Iterator<Item = (&'a StoreEntry, &'p Probes)>,
    text: &Text<'_>,
    census: &Census,
    rank_multi: bool,
    df: &HashMap<String, usize>,
    admit: impl Fn(&StoreEntry) -> bool,
) -> Vec<(bool, f64, f64, &'a StoreEntry)> {
    let mut scored = Vec::new();
    for (e, ps) in candidates {
        let (specific, matched, spans) = probe_hits(e, ps, text);
        if matched.is_empty() || !specific {
            continue;
        }
        let multi = matched.iter().any(|p| p.contains(' '))
            || (matched.len() > 1 && distinct_support(&spans));
        if lone_common(&matched, multi, census).is_some() || !admit(e) {
            continue;
        }
        let score = e.confidence
            * matched
                .iter()
                .map(|p| 1.0 / df.get(*p).copied().unwrap_or(1).max(1) as f64)
                .sum::<f64>();
        scored.push((rank_multi && multi, score, recency(stamp_of(e)), e));
    }
    // Stable sort keeps the caller's candidate order on a tie.
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.total_cmp(&a.1))
            .then(b.2.total_cmp(&a.2))
    });
    scored
}

fn retracted_candidate(entry: &StoreEntry) -> bool {
    entry.status == STATUS_RETRACTED && JIT_TYPES.contains(&entry.entry_type.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_find_reads_the_word_boundary_and_inflection_law() {
        assert_eq!(probe_find("await", "still awaiting it"), Some((6, 14)));
        assert_eq!(probe_find("cap", "a capability"), None);
        assert_eq!(probe_find("cap", "the cap, again"), Some((4, 7)));
        assert_eq!(probe_find("ban", "a band"), None);
        assert_eq!(probe_find("land-train", "the land-trains"), None);
        assert_eq!(probe_find("rate", "x2rate rates"), Some((7, 12)));
        assert_eq!(probe_find("pane", "panes_"), Some((0, 5)));
    }

    #[test]
    fn the_word_index_never_hides_a_probe_the_scan_finds() {
        let texts = [
            "still awaiting it; the land-trains ran at x2rate rates, panes_ and a café-bar.",
            "the cap, again: re-run .claude/hooks then rated the hooks' ratings (v2 build) — naïve résumé",
            "deploys deployed deploying redeploy; ok-ish, q4 2026 #tag @seat c++ x86_64",
        ];
        let probes = [
            "await",
            "cap",
            "ban",
            "land-train",
            "land",
            "train",
            "rate",
            "pane",
            "café",
            "caf",
            "café-bar",
            "again",
            "re-run",
            "run",
            ".claude",
            "claude/hooks",
            "hook",
            "rated",
            "rating",
            "v2",
            "v2 build",
            "naïve",
            "résumé",
            "deploy",
            "deploys",
            "deployed",
            "redeploy",
            "ok-ish",
            "q4",
            "2026",
            "#tag",
            "tag",
            "@seat",
            "c++",
            "x86",
            "x86_64",
            "the cap",
            "is",
            "ed",
            "s",
            "",
        ];
        for t in texts {
            let low = t.to_lowercase();
            let text = Text::new(&low);
            for p in probes {
                if probe_find(p, &low).is_some() {
                    assert!(text.may_hold(p), "{p:?} in {low:?}");
                }
            }
        }
        let low = "the land-trains ran".to_string();
        assert!(
            !Text::new(&low).may_hold("merge"),
            "a word the text lacks is skipped"
        );
    }

    #[test]
    fn distinct_support_never_counts_one_word_twice() {
        assert!(!distinct_support(&[("rate", (0, 4)), ("rates", (9, 14))]));
        assert!(distinct_support(&[("land", (0, 4)), ("merge", (9, 14))]));
        assert!(!distinct_support(&[
            ("land", (0, 4)),
            ("land train", (0, 10))
        ]));
        assert!(inflection_alias("decisions", "decision"));
        assert!(!inflection_alias("cap", "caps"));
    }
}
