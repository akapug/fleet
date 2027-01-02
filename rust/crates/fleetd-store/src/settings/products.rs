
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use fleetd_infra::role_traits;
use fleetd_infra::release_estate::{RELEASES_DIR, STAGING_RELEASES_DIR};
use fleetd_infra::time::UtcTimestamp;

use super::catalog::{self, Catalog};
use super::hostbinding;
use super::timed;
use super::val::{self, Value};

pub const CONFIG: &str = "settings.json";
pub const CHANGES: &str = "settings-changes.jsonl";
pub const VERSION_FILE: &str = ".settings-version";
pub const REFUSED_LEDGER: &str = "settings-refused.jsonl";

pub fn running_release_root() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FLEET_RELEASE_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_dir()) {
        return Some(p);
    }
    let exe = std::env::current_exe().and_then(|p| fs::canonicalize(&p).or(Ok(p))).ok()?;
    let (bin, tree) = (exe.parent()?, exe.parent()?.parent()?);
    let ch = tree.parent()?.file_name()?;
    (bin.file_name()? == "bin" && (ch == RELEASES_DIR || ch == STAGING_RELEASES_DIR)).then(|| tree.to_path_buf())
}

pub fn resolve_culture_dir(global: &Path, name: &str, release_root: Option<&Path>) -> Option<PathBuf> {
    if !catalog::is_valid_culture_name(name) { return None; }
    let rel = release_root.map(Path::to_path_buf).or_else(running_release_root);
    if let Some(p) = rel.as_ref().map(|r| r.join("culture").join(name)).filter(|p| p.is_dir()) { return Some(p); }
    let p = global.join("cultures").join(name);
    if p.is_dir() { return Some(p); }
    (name != "plain").then(|| rel.as_ref().map(|r| r.join("contrib/cultures").join(name))).flatten().filter(|p| p.is_dir())
}

pub fn resolve_culture_part(global: &Path, name: &str, kind: &str, release_root: Option<&Path>) -> Option<PathBuf> {
    let dir = resolve_culture_dir(global, name, release_root)?;
    let rel = match read_file_shared(&dir.join("culture.json")) {
        (Some(doc), None) => doc.get("carries")?.get(kind)?.as_str().map(str::trim).filter(|s| !s.is_empty())
            .map(Path::new).filter(|p| p.components().all(|c| matches!(c, std::path::Component::Normal(_))))?.to_path_buf(),
        (None, None) => PathBuf::from(match kind { "settings" => CONFIG, "store" => "store", _ => return None }),
        (_, Some(_)) => return None,
    };
    Some(dir.join(rel))
}

fn read_culture_settings_with_doc(
    global: &Path,
    name: &str,
    release_root: Option<&Path>,
    _own_doc: Option<&Value>,
) -> Option<Arc<Value>> {
    read_file_shared(&resolve_culture_part(global, name, "settings", release_root)?).0
}

/// Every culture name that can carry a `culture <name>` source on this host, read from the same three places [`resolve_culture_dir`] resolves a name: the release's `culture/`, the fleet home's `cultures/` (the installed layer; skipped when `global` is None, no fleet home named) and the release's `contrib/cultures/` — `plain` never resolving from contrib, exactly as the resolver rules.
pub fn culture_names(global: Option<&Path>, release_root: Option<&Path>) -> Vec<String> {
    let rel = release_root.map(Path::to_path_buf).or_else(running_release_root);
    let mut names = std::collections::BTreeSet::new();
    // `plain_ok` marks the bases `resolve_culture_dir` lets `plain` resolve from; contrib is not one.
    let mut take = |base: PathBuf, plain_ok: bool| {
        let Ok(entries) = fs::read_dir(&base) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if path.is_dir() && catalog::is_valid_culture_name(&name) && (plain_ok || name != "plain") {
                names.insert(name);
            }
        }
    };
    if let Some(r) = &rel {
        take(r.join("culture"), true);
    }
    if let Some(g) = global {
        take(g.join("cultures"), true);
    }
    if let Some(r) = &rel {
        take(r.join("contrib").join("cultures"), false);
    }
    names.into_iter().collect()
}

pub const FLEET_USAGE: &str = "settings get [KEY] [--json] | (alone, or with --json: the choices a person makes, by group) | explain [KEY [--seat S]] | search WORDS... | diff | history [KEY] [--last N] [--json] | stale [--days N] | set KEY VALUE --because TEXT [--empty] [--replace] [--until TIME] [--pin] | set KEY [--add WORD]... [--drop WORD]... --because TEXT [--until TIME] [--pin] (a words key: only these words change, and the list keeps its end; a VALUE that takes out words another writer put there needs --replace; subagent_cap.by_family --drop NAME takes out NAME's word) | revert KEY --because TEXT [--default] (KEY: the value set before; --default: the shipped one); a write leaving a key's duty adds --held-by HOLDER or --accept-loss WHY";
pub const FAB_USAGE: &str = "settings get [KEY] [--project P] [--json] | explain [KEY] | search WORDS... | diff | history [KEY] [--last N] [--json] | stale [--days N] | set KEY VALUE --because TEXT [--empty] [--replace] [--until TIME] [--pin] [--project P] | set KEY [--add WORD]... [--drop WORD]... --because TEXT [--until TIME] [--pin] [--project P] (a words key: only these words change, and the list keeps its end; a VALUE that takes out words another writer put there needs --replace) | revert KEY --because TEXT [--default] [--project P] (KEY: the value set before; --default: the shipped one); a write leaving a key's duty adds --held-by HOLDER or --accept-loss WHY";

/// Which layer of the 4-layer lookup (`default -> culture -> override -> project`) supplied a resolved value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Default,
    Culture,
    Host,
    Project,
}

/// One resolved key: its value, the layer that supplied it, and the instant an `--until` override ends at.
///
/// A value-only read cannot tell an override from the catalog's own default: a reader that sizes something from
/// a supplied value (the rulehost pool) keeps the `Default` rows out and reads these.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resolved {
    pub key: String,
    pub value: serde_json::Value,
    pub layer: Layer,
    /// The engine's own sentence naming where the value came from (`"default"`, `"culture arc"`, `"override"`, ...).
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
}

/// Why a key resolved to nothing: it is no key of this product, or the project named escapes its root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    UnknownKey(String),
    Invalid(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKey(k) => write!(f, "unknown setting key: {k}"),
            Self::Invalid(m) => write!(f, "invalid: {m}"),
        }
    }
}

impl std::error::Error for ResolveError {}

pub fn until_of(source: &str) -> Option<String> {
    // An ended local write can reveal a sibling override with its own live deadline.
    let (_, rest) = source.split_once(" until ")?;
    Some(rest.split_once(timed::ENDED).map_or(rest, |(end, _)| end).to_owned())
}

impl Resolved {
    /// From the lookup's own `(value, source)`: the layer the source names, and the instant it ends at.
    pub(super) fn of(key: &str, value: Value, source: String) -> Self {
        let base = source.split_once(" until ").map_or(source.as_str(), |(base, _)| base);
        let (layer, until) = (Product::layer_of(base), until_of(&source));
        Self {
            key: key.to_owned(),
            value: val::to_serde(&value),
            layer,
            source,
            until,
        }
    }
}

/// One key present in `settings.json` (host or per-project override) that this release's catalog no longer knows:
/// the key name, optional project scope, the user's stored value (`val::repr_py`), and what now stands in its place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadEntry {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub had: String,
    pub now: String,
}

impl UnreadEntry {
    /// Display name: `KEY` for host overrides, `KEY (project NAME)` for per-project overrides.
    pub fn label(&self) -> String {
        match self.project.as_deref() {
            Some(p) => format!("{} (project {p})", self.key),
            None => self.key.clone(),
        }
    }

    /// Concise per-key description: `NAME (you had VALUE, it is now VALUE2)`.
    pub fn summary(&self) -> String {
        format!("{} (you had {}, it is now {})", self.label(), self.had, self.now)
    }
}

/// Format one clear notice line naming every dropped/retired set key with its old and new value, or `None` when empty.
pub fn format_unread_notice(entries: &[UnreadEntry]) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let items: Vec<String> = entries.iter().map(UnreadEntry::summary).collect();
    Some(format!(
        "These settings of yours no longer exist in this version: {}",
        items.join("; ")
    ))
}

/// One product (`fleet` or `fab`) with its catalog, override path, sibling path, and state root.
#[derive(Clone, Debug)]
pub struct Product {
    pub name: &'static str,
    pub usage: &'static str,
    pub cat: Arc<Catalog>,
    pub own_path: PathBuf,
    pub other_path: Option<PathBuf>,
    pub state_root: PathBuf,
    pub projects_root: Option<PathBuf>,
    pub other_name: Option<&'static str>,
    pub release_root: Option<PathBuf>,
}

impl Product {
    pub fn fleet(global_dir: &Path, fab_home: Option<&Path>, cat: impl Into<Arc<Catalog>>) -> Self {
        let own_path = global_dir.join(CONFIG);
        let other_path = fab_home.map(|h| h.join("_global").join(CONFIG));
        // The project layer lives beside the global dir: `<global>/../<project>/settings.json`, the way the old
        // engine read it (state_root.parent()/<project>). A caller that routes project writes elsewhere (the owner
        // web) overwrites this after construction.
        let projects_root = global_dir.parent().map(|p| p.to_path_buf()).or_else(|| Some(global_dir.to_path_buf()));
        Self {
            name: "fleet",
            usage: FLEET_USAGE,
            cat: cat.into(),
            own_path,
            other_path,
            state_root: global_dir.to_path_buf(),
            projects_root,
            other_name: Some("fab"),
            release_root: None,
        }
    }

    pub fn with_release_root(mut self, release_root: Option<&Path>) -> Self { self.release_root = release_root.map(Path::to_path_buf); self }

    pub fn fab(fab_home: &Path, fleet_global: Option<&Path>, cat: impl Into<Arc<Catalog>>) -> Self {
        let global_dir = fab_home.join("_global");
        let own_path = global_dir.join(CONFIG);
        let other_path = fleet_global.map(|g| g.join(CONFIG));
        Self {
            name: "fab",
            usage: FAB_USAGE,
            cat: cat.into(),
            own_path,
            other_path,
            state_root: global_dir,
            projects_root: Some(fab_home.to_path_buf()),
            other_name: Some("fleet"),
            release_root: None,
        }
    }

    /// Why `key` is no key of this product: read in another place or retired here, or the sibling product's own key
    /// with the command that does what was asked there, or none. A key in the wrong product's file has no reader. `sub`
    /// is the verb asked of this product: who reads is told how to read it there, who changes it, how to change it.
    pub fn not_a_key(&self, key: &str, sub: &str) -> String {
        self.known_elsewhere(key, sub).unwrap_or_else(|| format!("{} settings explain lists them", self.name))
    }

    /// [`Self::not_a_key`] where the catalogs know the key, else None.
    pub(super) fn known_elsewhere(&self, key: &str, sub: &str) -> Option<String> {
        if let Some(why) = self.cat.absent_why(key) {
            return Some(why);
        }
        let sibling = match self.name {
            "fleet" => ("fab", Catalog::cached_fab()),
            _ => ("fleet", Catalog::cached_fleet()),
        };
        let canon = sibling.1.resolve_key(key)?;
        let head = format!("it is {0}'s: nothing reads it from {1}'s file; ", sibling.0, self.name);
        Some(match sub {
            "get" | "explain" | "history" => format!("{head}`{0} settings {sub} {canon}`", sibling.0),
            _ => format!("{head}`{0} settings set {canon} VALUE --because TEXT`", sibling.0),
        })
    }

    pub fn project_override_path(&self, project: &str) -> Option<PathBuf> {
        if check_project_name(project).is_some() {
            return None;
        }
        self.projects_root
            .as_ref()
            .map(|root| root.join(project).join(CONFIG))
    }

    pub fn changes_path(&self) -> PathBuf {
        self.own_path
            .parent()
            .unwrap_or(&self.state_root)
            .join(CHANGES)
    }

    pub fn other_changes_path(&self) -> Option<PathBuf> {
        self.other_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|d| d.join(CHANGES))
    }

    pub fn version(&self) -> Result<i64, String> {
        let p = self.state_root.join(VERSION_FILE);
        let bytes = match fleetd_infra::fs::read_regular(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(format!("read {}: {e}", p.display())),
        };
        let text =
            String::from_utf8(bytes).map_err(|e| format!("corrupt {}: {e}", p.display()))?;
        text.trim()
            .parse::<i64>()
            .map_err(|e| format!("corrupt {}: {e}", p.display()))
    }

    // writes: fleet's own
    pub fn bump_version(&self) -> Result<i64, String> {
        let next = self.version()? + 1;
        let p = self.state_root.join(VERSION_FILE);
        fleetd_infra::fs::replace_atomic(
            &p,
            format!("{next}\n").as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .map_err(|e| format!("write {}: {e}", p.display()))?;
        Ok(next)
    }

    /// The wall every time comparison in this crate reads: the 2 s racy window (`is_racy`), `--until` expiry, recency and the JIT horizon.
    pub fn now_secs() -> f64 {
        if let Some(ns) = fleetd_infra::time::unix_now_ns() {
            return ns as f64 / 1e9;
        }
        UtcTimestamp::now()
            .map(UtcTimestamp::as_unix_f64)
            .unwrap_or(0.0)
    }

    pub fn now_iso() -> String {
        UtcTimestamp::now()
            .map(UtcTimestamp::format_utc_seconds)
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
    }

    pub fn culture_name(&self, own_doc: Option<&Value>) -> String {
        let raw = own_doc.and_then(|d| d.get("fleet.culture")).or_else(|| self.cat.default_of("fleet.culture"));
        catalog::selected_culture(raw)
    }

    /// Lookup a single key at current wall time: `Some((value, source))` or `None` if unknown.
    pub fn lookup(&self, key: &str, project: Option<&str>) -> Option<(Value, String)> {
        self.lookup_at(key, project, Self::now_secs())
    }

    /// Resolve `key` (optionally scoped to `project`) through the exact same layered resolver as `settings get`
    /// (`default -> culture -> host override -> project override`, including `{add, drop}` list deltas, keyed merges,
    /// and `_settings_until`), returning `Err` instead of silently falling back to a lower layer when a project or
    /// host settings file exists and cannot be read or holds a malformed value / timed record for `key`.
    pub fn lookup_strict(&self, key: &str, project: Option<&str>) -> Result<serde_json::Value, String> {
        let canon = self.cat.resolve_key(key).ok_or_else(|| format!("{key} is not a known {} setting", self.name))?;
        let entry = self.cat.entry(canon).ok_or_else(|| format!("{key} is not a known {} setting", self.name))?;
        let now = Self::now_secs();
        let root = Some(self.state_root.as_path());
        let layers = self.preload_layers(project);

        let ensure_readable = |path: &Path, doc: Option<&Value>, label: &str| -> Result<(), String> {
            if doc.is_none() {
                match fs::symlink_metadata(path) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return Err(format!("{label} {} does not read", path.display())),
                }
            }
            Ok(())
        };
        let check_doc = |doc: &Value, label: &str, over_host: bool| -> Result<(), String> {
            let was = entry.get("was").and_then(val::as_list).unwrap_or_default();
            for name in std::iter::once(canon).chain(was.iter().filter_map(Value::as_str)) {
                let seen = timed::view(doc, name, now);
                if seen.malformed {
                    return Err(format!("{label}: {canon} has a malformed timed override"));
                }
                if let Some(raw) = seen.value {
                    let (resolved, _) = self.resolve_words(entry, &raw, || {
                        if over_host {
                            self.lookup_with_layers(canon, None, Some(&layers), now)
                        } else {
                            self.beneath_override(canon, entry, layers.own.as_deref(), Some(&layers), now)
                        }
                    });
                    if let Some(why) = catalog::value_error(canon, &resolved, entry, root) {
                        return Err(format!("{label}: {canon} holds an invalid value ({why})"));
                    }
                }
            }
            Ok(())
        };

        ensure_readable(&self.own_path, layers.own.as_deref(), &format!("{} host settings", self.name))?;
        if let Some((proj, doc)) = &layers.project {
            let Some(path) = self.project_override_path(proj) else {
                return Err(format!("invalid project name {proj:?}"));
            };
            ensure_readable(&path, doc.as_deref(), &format!("project {proj}'s settings"))?;
            if let Some(doc) = doc.as_deref() {
                check_doc(doc, &format!("project {proj}"), true)?;
            }
        }
        if let Some(doc) = layers.own.as_deref() {
            check_doc(doc, &format!("{} host settings", self.name), false)?;
        }
        self.lookup_with_layers(canon, project, Some(&layers), now)
            .map(|(v, _)| val::to_serde(&v))
            .ok_or_else(|| format!("{canon} did not resolve"))
    }

    /// Read an unscoped, host-only text authority setting for admission, not display.
    pub fn lookup_host_authority(&self, key: &str) -> Result<Value, String> {
        let canon = self.cat.resolve_key(key).ok_or("unknown authority setting")?;
        let entry = self.cat.entry(canon).ok_or("unknown authority setting")?;
        if self.name != "fleet" || self.cat.authority_of(canon).is_none() || self.cat.is_cross_read(canon)
            || entry.get("type").and_then(Value::as_str) != Some("text") || entry.get("was").is_some()
        {
            return Err(format!("{canon} is not an unscoped, host-only text authority setting"));
        }
        let (doc, failed) = read_file_shared(&self.own_path);
        if let Some(why) = failed {
            return Err(why);
        }
        let current = if let Some(doc) = doc.as_deref() {
            let seen = timed::view(doc, canon, Self::now_secs());
            if seen.malformed {
                return Err(format!("{canon} has a malformed timed override"));
            }
            seen.value
        } else {
            // The display loader reports ENOENT both for absence and for a dangling alias.
            // Only a genuinely absent directory entry may fall through to the default.
            match fs::symlink_metadata(&self.own_path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                _ => return Err("the authority settings file did not resolve".to_owned()),
            }
        };
        let value = current.or_else(|| entry.get("default").cloned()).ok_or("authority setting has no default")?;
        if let Some(why) = catalog::value_error(canon, &value, entry, Some(self.state_root.as_path())) {
            return Err(why);
        }
        Ok(value)
    }

    /// Lookup a single key at explicit `now` (unix seconds).
    pub fn lookup_at(&self, key: &str, project: Option<&str>, now: f64) -> Option<(Value, String)> {
        self.lookup_with_layers(key, project, None, now)
    }

    pub(super) fn lookup_with_layers(&self, key: &str, project: Option<&str>, pre: Option<&PreloadedLayers<'_>>, now: f64) -> Option<(Value, String)> {
        let canon = self.cat.resolve_key(key)?;
        let entry = self.cat.entry(canon)?;
        let root = Some(self.state_root.as_path());
        let tag = |base: String, until: Option<String>| match until { Some(u) => format!("{base} until {u}"), None => base };

        // 2. Own host override (`<global>/settings.json`) — loaded first so keyed/delta project/sibling overrides can resolve beneath.
        let own_owned;
        let own_doc = match pre {
            Some(l) => l.own.as_deref(),
            None => { own_owned = read_file_shared(&self.own_path).0; own_owned.as_deref() }
        };
        let pick_valid = |doc: &Value, base: String, over_host: bool| {
            let (raw, until) = self.pick_from_doc(doc, canon, entry, now)?;
            let (v, suffix) = self.resolve_words(entry, &raw, || {
                if over_host {
                    self.lookup_with_layers(canon, None, pre, now)
                } else {
                    self.beneath_override(canon, entry, own_doc, pre, now)
                }
            });
            catalog::value_error(canon, &v, entry, root).is_none().then(|| (v, tag(format!("{base}{suffix}"), until)))
        };

        // 1. Project layer (fab only, when project is requested)
        let p_owned;
        let proj_pair = match (pre, project) {
            (Some(l), Some(_)) => l.project.as_ref().and_then(|(p, d)| d.as_deref().map(|v| (*p, v))),
            (Some(_), None) => None,
            (None, Some(proj)) => { p_owned = self.project_override_path(proj).and_then(|p| read_file_shared(&p).0); p_owned.as_deref().map(|d| (proj, d)) }
            (None, None) => None,
        };
        if let Some((proj, doc)) = proj_pair {
            if let Some(hit) = pick_valid(doc, format!("project {proj} override"), true) { return Some(hit); }
        }

        // A timed write the clock ended reads as what answers without it, named with its end on every layer's source below.
        let ended = own_doc.and_then(|doc| timed::ended_note(doc, canon, now)).unwrap_or_default();
        let named = |(v, src): (Value, String)| (v, format!("{src}{ended}"));
        if let Some(doc) = own_doc {
            if let Some((raw, until)) = self.pick_from_doc(doc, canon, entry, now) {
                let (v, suffix) = self.resolve_words(entry, &raw, || self.beneath_override(canon, entry, Some(doc), pre, now));
                match catalog::value_error(canon, &v, entry, root) {
                    None => return Some(named((v, tag(format!("override{suffix}"), until)))),
                    Some(why) => self.record_refusal_once(canon, &v, &why),
                }
            }
        }

        // 3. Sibling cross-read override
        if self.cat.is_cross_read(canon) {
            let other_owned;
            let other_doc = match pre {
                Some(l) => l.other.as_deref(),
                None => { other_owned = self.other_path.as_deref().and_then(|p| read_file_shared(p).0); other_owned.as_deref() }
            };
            if let Some(doc) = other_doc {
                if let Some(hit) = pick_valid(doc, format!("{} override", self.other_name.unwrap_or("other")), false) { return Some(named(hit)); }
            }
        }

        self.beneath_override(canon, entry, own_doc, pre, now).map(named)
    }

    fn resolve_words(
        &self,
        entry: &Value,
        value: &Value,
        beneath: impl FnOnce() -> Option<(Value, String)>,
    ) -> (Value, String) {
        let needs_beneath = entry.get("keyed") == Some(&Value::Bool(true))
            || (entry.get("type").and_then(Value::as_str) == Some("words") && catalog::delta_parts(value).is_some());
        if needs_beneath {
            if let Some((base, source)) = beneath() {
                if let Some((merged, kind)) = catalog::resolve_words_override(entry, &base, value) {
                    return (merged, format!(" by {kind} over {source}"));
                }
            }
        }
        (value.clone(), String::new())
    }

    /// What `canon` reads when no override of this product's own names it: its culture's value, else its default.
    pub(super) fn shipped(&self, canon: &str, entry: &Value, now: f64) -> Option<Value> {
        self.beneath_override(canon, entry, read_file_shared(&self.own_path).0.as_deref(), None, now).map(|(value, _)| value)
    }

    fn beneath_override(
        &self,
        canon: &str,
        entry: &Value,
        own_doc: Option<&Value>,
        pre: Option<&PreloadedLayers<'_>>,
        now: f64,
    ) -> Option<(Value, String)> {
        let found = self.culture_or_default(canon, entry, own_doc, pre, now)?;
        if self.name != "fleet" || canon != role_traits::KEY { return Some(found); }
        // The lists seats.role_traits replaced, while this file still holds one, are rows of their own between the shipped
        // rows and the host's: no seat changes when the key moves, a timed list still ends by its own clock, and a write of
        // the new key edits its own rows alone. Reverting the retired key takes its rows out.
        let held = |old: &str| own_doc.and_then(|doc| timed::view(doc, old, now).value).map(|v| val::to_serde(&v));
        let rows: Vec<Value> = role_traits::carried(&held).into_iter().map(Value::Str).collect();
        if rows.is_empty() { return Some(found); }
        let names = role_traits::REPLACED.into_iter().filter(|old| held(old).is_some()).collect::<Vec<_>>().join(", ");
        let merged = catalog::keyed_merge(entry, &found.0, &Value::Array(rows))?;
        Some((merged, format!("{} under the rows of the retired {names}", found.1)))
    }

    fn culture_or_default(
        &self,
        canon: &str,
        entry: &Value,
        own_doc: Option<&Value>,
        pre: Option<&PreloadedLayers<'_>>,
        now: f64,
    ) -> Option<(Value, String)> {
        let root = Some(self.state_root.as_path());
        // 4. Culture values cannot replace authority keys. Opted-in words may
        // still extend the shipped list, never a host/project override.
        let default = entry.get("default")?;
        let takes_value = self.cat.authority_of(canon).is_none();
        let takes_adds = entry.get("type").and_then(Value::as_str) == Some("words")
            && entry.get("culture_adds").and_then(val::as_bool) == Some(true);
        if self.name == "fleet" && canon != "fleet.culture" && (takes_value || takes_adds) {
            let cult_owned;
            let (name, cult_doc) = match pre.and_then(|l| l.culture.as_ref()) {
                Some((n, d)) => (n.as_str(), d.as_deref()),
                None => {
                    let n = self.culture_name(own_doc);
                    cult_owned = (n.clone(), read_culture_settings_with_doc(&self.state_root, &n, self.release_root.as_deref(), own_doc));
                    (cult_owned.0.as_str(), cult_owned.1.as_deref())
                }
            };
            if let Some(doc) = cult_doc {
                if takes_value {
                    if let Some((v, _)) = self.pick_from_doc(doc, canon, entry, now) {
                        if catalog::value_error(canon, &v, entry, root).is_none() {
                            return Some((v, format!("culture {name}")));
                        }
                    }
                }
                if takes_adds {
                    let sum = (|| catalog::append_culture_words(val::as_list(default)?, val::as_list(doc.get("adds")?.get(canon)?)?, Value::as_str))();
                    if let Some(sum) = sum.map(Value::Array) {
                        if catalog::value_error(canon, &sum, entry, root).is_none() {
                            return Some((sum, format!("culture {name} adds")));
                        }
                    }
                }
            }
        }

        // 5. Shipped default
        Some((default.clone(), "default".to_string()))
    }

    fn pick_from_doc(
        &self,
        doc: &Value,
        canon: &str,
        entry: &Value,
        now: f64,
    ) -> Option<(Value, Option<String>)> {
        let tv = timed::view(doc, canon, now);
        if canon == fleetd_infra::guardmodes::KEY && tv.malformed {
            if let Some(raw) = doc.get(canon) {
                self.record_refusal_once(canon, raw, "malformed timed override");
            }
            return None;
        }
        if let Some(v) = tv.value {
            return Some((v, tv.until));
        }
        // Check `was` aliases
        match entry.get("was") {
            Some(Value::Str(old)) => {
                let tv = timed::view(doc, old, now);
                if let Some(v) = tv.value {
                    return Some((v, tv.until));
                }
            }
            Some(Value::Array(items)) => {
                for item in items {
                    if let Some(old) = item.as_str() {
                        let tv = timed::view(doc, old, now);
                        if let Some(v) = tv.value {
                            return Some((v, tv.until));
                        }
                    }
                }
            }
            _ => {}
        }
        None
    }

    pub(super) fn preload_layers<'a>(&self, project: Option<&'a str>) -> PreloadedLayers<'a> {
        let project = project.map(|p| (p, self.project_override_path(p).and_then(|pp| read_file_shared(&pp).0)));
        let (own, why) = read_file_shared(&self.own_path);
        // No file reads as no settings. A link that leads nowhere, or a journal with no file beside it, is a file lost.
        let lost = || own.is_none() && (fs::symlink_metadata(&self.own_path).is_ok() || self.changes_path().exists());
        let own_unread = why.or_else(|| lost().then(|| "is gone, and this box had one".to_owned()));
        let other = (!self.cat.cross_read.is_empty()).then(|| self.other_path.as_deref().and_then(|p| read_file_shared(p).0)).flatten();
        let culture = (self.name == "fleet").then(|| {
            let name = self.culture_name(own.as_deref());
            (name.clone(), read_culture_settings_with_doc(&self.state_root, &name, self.release_root.as_deref(), own.as_deref()))
        });
        PreloadedLayers { project, own, own_unread, other, culture }
    }

    /// What a text setting reads, or why that is not known. `lookup` answers the default for a settings file that did
    /// not read and for a value the key does not take: right for a display, wrong for an alarm the default silences.
    pub(super) fn text_or_why(&self, key: &str, layers: &PreloadedLayers<'_>, now: f64) -> Result<String, String> {
        if let Some(why) = &layers.own_unread {
            return Err(format!("{CONFIG} {why}"));
        }
        let canon = self.cat.resolve_key(key).ok_or_else(|| format!("{key} is no setting"))?;
        let entry = self.cat.entry(canon).ok_or_else(|| format!("{key} is no setting"))?;
        if let Some(doc) = layers.own.as_deref() {
            let was = entry.get("was").and_then(val::as_list).unwrap_or_default();
            for name in std::iter::once(canon).chain(was.iter().filter_map(Value::as_str)) {
                let seen = timed::view(doc, name, now);
                if seen.malformed || seen.value.is_some_and(|v| catalog::value_error(canon, &v, entry, Some(self.state_root.as_path())).is_some()) {
                    return Err(format!("{name} holds a value it does not take"));
                }
            }
        }
        let read = self.lookup_with_layers(canon, None, Some(layers), now);
        read.and_then(|(v, _)| v.as_str().map(|s| s.trim().to_owned())).ok_or_else(|| format!("{canon} did not read"))
    }

    /// What `canon` reads once this layer's own value is out: the host's for a project, else the sibling's or the shipped one.
    pub(super) fn without_layer(&self, canon: &str, project: Option<&str>) -> Option<Value> {
        self.without_layer_at(canon, project, Self::now_secs())
    }

    pub(super) fn without_layer_at(&self, canon: &str, project: Option<&str>, now: f64) -> Option<Value> {
        let mut layers = self.preload_layers(None);
        if project.is_none() { layers.own = None; }
        self.lookup_with_layers(canon, None, Some(&layers), now).map(|(v, _)| v)
    }

    /// `src` as a person is shown it: a live end (`... until T`) says what the key reads after it, the value the dose
    /// replaced or the default.
    pub fn source_said(&self, key: &str, project: Option<&str>, src: &str) -> String {
        let after = until_of(src).as_deref()
            .and_then(fleetd_infra::settings_until::parse_until_str)
            .and_then(|at| self.lookup_at(key, project, at + 1.0));
        match after {
            Some((v, from)) => {
                let default = if from.starts_with("default") { "the default " } else { "" };
                format!("{src}, then {default}{}", val::repr_py(&v))
            }
            None => src.to_string(),
        }
    }

    /// All catalog keys with `(key, value, source)` sorted by key.
    pub fn entries(&self, project: Option<&str>) -> Vec<(String, Value, String)> {
        let (now, layers) = (Self::now_secs(), self.preload_layers(project));
        self.cat.keys.keys().filter_map(|k| self.lookup_with_layers(k, project, Some(&layers), now).map(|(v, s)| (k.clone(), v, s))).collect()
    }

    /// The layer a lookup's own source names, read back from the sentence the engine says. The note of
    /// an ended timed write stands behind the layer beneath it, and is no layer of its own.
    pub fn layer_of(source: &str) -> Layer {
        let head = source.split(timed::ENDED).next().unwrap_or(source);
        if head.starts_with("project ") {
            Layer::Project
        } else if head.starts_with("culture ") {
            Layer::Culture
        } else if head == "default" {
            Layer::Default
        } else {
            Layer::Host
        }
    }

    /// One key across the 4-layer lookup, with the layer that supplied it. An unknown key is refused, never read
    /// as absent: a caller that asked for a key this product does not declare is asking the wrong question.
    pub fn resolve(&self, key: &str, project: Option<&str>, now: f64) -> Result<Resolved, ResolveError> {
        let project = Self::checked_project(project)?;
        let canon = self.cat.resolve_key(key).ok_or_else(|| ResolveError::UnknownKey(key.to_string()))?;
        let (value, source) = self
            .lookup_at(canon, project, now)
            .ok_or_else(|| ResolveError::UnknownKey(canon.to_owned()))?;
        Ok(Resolved::of(canon, value, source))
    }

    /// Many keys in one call: the override layers are read once for all of them.
    pub fn resolve_many(&self, keys: &[&str], project: Option<&str>, now: f64) -> Result<BTreeMap<String, Resolved>, ResolveError> {
        let project = Self::checked_project(project)?;
        let layers = self.preload_layers(project);
        let mut out = BTreeMap::new();
        for key in keys {
            let canon = self.cat.resolve_key(key).ok_or_else(|| ResolveError::UnknownKey(key.to_string()))?;
            let (value, source) = self
                .lookup_with_layers(canon, project, Some(&layers), now)
                .ok_or_else(|| ResolveError::UnknownKey(canon.to_owned()))?;
            out.insert(canon.to_owned(), Resolved::of(canon, value, source));
        }
        Ok(out)
    }

    /// Every catalog key resolved, in one read of the override layers.
    pub fn resolved_all(&self, project: Option<&str>, now: f64) -> BTreeMap<String, Resolved> {
        let layers = self.preload_layers(project);
        self.cat
            .keys
            .keys()
            .filter_map(|k| {
                self.lookup_with_layers(k, project, Some(&layers), now)
                    .map(|(v, s)| (k.clone(), Resolved::of(k, v, s)))
            })
            .collect()
    }

    /// The value `<state_root>/settings.json` supplies for `key`, and nothing else: no catalog default, no culture
    /// and no project layer. The direct read the injector, the event writer and the store's own knobs take, through
    /// the one engine's read-once cache. `None` when the key is unset, its dose has ended, or the file does not read.
    pub fn host_override(&self, key: &str) -> Option<serde_json::Value> {
        let (doc, failed) = read_file_shared(&self.own_path);
        if failed.is_some() {
            return None;
        }
        let owned = val::to_serde(doc.as_deref()?);
        let got = owned.as_object().and_then(|map| resolve_in_map(map, key, Self::now_secs()))?;
        if let Some(canon) = self.cat.resolve_key(key) {
            if let Some(base) = self.cat.default_of(canon).and_then(val::as_list) {
                let base_words: Option<Vec<String>> = base.iter().map(|v| v.as_str().map(str::to_owned)).collect();
                if let Some(merged) = base_words.as_deref().and_then(|b| fleetd_infra::settings_keyed::resolve_delta(b, &got)) {
                    return Some(serde_json::Value::Array(merged.into_iter().map(serde_json::Value::String).collect()));
                }
            }
        }
        Some(got)
    }

    pub fn owner_zone(&self, project: Option<&str>) -> fleetd_infra::time::Zone {
        fleetd_infra::settings_until::owner_zone(&|key| {
            self.lookup(key, project)
                .and_then(|(v, _)| v.as_str().map(str::to_owned))
                .or_else(|| self.host_override(key).and_then(|v| v.as_str().map(str::to_owned)))
        })
    }

    /// A project name that escapes its root is refused, never read as none.
    fn checked_project(project: Option<&str>) -> Result<Option<&str>, ResolveError> {
        let Some(p) = project.filter(|p| !p.trim().is_empty()) else {
            return Ok(None);
        };
        check_project_name(p).map_or_else(|| Ok(Some(p)), |why| Err(ResolveError::Invalid(why)))
    }

    /// The value `canon` has in the sibling product's file, where nothing reads it: a key moved between the catalogs, or a
    /// hand edit, leaves one there.
    fn stranded(&self, canon: &str) -> Option<String> {
        if self.cat.is_cross_read(canon) {
            return None;
        }
        let sibling = self.other_name?;
        let there = if sibling == "fab" { Catalog::cached_fab() } else { Catalog::cached_fleet() };
        if there.resolve_key(canon).is_some() {
            return None;
        }
        let path = self.other_path.as_deref()?;
        match read_file(path) {
            (_, Some(why)) => Some(format!("  {sibling}'s settings file {} does not read ({why}): a value there is UNKNOWN", path.display())),
            (Some(doc), None) => doc.get(canon).map(|v| format!("  NOT READ: {} also sets it, to {}, and nothing reads it from there", path.display(), val::repr_py(v))),
            (None, None) => None,
        }
    }

    pub fn explain_lines(&self, key: &str, host: &hostbinding::Host) -> Option<Vec<String>> {
        let canon = self.cat.resolve_key(key)?;
        let entry = self.cat.entry(canon)?;
        let (val, src) = self.lookup(canon, None)?;

        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let default = entry.get("default").unwrap_or(&Value::Null);
        let mut head = format!("{canon}: type {kind}, default {}", val::repr_py(default));
        if let Some(min_v) = entry.get("min").filter(|v| !matches!(v, Value::Null)) {
            head.push_str(&format!(", floor {}", val::repr_py(min_v)));
        }
        if let Some(max_v) = entry.get("max").filter(|v| !matches!(v, Value::Null)) {
            head.push_str(&format!(", ceiling {}", val::repr_py(max_v)));
        }
        if let Some(choices) = entry.get("choices").and_then(val::as_list) {
            let cs: Vec<String> = choices.iter().map(val::str_py).collect();
            if !cs.is_empty() {
                head.push_str(&format!(", choices {}", cs.join(", ")));
            }
        }
        let mut lines = vec![head];
        if let Some(doc) = entry.get("doc").and_then(Value::as_str) {
            if !doc.is_empty() {
                lines.push(format!("  {doc}"));
            }
        }
        if val == *default {
            if let Some(because) = entry.get("off_because").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let class = entry.get("off_class").and_then(Value::as_str).unwrap_or("record");
                let until = entry
                    .get("until")
                    .and_then(Value::as_str)
                    .filter(|u| !u.trim().is_empty())
                    .map(|u| format!(" (until {u})"))
                    .unwrap_or_default();
                lines.push(format!("  off by {class}: {because}{until}"));
            }
        }
        lines.push(match self.cat.fabd_reads(canon) {
            Some(_) => "  fabd alone reads it, from its own settings; a value in this host's override does nothing".to_string(),
            None if self.cat.fabd_policy_reads(canon).is_some() => {
                "  fabd reads it from its policy file (fabd.json), overlaid by this host's fab settings".to_string()
            }
            None => format!("  this host reads {} ({})", val::repr_py(&val), self.source_said(canon, None, &src)),
        });
        if self.cat.fabd_reads(canon).is_none() && kind == "words" && entry.get("keyed") != Some(&Value::Bool(true)) {
            let (own_doc, _) = read_file_shared(&self.own_path);
            let is_whole_list = own_doc
                .as_deref()
                .and_then(|doc| self.pick_from_doc(doc, canon, entry, Self::now_secs()))
                .is_some_and(|(raw, _)| val::as_list(&raw).is_some());
            if is_whole_list {
                let default_words: Vec<&str> = val::as_list(default)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                let live_words: Vec<&str> = val::as_list(&val)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                let hidden: Vec<&str> = default_words
                    .iter()
                    .copied()
                    .filter(|w| !live_words.contains(w))
                    .collect();
                if !hidden.is_empty() {
                    lines.push(format!(
                        "  whole-list override hides {} of {} default words: {}",
                        hidden.len(),
                        default_words.len(),
                        hidden.join(", ")
                    ));
                }
            }
        }
        if self.cat.read_at_start(canon) {
            lines.push("  read at start: changes take effect on the next restart".to_string());
        }
        lines.extend(self.row_lines(canon, &val));
        if let Some(bind_line) = hostbinding::line(entry, host) {
            lines.push(format!("  {bind_line}"));
        }
        if let Some(stray) = self.stranded(canon) {
            lines.push(stray);
        }
        Some(lines)
    }

    /// Every row of a table of rows as its reader has it, one a line: the entry's `shipped_rows` with `set`'s columns laid over.
    pub(super) fn row_lines(&self, canon: &str, set: &Value) -> Vec<String> {
        let words = |v: &Value| -> Vec<String> { val::as_list(v).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect() };
        self.cat.entry(canon).and_then(|e| e.get("shipped_rows")).map_or_else(Vec::new, |shipped| {
            fleetd_infra::work_kinds::lines(&words(shipped), &words(set)).into_iter().map(|l| format!("  {l}")).collect()
        })
    }

    /// Concise current status / replacement for an unread key (`self.cat.resolve_key(key).is_none()`).
    pub(super) fn unread_now(&self, key: &str) -> String {
        if let Some(place) = self.cat.read_elsewhere.get(key) {
            let trimmed = place.split_whitespace().collect::<Vec<_>>().join(" ");
            if !trimmed.is_empty() {
                return format!("read elsewhere: {trimmed}");
            }
        }
        if let Some(why) = self.cat.retired_why(key) {
            let trimmed = why.split_whitespace().collect::<Vec<_>>().join(" ");
            return if trimmed.is_empty() {
                "retired / removed".to_string()
            } else {
                trimmed
            };
        }
        let (sib_name, sib_cat) = match self.name {
            "fleet" => ("fab", Catalog::cached_fab()),
            _ => ("fleet", Catalog::cached_fleet()),
        };
        if let Some(canon) = sib_cat.resolve_key(key) {
            let def = sib_cat
                .default_of(canon)
                .map(|d| format!(", default {}", val::repr_py(d)))
                .unwrap_or_default();
            return format!(
                "{sib_name}'s setting ({canon}{def}); not read from {}'s file",
                self.name
            );
        }
        "removed / default stands".to_string()
    }

    /// Whether `dir` looks like an agent credential/config home (e.g. `CLAUDE_CONFIG_DIR` credhome) rather than a
    /// Fleet project override directory. Used as defense-in-depth when no `registry.json` is present.
    fn is_agent_credhome_dir(name: &str, dir: &Path) -> bool {
        if name.ends_with("-home")
            || name.ends_with("_home")
            || matches!(name, "agy-homes" | "claude-homes")
        {
            return true;
        }
        [".credentials.json", ".claude.json", "history.jsonl", "hooks.json"]
            .iter()
            .any(|marker| dir.join(marker).exists())
    }

    /// Read the registered project list from `<own_dir>/registry.json` (or `<other_dir>/registry.json` when absent).
    /// Returns `Ok(None)` when neither registry exists on disk.
    pub fn registered_projects(&self) -> Result<Option<Vec<String>>, String> {
        use crate::registry_read::{Projection, ProjectionFailure};
        let own_dir = self.own_path.parent();
        for dir in [own_dir, self.other_path.as_deref().and_then(Path::parent)].into_iter().flatten() {
            match Projection::read(dir) {
                Ok(projection) => return Ok(Some(projection.keys())),
                // Projection also classifies some stat failures as absent. Only a confirmed
                // missing registry permits trying the sibling or scanning directories.
                Err(e) if e.kind == ProjectionFailure::Absent && matches!(
                    fs::symlink_metadata(dir.join("registry.json")),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound
                ) => continue,
                Err(_) => return Err("project scan incomplete: cannot read registry.json".into()),
            }
        }
        Ok(None)
    }

    /// Read `<own_dir>/registry.json` only (no fallback to `other_path`), returning `Ok(None)` when absent.
    pub fn own_registered_projects(&self) -> Result<Option<Vec<String>>, String> {
        use crate::registry_read::{Projection, ProjectionFailure};
        let Some(own_dir) = self.own_path.parent() else { return Ok(None) };
        match Projection::read(own_dir) {
            Ok(projection) => Ok(Some(projection.keys())),
            Err(e) if e.kind == ProjectionFailure::Absent && matches!(
                fs::symlink_metadata(own_dir.join("registry.json")),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound
            ) => Ok(None),
            Err(_) => Err("project scan incomplete: cannot read registry.json".into()),
        }
    }

    /// Whether this product has a live project-overrides directory to scan (skipping non-existent `projects_root`
    /// and isolated non-`_global` test roots so startup never reads a large `registry.json` for nothing).
    pub fn wants_project_scan(&self) -> bool {
        let Some(root) = &self.projects_root else { return false };
        if !root.is_dir() {
            return false;
        }
        let own_dir = self.own_path.parent();
        let implicit_non_global = own_dir.is_some_and(|d| {
            d.parent() == Some(root.as_path()) && d.file_name() != Some(std::ffi::OsStr::new("_global"))
        });
        !implicit_non_global
    }

    /// Append every readable project notice in name order, even after a failed read.
    /// Only doctor requires a complete scan; startup and diff keep partial results.
    fn collect_project_unread_with(
        &self,
        preloaded: Option<&[String]>,
        out: &mut Vec<UnreadEntry>,
    ) -> Result<(), String> {
        if !self.wants_project_scan() {
            return Ok(());
        }
        let Some(root) = &self.projects_root else { return Ok(()) };
        let owned_registered = match preloaded {
            Some(_) => None,
            None => self.registered_projects()?,
        };
        let registered: Option<&[String]> = preloaded.or(owned_registered.as_deref());
        let projects: Vec<String> = match registered {
            Some(names) => names.to_vec(),
            None => {
                // No registry.json (isolated unit tests or fresh install before first project): scan non-credhome dirs.
                // fail-open-allow: absent or unreadable projects_root yields no project overrides and never blocks startup
                let Ok(entries) = fs::read_dir(root) else { return Ok(()) };
                let mut found: Vec<String> = entries
                    .filter_map(Result::ok)
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|p| {
                        p != "_global"
                            && !p.starts_with('.')
                            && !Self::is_agent_credhome_dir(p, &root.join(p))
                            && root.join(p).join(CONFIG).is_file()
                    })
                    .collect();
                found.sort_unstable();
                found
            }
        };
        let mut status = Ok(());
        for project in projects {
            let Some(path) = self.project_override_path(&project) else {
                status = Err("project scan incomplete: invalid project name in registry.json".into());
                continue;
            };
            if path == self.own_path {
                continue;
            }
            let (doc, why) = read_file_shared(&path);
            if let Some(doc) = doc.as_deref() {
                self.collect_unread_from_doc(doc, Some(&project), out);
            } else if let Some(why) = why {
                status = Err(format!("for project {project:?} {why}"));
            }
        }
        status
    }

    fn collect_project_unread(&self, out: &mut Vec<UnreadEntry>) -> Result<(), String> {
        self.collect_project_unread_with(None, out)
    }

    fn collect_unread_from_doc(&self, doc: &Value, project: Option<&str>, out: &mut Vec<UnreadEntry>) {
        let Some(pairs) = val::as_map(doc) else { return };
        let mut keys: Vec<(&str, &Value)> = pairs
            .iter()
            .filter(|(k, _)| {
                !k.starts_with('_')
                    && self.cat.resolve_key(k).is_none()
                    && !self.cat.read_elsewhere.contains_key(k)
            })
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        keys.sort_unstable_by_key(|(k, _)| *k);
        for (k, v) in keys {
            out.push(UnreadEntry {
                key: k.to_string(),
                project: project.map(str::to_owned),
                had: val::repr_py(v),
                now: self.unread_now(k),
            });
        }
    }

    fn collect_unread_with(&self, preloaded: Option<&[String]>) -> (Vec<UnreadEntry>, Result<(), String>) {
        let (doc, why) = read_file_shared(&self.own_path);
        let mut out = Vec::new();
        if let Some(doc) = doc.as_deref() {
            self.collect_unread_from_doc(doc, None, &mut out);
        }
        let status = self.collect_project_unread_with(preloaded, &mut out);
        (out, why.map_or(status, Err))
    }

    /// Doctor must not report a clean host when any registered override could not be checked.
    pub fn unread_entries_checked(&self) -> Result<Vec<UnreadEntry>, String> {
        let (entries, status) = self.collect_unread_with(None);
        status.map(|()| entries)
    }

    /// Startup announces unknown or retired keys from every readable file, even on a partial scan.
    pub fn unread_entries(&self) -> Vec<UnreadEntry> {
        self.collect_unread_with(None).0
    }

    pub fn unread_entries_with_projects(&self, registered: Option<&[String]>) -> Vec<UnreadEntry> {
        self.collect_unread_with(registered).0
    }

    /// Whether `key` sits in the override `project` names (the host's own when None) while this catalog cannot resolve
    /// it and does not list it in `read_elsewhere`: a dead override — set in the file, read by nothing. `revert` ends
    /// it, and a refusal of it names that verb. `_`-prefixed rows are the file's own machinery, never a dead key;
    /// `read_elsewhere` keys are still live and read by another module.
    pub fn holds_dead_key(&self, key: &str, project: Option<&str>) -> bool {
        if key.starts_with('_')
            || self.cat.resolve_key(key).is_some()
            || self.cat.read_elsewhere.contains_key(key)
        {
            return false;
        }
        let target = project
            .and_then(|p| self.project_override_path(p))
            .unwrap_or_else(|| self.own_path.clone());
        let (doc, _) = read_file_shared(&target);
        doc.as_deref()
            .and_then(val::as_map)
            .is_some_and(|pairs| pairs.iter().any(|(k, _)| k.as_str() == key))
    }

    /// Hint appended when `key` sits in an override file unread (`holds_dead_key`): names the exact
    /// revert command (including `--project` when set) and notes that ending an uncatalogued/retired
    /// override requires `settings.revert`, so callers holding only `settings.scoped_set` are not sent
    /// to a command that will be refused.
    pub(super) fn dead_key_note(&self, key: &str, project: Option<&str>) -> Option<String> {
        if !self.holds_dead_key(key, project) {
            return None;
        }
        let where_s = match project {
            Some(p) => format!("project {p}'s override"),
            None => format!("{}'s host override", self.name),
        };
        let proj_flag = project.map(|p| format!(" --project {p}")).unwrap_or_default();
        Some(format!(
            "; it sits in {where_s} unread — `{} settings revert {key}{proj_flag} --because TEXT` ends it (needs settings.revert)",
            self.name
        ))
    }

    /// `settings diff`: list keys in own override that differ from default, plus retired/unknown/refused.
    pub fn diff_lines(&self) -> Vec<String> {
        let (doc, why) = read_file(&self.own_path);
        let mut lines = Vec::new();
        if let Some(w) = why {
            lines.push(format!("{}'s host override ({CONFIG}) {w}", self.name));
        }
        let now = Self::now_secs();
        if let Some(doc) = doc {
            if let Some(pairs) = val::as_map(&doc) {
                let mut keys: Vec<&str> = pairs
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .filter(|k| !k.starts_with('_'))
                    .collect();
                keys.sort_unstable();
                for k in keys {
                    if let Some(entry) = self.cat.entry(k) {
                        let tv = timed::view(&doc, k, now);
                        if let Some(ended) = tv.ended.as_deref() {
                            // The clock ended a timed write: what reads now, named with its end, never left out of the diff.
                            let def = entry.get("default").unwrap_or(&Value::Null);
                            let (v, src) = self.lookup_at(k, None, now).unwrap_or_else(|| (def.clone(), "default".to_string()));
                            let src = if src.contains(timed::ENDED) { src } else { src + &timed::ended_words(ended) };
                            lines.push(format!("{k} = {} ({src}; default {})", val::repr_py(&v), val::repr_py(def)));
                            continue;
                        }
                        if let Some(raw) = tv.value {
                            let (v, is_delta) = if catalog::delta_parts(&raw).is_some() {
                                let base = self.beneath_override(k, entry, Some(&doc), None, now).map(|(b, _)| b);
                                match base.as_ref().and_then(|b| catalog::resolve_words_override(entry, b, &raw)) {
                                    Some((merged, _)) => (merged, true),
                                    None => (raw, false),
                                }
                            } else {
                                (raw, false)
                            };
                            if let Some(err) = catalog::value_error(k, &v, entry, Some(&self.state_root)) {
                                lines.push(format!("{k}: REFUSED ({err}); the default stands"));
                            } else {
                                let def = entry.get("default").unwrap_or(&Value::Null);
                                let base_tag = if is_delta { "override by delta" } else { "override" };
                                let tag = match tv.until {
                                    _ if self.cat.fabd_reads(k).is_some() => "DEAD override: fabd alone reads this key, from its own settings".to_string(),
                                    Some(u) => self.source_said(k, None, &format!("{base_tag} until {u}")),
                                    None => base_tag.to_string(),
                                };
                                lines.push(format!(
                                    "{k} = {} ({tag}; default {})",
                                    val::repr_py(&v),
                                    val::repr_py(def)
                                ));
                            }
                        }
                    } else if let Some(place) = self.cat.read_elsewhere.get(k) {
                        let had = doc.get(k).map(val::repr_py).unwrap_or_else(|| "None".to_string());
                        lines.push(format!("{k} = {had} (still live, read elsewhere: {place})"));
                    } else if let Some(why) = self.cat.retired_why(k) {
                        let had = doc.get(k).map(val::repr_py).unwrap_or_else(|| "None".to_string());
                        let now_s = self.unread_now(k);
                        lines.push(format!("{k}: IGNORED (retired: {why}) (you had {had}, it is now {now_s})"));
                    } else {
                        // The file holds a key this catalog cannot resolve, so nothing reads the override and no shipped default stands
                        // under it. DEAD when no catalog of either product knows the key; REFUSED when the sibling's does — its value is
                        // stranded in the wrong file, not gone. Either way the line names the verb that ends it here.
                        let sibling = match self.name {
                            "fleet" => Catalog::cached_fab(),
                            _ => Catalog::cached_fleet(),
                        };
                        let tag = if sibling.resolve_key(k).is_some() { "REFUSED" } else { "DEAD" };
                        let had = doc.get(k).map(val::repr_py).unwrap_or_else(|| "None".to_string());
                        let now_s = self.unread_now(k);
                        lines.push(format!(
                            "{k}: {tag} ({}) (you had {had}, it is now {now_s}); `{} settings revert {k} --because TEXT` ends it (needs settings.revert)",
                            self.not_a_key(k, "set"),
                            self.name
                        ));
                    }
                }
            }
        }
        let mut proj_unread = Vec::new();
        let _ = self.collect_project_unread(&mut proj_unread);
        for entry in proj_unread {
            let proj = entry.project.as_deref().unwrap_or("");
            if let Some(why) = self.cat.retired_why(&entry.key) {
                lines.push(format!(
                    "{}: IGNORED (retired: {why}) (you had {}, it is now {}); `{} settings revert {} --project {proj} --because TEXT` ends it (needs settings.revert)",
                    entry.label(),
                    entry.had,
                    entry.now,
                    self.name,
                    entry.key
                ));
            } else {
                let sibling = match self.name {
                    "fleet" => Catalog::cached_fab(),
                    _ => Catalog::cached_fleet(),
                };
                let tag = if sibling.resolve_key(&entry.key).is_some() { "REFUSED" } else { "DEAD" };
                lines.push(format!(
                    "{}: {tag} ({}) (you had {}, it is now {}); `{} settings revert {} --project {proj} --because TEXT` ends it (needs settings.revert)",
                    entry.label(),
                    self.not_a_key(&entry.key, "set"),
                    entry.had,
                    entry.now,
                    self.name,
                    entry.key
                ));
            }
        }
        if lines.is_empty() {
            lines.push(format!(
                "{} settings diff: no overrides in {}'s host override",
                self.name, self.name
            ));
        }
        lines
    }

    /// `settings history [KEY] [--last N] [--json]`: read `settings-changes.jsonl` from own + sibling ledgers.
    pub fn history_lines(&self, key: Option<&str>, last: Option<usize>) -> Vec<String> {
        self.history_lines_impl(key, last, false)
    }

    pub fn history_lines_json(&self, key: Option<&str>, last: Option<usize>) -> Vec<String> {
        self.history_lines_impl(key, last, true)
    }

    fn history_lines_impl(&self, key: Option<&str>, last: Option<usize>, json: bool) -> Vec<String> {
        let key = key.map(|k| k.trim_end_matches(['.', '*'])).filter(|k| !k.is_empty());
        let under = key.map(|k| format!("{k}."));
        enum JsonRow {
            Inline(Value),
            Lazy { path: PathBuf, default_prod: String, item: Box<super::changes_cache::HistoryItem> },
        }
        // (ts, text_line, json_row, a read back): a `readback` row is written when a watched dial starts a trial
        // and when it is read back, beside the change it measures; it is shown and counted, never as a write.
        let mut rows: Vec<(String, Option<String>, Option<JsonRow>, bool)> = Vec::new();
        let mut read_ledger = |path: &Path, default_prod: &str| {
            match super::changes_cache::load(path) {
                Ok(super::changes_cache::LedgerRead::Cached(cached)) => {
                    for item in &cached.history {
                        if let (Some(want), Some(under)) = (key, under.as_deref()) {
                            if item.key != want && !item.key.starts_with(under) {
                                continue;
                            }
                        }
                        if json {
                            rows.push((
                                item.ts.clone(),
                                None,
                                Some(JsonRow::Lazy {
                                    path: path.to_path_buf(),
                                    default_prod: default_prod.to_string(),
                                    item: Box::new(item.clone()),
                                }),
                                item.readback,
                            ));
                        } else {
                            rows.push((item.ts.clone(), Some(item.format_line(default_prod)), None, item.readback));
                        }
                    }
                    return;
                }
                Ok(super::changes_cache::LedgerRead::Absent) | Err(_) => return,
                Ok(super::changes_cache::LedgerRead::TooLarge) => {}
            }
            // Streaming fallback when a ledger exceeds the cache's valid-row heap cap: a line at a time, never whole.
            // fail-open-allow: settings history reads each ledger as the base's whole read did, now a line at a time: a ledger that does not open adds no row, as before
            let Ok(file) = fs::File::open(path) else {
                return;
            };
            let mut read = Vec::new();
            for line in fleetd_infra::lines::Lines::new(file, 0).text() {
                let Ok(line) = line else {
                    return;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(obj) = val::loads_strict(trimmed) else {
                    continue;
                };
                let rkey = obj.get("key").and_then(Value::as_str).unwrap_or("");
                if let (Some(want), Some(under)) = (key, under.as_deref()) {
                    if rkey != want && !rkey.starts_with(under) {
                        continue;
                    }
                }
                let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("").to_string();
                let prod = obj
                    .get("product")
                    .and_then(Value::as_str)
                    .unwrap_or(default_prod);
                let str_of = |a: &str, b: &str| obj.get(a).and_then(Value::as_str).or_else(|| obj.get(b).and_then(Value::as_str));
                let refused = if obj.get("phase").and_then(Value::as_str) == Some("refused") { " REFUSED" } else { "" };
                let readback = str_of("op", "action") == Some("readback");
                let phase = obj.get("phase").and_then(Value::as_str).filter(|p| readback && !p.is_empty()).map(|p| format!(" {p}")).unwrap_or_default();
                let op = format!("{}{phase}{refused}", str_of("op", "action").unwrap_or("set"));
                let who = str_of("who", "by").unwrap_or("unknown");
                let why = str_of("why", "because").unwrap_or("");
                let until = super::changes_cache::format_until(obj.get("until"));
                let project = obj.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
                let change_pair = obj.get("change").and_then(val::as_list).and_then(|pair| match pair {
                    [old_v, new_v] => Some((old_v.clone(), new_v.clone())),
                    _ => None,
                });
                let (has_change, short_change) = match &change_pair {
                    Some((old_v, new_v)) => (true, super::changes_cache::short_change_of(old_v, new_v)),
                    None => (false, String::new()),
                };
                let item = super::changes_cache::HistoryItem {
                    key: rkey.to_string(),
                    ts: ts.clone(),
                    product: Some(prod.to_string()),
                    op,
                    readback,
                    who: who.to_string(),
                    why: why.to_string(),
                    until,
                    has_change,
                    short_change,
                    change_from: None,
                    change_to: None,
                    project: project.map(str::to_string),
                    line_at: 0,
                    line_len: 0,
                };
                if json {
                    read.push((ts, None, Some(JsonRow::Inline(item.to_json(prod, change_pair.as_ref(), None))), readback));
                } else {
                    read.push((ts, Some(item.format_line(prod)), None, readback));
                }
            }
            rows.append(&mut read);
        };
        read_ledger(&self.changes_path(), self.name);
        if let Some(opath) = self.other_changes_path() {
            read_ledger(&opath, self.other_name.unwrap_or("other"));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        if json {
            let start = match last {
                Some(n) if n < rows.len() => rows.len() - n,
                _ => 0,
            };
            let mut open_files: HashMap<PathBuf, Option<fs::File>> = HashMap::new();
            let items: Vec<Value> = rows
                .into_iter()
                .skip(start)
                .filter_map(|r| match r.2? {
                    JsonRow::Inline(v) => Some(v),
                    JsonRow::Lazy { path, default_prod, item } => {
                        let file = if item.has_change {
                            open_files
                                .entry(path.clone())
                                .or_insert_with(|| {
                                    let mut opts = fs::OpenOptions::new();
                                    opts.read(true);
                                    // fail-open-allow: settings history --json omits change values if the ledger disappears mid-read
                                    fleetd_infra::fs::open_no_follow(&path, &mut opts, true)
                                        .ok()
                                        .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))
                                })
                                .as_ref()
                        } else {
                            None
                        };
                        Some(item.to_json(&default_prod, None, file))
                    }
                })
                .collect();
            return vec![val::dumps_compact(&Value::Array(items))];
        }
        let total = rows.len();
        let readbacks = rows.iter().filter(|r| r.3).count();
        let start = match last {
            Some(n) if n < rows.len() => rows.len() - n,
            _ => 0,
        };
        let shown: Vec<String> = rows.into_iter().skip(start).filter_map(|r| r.1).collect();
        let suffix = match key {
            Some(k) => format!(" for {k}"),
            None => String::new(),
        };
        let writes = total - readbacks;
        let noun = match (readbacks, total) {
            (0, 1) => "write".to_string(),
            (0, _) => "writes".to_string(),
            (r, _) => format!("rows ({writes} {}, {r} read {})", if writes == 1 { "write" } else { "writes" }, if r == 1 { "back" } else { "backs" }),
        };
        let mut out = vec![format!(
            "{} settings history: {} of {} {} in the fleet and fab ledgers{}, merged by time, oldest first (store: the ledger that recorded it)",
            self.name,
            shown.len(),
            total,
            noun,
            suffix
        )];
        out.extend(shown);
        out
    }

    // writes: fleet's own
    fn record_refusal_once(&self, key: &str, value: &Value, why: &str) {
        let seen = REFUSAL_SEEN.get_or_init(Default::default);
        let token = (self.state_root.clone(), key.to_string(), why.to_string());
        {
            let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
            let tick = guard.clock.wrapping_add(1);
            guard.clock = tick;
            if let Some(used) = guard.entries.get_mut(&token) {
                *used = tick;
                return;
            }
            if guard.entries.len() >= REFUSAL_SEEN_MAX {
                let drop_n = (REFUSAL_SEEN_MAX / 4).max(1);
                let mut by_age: Vec<(u64, RefusalKey)> =
                    guard.entries.iter().map(|(k, &u)| (u, k.clone())).collect();
                by_age.sort_unstable_by_key(|(u, _)| *u);
                for (_, old_key) in by_age.into_iter().take(drop_n) {
                    guard.entries.remove(&old_key);
                }
            }
            guard.entries.insert(token, tick);
        }
        let state_dir = self.state_root.join(".state");
        if fs::create_dir_all(&state_dir).is_err() {
            return;
        }
        let path = state_dir.join(REFUSED_LEDGER);
        let row = val::map(vec![
            ("at", Value::Float(Self::now_secs())),
            ("file", Value::Str(self.own_path.to_string_lossy().into_owned())),
            ("key", Value::Str(key.to_string())),
            ("type", Value::Str(val::type_name_py(value).to_string())),
            ("why", Value::Str(why.to_string())),
        ]);
        let mut line = val::dumps_compact(&row);
        line.push('\n');
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        if let Ok(mut f) = fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
            if f.metadata().is_ok_and(|m| m.is_file()) {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }
}

/// The store's catalog: the shipped fleet catalog's one cached parse (which includes `store.resolve_prompt_cap`
/// via `fleetd_infra::settings_spec`).
pub fn store_catalog() -> Arc<Catalog> {
    Catalog::shipped_fleet_arc()
}

/// The engine the store's own commands read through: every key `fleet store` may read, over the store's catalog.
pub fn store_product(state_root: &Path) -> Product {
    Product::fleet(state_root, None, store_catalog())
}

/// One product's settings document at `state_root`, over the cached shipped fleet catalog: the engine the
/// store's direct readers take. The catalog is the one cached parse ([`Catalog::shipped_fleet_arc`]).
pub fn fleet_at(state_root: &Path) -> Product {
    Product::fleet(state_root, None, Catalog::shipped_fleet_arc())
}

/// What the owner made of each guard (`judge.guard_modes`), for a door outside the hook chain: read at the refusal.
pub fn guard_modes(fleet: &Product) -> fleetd_infra::guardmodes::GuardModes {
    let value = fleet.lookup(fleetd_infra::guardmodes::KEY, None).map(|(v, _)| super::val::to_serde(&v));
    fleetd_infra::guardmodes::GuardModes::of_value(value.as_ref())
}

/// The value `<state_root>/settings.json` supplies for `key`, through the read-once cache: the direct read
/// `inject`, the event writer and the store's own knobs take. See [`Product::host_override`].
pub fn host_setting(state_root: &Path, key: &str) -> Option<serde_json::Value> {
    fleet_at(state_root).host_override(key)
}

pub fn host_setting_bool(state_root: &Path, key: &str) -> Option<bool> {
    host_setting(state_root, key).and_then(|v| v.as_bool())
}

pub fn host_setting_usize(state_root: &Path, key: &str) -> Option<usize> {
    host_setting(state_root, key).and_then(|v| v.as_u64()).and_then(|n| usize::try_from(n).ok())
}

/// Stat-checked read of a JSON object file (`settings.json`).
pub fn read_file(path: &Path) -> (Option<Value>, Option<String>) {
    let (doc, why) = read_file_shared(path);
    (doc.map(|d| (*d).clone()), why)
}

pub type StatSig = (u64, u64, u64, i64, i64, i64, i64);

type RefusalKey = (PathBuf, String, String);
const REFUSAL_SEEN_MAX: usize = 1024;
const SETTINGS_MEMO_MAX: usize = 256;

#[derive(Default)]
struct RefusalSeen {
    clock: u64,
    entries: HashMap<RefusalKey, u64>,
}

static REFUSAL_SEEN: OnceLock<Mutex<RefusalSeen>> = OnceLock::new();

type Kept = (StatSig, bool, (Option<Arc<Value>>, Option<String>));

#[derive(Default)]
struct MemoCache {
    clock: u64,
    entries: HashMap<PathBuf, (u64, Kept)>,
    /// `(bodies read, bytes read, last used)` per settings directory, the ops read of what the cache saves.
    per_dir: HashMap<PathBuf, (u64, u64, u64)>,
}

/// Each settings file read, parsed, until its stat moves; bounded LRU capped at [`SETTINGS_MEMO_MAX`], and by
/// [`READ_ONCE_BUDGET_DEFAULT`] in bytes: a body over the budget is read again, never kept.
static MEMO: OnceLock<Mutex<MemoCache>> = OnceLock::new();

/// The fixed byte budget (1 MiB) one cached settings document may hold.
pub const READ_ONCE_BUDGET_DEFAULT: usize = 1024 * 1024;

static DOC_READS: AtomicU64 = AtomicU64::new(0);
static DOC_READ_BYTES: AtomicU64 = AtomicU64::new(0);

/// Process-wide `(file bodies read, bytes read)` through the settings read-once cache.
pub fn settings_doc_read_stats() -> (u64, u64) {
    (DOC_READS.load(Ordering::Relaxed), DOC_READ_BYTES.load(Ordering::Relaxed))
}

/// Per-directory `(file bodies read, bytes read)` for the settings documents under `dir`.
pub fn settings_doc_read_stats_for(dir: &Path) -> (u64, u64) {
    MEMO
        .get()
        .and_then(|memo| {
            memo.lock()
                .unwrap_or_else(|e| e.into_inner())
                .per_dir
                .get(dir)
                .map(|&(bodies, bytes, _)| (bodies, bytes))
        })
        .unwrap_or((0, 0))
}

/// Process-wide caps on the per-directory read counters.
const PER_DIR_MAX: usize = 512;

/// Count one body read against its directory, evicting the least recently used directories past [`PER_DIR_MAX`].
fn record_dir_read(memo: &mut MemoCache, dir: &Path, len: u64) {
    let tick = memo.clock.wrapping_add(1);
    memo.clock = tick;
    if memo.per_dir.len() >= PER_DIR_MAX && !memo.per_dir.contains_key(dir) {
        let drop_n = (PER_DIR_MAX / 4).max(1);
        let mut by_age: Vec<(u64, PathBuf)> = memo
            .per_dir
            .iter()
            .map(|(k, &(_, _, u))| (u, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(u, _)| *u);
        for (_, old_dir) in by_age.into_iter().take(drop_n) {
            memo.per_dir.remove(&old_dir);
        }
    }
    let entry = memo.per_dir.entry(dir.to_path_buf()).or_insert((0, 0, tick));
    entry.0 = entry.0.wrapping_add(1);
    entry.1 = entry.1.wrapping_add(len);
    entry.2 = tick;
}

/// One fresh read+parse of a settings JSON object file, with the body's length. Every body read counts in
/// [`settings_doc_read_stats`].
fn read_measured(path: &Path) -> (Option<Value>, Option<String>, u64) {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, None, 0),
        Err(e) => return (None, Some(format!("did not read: {e}")), 0),
    };
    let len = bytes.len() as u64;
    DOC_READS.fetch_add(1, Ordering::Relaxed);
    DOC_READ_BYTES.fetch_add(len, Ordering::Relaxed);
    if let (Some(dir), Some(memo)) = (path.parent(), MEMO.get()) {
        record_dir_read(&mut memo.lock().unwrap_or_else(|e| e.into_inner()), dir, len);
    }
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => return (None, Some("did not read: invalid UTF-8".to_string()), len),
    };
    match val::loads_strict(&text) {
        Ok(doc @ Value::Object(_)) => (Some(doc), None, len),
        Ok(_) => (None, Some("is not a JSON object".to_string()), len),
        Err(_) => (None, Some("did not read: invalid JSON".to_string()), len),
    }
}

/// Resolve `key` in a `settings.json` map: through the `_settings_until` sidecar when the document records one for
/// it, else the plain value, else a legacy inline `{"value": V, "until"|"until_epoch": T}` wrapper that retires with
/// its deadline. `None` when the key is absent or its dose has ended.
pub(crate) fn resolve_in_map(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    now: f64,
) -> Option<serde_json::Value> {
    let recorded = map
        .get(timed::RECORDS)
        .and_then(serde_json::Value::as_object)
        .is_some_and(|rows| rows.contains_key(key));
    if recorded {
        return fleetd_infra::settings_until::view_key_with_until(map, key, now).0;
    }
    let raw = map.get(key)?;
    let Some(wrapper) = raw
        .as_object()
        .filter(|o| o.contains_key("value") && (o.contains_key("until") || o.contains_key("until_epoch")))
    else {
        return Some(raw.clone());
    };
    let until = ["until_epoch", "until"]
        .into_iter()
        .find_map(|k| wrapper.get(k).and_then(fleetd_infra::settings_until::parse_until_value));
    (!until.is_some_and(|end| now >= end))
        .then(|| wrapper.get("value").cloned().unwrap_or(serde_json::Value::Null))
}

pub fn read_file_shared(path: &Path) -> (Option<Arc<Value>>, Option<String>) {
    let memo = MEMO.get_or_init(Default::default);
    let sig = match stat_sig(path) {
        Ok(sig) => sig,
        Err(_) => {
            memo.lock().unwrap_or_else(|e| e.into_inner()).entries.remove(path);
            let (doc, why, _) = read_measured(path);
            return (doc.map(Arc::new), why);
        }
    };
    let kept = {
        let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.clock.wrapping_add(1);
        guard.clock = tick;
        guard
            .entries
            .get_mut(path)
            .filter(|(_, (s, was_racy, _))| *s == sig && !*was_racy)
            .map(|(used, (_, _, got))| {
                *used = tick;
                got.clone()
            })
    };
    if let Some(got) = kept {
        return got;
    }
    let (doc, why, len) = read_measured(path);
    let got = (doc.map(Arc::new), why);
    // A body over the fixed byte budget is read again, never kept: the cache holds what a resident can afford.
    let keep = got.0.is_some()
        && got.1.is_none()
        && stat_sig(path).ok() == Some(sig)
        && len <= READ_ONCE_BUDGET_DEFAULT as u64;
    let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
    if keep {
        let tick = guard.clock.wrapping_add(1);
        guard.clock = tick;
        if guard.entries.len() >= SETTINGS_MEMO_MAX && !guard.entries.contains_key(path) {
            let drop_n = (SETTINGS_MEMO_MAX / 4).max(1);
            let mut by_age: Vec<(u64, PathBuf)> =
                guard.entries.iter().map(|(k, (u, _))| (*u, k.clone())).collect();
            by_age.sort_unstable_by_key(|(u, _)| *u);
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                guard.entries.remove(&old_key);
            }
        }
        guard
            .entries
            .insert(path.to_path_buf(), (tick, (sig, is_racy(&sig), got.clone())));
    } else {
        guard.entries.remove(path);
    }
    got
}

/// Seed `MEMO` immediately after a resident atomic replace (`replace_atomic`) to `path` while the writer holds the settings lock.
pub(crate) fn seed_own_write(path: &Path, doc: Value, len: u64) {
    let memo = MEMO.get_or_init(Default::default);
    let keep = stat_sig(path)
        .ok()
        .filter(|sig| sig.2 == len && len <= READ_ONCE_BUDGET_DEFAULT as u64);
    let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(sig) = keep {
        let tick = guard.clock.wrapping_add(1);
        guard.clock = tick;
        if guard.entries.len() >= SETTINGS_MEMO_MAX && !guard.entries.contains_key(path) {
            let drop_n = (SETTINGS_MEMO_MAX / 4).max(1);
            let mut by_age: Vec<(u64, PathBuf)> =
                guard.entries.iter().map(|(k, (u, _))| (*u, k.clone())).collect();
            by_age.sort_unstable_by_key(|(u, _)| *u);
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                guard.entries.remove(&old_key);
            }
        }
        guard
            .entries
            .insert(path.to_path_buf(), (tick, (sig, false, (Some(Arc::new(doc)), None))));
    } else {
        guard.entries.remove(path);
    }
}

/// Drop any cached `MEMO` entry for `path` (e.g. after a raw-byte rollback).
pub(crate) fn invalidate_memo(path: &Path) {
    if let Some(memo) = MEMO.get() {
        memo.lock().unwrap_or_else(|e| e.into_inner()).entries.remove(path);
    }
}

pub fn read_file_fresh(path: &Path) -> (Option<Value>, Option<String>) {
    let (doc, why, _) = read_measured(path);
    (doc, why)
}

/// own-stamp: a signature of dev, ino and both times for the settings' own record
pub fn stat_sig(path: &Path) -> Result<StatSig, std::io::Error> {
    let md = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((
            md.dev(),
            md.ino(),
            md.size(),
            md.mtime(),
            md.mtime_nsec(),
            md.ctime(),
            md.ctime_nsec(),
        ))
    }
    #[cfg(not(unix))]
    {
        Ok((0, 0, md.len(), 0, 0, 0, 0))
    }
}

pub fn is_racy(sig: &StatSig) -> bool {
    let changed = (sig.3 as f64 + sig.4 as f64 / 1e9).max(sig.5 as f64 + sig.6 as f64 / 1e9);
    let wall = Product::now_secs();
    wall - changed < crate::store_jit::RACY_S
}

impl PreloadedLayers<'_> {
    /// Why the host's own settings did not read, None when they did.
    pub(super) fn unread(&self) -> Option<&str> { self.own_unread.as_deref() }
}

pub(super) struct PreloadedLayers<'a> {
    project: Option<(&'a str, Option<Arc<Value>>)>,
    own: Option<Arc<Value>>,
    own_unread: Option<String>,
    other: Option<Arc<Value>>,
    culture: Option<(String, Option<Arc<Value>>)>,
}

pub fn check_project_name(project: &str) -> Option<String> {
    if project.is_empty()
        || project == "."
        || project == ".."
        || project.contains(['/', '\\', '\0'])
    {
        return Some(format!(
            "project {} must be a plain project name",
            val::repr_py(&Value::Str(project.to_string()))
        ));
    }
    None
}

#[cfg(test)]
mod ledger_stream_tooth {
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-store-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_settings_ledger_reads_a_line_at_a_time() {
        let d = dir();
        let product = Product::fleet(&d, None, Catalog::shipped_fleet());
        tooth_ledger(&product.changes_path(), &line()).unwrap();
        let (got, held) = peak(|| product.history_lines(Some("tooth.key"), None));
        assert!(!got.iter().any(|l| l.contains("tooth.key by")), "no line is a row: {got:?}");
        assert!(held < TOOTH_PEAK_MAX, "history_lines held {held} bytes over a 64 MiB ledger");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn audit16_project_override_path_rejects_traversal() {
        let d = std::env::temp_dir().join(format!("g5products-trav-{}", std::process::id()));
        let product = Product::fab(&d, None, Catalog::shipped_fab());
        assert!(product.project_override_path("../escaped").is_none());
        assert!(product.project_override_path("..").is_none());
        assert!(product.project_override_path("a/b").is_none());
        assert!(product.project_override_path("bad\0name").is_none());
    }

    #[test]
    fn audit16_record_refusal_once_refuses_symlink() {
        let d = std::env::temp_dir().join(format!("g5products-refuse-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let global = d.join("_global");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let victim = d.join("victim.txt");
        std::fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, global.join(".state").join(REFUSED_LEDGER)).unwrap();

        let product = Product::fleet(&global, None, Catalog::shipped_fleet());
        product.record_refusal_once("audit16.symlink.key", &Value::Int("1".into()), "bad");
        let after = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(after, "keep\n", "record_refusal_once must never append through symlink");
    }

    #[test]
    fn racy_lookup_reads_settings_json_once_not_twice_for_culture_dir() {
        let d = std::env::temp_dir().join(format!("g5products-racy-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let pad = "a".repeat(8192);
        let body = val::dumps_compact(&val::map(vec![
            ("console.port", Value::Int("0".into())),
            ("unused.pad", Value::Str(pad)),
        ]));
        let len = body.len() as u64;
        std::fs::write(d.join(CONFIG), &body).unwrap();
        let product = Product::fleet(&d, None, Catalog::shipped_fleet());
        let before = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let got = product.lookup("bones.poll_s", None);
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(before);
        let _ = std::fs::remove_dir_all(&d);
        assert!(got.is_some(), "bones.poll_s must resolve to default");
        assert!(
            delta < len * 2,
            "single lookup over fresh racy settings.json ({len} B) read {delta} B; resolve_culture_dir must reuse own_doc instead of re-reading settings.json"
        );
    }
}

#[cfg(test)]
mod culture_names {
    use super::*;

    fn tree(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("g5products-culture-names-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn every_dir_the_resolver_would_answer_is_named_and_nothing_else() {
        let d = tree("all");
        let release = d.join("release");
        let global = d.join("_global");
        for dir in [
            release.join("culture").join("plain"),
            release.join("culture").join("arc"),
            release.join("contrib").join("cultures").join("arc"),
            release.join("contrib").join("cultures").join("night-shift"),
            // A culture this host installed under the fleet home's `cultures/`, likewise in no hand list.
            global.join("cultures").join("installed-culture"),
            // `plain` in contrib resolves nothing — the resolver never looks there for it — so it lists none
            // of its own; the `culture/plain` dir above is what names it.
            release.join("contrib").join("cultures").join("plain"),
            // A name the catalog grammar refuses, and a plain file, are not cultures.
            release.join("contrib").join("cultures").join("Not A Culture!"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
        }
        std::fs::write(release.join("contrib").join("cultures").join("a-file"), "not a dir").unwrap();

        let names = culture_names(Some(&global), Some(&release));
        assert_eq!(
            names,
            vec!["arc".to_owned(), "installed-culture".to_owned(), "night-shift".to_owned(), "plain".to_owned()],
            "the release's culture/, the home's cultures/ and the release's contrib/cultures/, deduplicated"
        );
        // The same name standing in two bases is ONE culture.
        assert_eq!(names.iter().filter(|n| *n == "arc").count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn plain_in_contrib_alone_names_no_plain_and_no_global_skips_the_home_layer() {
        let d = tree("plain");
        let release = d.join("release");
        std::fs::create_dir_all(release.join("contrib").join("cultures").join("plain")).unwrap();
        // No `culture/plain`, no home layer asked: contrib's `plain` resolves nothing, so nothing is named.
        assert!(culture_names(None, Some(&release)).is_empty());
        // With the home layer asked and it carrying `plain`, the name resolves from there.
        let global = d.join("_global");
        std::fs::create_dir_all(global.join("cultures").join("plain")).unwrap();
        assert_eq!(culture_names(Some(&global), Some(&release)), vec!["plain".to_owned()]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
