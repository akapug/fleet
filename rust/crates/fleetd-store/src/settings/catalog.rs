
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use fleetd_infra::settings_spec::{self, Product as SpecProduct, SettingSpec};

use super::hostbinding;
use super::val::{self, Value};
use super::wordgrammar;

/// The shipped Fleet catalog's text.
pub fn shipped_fleet_json() -> &'static str {
    fleetd_infra::tree_text!(include_str!("shipped_fleet.json"))
}

/// The shipped fab catalog's text.
pub fn shipped_fab_json() -> &'static str {
    fleetd_infra::tree_text!(include_str!("shipped_fab.json"))
}

/// The catalog's types.
pub const TYPES: [&str; 8] = ["int", "number", "bool", "text", "choice", "words", "ranks", "object"];
pub const PROJECT_SCOPE: &str = "project";

/// Loaded settings catalog for one product (`fleet` or `fab`).
#[derive(Clone, Debug)]
pub struct Catalog {
    pub other: Option<String>,
    pub cross_read: Vec<String>,
    pub retired: BTreeMap<String, String>,
    /// Settings a reader asks this door for that another place holds, with where: a project's own config document, a
    /// daemon's policy file. No value of them is read or written here.
    pub read_elsewhere: BTreeMap<String, String>,
    pub keys: BTreeMap<String, Value>,
    pub aliases: BTreeMap<String, String>,
    /// Non-fatal `entry_error` warnings observed at load time (writes to malformed entries are still refused).
    pub entry_warnings: Vec<String>,
}

impl Catalog {
    pub(crate) fn cached_fleet() -> &'static Arc<Self> {
        static CACHE: OnceLock<Arc<Catalog>> = OnceLock::new();
        CACHE.get_or_init(|| {
            let mut cat = Self::from_json_str(shipped_fleet_json()).expect("shipped fleet catalog is valid JSON");
            cat.merge_specs(&settings_spec::shipped_specs(SpecProduct::Fleet))
                .expect("shipped fleet SettingSpecs match shipped_fleet.json");
            Arc::new(cat)
        })
    }

    pub(crate) fn cached_fab() -> &'static Arc<Self> {
        static CACHE: OnceLock<Arc<Catalog>> = OnceLock::new();
        CACHE.get_or_init(|| {
            let mut cat = Self::from_json_str(shipped_fab_json()).expect("shipped fab catalog is valid JSON");
            cat.merge_specs(&settings_spec::shipped_specs(SpecProduct::Fab))
                .expect("shipped fab SettingSpecs match shipped_fab.json");
            Arc::new(cat)
        })
    }

    pub fn shipped_fleet() -> Self {
        Catalog::clone(Self::cached_fleet())
    }

    /// The cached shipped fleet catalog as a shared handle: a caller that looks up a few keys per request shares the
    /// one parse instead of deep-cloning its entries (~3.15 MiB) on each call.
    pub fn shipped_fleet_arc() -> Arc<Self> {
        Arc::clone(Self::cached_fleet())
    }

    pub fn shipped_fab() -> Self {
        Catalog::clone(Self::cached_fab())
    }

    /// The cached shipped fab catalog as a shared handle, sharing the one parse instead of deep-cloning on each call.
    pub fn shipped_fab_arc() -> Arc<Self> {
        Arc::clone(Self::cached_fab())
    }

    /// Cached shipped fleet and fab catalogs with `cross_read` merged once per process.
    pub fn shipped_merged_arcs() -> (Arc<Self>, Arc<Self>) {
        static CACHE: OnceLock<(Arc<Catalog>, Arc<Catalog>)> = OnceLock::new();
        let (fleet, fab) = CACHE.get_or_init(|| {
            let mut fleet_cat = Self::shipped_fleet();
            let mut fab_cat = Self::shipped_fab();
            fleet_cat.merge_cross_read(&fab_cat);
            fab_cat.merge_cross_read(&fleet_cat);
            (Arc::new(fleet_cat), Arc::new(fab_cat))
        });
        (Arc::clone(fleet), Arc::clone(fab))
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let doc = val::loads_strict(raw)?;
        if val::as_map(&doc).is_none() {
            return Err("catalog root must be a JSON object".to_string());
        }
        let other = doc.get("other").and_then(Value::as_str).map(str::to_string);
        let cross_read = doc
            .get("cross_read")
            .and_then(val::as_list)
            .map(|xs| {
                xs.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let texts = |table: &str| -> BTreeMap<String, String> {
            let rows = doc.get(table).and_then(val::as_map).into_iter().flatten();
            rows.filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()
        };
        let (retired, read_elsewhere) = (texts("retired"), texts("read_elsewhere"));
        let mut keys = BTreeMap::new();
        let mut aliases = BTreeMap::new();
        let mut entry_warnings = Vec::new();
        // The keys move out of the document: they are nearly all of it.
        let Value::Object(members) = doc else { unreachable!("an object, asked above") };
        if let Some((_, Value::Object(entries))) = members.into_iter().find(|(name, _)| name == "keys") {
            for (k, v) in entries {
                if let Some(why) = entry_error(&k, &v) {
                    eprintln!("fleetd-store: catalog entry warning: {why}");
                    entry_warnings.push(why);
                }
                register_was(&k, &v, &mut aliases);
                keys.insert(k, v);
            }
        }
        Ok(Self {
            other,
            cross_read,
            retired,
            read_elsewhere,
            keys,
            aliases,
            entry_warnings,
        })
    }

    pub fn merge_from(&mut self, extra: &Catalog) {
        for (k, v) in &extra.keys {
            if let Some(why) = entry_error(k, v) {
                eprintln!("fleetd-store: catalog entry warning: {why}");
                self.entry_warnings.push(why);
            }
            for old in extra.aliases.iter().filter(|(_, canon)| *canon == k).map(|(old, _)| old.clone()) {
                self.aliases.insert(old, k.clone());
            }
            self.keys.insert(k.clone(), v.clone());
        }
        for (k, v) in &extra.retired {
            self.retired.insert(k.clone(), v.clone());
        }
        for (k, v) in &extra.read_elsewhere {
            self.read_elsewhere.insert(k.clone(), v.clone());
        }
        self.cross_read.extend(extra.cross_read.iter().cloned());
    }

    /// Build a catalog directly from declarative `SettingSpec`s; refuses duplicate or conflicting specs.
    pub fn from_specs(specs: &[&'static SettingSpec]) -> Result<Self, String> {
        settings_spec::validate_specs(specs).map_err(|errs| errs.join("; "))?;
        let mut out = Self::from_json_str("{}")?;
        for &spec in specs {
            let new_entry = val::from_serde(&spec.to_catalog_entry());
            if let Some(why) = entry_error(spec.key, &new_entry) {
                return Err(why);
            }
            register_was(spec.key, &new_entry, &mut out.aliases);
            out.keys.insert(spec.key.to_owned(), new_entry);
        }
        Ok(out)
    }

    /// Fold declarative `SettingSpec`s into this catalog. Refuses any duplicate spec or any key whose
    /// type, default, bounds, or choices disagree with an entry already present (never chooses silently).
    pub fn merge_specs(&mut self, specs: &[&'static SettingSpec]) -> Result<(), String> {
        let extra = Self::from_specs(specs)?;
        for (key, new_entry) in extra.keys {
            if let Some(existing) = self.keys.get_mut(&key) {
                for field in ["type", "default", "min", "max", "choices"] {
                    let old_v = existing.get(field).map(val::to_serde);
                    let new_v = new_entry.get(field).map(val::to_serde);
                    let same = match (&old_v, &new_v) {
                        (None, None) => true,
                        (Some(a), Some(b)) => fleetd_infra::settings_until::same_value(a, b),
                        _ => false,
                    };
                    if !same {
                        return Err(format!(
                            "{key}: SettingSpec conflicts with catalog entry on {field} ({old_v:?} vs {new_v:?})"
                        ));
                    }
                }
                if new_entry.get("reads").and_then(Value::as_str) == Some("start") {
                    if let Value::Object(pairs) = existing {
                        if !pairs.iter().any(|(k, _)| k == "reads") {
                            pairs.push(("reads".to_owned(), Value::Str("start".to_owned())));
                        }
                    }
                }
                if let Some(fp) = new_entry.get("fabd_policy").and_then(Value::as_str) {
                    if let Value::Object(pairs) = existing {
                        if !pairs.iter().any(|(k, _)| k == "fabd_policy") {
                            pairs.push(("fabd_policy".to_owned(), Value::Str(fp.to_owned())));
                        }
                    }
                }
                register_was(&key, &new_entry, &mut self.aliases);
                continue;
            }
            register_was(&key, &new_entry, &mut self.aliases);
            self.keys.insert(key, new_entry);
        }
        Ok(())
    }

    /// The keys a `defaults.d` directory declares: every `*.json` file in sorted filename order, each read as a
    /// regular file (a symlink is refused, never followed) and folded in under its own file name.
    pub fn from_dir(dir: &Path) -> Result<Self, String> {
        let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut files: Vec<std::path::PathBuf> = rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        files.sort();
        let mut out = Self::from_json_str("{}").expect("an empty catalog loads");
        for path in files {
            let bytes = fleetd_infra::fs::read_regular(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let raw = String::from_utf8(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            out.merge_from(&Self::from_json_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?);
        }
        Ok(out)
    }

    /// Non-fatal `entry_error` warnings observed while loading this catalog.
    pub fn entry_warnings(&self) -> &[String] {
        &self.entry_warnings
    }

    pub fn merge_cross_read(&mut self, other_cat: &Catalog) {
        for key in &self.cross_read {
            if !self.keys.contains_key(key) {
                if let Some(entry) = other_cat.keys.get(key) {
                    register_was(key, entry, &mut self.aliases);
                    self.keys.insert(key.clone(), entry.clone());
                }
            }
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.keys.contains_key(key)
    }

    pub fn entry(&self, key: &str) -> Option<&Value> {
        self.keys.get(key)
    }

    pub fn resolve_key<'a>(&'a self, key: &'a str) -> Option<&'a str> {
        if self.keys.contains_key(key) {
            return Some(key);
        }
        self.aliases.get(key).map(String::as_str)
    }

    pub fn retired_why(&self, key: &str) -> Option<&str> {
        self.retired.get(key).map(String::as_str)
    }

    /// Whether the first word of `key` begins a setting of this catalog, live or retired: `hub_cost` does, a typed `no` does not.
    pub(super) fn family_known(&self, key: &str) -> bool {
        key.split_once('.').is_some_and(|(family, _)| {
            self.keys.keys().chain(self.retired.keys()).any(|k| k.split_once('.').is_some_and(|(f, _)| f == family))
        })
    }

    /// Why this door has no value of `key`: the place that does, else what retired it.
    pub fn absent_why(&self, key: &str) -> Option<String> {
        match self.read_elsewhere.get(key) {
            Some(place) => Some(format!("not read here: {place}")),
            None => self.retired_why(key).map(|why| format!("retired: {why}")),
        }
    }

    pub fn default_of(&self, key: &str) -> Option<&Value> {
        self.keys.get(key).and_then(|e| e.get("default"))
    }

    /// How fabd reads a key of which it is the one reader: `live` at each use, or `start` as it starts (catalog
    /// `fabd_reads`). It takes such a key from its own settings (config.set over its policy file) and never reads this
    /// host's override. None: the key is read here.
    pub fn fabd_reads(&self, key: &str) -> Option<&str> {
        self.entry(key).and_then(|e| e.get("fabd_reads")).and_then(Value::as_str)
    }

    /// How fabd reads any key whose live value can live in `fabd.json`: either `fabd_reads` (fabd-only) or
    /// `fabd_policy` (`fabd.json` overlaid by `_global/settings.json`). `fab settings get` and `fab settings explain`
    /// route every such key to `fabd`'s single `config.get` resolver.
    pub fn fabd_policy_reads(&self, key: &str) -> Option<&str> {
        self.fabd_reads(key)
            .or_else(|| self.entry(key).and_then(|e| e.get("fabd_policy")).and_then(Value::as_str))
    }

    /// True when the key is read once at process start (`reads: "start"` or `fabd_reads: "start"`).
    pub fn read_at_start(&self, key: &str) -> bool {
        self.entry(key).is_some_and(|e| {
            e.get("reads").and_then(Value::as_str) == Some("start")
                || e.get("fabd_reads").and_then(Value::as_str) == Some("start")
        })
    }

    pub fn is_cross_read(&self, key: &str) -> bool {
        self.cross_read.iter().any(|k| k == key)
    }

    pub fn is_project_scoped(&self, key: &str) -> bool {
        self.entry(key)
            .and_then(|e| e.get("scope"))
            .and_then(Value::as_str)
            == Some(PROJECT_SCOPE)
    }

    pub fn authority_of(&self, key: &str) -> Option<&Value> {
        self.entry(key)
            .and_then(|e| e.get("authority"))
            .filter(|a| matches!(a, Value::Object(_)))
    }

    pub fn all_key_names(&self) -> Vec<String> {
        self.keys.keys().cloned().collect()
    }
}

fn register_was(key: &str, entry: &Value, aliases: &mut BTreeMap<String, String>) {
    match entry.get("was") {
        Some(Value::Str(old)) => {
            aliases.insert(old.clone(), key.to_string());
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(old) = item.as_str() {
                    aliases.insert(old.to_string(), key.to_string());
                }
            }
        }
        _ => {}
    }
}

/// Canonical dotted settings key: `[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+`.
pub fn key_shape_ok(key: &str) -> bool {
    let mut parts = key.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let segment = |s: &str| {
        let mut cs = s.chars();
        match cs.next() {
            Some(c) if c.is_ascii_lowercase() => {}
            _ => return false,
        }
        cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    if !segment(first) {
        return false;
    }
    let mut rest = 0usize;
    for p in parts {
        if !segment(p) {
            return false;
        }
        rest += 1;
    }
    rest >= 1
}

pub fn selected_culture(raw: Option<&Value>) -> String {
    select_culture_name(raw.and_then(Value::as_str)).to_owned()
}

pub(crate) fn select_culture_name(raw: Option<&str>) -> &str {
    raw.map(str::trim)
        .filter(|name| is_valid_culture_name(name))
        .unwrap_or("plain")
}

pub(crate) fn append_culture_words<T: Clone + PartialEq>(
    default: &[T],
    adds: &[T],
    as_str: impl Fn(&T) -> Option<&str>,
) -> Option<Vec<T>> {
    if adds.is_empty() {
        return None;
    }
    let mut sum = default.to_vec();
    for word in adds {
        if as_str(word)?.trim().is_empty() {
            return None;
        }
        if !sum.contains(word) {
            sum.push(word.clone());
        }
    }
    Some(sum)
}

pub fn is_valid_culture_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub fn entry_error(key: &str, entry: &Value) -> Option<String> {
    if !key_shape_ok(key) {
        return Some(format!("{key} is not a valid dotted settings key"));
    }
    if !matches!(entry, Value::Object(_)) {
        return Some(format!("{key} entry must be an object"));
    }
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    if !TYPES.contains(&kind) {
        return Some(format!("{key} has unknown type {kind:?}"));
    }
    if let Some(flag) = entry.get("culture_adds") {
        match flag {
            Value::Bool(true) if kind != "words" => {
                return Some(format!("{key} culture_adds requires a words entry"));
            }
            Value::Bool(_) => {}
            _ => return Some(format!("{key} culture_adds must be a boolean")),
        }
    }
    if let Some(flag) = entry.get("keyed") {
        match flag {
            Value::Bool(true) => {
                let rows = entry.get("default").and_then(val::as_list).and_then(|xs| {
                    xs.iter().map(|w| w.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()
                });
                if kind != "words" || !rows.is_some_and(|r| keyed_rows(&r)) {
                    return Some(format!("{key} keyed marks a words list of `<word>=<value>` rows, each word named once"));
                }
            }
            Value::Bool(false) => {}
            _ => return Some(format!("{key} keyed must be a boolean")),
        }
    }
    if let Some(auth) = entry.get("authority") {
        let Some(pairs) = val::as_map(auth) else {
            return Some(format!("{key} authority must be an object"));
        };
        if pairs.len() == 1
            && pairs[0].0 == "steers_nothing"
            && !pairs[0].1.as_str().is_some_and(|s| !s.trim().is_empty())
        {
            return Some(format!("{key} authority.steers_nothing must say why, in words"));
        }
    }
    if entry.get("fabd_reads").is_some_and(|r| !matches!(r.as_str(), Some("live" | "start"))) {
        return Some(format!("{key} fabd_reads must be live or start"));
    }
    if entry.get("fabd_policy").is_some_and(|r| !matches!(r.as_str(), Some("live" | "start"))) {
        return Some(format!("{key} fabd_policy must be live or start"));
    }
    if entry.get("reads").is_some_and(|r| !matches!(r.as_str(), Some("live" | "start"))) {
        return Some(format!("{key} reads must be live or start"));
    }
    let Some(default) = entry.get("default") else {
        return Some(format!("{key} is missing default"));
    };
    if let Some(why) = value_error(key, default, entry, None) {
        return Some(format!("{key} default invalid: {why}"));
    }
    if let Some(why) = hostbinding::entry_error(key, entry).or_else(|| super::choices::entry_error(key, entry)) {
        return Some(why);
    }
    if let Some(wg) = entry.get("word_grammar") {
        if kind != "words" {
            return Some(format!("{key} word_grammar is allowed on words entries only"));
        }
        let ok = wg
            .as_str()
            .is_some_and(|g| wordgrammar::GRAMMARS.contains(&g));
        if !ok {
            return Some(format!(
                "{key} word_grammar must be one of {}",
                wordgrammar::GRAMMARS.join(", ")
            ));
        }
    }
    None
}

pub(crate) fn keyed_rows(words: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    words.iter().all(|w| {
        w.split_once('=')
            .is_some_and(|(n, _)| !n.trim().is_empty() && seen.insert(n.trim().to_string()))
    })
}

pub(crate) use fleetd_infra::settings_keyed::merge_words as keyed_merge_words;

/// Parse a list-delta override `{"add": [...], "drop": [...]}` in PyJson form: an object holding at least one of
/// `"add"` / `"drop"`, no other keys, and each present value an array of non-empty strings.
pub(crate) fn delta_parts(raw: &Value) -> Option<(Vec<String>, Vec<String>)> {
    let pairs = val::as_map(raw)?;
    if pairs.is_empty() || pairs.iter().any(|(k, _)| !matches!(k.as_str(), "add" | "drop")) {
        return None;
    }
    let list = |want: &str| -> Option<Vec<String>> {
        match raw.get(want) {
            None => Some(Vec::new()),
            Some(v) => val::as_list(v)?
                .iter()
                .map(|item| item.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string))
                .collect(),
        }
    };
    Some((list("add")?, list("drop")?))
}

/// Build the canonical PyJson list-delta override `{"add": [...], "drop": [...]}`.
pub(crate) fn make_delta(add: Vec<String>, drop: Vec<String>) -> Value {
    val::map(vec![
        ("add", Value::Array(add.into_iter().map(Value::Str).collect())),
        ("drop", Value::Array(drop.into_iter().map(Value::Str).collect())),
    ])
}

/// Resolve a `words` override (either a `{"add": [...], "drop": [...]}` list delta or `keyed: true` rows) over
/// `base`. Returns `Some((resolved, kind_tag))` where `kind_tag` is `"delta"` or `"word"`, else `None`.
pub(crate) fn resolve_words_override(entry: &Value, base: &Value, over: &Value) -> Option<(Value, &'static str)> {
    if entry.get("type").and_then(Value::as_str) != Some("words") {
        return None;
    }
    if let Some((add, drop)) = delta_parts(over) {
        let base_words: Vec<String> = val::as_list(base)?
            .iter()
            .map(|w| w.as_str().map(str::to_string))
            .collect::<Option<_>>()?;
        let merged = fleetd_infra::settings_keyed::apply_delta(&base_words, &add, &drop);
        return Some((Value::Array(merged.into_iter().map(Value::Str).collect()), "delta"));
    }
    keyed_merge(entry, base, over).map(|v| (v, "word"))
}

pub(crate) fn keyed_merge(entry: &Value, base: &Value, over: &Value) -> Option<Value> {
    if entry.get("keyed") != Some(&Value::Bool(true)) { return None; }
    let strs = |v: &Value| val::as_list(v)?.iter().map(|w| w.as_str().map(str::to_string)).collect::<Option<Vec<_>>>();
    let merged = if entry.get("word_grammar").and_then(Value::as_str) == Some("role_traits") {
        fleetd_infra::role_traits::merge_rows(&strs(base)?, &strs(over)?)
    } else {
        keyed_merge_words(&strs(base)?, &strs(over)?)
    };
    Some(Value::Array(merged.into_iter().map(Value::Str).collect()))
}

pub fn value_error(
    key: &str,
    value: &Value,
    entry: &Value,
    state_root: Option<&Path>,
) -> Option<String> {
    if let Some(why) = type_error(key, value, entry) {
        return Some(why);
    }
    if entry.get("under_state_root").and_then(val::as_bool) == Some(true) {
        if let (Value::Str(s), Some(root)) = (value, state_root) {
            return under_root(key, s, root);
        }
    }
    None
}

pub fn write_error(key: &str, value: &Value, entry: &Value) -> Option<String> {
    write_error_against(key, None, value, entry)
}

pub fn write_error_against(
    key: &str,
    current: Option<&Value>,
    value: &Value,
    entry: &Value,
) -> Option<String> {
    if key == super::guest_rights::KEY {
        if let Some(why) = super::guest_rights::write_error(value) {
            return Some(why);
        }
    }
    if key == super::rungs::RUNGS_KEY {
        if let Value::Array(items) = value {
            let standing: Vec<&str> = current
                .and_then(val::as_list)
                .map(|xs| xs.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let added = items
                .iter()
                .filter_map(Value::as_str)
                .filter(|w| !standing.contains(w));
            let missing = super::rungs::unknown_rungs(added);
            if !missing.is_empty() {
                return Some(format!(
                    "{key} names rung(s) without a rule file: {} (every rung must have a rule in rules/files.txt)",
                    missing.join(", ")
                ));
            }
        }
    }
    if entry.get("full_sha").is_some() {
        if let Value::Str(text) = value {
            if !text.is_empty() && !fleetd_infra::crypto::is_lower_hex(text, 40) {
                let or_empty = if entry.get("empty_ok").and_then(val::as_bool) == Some(true) {
                    " or empty"
                } else {
                    ""
                };
                let shown = {
                    let t = text.trim();
                    if t.is_empty() {
                        "<commit>"
                    } else {
                        t
                    }
                };
                return Some(format!(
                    "{key} must be a full 40-hex lowercase commit sha{or_empty}, not {}: write `git rev-parse {}` instead",
                    val::repr_py(value),
                    shown
                ));
            }
        }
    }
    None
}

fn type_error(key: &str, value: &Value, entry: &Value) -> Option<String> {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "int" | "number" => {
            if kind == "int" && !val::is_exact_int(value) {
                return Some(format!(
                    "{key} must be a whole number, not {}",
                    val::repr_py(value)
                ));
            }
            bounds_error(key, value, entry)
        }
        "bool" => match value {
            Value::Bool(_) => None,
            _ => Some(format!(
                "{key} must be true or false, not {}",
                val::repr_py(value)
            )),
        },
        "text" => match value {
            Value::Str(s) => {
                let empty_ok = entry.get("empty_ok").and_then(val::as_bool) == Some(true)
                    || entry
                        .get("default")
                        .and_then(Value::as_str)
                        .is_some_and(str::is_empty);
                if s.trim().is_empty() && !empty_ok {
                    Some(format!("{key} must be non-empty text"))
                } else {
                    None
                }
            }
            _ => Some(format!("{key} must be text, not {}", val::repr_py(value))),
        },
        "choice" => {
            let choices: Vec<&str> = entry
                .get("choices")
                .and_then(val::as_list)
                .map(|xs| xs.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            match value {
                Value::Str(s) if choices.contains(&s.as_str()) => None,
                _ => Some(format!(
                    "{key} must be one of {}, not {}",
                    choices.join(", "),
                    val::repr_py(value)
                )),
            }
        }
        "words" => {
            let Some(items) = val::as_list(value) else {
                return Some(format!(
                    "{key} must be a list of non-empty words, not {}",
                    val::repr_py(value)
                ));
            };
            if items.is_empty() && !empty_ok(entry) {
                return Some(format!("{key} must be a non-empty list of words"));
            }
            for item in items {
                match item {
                    Value::Str(s) if !s.trim().is_empty() => {}
                    _ => {
                        return Some(format!(
                            "{key} words must be non-empty strings, not {}",
                            val::repr_py(item)
                        ))
                    }
                }
            }
            None
        }
        "ranks" => {
            let Some(pairs) = val::as_map(value) else {
                return Some(format!(
                    "{key} must be a map of name -> rank, not {}",
                    val::repr_py(value)
                ));
            };
            let mut seen = BTreeSet::new();
            for (k, v) in pairs {
                if k.trim().is_empty() || !seen.insert(k.as_str()) {
                    return Some(format!("{key} rank name {} is invalid", val::repr_py(&Value::Str(k.clone()))));
                }
                if !val::is_exact_int(v) || val::as_i64(v).is_some_and(|n| n < 0) {
                    return Some(format!(
                        "{key} rank for {k} must be a whole number >= 0, not {}",
                        val::repr_py(v)
                    ));
                }
            }
            None
        }
        "object" => {
            let words: Vec<&str> = entry.get("choices").and_then(val::as_list).map(|xs| xs.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let holds = words.join("|");
            let Some(pairs) = val::as_map(value) else {
                return Some(format!(
                    "{key} must be a map of name -> {holds}, not {}",
                    val::repr_py(value)
                ));
            };
            if pairs.is_empty() && !empty_ok(entry) {
                return Some(format!("{key} must be a non-empty map of name -> {holds}"));
            }
            let mut seen = BTreeSet::new();
            for (k, v) in pairs {
                if k.trim().is_empty() || !seen.insert(k.as_str()) {
                    return Some(format!("{key} name {} is invalid", val::repr_py(&Value::Str(k.clone()))));
                }
                if !v.as_str().is_some_and(|w| words.contains(&w)) {
                    return Some(format!("{key} {k} must be one of {}, not {}", words.join(", "), val::repr_py(v)));
                }
            }
            None
        }
        _ => Some(format!("{key} has unknown type {kind:?}")),
    }
}

/// Whether an entry takes an empty value: its own `empty_ok`, or a default that already ships empty.
fn empty_ok(entry: &Value) -> bool {
    entry.get("empty_ok").and_then(val::as_bool) == Some(true)
        || match entry.get("default") {
            Some(Value::Array(xs)) => xs.is_empty(),
            Some(Value::Object(ps)) => ps.is_empty(),
            _ => false,
        }
}

/// A number inside the entry's `min` and `max`, the one law `int`, `number` and every value of an `object` share.
fn bounds_error(key: &str, value: &Value, entry: &Value) -> Option<String> {
    let Some(got) = val::as_f64(value) else {
        return Some(format!("{key} must be a finite number, not {}", val::repr_py(value)));
    };
    if let Some(min_v) = entry.get("min") {
        if let Some(floor) = val::as_f64(min_v) {
            if got < floor {
                return Some(format!("{key} {} is under its floor of {}", val::repr_py(value), val::repr_py(min_v)));
            }
        }
    }
    if let Some(max_v) = entry.get("max").filter(|m| !matches!(m, Value::Null)) {
        if let Some(ceil) = val::as_f64(max_v) {
            if got > ceil {
                return Some(format!("{key} {} is over its ceiling of {}", val::repr_py(value), val::repr_py(max_v)));
            }
        }
    }
    None
}

fn under_root(key: &str, raw: &str, root: &Path) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        if !p.starts_with(root) {
            return Some(format!(
                "{key} path {} leaves state root {}",
                val::repr_py(&Value::Str(raw.to_string())),
                root.display()
            ));
        }
        return None;
    }
    for comp in p.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Some(format!(
                "{key} path {} leaves state root {}",
                val::repr_py(&Value::Str(raw.to_string())),
                root.display()
            ));
        }
    }
    None
}

#[cfg(test)]
mod shared_catalog_tests {
    use super::*;

    /// The shared handle is the one cached parse, never a deep clone of its 3,400-odd entries: two handles are the
    /// same allocation, and the catalog it answers from is the shipped fleet one.
    #[test]
    fn the_shared_shipped_fleet_handle_is_the_one_cached_parse_not_a_clone() {
        let one = Catalog::shipped_fleet_arc();
        let two = Catalog::shipped_fleet_arc();
        assert!(Arc::ptr_eq(&one, &two), "each call deep-cloned the shipped catalog");
        assert_eq!(one.keys.len(), Catalog::shipped_fleet().keys.len());
    }
}
