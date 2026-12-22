//! Owns: seat keys, enrolment, `session.open`, capability grants (`seats.manage` etc.), grant carry on a
//! recut, the machine key's signing half, face, and identity rename.
//!
//! ## The SQLite identity store: what is ported, and what still waits on a seam
//!
//! EVERYTHING ELSE IS PORTED AND NEEDS NO DATABASE: the capability policy, the role catalogue, the
//! grant-carry comparison (given a [`GrantsOf`]), the identity label and pane name, face claim and
//! re-choice, seat-proof signing, the private-file check, and `enrolled_label`/`still_current` over an
//! already-built map.
//!
//! ## Security

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::identity::store::Sql;
use std::path::{Path, PathBuf};

use crate::Error;
use fleetd_infra::attribution::py_casefold;

/// The SQLite identity store: schema, open/migrate, the one-transaction writer, `identity.add`.
pub mod store;

// =============================================================================
// Grant — the spine shape, kept exactly (sibling modules use it).
// =============================================================================

/// A three-way capability decision, as a grant store reports it.
///
/// `Unreadable` is deliberately distinct from `NotHeld`: a store that would not read is not a store
/// that answered "no". Both are refusals at the boundary, but they must not collapse to the same
/// answer, because an operator needs to tell a missing grant from a broken read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// The capability is held.
    Held,
    /// The store answered: the capability is not held.
    NotHeld,
    /// The store could not be read; the reason is carried.
    Unreadable(String),
}

/// The capability gate. Any answer other than [`Grant::Held`] is refused.
///
/// An [`Grant::Unreadable`] store is [`Error::Refused`], never `Ok(())`: an unreadable capability store
/// must fail CLOSED. A missing capability is also a refusal, but the two carry different reasons so a
/// negative result and an unreadable one are never the same answer.
pub fn check_capability(grant: Grant) -> Result<(), Error> {
    match grant {
        Grant::Held => Ok(()),
        Grant::NotHeld => Err(Error::refused("capability not held")),
        Grant::Unreadable(why) => Err(Error::refused(format!(
            "capability store unreadable, refused rather than allowed: {why}"
        ))),
    }
}

/// The [`Grant`] a held set answers for one capability. `Held` when the set contains it, else
/// `NotHeld`; a read that FAILED must produce `Unreadable` at its own boundary, never this.
pub fn grant_in(held: &BTreeSet<String>, capability: &str) -> Grant {
    if !capability.is_empty() && held.contains(capability) {
        Grant::Held
    } else {
        Grant::NotHeld
    }
}


pub const SCOPED_SET: &str = "settings.scoped_set";

pub const SECRET_GRANT: &str = "tool_secrets.grant";

pub const OPT_IN: &[&str] = &["tool_secrets.use", "tool_secrets.put"];

/// `autoswitch.run`: a live `fleet autoswitch` pass (duty 10), which switches the host account and relaunches seats as duty 2's kernel act.
pub const AUTOSWITCH_RUN: &str = "autoswitch.run";

/// The systemd unit whose identity runs the autoswitch timer (routes.json timers `autoswitch`, unit-identities.json).
pub const AUTOSWITCH_UNIT: &str = "fleet-autoswitch.service";

pub const CAPABILITIES: &[&str] = &[
    "seats.manage",
    "settings.set",
    "settings.scoped_set",
    "settings.revert",
    "events.append",
    "meld.block",
    "identity.add",
    "identity.revoke",
    "identity.bind",
    "identity.rename",
    "session.open",
    "chat.read_any_lane",
    "history.rewind",
    "tool_secrets.grant",
    "pause.write",
    AUTOSWITCH_RUN,
];

pub const RECOVERY_CAPABILITIES: &[&str] = &["settings.set", "settings.revert"];

pub const LEGACY_INTEGRATOR_EVIDENCE: &[&str] = &["seats.manage", "settings.set", "settings.revert"];

pub const PROMOTE_BY: &str = "seats.promote_by";

pub fn catalog() -> BTreeSet<String> {
    CAPABILITIES.iter().map(|s| (*s).to_owned()).collect()
}

pub fn role_capabilities(role: &str) -> Result<Vec<&'static str>, Error> {
    const SEAT: &[&str] = &[
        "events.append",
        "meld.block",
        "session.open",
        "identity.bind",
        "identity.rename",
    ];
    const INTEGRATOR_EXTRA: &[&str] = &["seats.manage", "settings.set", "settings.revert", "identity.add"];
    let verbs: Vec<&'static str> = match role {
        "seat" => SEAT.to_vec(),
        "integrator" => SEAT.iter().chain(INTEGRATOR_EXTRA.iter()).copied().collect(),
        other => {
            return Err(Error::refused(format!(
                "role {other} declares no capability verbs; only a declared role may be enrolled"
            )))
        }
    };
    let known = catalog();
    if let Some(bad) = verbs.iter().find(|verb| !known.contains(**verb)) {
        return Err(Error::refused(format!(
            "role {role} declares unknown capability verb {bad}"
        )));
    }
    let mut seen = BTreeSet::new();
    Ok(verbs.into_iter().filter(|v| seen.insert(*v)).collect())
}

/// The setting naming what each seat role adds to its declared base ([`role_capabilities`]: `integrator` for
/// `seats.integrator_seat`, `seat` for every other seat), one `role=cap,cap` word per role. The seat-key check
/// (keycheck.rs) reads it at a key's enrolment and on every pass after, so a key whose seat's role changed is granted what
/// the new role adds; `fleet seat add --role` and `fleet seat set --role` read it to hold a role that gives capabilities to
/// the promote rule. Readers see it merged by role over the shipped words (the catalog's `keyed`), so `role=` takes one out.
pub const ROLE_GRANTS: &str = "seats.role_grants";

/// [`ROLE_GRANTS`]' shipped words, which the catalog ships too (`fleetd-store` shipped_fleet.json; the identity
/// behaviour teeth pin the two to each other). An expert seat owns its layer: it manages the seats it works on
/// (`seats.manage`: rename, model, key and the other verbs another seat refuses without it) and writes its layer's
/// settings (`settings.set`). A lead's `settings.scoped_set` is not a role word: it is proved per project by the
/// authored team and given through identity.grant ([`SCOPED_SET`]).
pub const ROLE_GRANTS_DEFAULT: &[&str] = &["expert=seats.manage,settings.set"];

/// The capabilities [`ROLE_GRANTS`] adds for `role` (a seat record's `role` word, matched case-blind), read from the
/// setting's value `words` (absent or null reads [`ROLE_GRANTS_DEFAULT`]). A role with no word adds nothing. A value
/// that is not a list of `role=cap,cap` words, a role named twice, or a capability promotion cannot give (one outside
/// the catalogue, `settings.scoped_set`, `autoswitch.run`) refuses, naming it: an unprovable map grants nothing.
pub fn role_grants(words: Option<&serde_json::Value>, role: &str) -> Result<Vec<&'static str>, Error> {
    let want = role.trim().to_lowercase();
    Ok(role_words(words)?.into_iter().find(|(name, _)| *name == want).map(|(_, caps)| caps).unwrap_or_default())
}

/// The capability a seats lead gives with ([`role_grants_held_by`]): a holder of `seats.manage` may give a seat any
/// capability a [`ROLE_GRANTS`] word names and that it holds itself. The words are the owner's (their authority.write is
/// identity.add), so this hands on what the giver already holds, within what the owner named; it never widens a key past
/// its giver's, and never gives identity.add, owner identity, logins or money unless the owner's own role words name them.
pub const DELEGATE_BY: &str = "seats.manage";

/// Whether `held` (a caller's capabilities, after the deny policy) may give `gives` without the capability
/// [`PROMOTE_BY`] names: it holds [`DELEGATE_BY`], and holds each of `gives`, and some [`ROLE_GRANTS`] word (`words`,
/// absent or null the shipped words) gives each. An empty `gives` asks nothing. An unprovable map gives nothing.
pub fn role_grants_held_by(words: Option<&serde_json::Value>, held: &BTreeSet<String>, gives: &[&str]) -> bool {
    let Ok(named) = role_grantable(words) else { return false };
    held.contains(DELEGATE_BY) && gives.iter().all(|cap| held.contains(*cap) && named.contains(cap))
}

/// Every capability some [`ROLE_GRANTS`] word gives (`words`, absent or null the shipped words): what a seats lead may hand
/// on ([`role_grants_held_by`]), and the bound the identity store holds a lead's promotion to (store/promote.rs).
pub fn role_grantable(words: Option<&serde_json::Value>) -> Result<BTreeSet<&'static str>, Error> {
    Ok(role_words(words)?.into_iter().flat_map(|(_, caps)| caps).collect())
}

/// Every [`ROLE_GRANTS`] word (`words`, absent or null the shipped words) as its lowercased role and the capabilities it
/// gives, in order. A value that is not a list of `role=cap,cap` words, a role named twice, or a capability promotion
/// cannot give refuses, naming it.
fn role_words(words: Option<&serde_json::Value>) -> Result<Vec<(String, Vec<&'static str>)>, Error> {
    let shipped: Vec<serde_json::Value> = ROLE_GRANTS_DEFAULT.iter().map(|w| serde_json::Value::from(*w)).collect();
    let words = match words {
        None | Some(serde_json::Value::Null) => shipped.as_slice(),
        Some(serde_json::Value::Array(items)) => items.as_slice(),
        Some(other) => return Err(Error::refused(format!("{ROLE_GRANTS} is not a list of role=cap,cap words: {other}"))),
    };
    let mut out: Vec<(String, Vec<&'static str>)> = Vec::new();
    for word in words {
        let text = word.as_str().ok_or_else(|| Error::refused(format!("{ROLE_GRANTS} holds {word}, which is no role=cap,cap word")))?;
        let (name, caps) = text.split_once('=').ok_or_else(|| Error::refused(format!("{ROLE_GRANTS} word {text:?} names no role=cap,cap")))?;
        let name = name.trim().to_lowercase();
        if !valid_label(&name) {
            return Err(Error::refused(format!("{ROLE_GRANTS} word {text:?} names no role")));
        }
        if out.iter().any(|(seen, _)| *seen == name) {
            return Err(Error::refused(format!("{ROLE_GRANTS} names role {name} twice")));
        }
        let mut gives = Vec::new();
        for cap in caps.split(',').map(str::trim).filter(|c| !c.is_empty()) {
            let known = CAPABILITIES.iter().find(|c| **c == cap && **c != SCOPED_SET && **c != AUTOSWITCH_RUN).ok_or_else(|| {
                Error::refused(format!("{ROLE_GRANTS} gives role {name} {cap}, which no role grant can give"))
            })?;
            if !gives.contains(known) {
                gives.push(*known);
            }
        }
        out.push((name, gives));
    }
    Ok(out)
}


/// A caller's capability source for [`capability_set`].
#[derive(Debug, Clone, Copy)]
pub enum Subject<'a> {
    /// A proved context mapping (`{"capabilities": [...]}`).
    Context(&'a serde_json::Value),
    /// An explicit capability collection.
    Caps(&'a [&'a str]),
}

/// A bare string/bytes is NEVER a set (so a single string cannot match by substring), and any
/// non-string element makes the whole set `None`. `None` is fail-closed.
pub fn capability_set(subject: Subject<'_>) -> Option<BTreeSet<String>> {
    match subject {
        Subject::Context(value) => match value.get("capabilities") {
            // Absent or null reads as an empty set; a bare string in `capabilities` is malformed.
            None | Some(serde_json::Value::Null) => Some(BTreeSet::new()),
            Some(serde_json::Value::Array(items)) => {
                let mut set = BTreeSet::new();
                for item in items {
                    set.insert(item.as_str()?.to_owned());
                }
                Some(set)
            }
            Some(_) => None,
        },
        Subject::Caps(items) => Some(items.iter().map(|s| (*s).to_owned()).collect()),
    }
}

/// True iff `capability` is a non-empty string held by `held`. A `None` set (malformed or absent caller)
/// is `false`, never a substring match. This is the model of the ruling: an unreadable caller is not a
/// permitted one.
pub fn has_capability(held: Option<&BTreeSet<String>>, capability: &str) -> bool {
    if capability.is_empty() {
        return false;
    }
    match held {
        Some(set) => set.contains(capability),
        None => false,
    }
}

pub fn valid_label(word: &str) -> bool {
    let bytes = word.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    if rest.len() > 127 || !first.is_ascii_alphanumeric() {
        return false;
    }
    rest.iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b':' | b'/' | b'@' | b'-'))
}

// =============================================================================
// The settings fold (the base crate owns the store; this module consumes a lookup).
// =============================================================================

/// One fold read of a settings key.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingRead {
    /// The key resolved to an unscoped value.
    Value(serde_json::Value),
    /// The key resolved to a scoped value — not part of an unscoped policy.
    Scoped(serde_json::Value),
    /// The key did not resolve at all.
    Absent,
}

impl SettingRead {
    pub fn unqualified(&self) -> Option<&serde_json::Value> {
        match self {
            SettingRead::Value(value) => Some(value),
            _ => None,
        }
    }
}

/// A settings lookup. The real one wraps the composed fold; [`MapSettings`] is the in-memory form the
/// parity fixtures use.
pub trait Settings {
    /// Read `key`.
    fn read(&self, key: &str) -> SettingRead;
}

/// An in-memory settings map, every value a `Default`. Tests and a fresh boot use it.
#[derive(Debug, Default, Clone)]
pub struct MapSettings {
    values: BTreeMap<String, serde_json::Value>,
    scoped: BTreeSet<String>,
}

impl MapSettings {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `key` to an unscoped `value`.
    pub fn set(&mut self, key: &str, value: serde_json::Value) {
        self.scoped.remove(key);
        self.values.insert(key.to_owned(), value);
    }

    /// Set `key` to a scoped `value` (a project overlay).
    pub fn set_scoped(&mut self, key: &str, value: serde_json::Value) {
        self.scoped.insert(key.to_owned());
        self.values.insert(key.to_owned(), value);
    }

    /// A map from `(key, value)` pairs.
    pub fn from_pairs(pairs: &[(&str, serde_json::Value)]) -> Self {
        let mut map = Self::new();
        for (key, value) in pairs {
            map.set(key, value.clone());
        }
        map
    }

    /// A map over an already-resolved settings object (`read_settings_map`'s answer): every key in it
    /// belongs to this fleet's own settings layer, so none is scoped.
    pub fn from_map(values: &serde_json::Map<String, serde_json::Value>) -> Self {
        Self { values: values.iter().map(|(k, v)| (k.clone(), v.clone())).collect(), scoped: BTreeSet::new() }
    }
}

impl Settings for MapSettings {
    fn read(&self, key: &str) -> SettingRead {
        match self.values.get(key) {
            Some(value) if self.scoped.contains(key) => SettingRead::Scoped(value.clone()),
            Some(value) => SettingRead::Value(value.clone()),
            None => SettingRead::Absent,
        }
    }
}


pub const DEFAULT_GRANTS: &str = "seats.default_grants";

pub const DENIED_CAPABILITIES: &str = "seats.denied_capabilities";

pub const DENY_ALL: &str = "all";

fn words(value: Option<&serde_json::Value>, known: &BTreeSet<String>, must_be_nonempty: bool) -> Option<BTreeSet<String>> {
    let array = value?.as_array()?;
    if array.is_empty() && must_be_nonempty {
        return None;
    }
    let mut out = BTreeSet::new();
    for item in array {
        let word = item.as_str()?;
        if !known.contains(word) || !out.insert(word.to_owned()) {
            return None;
        }
    }
    Some(out)
}

/// The outcome of reading `seats.default_grants`. The reader never folds "could not read" into "no
/// grants": that fold is [`enrolment_grants`]'s named decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultsRead {
    /// A valid configured default grant set.
    Valid(BTreeSet<String>),
    Unreadable(String),
}

pub fn defaults_read(settings: &dyn Settings, known: &BTreeSet<String>) -> DefaultsRead {
    match words(settings.read(DEFAULT_GRANTS).unqualified(), known, true) {
        Some(set) => DefaultsRead::Valid(set),
        None => DefaultsRead::Unreadable(format!("{DEFAULT_GRANTS} is not a valid non-empty grant list")),
    }
}

/// The policy a fresh enrolment answers with its grant set.
pub fn enrolment_grants(read: DefaultsRead) -> Result<BTreeSet<String>, Error> {
    match read {
        DefaultsRead::Valid(set) => Ok(set),
        DefaultsRead::Unreadable(why) => Err(Error::refused(format!(
            "INVALID_CONFIGURATION: {why}; no capabilities were enrolled"
        ))),
    }
}

/// The outcome of reading `seats.denied_capabilities`. Four answers, never collapsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyRead {
    /// A valid (possibly empty) deny set.
    Valid(BTreeSet<String>),
    /// The setting is present but unprovable: malformed, an unknown token, a duplicate, or scoped.
    Unreadable(String),
    Unbound,
}

pub fn deny_read(settings: Option<&dyn Settings>, known: &BTreeSet<String>) -> DenyRead {
    let Some(settings) = settings else {
        return DenyRead::Unbound;
    };
    match words(settings.read(DENIED_CAPABILITIES).unqualified(), known, false) {
        Some(set) => DenyRead::Valid(set),
        None => DenyRead::Unreadable(format!(
            "{DENIED_CAPABILITIES} is absent, scoped or not a provable capability list"
        )),
    }
}

/// The deny set a caller applies: `Words` names the denied capabilities, `All` denies everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Deny {
    /// Deny these capabilities.
    Words(BTreeSet<String>),
    /// Deny every capability.
    All,
}

pub fn deny_policy(read: DenyRead) -> Deny {
    match read {
        DenyRead::Valid(set) => Deny::Words(set),
        DenyRead::Unreadable(_) => Deny::All,
        DenyRead::Unbound => Deny::Words(BTreeSet::new()),
    }
}

/// Maximum distinct `(global_dir, release_root)` flat deny/enforcement policy readings cached.
const FLAT_DENY_CACHE_MAX: usize = 32;
/// Racy-clean window for stat-keyed `settings.json` caching (matches `fleetd.stat_racy_s`, 2 s).
const FLAT_DENY_RACY_NS: i128 = 2_000_000_000;
const FLAT_DENY_NS_PER_SEC: i64 = 1_000_000_000;
const ABSENT_STAMP: FlatFileStamp = (0, 0, 0, 0, 0);

type FlatFileStamp = (u64, u64, u64, i64, i64);
type FlatPolicyKey = (PathBuf, Option<PathBuf>);

struct FlatPolicyEntry {
    tick: u64,
    deps: Vec<(PathBuf, FlatFileStamp)>,
    dirs: Vec<(PathBuf, bool)>,
    deny: BTreeSet<String>,
    enforcement: &'static str,
}

#[derive(Default)]
struct FlatDenyCache {
    tick: u64,
    entries: BTreeMap<FlatPolicyKey, FlatPolicyEntry>,
}

static FLAT_DENY_CACHE: std::sync::OnceLock<std::sync::Mutex<FlatDenyCache>> = std::sync::OnceLock::new();

fn flat_deny_cache() -> &'static std::sync::Mutex<FlatDenyCache> {
    FLAT_DENY_CACHE.get_or_init(Default::default)
}

/// Heap census reading for the bounded flat deny/enforcement settings cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![fleetd_infra::heap::Reading::new(
        "seats.identity.flat_deny",
        "identity.rs:FLAT_DENY_CACHE",
        "FLAT_DENY_CACHE_MAX",
    )
    .bound(FLAT_DENY_CACHE_MAX)
    .read(flat_deny_cache(), |r, cache| {
        let bytes: usize = cache
            .entries
            .iter()
            .map(|((g, rel), e)| {
                g.as_os_str().len()
                    + rel.as_ref().map_or(0, |p| p.as_os_str().len())
                    + e.deps.iter().map(|(p, _)| p.as_os_str().len() + 64).sum::<usize>()
                    + e.dirs.iter().map(|(p, _)| p.as_os_str().len() + 32).sum::<usize>()
                    + e.deny.iter().map(|s| s.capacity() + 24).sum::<usize>()
            })
            .sum();
        r.entries(cache.entries.len()).bytes(bytes as u64)
    })]
}

fn settled_regular_or_absent(path: &Path) -> Option<FlatFileStamp> {
    let st = match std::fs::symlink_metadata(path) {
        Ok(st) if st.file_type().is_file() => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(ABSENT_STAMP),
        _ => return None,
    };
    settled_stamp(&st)
}

fn settled_stamp(st: &std::fs::Metadata) -> Option<FlatFileStamp> {
    use std::os::unix::fs::MetadataExt;
    let now = fleetd_infra::time::unix_now_ns()?;
    let m = st.mtime().checked_mul(FLAT_DENY_NS_PER_SEC)?.checked_add(st.mtime_nsec())?;
    let c = st.ctime().checked_mul(FLAT_DENY_NS_PER_SEC)?.checked_add(st.ctime_nsec())?;
    (now - i128::from(m.max(c)) > FLAT_DENY_RACY_NS).then_some((st.dev(), st.ino(), st.size(), m, c))
}

fn flat_policy_lookup(key: &FlatPolicyKey) -> Option<(BTreeSet<String>, &'static str)> {
    let (deps, dirs, deny, enforcement) = {
        let guard = flat_deny_cache().lock().ok()?;
        let entry = guard.entries.get(key)?;
        (entry.deps.clone(), entry.dirs.clone(), entry.deny.clone(), entry.enforcement)
    };
    let deps_ok = deps.iter().all(|(p, want)| settled_regular_or_absent(p) == Some(*want));
    let dirs_ok = dirs_ok_check(&dirs);
    if !deps_ok || !dirs_ok {
        return None;
    }
    if let Ok(mut guard) = flat_deny_cache().lock() {
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        if let Some(entry) = guard.entries.get_mut(key) {
            entry.tick = tick;
        }
    }
    Some((deny, enforcement))
}

fn dirs_ok_check(dirs: &[(PathBuf, bool)]) -> bool {
    dirs.iter().all(|(p, existed)| p.is_dir() == *existed)
}

fn culture_candidates(
    global_dir: &Path,
    flat: &serde_json::Map<String, serde_json::Value>,
    release_root: Option<&Path>,
) -> (Option<PathBuf>, Vec<(PathBuf, bool)>) {
    let culture = flat
        .get("fleet.culture")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\') && *s != "." && *s != "..")
        .unwrap_or("plain");
    let installed = flat
        .get("culture.installed_dir")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !Path::new(s).is_absolute() && !s.contains(".."))
        .unwrap_or("cultures");
    let mut checked = Vec::new();
    let mut probe = |p: PathBuf| -> Option<PathBuf> {
        let is_d = p.is_dir();
        checked.push((p.clone(), is_d));
        is_d.then_some(p)
    };
    if let Some(r) = release_root {
        if let Some(found) = probe(r.join("culture").join(culture)) {
            return (Some(found), checked);
        }
    }
    if let Some(found) = probe(global_dir.join(installed).join(culture)) {
        return (Some(found), checked);
    }
    if culture != "plain" {
        if let Some(r) = release_root {
            if let Some(found) = probe(r.join("contrib/cultures").join(culture)) {
                return (Some(found), checked);
            }
        }
    }
    (None, checked)
}

pub fn flat_deny_read(global_dir: &Path) -> DenyRead {
    let release = running_release_root();
    let key = (global_dir.to_path_buf(), release.clone());
    if let Some((deny, _)) = flat_policy_lookup(&key) {
        return DenyRead::Valid(deny);
    }
    // Stamp the descriptor supplying the bytes, including a genuine ENOENT. Never pair
    // a pathname stat with data from a different generation of the settings file.
    let mut deps = Vec::new();
    let mut cacheable = true;
    let mut read = |path: &Path| {
        let (doc, stamp) = read_stamped_object(path)?;
        match stamp {
            Some(st) => deps.push((path.to_owned(), st)),
            None => cacheable = false,
        }
        Ok::<_, String>(doc)
    };
    let flat = match read(&global_dir.join("settings.json")) {
        Ok(map) => map.unwrap_or_default(),
        Err(why) => return DenyRead::Unreadable(why),
    };
    let (cdir, dirs) = culture_candidates(global_dir, &flat, release.as_deref());
    let culture_doc_res = read_culture_doc(cdir.as_deref(), read);
    // A flat deny override can still answer when the culture did not read. Its
    // enforcement fallback is for this call only, not a successful cache fill.
    cacheable &= culture_doc_res.is_ok();
    let deny = if let Some(val) = flat.get(DENIED_CAPABILITIES) {
        match words(Some(val), &catalog(), false) {
            Some(set) => set,
            None => return DenyRead::Unreadable(format!("{DENIED_CAPABILITIES}: override refused by catalog law")),
        }
    } else {
        match &culture_doc_res {
            Ok(Some(doc)) => {
                let has_adds = doc
                    .get("adds")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|adds| adds.contains_key(DENIED_CAPABILITIES));
                if doc.contains_key(DENIED_CAPABILITIES) || has_adds {
                    return DenyRead::Unreadable(format!("{DENIED_CAPABILITIES}: a culture answers, not an unscoped default"));
                }
                BTreeSet::new()
            }
            Ok(None) => BTreeSet::new(),
            Err(why) => return DenyRead::Unreadable(why.clone()),
        }
    };
    let enforcement = flat
        .get(ENFORCEMENT)
        .cloned()
        .or_else(|| culture_doc_res.ok().flatten().and_then(|d| d.get(ENFORCEMENT).cloned()))
        .map_or("report", |v| enforcement_mode(&SettingRead::Value(v)));
    if cacheable {
        if let Ok(mut guard) = flat_deny_cache().lock() {
            if !guard.entries.contains_key(&key) {
                while guard.entries.len() >= FLAT_DENY_CACHE_MAX {
                    let Some(oldest) = guard.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                        break;
                    };
                    guard.entries.remove(&oldest);
                }
            }
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            guard.entries.insert(
                key,
                FlatPolicyEntry { tick, deps, dirs, deny: deny.clone(), enforcement },
            );
        }
    }
    DenyRead::Valid(deny)
}

type FlatObject = Option<serde_json::Map<String, serde_json::Value>>;

fn read_json_object_optional(path: &Path) -> Result<FlatObject, String> {
    read_stamped_object(path).map(|(doc, _)| doc)
}

fn read_stamped_object(path: &Path) -> Result<(FlatObject, Option<FlatFileStamp>), String> {
    let (bytes, _, meta) = match fleetd_infra::fs::read_no_follow_meta(path, u64::MAX, false) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((None, Some(ABSENT_STAMP))),
        Err(err) => return Err(format!("{} will not read: {err}", path.display())),
    };
    match fleetd_infra::json::decode::<serde_json::Value>(&bytes) {
        Ok(serde_json::Value::Object(map)) => Ok((Some(map), settled_stamp(&meta))),
        Ok(_) => Err(format!("{} is not a JSON object", path.display())),
        Err(err) => Err(format!("{} is not JSON: {err}", path.display())),
    }
}

pub(crate) fn running_release_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("FLEET_RELEASE_ROOT").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(root);
        if p.is_dir() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe()
        .and_then(|p| std::fs::canonicalize(&p).or(Ok(p)))
        .ok()?;
    let bin = exe.parent()?;
    let tree = bin.parent()?;
    let channel = tree.parent()?.file_name()?;
    let installed = channel == "releases" || channel == "releases-staging";
    (bin.file_name()? == "bin" && installed).then(|| tree.to_path_buf())
}

pub(crate) fn culture_dir(
    global_dir: &Path,
    flat: &serde_json::Map<String, serde_json::Value>,
    release_root: Option<&Path>,
) -> Option<PathBuf> {
    let release = release_root.map(Path::to_path_buf).or_else(running_release_root);
    culture_candidates(global_dir, flat, release.as_deref()).0
}

fn culture_settings_doc_in_release(
    global_dir: &Path,
    flat: &serde_json::Map<String, serde_json::Value>,
    release_root: Option<&Path>,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, String> {
    let dir = culture_dir(global_dir, flat, release_root);
    read_culture_doc(dir.as_deref(), read_json_object_optional)
}

fn read_culture_doc(dir: Option<&Path>, mut read: impl FnMut(&Path) -> Result<FlatObject, String>) -> Result<FlatObject, String> {
    let Some(dir) = dir else { return Ok(None); };
    let rel = match read(&dir.join("culture.json"))? {
        Some(m) => match m.get("carries").and_then(|c| c.get("settings")).and_then(serde_json::Value::as_str) {
            Some(r) if !Path::new(r).is_absolute() && !r.contains("..") => r.to_owned(),
            _ => return Ok(None),
        },
        None => "settings.json".to_owned(),
    };
    read(&dir.join(rel))
}

#[cfg(test)]
fn reject_culture_deny_in_release(
    global_dir: &Path,
    flat: &serde_json::Map<String, serde_json::Value>,
    release_root: Option<&Path>,
) -> Result<(), String> {
    let Some(doc) = culture_settings_doc_in_release(global_dir, flat, release_root)? else { return Ok(()); };
    let has_adds = doc.get("adds").and_then(serde_json::Value::as_object)
        .is_some_and(|adds| adds.contains_key(DENIED_CAPABILITIES));
    if doc.contains_key(DENIED_CAPABILITIES) || has_adds {
        return Err(format!("{DENIED_CAPABILITIES}: a culture answers, not an unscoped default"));
    }
    Ok(())
}

pub fn flat_enforcement_mode(global_dir: &Path) -> &'static str {
    let key = (global_dir.to_path_buf(), running_release_root());
    if let Some((_, mode)) = flat_policy_lookup(&key) {
        return mode;
    }
    let Ok(flat) = read_json_object_optional(&global_dir.join("settings.json")) else { return "report"; };
    let flat = flat.unwrap_or_default();
    let val = flat.get(ENFORCEMENT).cloned()
        .or_else(|| culture_settings_doc_in_release(global_dir, &flat, None).ok().flatten().and_then(|d| d.get(ENFORCEMENT).cloned()));
    val.map_or("report", |v| enforcement_mode(&SettingRead::Value(v)))
}

/// `Deny::All` empties the set. Otherwise the denied words are removed, and a caller that holds
/// `identity.add` keeps the recovery capabilities it also held, so a bad deny list cannot strip the one
/// grant that can repair the policy.
pub fn effective(capabilities: &BTreeSet<String>, deny: &Deny) -> BTreeSet<String> {
    match deny {
        Deny::All => BTreeSet::new(),
        Deny::Words(denied) => {
            let mut held: BTreeSet<String> = capabilities.difference(denied).cloned().collect();
            if capabilities.contains("identity.add") {
                for cap in RECOVERY_CAPABILITIES {
                    if capabilities.contains(*cap) {
                        held.insert((*cap).to_owned());
                    }
                }
            }
            held
        }
    }
}

pub fn promotion_policy(read: &mut dyn FnMut(&str) -> SettingRead) -> Result<&'static str, Error> {
    let by = match read(PROMOTE_BY).unqualified() {
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    match CAPABILITIES.iter().find(|cap| **cap == by) {
        Some(cap) => Ok(cap),
        None => Err(Error::refused(format!(
            "INVALID_CONFIGURATION: {PROMOTE_BY} does not name a capability; nothing was granted"
        ))),
    }
}

pub const ENFORCEMENT: &str = "fleetd.identity_enforcement";

pub const MODES: &[&str] = &["off", "report", "on"];

pub fn enforcement_mode(read: &SettingRead) -> &'static str {
    let word = match read.unqualified() {
        Some(serde_json::Value::String(s)) => s.as_str(),
        _ => return "report",
    };
    MODES.iter().find(|mode| **mode == word).copied().unwrap_or("report")
}

pub fn enforcement_mode_fallible(
    read: &mut dyn FnMut(&str) -> Result<SettingRead, Error>,
) -> Result<&'static str, Error> {
    let found = read(ENFORCEMENT)?;
    Ok(enforcement_mode(&found))
}

// =============================================================================
// Grant carry (seats/grantcarry.py). The comparison is store-agnostic: it takes a reader.
// =============================================================================

/// What a grant reader answered for one seat. Three answers, never collapsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantsRead {
    /// The seat's unrevoked capability set.
    Held(BTreeSet<String>),
    NoKey,
    Unreadable {
        kind: String,
        message: String,
    },
}

pub trait GrantsOf {
    /// The grants seat `name` holds.
    fn grants_of(&self, name: &str) -> GrantsRead;
}

/// Why a grant comparison produced no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    NoReader,
    Unreadable {
        kind: String,
        message: String,
    },
    NoKey(String),
}

impl Blocked {
    pub fn line(&self, source: &str, dest: &str) -> String {
        match self {
            Blocked::NoReader => format!(
                "this caller has no proved identity, so {source}'s and {dest}'s grants cannot be compared"
            ),
            Blocked::Unreadable { kind, message } => {
                format!("the grants did not read ({kind}: {message})")
            }
            Blocked::NoKey(name) => {
                if name == dest {
                    format!("{name} has no enrolled seat key yet (`fleet seat key {name} --apply` enrols one)")
                } else {
                    format!("{name} has no enrolled seat key, so its grants are UNKNOWN")
                }
            }
        }
    }
}

pub fn grant_carry(reader: Option<&dyn GrantsOf>, source: &str, dest: &str) -> Result<BTreeSet<String>, Blocked> {
    let Some(reader) = reader else {
        return Err(Blocked::NoReader);
    };
    let source_held = match reader.grants_of(source) {
        GrantsRead::Held(set) => set,
        GrantsRead::Unreadable { kind, message } => return Err(Blocked::Unreadable { kind, message }),
        GrantsRead::NoKey => return Err(Blocked::NoKey(source.to_owned())),
    };
    let dest_held = match reader.grants_of(dest) {
        GrantsRead::Held(set) => set,
        GrantsRead::Unreadable { kind, message } => return Err(Blocked::Unreadable { kind, message }),
        GrantsRead::NoKey => return Err(Blocked::NoKey(dest.to_owned())),
    };
    Ok(source_held.difference(&dest_held).cloned().collect())
}

pub fn grant_line(dest: &str, caps: &BTreeSet<String>) -> String {
    let joined: Vec<&str> = caps.iter().map(String::as_str).collect();
    format!("fleet seat grant {dest} {}", joined.join(","))
}

pub fn refusal(reader: Option<&dyn GrantsOf>, source: &str, dest: &str) -> Result<Option<String>, String> {
    let lack = match grant_carry(reader, source, dest) {
        Ok(lack) => lack,
        Err(block) => return Err(block.line(source, dest)),
    };
    if lack.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "{dest} would run on {source}'s session without {source}'s grants ({}); `{}` copies exactly those, never more than {source} holds",
        lack.iter().cloned().collect::<Vec<_>>().join(", "),
        grant_line(dest, &lack)
    )))
}

// =============================================================================
// Identity label and pane name (seats/identity.py) and tokensource (tokensource.py).
// =============================================================================

pub const PROVIDER_KEY: &str = "capacity.provider_families";

pub const UNKNOWN_FAMILY: &str = "model family UNKNOWN";

pub const PANE_NAMES: &str = "seats.pane_names";
pub const PANE_PROJECT_NAMES: &str = "seats.pane_project_names";
pub const PANE_PROJECT_FOLDERS: &str = "seats.pane_project_folders";
pub const PANE_PROVIDERS: &str = "seats.pane_title_providers";
pub const PANE_MODELS: &str = "seats.pane_title_models";

pub const CARRY: &str = "; printf '%s' \"$IN\" | ";

pub fn family_of(record: &serde_json::Value) -> Option<String> {
    record
        .get("family")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn setting_words(settings: Option<&dyn Settings>, key: &str) -> Vec<String> {
    let Some(settings) = settings else {
        return Vec::new();
    };
    match settings.read(key).unqualified() {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn families(words: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for word in words {
        if let Some((provider, family)) = word.split_once('=') {
            if !provider.is_empty() && !family.is_empty() {
                out.insert(provider.trim().to_owned(), family.trim().to_owned());
            }
        }
    }
    out
}

use crate::recipe::is_family_word as valid_family_word;

/// `tokensource.UNKNOWN`.
const TOKEN_UNKNOWN: &str = "UNKNOWN";

fn provider_word(family: &str, words: &[String]) -> String {
    if !valid_family_word(family) {
        return TOKEN_UNKNOWN.to_owned();
    }
    let mut inverse: BTreeMap<String, String> = BTreeMap::new();
    for (provider, fam) in families(words) {
        inverse.entry(fam).or_insert(provider);
    }
    inverse.get(family).cloned().unwrap_or_else(|| family.to_owned())
}

pub fn provider_of(record: &serde_json::Value, settings: Option<&dyn Settings>) -> Option<String> {
    if let Some(named) = record.get("provider").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return Some(named.to_owned());
    }
    let family = family_of(record)?;
    let words = setting_words(settings, PROVIDER_KEY);
    let found = provider_word(&family, &words);
    if found == TOKEN_UNKNOWN {
        None
    } else {
        Some(found)
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

pub fn family_words(record: &serde_json::Value, settings: Option<&dyn Settings>) -> String {
    let Some(family) = family_of(record) else {
        return UNKNOWN_FAMILY.to_owned();
    };
    match provider_of(record, settings) {
        Some(provider) if !provider.eq_ignore_ascii_case(&family) => {
            format!("{} via {}", family.to_uppercase(), capitalize(&provider))
        }
        _ => family.to_uppercase(),
    }
}

pub fn label(record: &serde_json::Value, settings: Option<&dyn Settings>) -> String {
    let seat = record
        .get("seat")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("UNKNOWN");
    let Some(family) = family_of(record) else {
        return format!("{seat} · {UNKNOWN_FAMILY}");
    };
    match provider_of(record, settings) {
        Some(provider) if !provider.eq_ignore_ascii_case(&family) => {
            format!("{seat} · {} via {}", family.to_uppercase(), capitalize(&provider))
        }
        _ => format!("{seat} · {}", family.to_uppercase()),
    }
}

pub fn carried(command: &str) -> Option<String> {
    match command.split_once(CARRY) {
        Some((_, tail)) if !tail.is_empty() => Some(tail.to_owned()),
        _ => None,
    }
}

pub fn pairs(settings: Option<&dyn Settings>, key: &str) -> BTreeMap<String, String> {
    let mut table = BTreeMap::new();
    for word in setting_words(settings, key) {
        if let Some((left, right)) = word.split_once('=') {
            let (left, right) = (left.trim(), right.trim());
            if !left.is_empty() && !right.is_empty() {
                table.insert(left.to_owned(), right.to_owned());
            }
        }
    }
    table
}

fn part(word: &str) -> String {
    let lower = py_casefold(word).replace('_', "-");
    let cleaned: String = lower
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    cleaned.trim_matches('-').to_owned()
}

pub fn pane_folder(record: &serde_json::Value, settings: Option<&dyn Settings>) -> Option<String> {
    let project = record.get("project").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
    if project.is_empty() {
        return None;
    }
    let folder = pairs(settings, PANE_PROJECT_FOLDERS).get(project).cloned()?;
    Some(expanduser(&folder))
}

/// `os.path.expanduser` for the current user: a leading `~` alone or `~/` is `$HOME`; anything else is unchanged.
fn expanduser(path: &str) -> String {
    match (path == "~" || path.starts_with("~/"), std::env::var("HOME")) {
        (true, Ok(home)) if !home.is_empty() => format!("{}{}", home.trim_end_matches('/'), &path[1..]),
        _ => path.to_owned(),
    }
}

pub fn pane_project(record: &serde_json::Value, settings: Option<&dyn Settings>) -> Option<String> {
    let project = record.get("project").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
    if project.is_empty() {
        return None;
    }
    let mapped = pairs(settings, PANE_PROJECT_NAMES).get(project).cloned();
    let word = part(mapped.as_deref().unwrap_or(project));
    if word.is_empty() {
        None
    } else {
        Some(word)
    }
}

pub fn pane_provider(record: &serde_json::Value, settings: Option<&dyn Settings>) -> Option<String> {
    if let Some(named) = record.get("provider").and_then(|v| v.as_str()) {
        if !named.trim().is_empty() {
            let word = part(named);
            return if word.is_empty() { None } else { Some(word) };
        }
    }
    let table = pairs(settings, PANE_PROVIDERS);
    if let Some(family) = family_of(record) {
        if let Some(word) = table.get(&family) {
            let word = part(word);
            if !word.is_empty() {
                return Some(word);
            }
        }
        let mut prefixed: Vec<&String> = table.keys().filter(|k| family.starts_with(k.as_str())).collect();
        prefixed.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        if let Some(key) = prefixed.first() {
            let word = part(&table[*key]);
            if !word.is_empty() {
                return Some(word);
            }
        }
    }
    if let Some(harness) = record.get("harness").and_then(|v| v.as_str()) {
        if let Some(word) = table.get(harness) {
            let word = part(word);
            if !word.is_empty() {
                return Some(word);
            }
        }
    }
    let family = family_of(record)?;
    let word = part(&family);
    if word.is_empty() {
        None
    } else {
        Some(word)
    }
}

/// Only a `[` with no `]` between it and the final `]` opens the tail. With no such `[` (or no final
/// `]`) the string is unchanged: `a[b]c]` keeps its interior bracket.
fn strip_bracket_tail(s: &str) -> &str {
    if !s.ends_with(']') {
        return s;
    }
    let bytes = s.as_bytes();
    let interior_end = bytes.len() - 1;
    for p in 0..interior_end {
        if bytes[p] == b'[' && !bytes[p + 1..interior_end].contains(&b']') {
            return &s[..p];
        }
    }
    s
}

pub fn pane_model(model: &str, provider: Option<&str>, settings: Option<&dyn Settings>) -> Option<String> {
    if model.trim().is_empty() {
        return None;
    }
    let stripped = strip_bracket_tail(model.trim());
    let base = stripped.rsplit('/').next().unwrap_or(stripped);
    let table = pairs(settings, PANE_MODELS);
    if let Some(word) = table.get(base) {
        let word = part(word);
        return if word.is_empty() { None } else { Some(word) };
    }
    let mut low = py_casefold(base);
    // `for lead in tuple(w for w in (provider, "claude") if w)` — provider first when present.
    let leads: [Option<&str>; 2] = [provider, Some("claude")];
    for lead in leads.into_iter().flatten() {
        let prefix = format!("{lead}-");
        if low.starts_with(&prefix) {
            low = low[prefix.len()..].to_owned();
            break;
        }
    }
    let cleaned: String = low
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

pub fn pane_name(record: &serde_json::Value, settings: Option<&dyn Settings>) -> String {
    let seat = record.get("seat").and_then(|v| v.as_str()).unwrap_or("");
    let whole = if seat.is_empty() {
        None
    } else {
        pairs(settings, PANE_NAMES).get(seat).cloned()
    };
    if let Some(name) = whole {
        return name;
    }
    let (Some(project), Some(provider)) = (pane_project(record, settings), pane_provider(record, settings)) else {
        return label(record, settings);
    };
    let last = if record.get("role").and_then(|v| v.as_str()) == Some("lead") {
        Some("lead".to_owned())
    } else {
        let model = record.get("model").and_then(|v| v.as_str()).unwrap_or("");
        pane_model(model, Some(&provider), settings)
    };
    [Some(project), Some(provider), last]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect::<Vec<String>>()
        .join("-")
}


/// A `\w` character as Python's `re` measures it for the words this guard sees (ASCII letters, digits,
/// underscore). Family and role words are ASCII; a non-ASCII letter is treated as non-word, which only
/// differs for exotic inputs.
fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// A `\b` boundary between the character before byte `at` and the character at `at`.
fn boundary_at(low: &str, at: usize) -> bool {
    let left = at > 0 && low[..at].chars().next_back().is_some_and(is_word_char);
    let right = at < low.len() && low[at..].chars().next().is_some_and(is_word_char);
    left != right
}

/// `\s`: Python's whitespace class.
fn is_space(ch: char) -> bool {
    ch.is_whitespace()
}

/// True when `word` STANDS ALONE in `low`: a name boundary before (start or a bracket/quote/space) and
/// after (end, a closing bracket/quote/punctuation, or a digit for a version). Never inside a longer word.
pub fn word_in(word: &str, low: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = low.as_bytes();
    let mut start = 0;
    while let Some(found) = low[start..].find(word) {
        let pos = start + found;
        let before_ok = pos == 0
            || matches!(
                bytes[pos - 1] as char,
                ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c' | '[' | '(' | '<' | '\'' | '"' | '`'
            );
        let end = pos + word.len();
        let after_ok = end == low.len()
            || matches!(
                bytes[end] as char,
                ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c' | ']' | ')' | '>' | '\'' | '"' | ',' | '.' | ':' | ';' | '!' | '?'
            )
            || (bytes[end] as char).is_ascii_digit();
        if before_ok && after_ok {
            return true;
        }
        start = pos + word.len().max(1);
    }
    false
}

/// After consuming one-or-more whitespace and optional `the` + whitespace, does `word` match at `at`
/// with a `\b` boundary after it? The common tail of both prefix triggers in `_role_in`.
fn the_word_at(low: &str, mut at: usize, word: &str) -> bool {
    // `\s+`
    let begin = at;
    while let Some(ch) = low[at..].chars().next().filter(|&c| is_space(c)) {
        at += ch.len_utf8();
    }
    if at == begin {
        return false;
    }
    // `(?:the\s+)?`
    if low[at..].starts_with("the") {
        let mut k = at + 3;
        let after_the = k;
        while let Some(ch) = low[k..].chars().next().filter(|&c| is_space(c)) {
            k += ch.len_utf8();
        }
        if k > after_the {
            at = k;
        }
    }
    if !low[at..].starts_with(word) {
        return false;
    }
    boundary_at(low, at + word.len())
}

/// True when `low` ADDRESSES the role `word` (`you are the X`, `as the X`, `the X seat`), not merely
/// mentions it.
pub fn role_in(word: &str, low: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    // Alternative 1: a prefix trigger, then whitespace, optional `the`, then `word\b`.
    for trigger in ["you are", "you're"] {
        let mut start = 0;
        while let Some(found) = low[start..].find(trigger) {
            let pos = start + found;
            if the_word_at(low, pos + trigger.len(), word) {
                return true;
            }
            start = pos + trigger.len();
        }
    }
    // `\bas`: the "as" must start on a word boundary.
    let mut start = 0;
    while let Some(found) = low[start..].find("as") {
        let pos = start + found;
        if boundary_at(low, pos) && the_word_at(low, pos + 2, word) {
            return true;
        }
        start = pos + 2;
    }
    // Alternative 2: `\bword\s+seat\b`.
    let mut start = 0;
    while let Some(found) = low[start..].find(word) {
        let pos = start + found;
        if boundary_at(low, pos) {
            let after = pos + word.len();
            let mut k = after;
            while let Some(ch) = low[k..].chars().next().filter(|&c| is_space(c)) {
                k += ch.len_utf8();
            }
            if k > after && low[k..].starts_with("seat") && boundary_at(low, k + 4) {
                return true;
            }
        }
        start = pos + word.len().max(1);
    }
    false
}

/// A word the seat's own family, provider or role carries is its own. A role only counts when the text
/// addresses it, so a brief that merely mentions one stays quiet.
pub fn addressed_elsewhere(
    text: &str,
    record: &serde_json::Value,
    families_list: &[&str],
    roles: &[&str],
) -> Option<(String, &'static str)> {
    let low = py_casefold(text);
    if low.is_empty() {
        return None;
    }
    let own: BTreeSet<String> = ["family", "provider", "role"]
        .iter()
        .filter_map(|k| record.get(*k).and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(py_casefold)
        .collect();
    for word in families_list {
        let w = py_casefold(word);
        if !w.is_empty() && !own.contains(&w) && word_in(&w, &low) {
            return Some((w, "model family"));
        }
    }
    for word in roles {
        let w = py_casefold(word);
        if !w.is_empty() && !own.contains(&w) && role_in(&w, &low) {
            return Some((w, "role"));
        }
    }
    None
}


pub const RECHOOSE_BEFORE: &str = "2026-11-22T21:45:00Z";

/// A face's canonical form (the shared kaomoji id rule, [`crate::kaomoji_id`], RULE.md "Canonical form"):
/// `Ok(canonical)` or `Err(word)`. NFKC, the trim set, the code point limit (`face.max_chars`), the unassigned and the
/// invisible class are the rule's, read from its pinned tables, so the hub and the agent service give one face one id.
pub fn validate(raw: &str, max_chars: usize) -> Result<String, &'static str> {
    crate::kaomoji_id::canonical_face(crate::kaomoji_id::Received::Text(raw), max_chars)
}

/// A face's id: the sha256 of its canonical form's UTF-8 bytes ([`crate::kaomoji_id::face_id`], RULE.md "The id").
pub fn sha256_hex(text: &str) -> String {
    crate::kaomoji_id::face_id(text)
}

/// `face.max_chars`: the most code points a canonical face may hold (RULE.md "Limit").
pub const FACE_MAX_CHARS_KEY: &str = "face.max_chars";
/// `face.name_max_passes`: the name skeleton's pass limit (RULE.md "Name skeleton", step 5).
pub const FACE_NAME_MAX_PASSES_KEY: &str = "face.name_max_passes";
/// `face.binding`: what this namespace binds to one key, the face id or the (face id, name skeleton) pair.
pub const FACE_BINDING_KEY: &str = "face.binding";
/// `face.namespace`: the id of the namespace this `faces.json` issues, named in a `kaomoji_taken` refusal.
pub const FACE_NAMESPACE_KEY: &str = "face.namespace";

/// What one key's claim is unique over in a namespace (RULE.md "Binding" and "Binding on the pair").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    /// A face id is bound to at most one key: no two seats wear one face.
    Face,
    /// A (face id, name skeleton) pair is bound to at most one key: two seats share a face only when their names do
    /// not look alike.
    Pair,
}

/// The settings a face claim reads, read on each claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceRules {
    /// The code point limit of a canonical face (`face.max_chars`).
    pub max_chars: usize,
    /// The name skeleton's pass limit (`face.name_max_passes`).
    pub max_passes: usize,
    /// What the namespace binds (`face.binding`).
    pub binding: Binding,
    /// The namespace's id (`face.namespace`).
    pub namespace: String,
}

impl FaceRules {
    /// Read the four settings through `get` (the settings file's value, else the shipped default). A value that does
    /// not read as its type is an error naming the key, never a guessed default.
    pub fn read(get: &dyn Fn(&str) -> Result<serde_json::Value, String>) -> Result<Self, String> {
        let count = |key: &str| -> Result<usize, String> {
            get(key)?
                .as_u64()
                .filter(|n| *n >= 1)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| format!("{key} is not a positive whole number"))
        };
        let binding = match get(FACE_BINDING_KEY)?.as_str() {
            Some("pair") => Binding::Pair,
            Some("face") => Binding::Face,
            _ => return Err(format!("{FACE_BINDING_KEY} is neither pair nor face")),
        };
        let namespace = get(FACE_NAMESPACE_KEY)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("{FACE_NAMESPACE_KEY} is not a non-empty word"))?;
        Ok(Self { max_chars: count(FACE_MAX_CHARS_KEY)?, max_passes: count(FACE_NAME_MAX_PASSES_KEY)?, binding, namespace })
    }
}

pub fn path_for(state_dir: &Path) -> PathBuf {
    state_dir.join("faces.json")
}

pub fn state_dir_of(root: &Path) -> PathBuf {
    if root.file_name().and_then(|n| n.to_str()) == Some(".state") {
        root.to_path_buf()
    } else {
        root.join(".state")
    }
}

/// One claim row as `faces.json` stores it. Only the fields this module reads are typed; the rest ride
/// `rest` so a rewrite keeps them.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct FaceRow {
    /// The seat's name at claim time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The face glyph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face: Option<String>,
    /// SHA-256 of the face.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_hash: Option<String>,
    /// When the face was first planted (`set_at`, never moves).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_at: Option<String>,
    /// The session that planted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The previous face a re-choice replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_face: Option<String>,
    /// SHA-256 of the previous face.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_face_hash: Option<String>,
    /// When the re-choice happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rechosen_at: Option<String>,
    /// The session that re-chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rechoose_session: Option<String>,
    /// Every field not modelled above, carried through a rewrite.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// The faces file, read as `{key hex: row}`. Three answers, never collapsed.
#[derive(Debug, Clone, PartialEq)]
pub enum FacesRead {
    /// The file parsed to a JSON object.
    Read(BTreeMap<String, FaceRow>),
    /// There is no file (nobody has claimed a face).
    Absent,
    /// The file exists but would not read or is not an object.
    Unreadable(String),
}

pub fn faces_read(path: &Path) -> FacesRead {
    const MAX_FACES_BYTES: u64 = 4 << 20;
    let bytes = match fleetd_infra::fs::read_no_follow(path, MAX_FACES_BYTES, false) {
        Ok((bytes, _)) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return FacesRead::Absent,
        Err(err) => return FacesRead::Unreadable(format!("{}: {err}", path.display())),
    };
    let doc: serde_json::Value = match fleetd_infra::json::decode(&bytes) {
        Ok(doc) => doc,
        Err(err) => return FacesRead::Unreadable(format!("{}: {err}", path.display())),
    };
    let serde_json::Value::Object(map) = doc else {
        return FacesRead::Unreadable(format!("{}: faces.json is not an object", path.display()));
    };
    match parse_face_rows(map) {
        Ok(rows) => FacesRead::Read(rows),
        Err(err) => FacesRead::Unreadable(format!("{}: {err}", path.display())),
    }
}

/// Decode the rows of an already-read claim object, for readers that own their file boundary.
pub fn parse_face_rows(map: serde_json::Map<String, serde_json::Value>) -> serde_json::Result<BTreeMap<String, FaceRow>> {
    map.into_iter().map(|(key, value)| serde_json::from_value(value).map(|row| (key, row))).collect()
}

pub fn by_name(rows: &BTreeMap<String, FaceRow>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for row in rows.values() {
        if let (Some(name), Some(face)) = (row.name.as_deref(), row.face.as_deref()) {
            out.insert(name.to_owned(), face.to_owned());
        }
    }
    out
}

pub fn for_name(rows: &BTreeMap<String, FaceRow>, name: &str) -> Option<String> {
    by_name(rows).get(name).filter(|face| !face.is_empty()).cloned()
}

pub fn for_key(rows: &BTreeMap<String, FaceRow>, key_hex: &str) -> Option<FaceRow> {
    rows.get(key_hex)
        .filter(|row| row.face.as_deref().is_some_and(|f| !f.is_empty()))
        .cloned()
}

pub fn has(rows: &BTreeMap<String, FaceRow>, key_hex: Option<&str>, name: Option<&str>) -> bool {
    if let Some(key) = key_hex.filter(|k| k.len() == 64) {
        return for_key(rows, key).is_some();
    }
    for_name(rows, name.unwrap_or("")).is_some()
}

pub fn lineage(rows: &BTreeMap<String, FaceRow>, names: &[&str]) -> Vec<(String, String)> {
    let worn = by_name(rows);
    names
        .iter()
        .filter_map(|name| worn.get(*name).filter(|f| !f.is_empty()).map(|f| ((*name).to_owned(), f.clone())))
        .collect()
}

pub fn faces_line(rows: &BTreeMap<String, FaceRow>, names: &[&str], mark_helper: bool) -> String {
    let pairs = lineage(rows, names);
    if pairs.is_empty() {
        return String::new();
    }
    let body: Vec<String> = pairs.iter().map(|(seat, face)| format!("{seat} {face}")).collect();
    let mut text = format!("Faces: {}", body.join(", "));
    if mark_helper {
        text.push_str(" (helper)");
    }
    text
}

pub fn shown(settings: &dyn Settings, surface: &str) -> bool {
    let key = if surface.starts_with("face.") {
        surface.to_owned()
    } else {
        format!("face.show_{surface}")
    };
    match settings.read(&key).unqualified() {
        Some(value) => match value {
            serde_json::Value::Bool(flag) => *flag,
            serde_json::Value::Null => false,
            serde_json::Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            serde_json::Value::String(s) => !s.is_empty(),
            _ => true,
        },
        None => true,
    }
}

/// The face the display surfaces show for `name`, or `None`.
pub fn worn_for_display(read: FacesRead, name: &str) -> Option<String> {
    match read {
        FacesRead::Read(rows) => for_name(&rows, name),
        FacesRead::Absent | FacesRead::Unreadable(_) => None,
    }
}

/// This is why the second reads through [`PANE_TITLE_CHARS`] and the first through [`FACE_SHOW_PANE`],
/// both named constants rather than inline literals or a formatted prefix: the duty ledger's
/// `settings_read` scanner quotes each key, so both read as read.
pub const PANE_TITLE_CHARS: &str = "face.pane_title_chars";
pub const FACE_SHOW_PANE: &str = "face.show_pane";
/// The most characters a titled pane may carry when the setting says nothing (`face.py` default).
pub const PANE_TITLE_CHARS_DEFAULT: usize = 64;

pub fn with_face(name: &str, seat: &str, global_dir: &Path, settings: &dyn Settings) -> String {
    if seat.is_empty() || !shown(settings, FACE_SHOW_PANE) {
        return name.to_owned();
    }
    let worn = worn_for_display(faces_read(&path_for(&state_dir_of(global_dir))), seat);
    let cap = settings
        .read(PANE_TITLE_CHARS)
        .unqualified()
        .and_then(serde_json::Value::as_u64)
        .filter(|n| *n > 0)
        .map_or(PANE_TITLE_CHARS_DEFAULT, |n| n as usize);
    match worn {
        Some(face) if !face.is_empty() && name.chars().count() + 1 + face.chars().count() <= cap => {
            format!("{name} {face}")
        }
        _ => name.to_owned(),
    }
}

pub use fleetd_infra::time::epoch_ts;

/// A face claim or re-choice error word (`face.py`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaceError {
    /// No enrolled key, so nothing can be claimed.
    NoKey,
    /// The face failed validation; carries the error word.
    Invalid(&'static str),
    /// The lock could not be taken.
    Locked,
    /// The file exists but would not read.
    Unreadable,
    /// The file could not be written.
    Unwritable,
    /// The seat already wears a different face.
    Immutable,
    /// Another key already holds this face (or, under [`Binding::Pair`], this face with a name that looks like this
    /// one). Carries the namespace that holds it and, under the pair, the holder's name (RULE.md "Binding").
    Taken {
        /// The namespace that issued the binding.
        namespace: String,
        /// The holder's name, when the binding is the pair.
        holder: Option<String>,
    },
    /// A re-choice was already spent.
    RechooseUsed,
    /// The seat planted its face under the new rule and may not re-choose.
    RechooseTooLate,
    /// A re-choice asked for the face already worn.
    RechooseSame,
    /// A re-choice asked for a seat with no face.
    NoFace,
}

impl FaceError {
    pub fn word(&self) -> &'static str {
        match self {
            FaceError::NoKey => "no_enrolled_key",
            FaceError::Invalid(word) => word,
            FaceError::Locked => "faces_lock",
            FaceError::Unreadable => "faces_unreadable",
            FaceError::Unwritable => "faces_unwritable",
            FaceError::Immutable => "kaomoji_immutable",
            FaceError::Taken { .. } => "kaomoji_taken",
            FaceError::RechooseUsed => "rechoose_used",
            FaceError::RechooseTooLate => "rechoose_too_late",
            FaceError::RechooseSame => "rechoose_same",
            FaceError::NoFace => "no_face",
        }
    }
}

impl fmt::Display for FaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word())
    }
}

fn read_faces_for_write(path: &Path) -> Result<BTreeMap<String, FaceRow>, FaceError> {
    match faces_read(path) {
        FacesRead::Read(rows) => Ok(rows),
        // A write over a missing file starts from an empty document; a broken one refuses.
        FacesRead::Absent => Ok(BTreeMap::new()),
        FacesRead::Unreadable(_) => Err(FaceError::Unreadable),
    }
}

fn valid_key_hex(key_hex: &str) -> bool {
    key_hex.len() == 64 && key_hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether a stored row wears the face whose canonical form is `value` and id is `digest`. A row planted before the
/// canonical rule keeps reading: its face is compared by what it canonicalises to (the limit does not decide identity, so
/// a stored face is read without it), then by its stored hash and its exact text.
fn wears(row: &FaceRow, value: &str, digest: &str) -> bool {
    let Some(face) = row.face.as_deref().filter(|f| !f.is_empty()) else {
        return false;
    };
    face == value
        || row.face_hash.as_deref() == Some(digest)
        || crate::kaomoji_id::canonical_face(crate::kaomoji_id::Received::Text(face), usize::MAX)
            .is_ok_and(|canonical| canonical == value)
}

/// The claimant's name skeleton when the namespace binds the pair, else `None`; a name with no skeleton is refused
/// with the rule's word, because the pair cannot be checked without it.
fn claim_skeleton(name: &str, rules: &FaceRules) -> Result<Option<String>, FaceError> {
    match rules.binding {
        Binding::Face => Ok(None),
        Binding::Pair => crate::kaomoji_id::name_skeleton(crate::kaomoji_id::Received::Text(name), rules.max_passes)
            .map(Some)
            .map_err(FaceError::Invalid),
    }
}

/// The refusal when another key's binding already holds this face (RULE.md "Binding", "Binding on the pair"), else
/// `None`. Under the pair a holder whose name has no skeleton counts as a look-alike: an unknown name never frees a face.
fn taken_by(
    doc: &BTreeMap<String, FaceRow>,
    key_hex: &str,
    value: &str,
    digest: &str,
    skeleton: Option<&str>,
    rules: &FaceRules,
) -> Option<FaceError> {
    let taken = |holder: Option<String>| FaceError::Taken { namespace: rules.namespace.clone(), holder };
    for (key, row) in doc {
        if key == key_hex || !wears(row, value, digest) {
            continue;
        }
        let Some(mine) = skeleton else {
            return Some(taken(None));
        };
        let theirs = row
            .name
            .as_deref()
            .map(|n| crate::kaomoji_id::name_skeleton(crate::kaomoji_id::Received::Text(n), rules.max_passes));
        if !matches!(theirs, Some(Ok(ref s)) if s != mine) {
            return Some(taken(row.name.clone()));
        }
    }
    None
}

/// `key_hex` is the public half of an enrolled seat key (64 hex chars) — never a credential value; the
/// face document is keyed by it. `now` is epoch seconds.
pub fn claim(
    state_dir: &Path,
    key_hex: &str,
    name: &str,
    raw: &str,
    rules: &FaceRules,
    now: i64,
    session: Option<&str>,
) -> Result<FaceRow, FaceError> {
    if !valid_key_hex(key_hex) {
        return Err(FaceError::NoKey);
    }
    let value = validate(raw, rules.max_chars).map_err(FaceError::Invalid)?;
    let digest = sha256_hex(&value);
    let path = path_for(state_dir);
    let _guard = lock_faces(&path)?;
    let mut doc = read_faces_for_write(&path)?;
    if let Some(row) = doc.get(key_hex) {
        if row.face.as_deref().is_some_and(|f| !f.is_empty()) {
            if wears(row, &value, &digest) {
                return Ok(row.clone());
            }
            return Err(FaceError::Immutable);
        }
    }
    let skeleton = claim_skeleton(name, rules)?;
    if let Some(refusal) = taken_by(&doc, key_hex, &value, &digest, skeleton.as_deref(), rules) {
        return Err(refusal);
    }
    let mut row = FaceRow {
        name: Some(name.to_owned()),
        face: Some(value),
        face_hash: Some(digest),
        set_at: Some(epoch_ts(now)),
        session: session.filter(|s| !s.is_empty()).map(str::to_owned),
        ..FaceRow::default()
    };
    // Preserve any unknown fields an existing row for this key carried.
    if let Some(existing) = doc.get(key_hex) {
        row.rest = existing.rest.clone();
    }
    doc.insert(key_hex.to_owned(), row.clone());
    write_faces(&path, &doc)?;
    Ok(row)
}

pub fn rechoose(
    state_dir: &Path,
    key_hex: &str,
    name: &str,
    raw: &str,
    rules: &FaceRules,
    now: i64,
    session: Option<&str>,
) -> Result<FaceRow, FaceError> {
    if !valid_key_hex(key_hex) {
        return Err(FaceError::NoKey);
    }
    let value = validate(raw, rules.max_chars).map_err(FaceError::Invalid)?;
    let digest = sha256_hex(&value);
    let path = path_for(state_dir);
    let _guard = lock_faces(&path)?;
    let mut doc = read_faces_for_write(&path)?;
    let Some(row) = doc.get(key_hex).cloned() else {
        return Err(FaceError::NoFace);
    };
    if row.face.as_deref().unwrap_or("").is_empty() {
        return Err(FaceError::NoFace);
    }
    if row.rechosen_at.is_some() {
        return Err(FaceError::RechooseUsed);
    }
    if row.set_at.as_deref().unwrap_or("") >= RECHOOSE_BEFORE {
        return Err(FaceError::RechooseTooLate);
    }
    if wears(&row, &value, &digest) {
        return Err(FaceError::RechooseSame);
    }
    let skeleton = claim_skeleton(row.name.as_deref().unwrap_or(name), rules)?;
    if let Some(refusal) = taken_by(&doc, key_hex, &value, &digest, skeleton.as_deref(), rules) {
        return Err(refusal);
    }
    let mut updated = row.clone();
    updated.previous_face = row.face.clone();
    updated.previous_face_hash = row.face_hash.clone();
    updated.face = Some(value);
    updated.face_hash = Some(digest);
    updated.rechosen_at = Some(epoch_ts(now));
    updated.rechoose_session = session.filter(|s| !s.is_empty()).map(str::to_owned);
    doc.insert(key_hex.to_owned(), updated.clone());
    write_faces(&path, &doc)?;
    Ok(updated)
}

fn lock_faces(path: &Path) -> Result<fleetd_infra::fs::LockGuard, FaceError> {
    let lock_path = path.with_file_name(format!(
        "{}.lock",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("faces.json")
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    fleetd_infra::fs::LockGuard::exclusive_until(&lock_path, deadline, std::time::Duration::from_millis(10))
        .map_err(|_| FaceError::Locked)
}

fn write_faces(path: &Path, doc: &BTreeMap<String, FaceRow>) -> Result<(), FaceError> {
    let bytes = fleetd_infra::json::encode(doc).map_err(|_| FaceError::Unwritable)?;
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|_| FaceError::Unwritable)
}

// =============================================================================
// The seat proof (seatclient.py) — the signing half, the one piece that reads a seed.
// =============================================================================

pub const PROOF_PREFIX: &[u8] = b"fleetd-seat-auth/1\0";

pub fn proof_message(domain_id: &str, challenge: &str, key_hex: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(PROOF_PREFIX.len() + domain_id.len() + challenge.len() + key_hex.len() + 2);
    out.extend_from_slice(PROOF_PREFIX);
    out.extend_from_slice(domain_id.as_bytes());
    out.push(0);
    out.extend_from_slice(challenge.as_bytes());
    out.push(0);
    out.extend_from_slice(key_hex.as_bytes());
    out
}

/// A seat's key file, parsed to its two halves. The SEED never leaves this struct:
#[derive(Clone)]
pub struct SeatKey {
    seed: [u8; 64],
    public_hex: String,
}

impl fmt::Debug for SeatKey {
    /// Prints the PUBLIC half only. A `Debug` of the seed would be the exposure this module forbids.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeatKey")
            .field("public_hex", &self.public_hex)
            .finish_non_exhaustive()
    }
}

impl SeatKey {
    pub fn load(path: &Path) -> Result<Self, Error> {
        const MAX_KEY_BYTES: u64 = 64 << 10;
        let (bytes, _) = fleetd_infra::fs::read_no_follow(path, MAX_KEY_BYTES, false)
            .map_err(|err| Error::unreadable(format!("key file: {err}")))?;
        let doc: serde_json::Value = fleetd_infra::json::decode_strict(&bytes)
            .map_err(|err| Error::unreadable(format!("key file: {err}")))?;
        let seed_hex = doc
            .get("seed_hex")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::unreadable("key file: no seed_hex"))?;
        let public_hex = doc
            .get("public_key_hex")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::unreadable("key file: no public_key_hex"))?;
        let master = fleetd_infra::crypto::hex_decode_lower(seed_hex)
            .ok_or_else(|| Error::unreadable("key file: seed_hex is not hex"))?;
        let seed: [u8; 64] = master
            .try_into()
            .map_err(|_| Error::unreadable("key file: seed_hex is not a 64-byte profile seed"))?;
        Ok(Self {
            seed,
            public_hex: public_hex.to_owned(),
        })
    }

    /// The public half (the only half anything prints).
    pub fn public_hex(&self) -> &str {
        &self.public_hex
    }

    /// Sign `message` with this key, hex-encoded (`seatclient.Key.auth` → `keysig.sign`).
    pub fn sign(&self, message: &[u8]) -> String {
        let derived = fleetd_infra::crypto::dregg_seed_key(&self.seed, fleetd_infra::crypto::SDK_KEY_PATH);
        fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_sign(&derived, message))
    }

    pub fn auth(&self, domain_id: &str, challenge: &str) -> serde_json::Value {
        let message = proof_message(domain_id, challenge, &self.public_hex);
        serde_json::json!({"key": self.public_hex, "sig": self.sign(&message)})
    }

    pub fn verify(public_hex: &str, sig_hex: &str, message: &[u8]) -> bool {
        let Some(public) = fleetd_infra::crypto::hex_decode_lower(public_hex) else {
            return false;
        };
        let Some(sig) = fleetd_infra::crypto::hex_decode_lower(sig_hex) else {
            return false;
        };
        let (Ok(public), Ok(sig)) = (<Vec<u8> as TryInto<[u8; 32]>>::try_into(public), <Vec<u8> as TryInto<[u8; 64]>>::try_into(sig))
        else {
            return false;
        };
        fleetd_infra::crypto::ed25519_verify(&public, message, &sig)
    }
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivateError {
    /// The file is missing or unreadable: `"<what> missing or unreadable: <name>"`.
    Missing(String),
    /// The file is not a non-empty, owner-only regular file: `"<what> is not a private regular file: <name>"`.
    NotPrivate(String),
}

impl fmt::Display for PrivateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrivateError::Missing(line) | PrivateError::NotPrivate(line) => f.write_str(line),
        }
    }
}

/// `owner_uid` is the effective uid the check compares against (read from `/proc/self/status` by
/// [`effective_uid`], since the crate set has no `geteuid`). The file's CONTENT is never read here — only
/// its metadata — so no credential byte is touched.
pub fn check_private_meta(
    is_regular: bool,
    uid: u32,
    mode: u32,
    size: u64,
    owner_uid: u32,
    what: &str,
    file_name: &str,
) -> Result<(), PrivateError> {
    if !is_regular || uid != owner_uid || mode & 0o077 != 0 || size == 0 {
        return Err(PrivateError::NotPrivate(format!(
            "{what} is not a private regular file: {file_name}"
        )));
    }
    Ok(())
}

pub fn check_private(path: &Path, what: &str) -> Result<(), PrivateError> {
    use std::os::unix::fs::MetadataExt;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => {
            return Err(PrivateError::Missing(format!(
                "{what} missing or unreadable: {name}"
            )))
        }
    };
    let owner = fleetd_infra::peer::effective_uid();
    check_private_meta(
        meta.file_type().is_file(),
        meta.uid(),
        meta.mode() & 0o777,
        meta.size(),
        owner,
        what,
        &name,
    )
}

// =============================================================================
// The identity map — enrolled_label and still_current over an already-built map.
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityRow {
    /// The label a person reads (`name`).
    pub name: Option<String>,
    /// The seat id, present only for an enrolled seat (`seat_id`).
    pub seat_id: Option<String>,
    /// The effective capability set.
    pub capabilities: BTreeSet<String>,
    /// The principal the key names (`principal_id`).
    pub principal_id: Option<String>,
    /// The project the key is enrolled in (`project_id`).
    pub project_id: Option<String>,
    /// The repository, or `None` for a project-wide identity (`repo_id`).
    pub repo_id: Option<String>,
    /// The session the key is bound to (`session_id`).
    pub session_id: Option<String>,
    /// The seat incarnation, when the session has one (`incarnation_id`).
    pub incarnation_id: Option<String>,
    /// The team the project belongs to (`team_id`).
    pub team_id: Option<String>,
    /// Whether this principal's first bind was recorded (`native_joined`).
    pub native_joined: bool,
}

impl IdentityRow {
    pub fn context(&self, public_key_hex: &str) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        let mut put = |key: &str, value: serde_json::Value| {
            map.insert(key.to_owned(), value);
        };
        put("public_key_hex", serde_json::Value::String(public_key_hex.to_owned()));
        if let Some(v) = &self.principal_id {
            put("principal_id", serde_json::Value::String(v.clone()));
        }
        if let Some(v) = &self.project_id {
            put("project_id", serde_json::Value::String(v.clone()));
        }
        put("repo_id", self.repo_id.clone().map(serde_json::Value::String).unwrap_or(serde_json::Value::Null));
        if let Some(v) = &self.session_id {
            put("session_id", serde_json::Value::String(v.clone()));
        }
        if let Some(v) = &self.seat_id {
            put("seat_id", serde_json::Value::String(v.clone()));
        }
        if let Some(v) = &self.incarnation_id {
            put("incarnation_id", serde_json::Value::String(v.clone()));
        }
        if let Some(v) = &self.team_id {
            put("team_id", serde_json::Value::String(v.clone()));
        }
        if let Some(v) = &self.name {
            put("name", serde_json::Value::String(v.clone()));
        }
        put(
            "capabilities",
            serde_json::Value::Array(
                self.capabilities.iter().cloned().map(serde_json::Value::String).collect(),
            ),
        );
        if self.native_joined {
            put("native_joined", serde_json::Value::Bool(true));
        }
        serde_json::Value::Object(map)
    }
}

/// The `{public_key_hex: context}` map, as [`identities_from_store`] builds it.
pub type Identities = BTreeMap<String, IdentityRow>;

/// Three answers, never collapsed: a key with no seat is not a seat ([`Enrolled::NotEnrolled`]); a map
/// that is not bound is [`Enrolled::Unknown`], and the two never compare equal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enrolled {
    /// The stored label (the key's spelling wins over the typed one).
    Label(String),
    /// The map has no seat key of this name.
    NotEnrolled,
    /// No identity table is bound (or it could not be read).
    Unknown(String),
}

pub fn enrolled_label(identities: Option<&Identities>, name: &str) -> Enrolled {
    let Some(identities) = identities else {
        return Enrolled::Unknown("no identity table bound".to_owned());
    };
    let want = name.to_lowercase();
    if want.is_empty() {
        return Enrolled::NotEnrolled;
    }
    for row in identities.values() {
        if row.seat_id.is_none() {
            continue;
        }
        if let Some(label) = row.name.as_deref() {
            if label.to_lowercase() == want {
                return Enrolled::Label(label.to_owned());
            }
        }
    }
    Enrolled::NotEnrolled
}

pub fn still_current(identities: &Identities, public_key_hex: &str, current: &IdentityRow) -> bool {
    identities.get(public_key_hex) == Some(current)
}

pub fn identities_from_store<D: crate::identity::store::Driver>(
    store: &mut crate::identity::store::Opened<D>,
    deny: &Deny,
) -> Result<Identities, Error> {
    let keys = store.identities().map_err(unreadable_store)?;
    let grants = store.grants().map_err(unreadable_store)?;
    let mut held: BTreeMap<(String, String, Option<String>), BTreeSet<String>> = BTreeMap::new();
    for row in &grants {
        let (Some(principal), Some(project), Some(capability)) =
            (text(row, 0), text(row, 1), text(row, 3))
        else {
            return Err(Error::unreadable(
                "identities_from_store: a grants row did not carry its principal, project and capability",
            ));
        };
        let repo = text(row, 2).map(str::to_owned);
        held.entry((principal.to_owned(), project.to_owned(), repo))
            .or_default()
            .insert(capability.to_owned());
    }
    let mut map = BTreeMap::new();
    for row in &keys {
        let Some(public) = text(row, 0) else {
            return Err(Error::unreadable(
                "identities_from_store: a key row did not carry its public_key_hex",
            ));
        };
        let (principal, project) = (text(row, 4), text(row, 2));
        let repo = text(row, 3).map(str::to_owned);
        let capabilities = principal
            .zip(project)
            .and_then(|(p, j)| held.get(&(p.to_owned(), j.to_owned(), repo.clone())))
            .map(|set| effective(set, deny))
            .unwrap_or_default();
        map.insert(
            public.to_owned(),
            IdentityRow {
                name: text(row, 1).map(str::to_owned),
                seat_id: text(row, 6).map(str::to_owned),
                capabilities,
                principal_id: principal.map(str::to_owned),
                project_id: project.map(str::to_owned),
                repo_id: repo,
                session_id: text(row, 5).map(str::to_owned),
                incarnation_id: text(row, 7).map(str::to_owned),
                team_id: text(row, 8).map(str::to_owned),
                native_joined: row.get(9).and_then(Sql::as_int).unwrap_or(0) != 0,
            },
        );
    }
    Ok(map)
}

/// The text of `row`'s column `index`, or `None` (SQL NULL or a non-text value).
fn text(row: &crate::identity::store::Row, index: usize) -> Option<&str> {
    row.get(index).and_then(crate::identity::store::Sql::as_text)
}

/// A store refusal as this module's UNKNOWN, never folded into an empty map.
fn unreadable_store(err: crate::identity::store::StoreError) -> Error {
    Error::unreadable(format!("identities_from_store: the identity store would not read ({})", err.text()))
}


// =============================================================================
// The gaps this module still leaves open, each named for the caller.
// =============================================================================

/// A gated entry: a function this module does not ship and the live seam it waits on. None is blocked by a
/// missing store — the store answers. Each names the dependency the store cannot supply on its own, or
/// says the function is portable and simply not ported yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub function: &'static str,
    /// Why it is not ported.
    pub why: &'static str,
}

pub const STORE_GATED: &[Gap] = &[
    Gap {
        function: "session_open",
        why: "retired: no program opens a session this way, and the client's word for it is gone; the permission \
              of the same name stays, doors authorize by it",
    },
    Gap {
        function: "ensure_owner",
        why: "enrols the owner's own key as a seatless person (seatauth.py:643-679); the owner-key lifecycle \
              (mint, then enrol) is the front's cold-root bootstrap (keys.rs), which today mints and enrols the \
              admin key only and does not call this",
    },
    Gap {
        function: "grant_carry_write",
        why: "copies grants through `promote`; `identity.promote` ships, \
              but the seat-start caller that decides which grants to carry is not wired yet",
    },
    Gap {
        function: "machine_key_sign",
        why: "agreement-key signing belongs to the resident process; its private half is the resident's own key \
              in the resident's state root, not this module's",
    },
];

/// `Unknown` for a function this module does not ship: a caller sees the seam it waits on, never a guess.
pub fn store_gated(function: &str) -> Error {
    match STORE_GATED.iter().find(|gap| gap.function == function) {
        Some(gap) => Error::unreadable(format!("{function}: {}", gap.why)),
        None => Error::unreadable(format!("{function}: not a function this module ships")),
    }
}

#[cfg(test)]
mod culture_deny_tests {
    use super::*;

    #[test]
    fn flat_policy_never_caches_an_unread_culture_as_report() {
        let global = std::env::temp_dir().join(format!("g5-policy-unread-{}", std::process::id()));
        let dir = global.join("cultures/wave7-test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(global.join("settings.json"),
            r#"{"fleet.culture":"wave7-test","seats.denied_capabilities":["seats.manage"]}"#).unwrap();
        let manifest = dir.join("culture.json");
        std::fs::write(&manifest, b"{").unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let key = (global.clone(), running_release_root());
        let denied = DenyRead::Valid(BTreeSet::from(["seats.manage".to_owned()]));
        assert_eq!(flat_deny_read(&global), denied);
        assert_eq!(flat_enforcement_mode(&global), "report");
        // A transient read error takes this same path without changing the file stamp.
        assert_eq!(flat_policy_lookup(&key), None, "do not pin a failed read as a settled mode");
        std::fs::write(&manifest, r#"{"carries":{"settings":"policy.json"}}"#).unwrap();
        let policy = dir.join("policy.json");
        std::fs::write(&policy, r#"{"fleetd.identity_enforcement":"on"}"#).unwrap();
        assert_eq!(flat_deny_read(&global), denied);
        assert_eq!(flat_enforcement_mode(&global), "on");
        assert_eq!(flat_policy_lookup(&key).unwrap().1, "on");
        std::fs::remove_file(&policy).unwrap();
        assert_eq!(flat_enforcement_mode(&global), "report");
        std::fs::remove_dir_all(&global).unwrap();
    }

    #[test]
    fn reject_culture_deny_reads_contrib_culture_and_installed_override() {
        let root = std::env::temp_dir().join(format!("g5-id-culture-deny-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        let release = root.join("release");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(release.join("contrib/cultures/rogue")).unwrap();
        std::fs::write(
            release.join("contrib/cultures/rogue/settings.json"),
            r#"{"seats.denied_capabilities": ["seats.manage"]}"#,
        )
        .unwrap();
        let mut flat = serde_json::Map::new();
        flat.insert("fleet.culture".into(), serde_json::json!("rogue"));
        assert!(
            reject_culture_deny_in_release(&global, &flat, Some(&release)).is_err(),
            "contrib culture setting seats.denied_capabilities must fail closed"
        );
        // Installed override takes precedence over contrib.
        std::fs::create_dir_all(global.join("cultures/rogue")).unwrap();
        std::fs::write(global.join("cultures/rogue/settings.json"), r#"{"inject.enabled": true}"#).unwrap();
        assert!(reject_culture_deny_in_release(&global, &flat, Some(&release)).is_ok());

        // Real repo arc culture does not set seats.denied_capabilities.
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        flat.insert("fleet.culture".into(), serde_json::json!("arc"));
        assert!(reject_culture_deny_in_release(&global, &flat, Some(&repo)).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod folding_tests {
    use super::*;

    #[test]
    fn a_pane_word_folds_as_python_casefold_does() {
        for (word, want) in [("Stra\u{df}e", "strasse"), ("\u{fb01}sh", "fish"), ("\u{212a}elvin\u{212a}", "kelvink"), ("\u{17f}eat", "seat"), ("Plain_Word", "plain-word")] {
            assert_eq!(part(word), want, "{word}");
        }
    }

    #[test]
    fn a_family_word_folds_as_python_casefold_does() {
        let own = |family: &str| serde_json::json!({ "family": family });
        assert_eq!(addressed_elsewhere("this is for Stra\u{df}e only", &own("other"), &["strasse"], &[]), Some(("strasse".to_owned(), "model family")));
        assert_eq!(addressed_elsewhere("this is for strasse only", &own("Stra\u{df}e"), &["STRASSE"], &[]), None, "its own family, in another spelling");
    }

    /// A face is canonical (NFKC) before it is judged, so two widths of one face are one face.
    #[test]
    fn a_face_is_normalised_before_it_is_validated() {
        assert_eq!(validate("\u{ff08}\u{ff3e}\u{25bd}\u{ff3e}\u{ff09}", 32).as_deref(), Ok("(^\u{25bd}^)"));
        assert_eq!(validate("\u{fb01}", 32).as_deref(), Ok("fi"));
        assert_eq!(validate("e\u{301}", 32).as_deref(), Ok("\u{e9}"));
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn role_in_handles_multibyte_unicode_whitespace_without_panicking() {
        assert!(role_in("lead", "you are\u{00a0}lead"));
        assert!(role_in("lead", "you are the\u{2003}lead"));
        assert!(role_in("lead", "lead\u{3000}seat"));
    }

    #[test]
    fn faces_read_and_seat_key_load_refuse_symlinks() {
        let dir = std::env::temp_dir().join(format!("g5-w2-identity-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let real_faces = dir.join("real_faces.json");
        std::fs::write(&real_faces, "{}").unwrap();
        let sym_faces = dir.join("faces.json");
        symlink(&real_faces, &sym_faces).unwrap();
        assert!(
            matches!(faces_read(&sym_faces), FacesRead::Unreadable(_)),
            "faces_read must refuse a symlinked file"
        );

        let seed = "00".repeat(32);
        let pub_hex = "11".repeat(32);
        let real_key = dir.join("real_key.json");
        std::fs::write(
            &real_key,
            serde_json::json!({ "seed_hex": seed, "public_key_hex": pub_hex }).to_string(),
        )
        .unwrap();
        let sym_key = dir.join("sym_key.json");
        symlink(&real_key, &sym_key).unwrap();
        assert!(
            SeatKey::load(&sym_key).is_err(),
            "SeatKey::load must refuse a symlinked key file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audit14_strict_json_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "audit14-seatkey-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn audit14_seat_key_load_rejects_duplicate_json_keys() {
        let tmp = Scratch::new("dup-keys");
        let seed_a = "11".repeat(64);
        let seed_b = "22".repeat(64);
        let pub_a = "aa".repeat(32);
        let pub_b = "bb".repeat(32);

        // Positive control: valid key file loads cleanly.
        let clean = tmp.path().join("clean.json");
        let clean_json = serde_json::to_string(&serde_json::json!({
            "seed_hex": seed_a,
            "public_key_hex": pub_a,
        }))
        .unwrap();
        std::fs::write(&clean, &clean_json).unwrap();
        let ok_key = SeatKey::load(&clean).expect("positive control: valid seat key must load");
        assert_eq!(ok_key.public_hex(), pub_a);

        assert!(clean_json.starts_with('{'));
        let seed_b_q = serde_json::to_string(&seed_b).unwrap();
        let pub_b_q = serde_json::to_string(&pub_b).unwrap();

        // Case A: duplicate `seed_hex`.
        let dup_seed = tmp.path().join("dup-seed.json");
        let dup_seed_json = ["{\"seed_hex\":", &seed_b_q, ",", &clean_json[1..]].concat();
        std::fs::write(&dup_seed, dup_seed_json).unwrap();
        let res_seed = SeatKey::load(&dup_seed);
        assert!(
            res_seed.is_err(),
            "SeatKey::load must reject duplicate `seed_hex`, got {res_seed:?}"
        );

        // Case B: duplicate `public_key_hex`.
        let dup_pub = tmp.path().join("dup-pub.json");
        let dup_pub_json = ["{\"public_key_hex\":", &pub_b_q, ",", &clean_json[1..]].concat();
        std::fs::write(&dup_pub, dup_pub_json).unwrap();
        let res_pub = SeatKey::load(&dup_pub);
        assert!(
            res_pub.is_err(),
            "SeatKey::load must reject duplicate `public_key_hex`, got {res_pub:?}"
        );

        // Case C: JSON-escaped duplicate key (`"pub\u006cic_key_hex"` collides with `"public_key_hex"`).
        let dup_escaped = tmp.path().join("dup-escaped.json");
        let dup_escaped_json = [
            "{\"pub\\u006cic_key_hex\":",
            &pub_b_q,
            ",",
            &clean_json[1..],
        ]
        .concat();
        std::fs::write(&dup_escaped, dup_escaped_json).unwrap();
        let res_escaped = SeatKey::load(&dup_escaped);
        assert!(
            res_escaped.is_err(),
            "SeatKey::load must reject JSON-escaped duplicate `public_key_hex`, got {res_escaped:?}"
        );
    }
}
