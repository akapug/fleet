//! Gen3 `fleetd/settings_catalog.py` (including hotfix `f4fe9b7af135`, `dcb6876f`, `93d1cc8709af`, `584a87fd669d`):
//! shipped fleet & fab catalogs, catalog entry law, 7-type value law, `full_sha` write law,
//! `retired` reasons, `was` aliases, `cross_read` keys, and the one `fleet.culture` selector rule.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::hostbinding;
use super::val::{self, Value};
use super::wordgrammar;

pub const SHIPPED_FLEET_JSON: &str = include_str!("shipped_fleet.json");
pub const SHIPPED_FAB_JSON: &str = include_str!("shipped_fab.json");

pub const TYPES: [&str; 7] = ["int", "number", "bool", "text", "choice", "words", "ranks"];
pub const PROJECT_SCOPE: &str = "project";

/// Loaded settings catalog for one product (`fleet` or `fab`).
#[derive(Clone, Debug)]
pub struct Catalog {
    pub other: Option<String>,
    pub cross_read: Vec<String>,
    pub retired: BTreeMap<String, String>,
    pub keys: BTreeMap<String, Value>,
    pub aliases: BTreeMap<String, String>,
}

impl Catalog {
    pub(crate) fn cached_fleet() -> &'static Arc<Self> {
        static CACHE: OnceLock<Arc<Catalog>> = OnceLock::new();
        CACHE.get_or_init(|| {
            Arc::new(Self::from_json_str(SHIPPED_FLEET_JSON).expect("shipped fleet catalog is valid JSON"))
        })
    }

    pub(crate) fn cached_fab() -> &'static Arc<Self> {
        static CACHE: OnceLock<Arc<Catalog>> = OnceLock::new();
        CACHE.get_or_init(|| {
            Arc::new(Self::from_json_str(SHIPPED_FAB_JSON).expect("shipped fab catalog is valid JSON"))
        })
    }

    pub fn shipped_fleet() -> Self {
        Catalog::clone(Self::cached_fleet())
    }

    pub fn shipped_fab() -> Self {
        Catalog::clone(Self::cached_fab())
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
        let Some(pairs) = val::as_map(&doc) else {
            return Err("catalog root must be a JSON object".to_string());
        };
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
        let mut retired = BTreeMap::new();
        if let Some(rmap) = doc.get("retired").and_then(val::as_map) {
            for (k, v) in rmap {
                if let Some(why) = v.as_str() {
                    retired.insert(k.clone(), why.to_string());
                }
            }
        }
        let mut keys = BTreeMap::new();
        let mut aliases = BTreeMap::new();
        if let Some(kmap) = doc.get("keys").and_then(val::as_map) {
            for (k, v) in kmap {
                register_was(k, v, &mut aliases);
                keys.insert(k.clone(), v.clone());
            }
        }
        let _ = pairs;
        Ok(Self {
            other,
            cross_read,
            retired,
            keys,
            aliases,
        })
    }

    /// Merge `cross_read` keys from the sibling catalog into this catalog (matching Gen3 `build_products`).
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

    pub fn default_of(&self, key: &str) -> Option<&Value> {
        self.keys.get(key).and_then(|e| e.get("default"))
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

/// The ONE `fleet.culture` selector rule (Gen3 hotfix `584a87fd669d`):
/// returns the normalized culture directory name (`[a-z0-9][a-z0-9-]*`), falling back to `"plain"`
/// for absent, null, non-string, blank, or non-name spellings.
pub fn selected_culture(raw: Option<&Value>) -> String {
    select_culture_name(raw.and_then(Value::as_str)).to_owned()
}

pub(crate) fn select_culture_name(raw: Option<&str>) -> &str {
    raw.map(str::trim)
        .filter(|name| is_valid_culture_name(name))
        .unwrap_or("plain")
}

/// Gen3 `_culture_adds`: reject the whole input if any added word is invalid;
/// retain the shipped prefix and append previously unseen words in culture order.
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

/// Catalog entry law (`settings_catalog.entry_error`), including `binds_on` (`dcb6876f`)
/// and `word_grammar` (`93d1cc8709af`).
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
    let Some(default) = entry.get("default") else {
        return Some(format!("{key} is missing default"));
    };
    if let Some(why) = value_error(key, default, entry, None) {
        return Some(format!("{key} default invalid: {why}"));
    }
    if let Some(why) = hostbinding::entry_error(key, entry) {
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

/// Gen3 `settings_catalog.keyed_merge` (`f5d8c4ada99c`): merge `<word>=<value>` rows by word.
pub(crate) fn keyed_merge_words(base: &[String], over: &[String]) -> Vec<String> {
    let name_of = |w: &str| w.split_once('=').map(|(n, _)| n.trim().to_string());
    let mut named: BTreeMap<String, &String> = BTreeMap::new();
    for w in over {
        if let Some(n) = name_of(w) { named.insert(n, w); }
    }
    let (mut out, mut done) = (Vec::new(), BTreeSet::new());
    let place = |n: String, out: &mut Vec<String>, done: &mut BTreeSet<String>| {
        if named.get(&n).is_some_and(|r| r.split_once('=').is_some_and(|(_, v)| !v.trim().is_empty())) {
            out.push(named[&n].clone());
        }
        done.insert(n);
    };
    for w in base {
        match name_of(w) {
            Some(n) if named.contains_key(&n) => if !done.contains(&n) { place(n, &mut out, &mut done); },
            _ => out.push(w.clone()),
        }
    }
    for w in over {
        match name_of(w) {
            None => if !out.contains(w) { out.push(w.clone()); },
            Some(n) => if !done.contains(&n) { place(n, &mut out, &mut done); },
        }
    }
    out
}

pub(crate) fn keyed_merge(entry: &Value, base: &Value, over: &Value) -> Option<Value> {
    if entry.get("keyed") != Some(&Value::Bool(true)) { return None; }
    let strs = |v: &Value| val::as_list(v)?.iter().map(|w| w.as_str().map(str::to_string)).collect::<Option<Vec<_>>>();
    Some(Value::Array(keyed_merge_words(&strs(base)?, &strs(over)?).into_iter().map(Value::Str).collect()))
}

/// Gen3 `settings_catalog.value_error(key, value, entry, state_root)`.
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

/// Gen3 `settings_catalog.write_error(key, value, entry)` (`full_sha` check).
pub fn write_error(key: &str, value: &Value, entry: &Value) -> Option<String> {
    if entry.get("full_sha").is_some() {
        if let Value::Str(text) = value {
            if !text.is_empty() && !is_full_sha(text) {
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

fn is_full_sha(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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
            if !val::is_finite_number(value) {
                return Some(format!(
                    "{key} must be a finite number, not {}",
                    val::repr_py(value)
                ));
            }
            let got = val::as_f64(value);
            if let (Some(min_v), Some(got)) = (entry.get("min"), got) {
                if let Some(floor) = val::as_f64(min_v) {
                    if got < floor {
                        return Some(format!(
                            "{key} {} is under its floor of {}",
                            val::repr_py(value),
                            val::repr_py(min_v)
                        ));
                    }
                }
            }
            if let (Some(max_v), Some(got)) = (entry.get("max"), got) {
                if !matches!(max_v, Value::Null) {
                    if let Some(ceil) = val::as_f64(max_v) {
                        if got > ceil {
                            return Some(format!(
                                "{key} {} is over its ceiling of {}",
                                val::repr_py(value),
                                val::repr_py(max_v)
                            ));
                        }
                    }
                }
            }
            None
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
            let empty_ok = entry.get("empty_ok").and_then(val::as_bool) == Some(true)
                || entry
                    .get("default")
                    .and_then(val::as_list)
                    .is_some_and(|xs| xs.is_empty());
            if items.is_empty() && !empty_ok {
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
        _ => Some(format!("{key} has unknown type {kind:?}")),
    }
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
