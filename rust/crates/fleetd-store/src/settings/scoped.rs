
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use fleetd_infra::attribution::py_casefold;
use fleetd_infra::pyjson::PyJson;

use crate::registry_read::Registry;

use super::catalog;
use super::ops::Fold;
use super::products::{self, Product};
use super::timed;
use super::val::{self, Value};

pub const BY_FAMILY: &str = "subagent_cap.by_family";
pub const SCOPED_CAP: &str = "settings.scoped_set";
pub const SCOPED_KEYS: &[&str] = &[BY_FAMILY];
pub const MEMBER_POLICY: &str = "seats.project_member_scoped_settings";

/// Result of looking up one setting key for scoped authorization.
#[derive(Clone, Debug, PartialEq)]
pub enum LookupResult {
    Bare(Value),
    Qualified(Value, String),
    Unavailable,
}

impl LookupResult {
    pub fn unqualified(&self) -> Option<&Value> {
        match self {
            Self::Bare(v) => Some(v),
            Self::Qualified(v, s) => unqualified_value(v, s),
            Self::Unavailable => None,
        }
    }

    /// Value for policy/pair reads: rejects unavailable and refused/unreadable override fallbacks.
    pub fn policy_value(&self) -> Option<&Value> {
        match self {
            Self::Bare(v) => Some(v),
            Self::Qualified(v, s) if !s.starts_with("default (override ") => Some(v),
            _ => None,
        }
    }
}

pub fn unqualified_value<'a>(value: &'a Value, source: &str) -> Option<&'a Value> {
    (source == "default" || source.starts_with("override")).then_some(value)
}

/// Strictly read one fleet setting for scoped authorization, distinguishing genuine absence
/// from an unreadable file, dangling symlink, malformed timed record, or refused override.
pub fn lookup_from_product(fleet: &Product, key: &str) -> LookupResult {
    let Some(canon) = fleet.cat.resolve_key(key) else { return LookupResult::Unavailable };
    let Some(entry) = fleet.cat.entry(canon) else { return LookupResult::Unavailable };
    let default_val = entry.get("default").cloned().unwrap_or(Value::Null);
    let (doc, read_err) = products::read_file_fresh(&fleet.own_path);
    if read_err.is_some() { return LookupResult::Unavailable; }
    let Some(doc) = doc else {
        return match std::fs::symlink_metadata(&fleet.own_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fleet.lookup(canon, None).map_or(LookupResult::Unavailable, |(v, s)| LookupResult::Qualified(v, s)),
            _ => LookupResult::Unavailable,
        };
    };
    let seen = pick_timed(&doc, canon, entry, Product::now_secs());
    if seen.malformed {
        return LookupResult::Qualified(default_val, "default (override refused: malformed timed override)".into());
    }
    if let Some(raw) = seen.value {
        if let Some(why) = catalog::value_error(canon, &raw, entry, Some(&fleet.state_root)) {
            return LookupResult::Qualified(default_val, format!("default (override refused: {why})"));
        }
        return LookupResult::Qualified(raw, seen.until.map_or_else(|| "override".into(), |u| format!("override until {u}")));
    }
    fleet.lookup(canon, None).map_or(LookupResult::Unavailable, |(v, s)| LookupResult::Qualified(v, s))
}

fn pick_timed(doc: &Value, canon: &str, entry: &Value, now: f64) -> timed::TimedView {
    let tv = timed::view(doc, canon, now);
    if tv.value.is_some() || tv.malformed { return tv; }
    let aliases: Vec<&str> = match entry.get("was") {
        Some(Value::Str(s)) => vec![s.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    for old in aliases {
        let alias = timed::view(doc, old, now);
        if alias.value.is_some() || alias.malformed { return alias; }
    }
    tv
}

/// One validated authored team member (`projectstate.team`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamMember {
    pub seat: String,
    pub family: String,
    pub role: String,
}

pub fn word_name(word: &str) -> Option<&str> {
    word.split_once('=').and_then(|(head, _)| (!head.is_empty()).then_some(head))
}

pub fn drop_word(standing: &Value, drop_name: &str, default_words: &[Value]) -> Value {
    let want = py_casefold(drop_name);
    let kept: Vec<Value> = val::as_list(standing).unwrap_or(&[]).iter()
        .filter(|item| word_name(&val::str_py(item)).is_none_or(|h| py_casefold(h) != want))
        .cloned().collect();
    Value::Array(if kept.is_empty() { default_words.to_vec() } else { kept })
}

pub fn member_policy(lookup: &dyn Fn(&str) -> LookupResult) -> bool {
    matches!(lookup(MEMBER_POLICY).unqualified(), Some(Value::Bool(true)))
}

pub fn roster(members: &[TeamMember]) -> BTreeSet<String> {
    members.iter().filter(|m| !m.seat.is_empty()).map(|m| py_casefold(&m.seat)).collect()
}

fn validate_team(said: &PyJson, min: i64, max: i64, roles: &[String]) -> Result<Vec<TeamMember>, ()> {
    if min > max || roles.is_empty() || !matches!(said, PyJson::Object(_)) { return Err(()); }
    let Some(tv @ PyJson::Object(_)) = said.get("team") else { return Err(()) };
    if tv.get("v").and_then(val::as_i64).is_none_or(|v| v < 1) { return Err(()); }
    let members = match tv.get("members") { None => &[][..], Some(PyJson::Array(a)) => a, Some(_) => return Err(()) };
    let shares = match tv.get("shares") { None => &[][..], Some(PyJson::Object(p)) => p, Some(_) => return Err(()) };
    let (mut seen, mut out) = (BTreeSet::new(), Vec::with_capacity(members.len()));
    for m in members {
        let PyJson::Object(_) = m else { return Err(()) };
        let field = |k| m.get(k).and_then(PyJson::as_str).filter(|s| !s.is_empty());
        let (Some(seat), Some(family), Some(role)) = (field("seat"), field("family"), field("role")) else { return Err(()) };
        let ok_seat = seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !ok_seat || !seen.insert(py_casefold(seat)) || !roles.iter().any(|r| r == role) { return Err(()); }
        out.push(TeamMember { seat: seat.into(), family: family.into(), role: role.into() });
    }
    if shares.iter().any(|(fam, sv)| fam.is_empty() || val::as_i64(sv).is_none_or(|n| !(min..=max).contains(&n))) {
        return Err(());
    }
    Ok(out)
}

pub fn teams(registry: Option<&Registry>, lookup: &dyn Fn(&str) -> LookupResult) -> Vec<(String, Vec<TeamMember>)> {
    let Some(rows) = registry.and_then(|r| r.authored_snapshot().ok()).filter(|r| !r.is_empty()) else { return Vec::new() };
    let (Some(min), Some(max)) = (
        lookup("project_state.share_min").policy_value().and_then(val::as_i64),
        lookup("project_state.share_max").policy_value().and_then(val::as_i64),
    ) else { return Vec::new() };
    let roles_res = lookup("project_state.team_roles");
    let roles: Vec<String> = roles_res.policy_value().and_then(val::as_list)
        .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    if min > max || roles.is_empty() { return Vec::new(); }
    rows.into_iter().filter_map(|(key, _, authored)| {
        let said = authored.filter(|s| matches!(s, PyJson::Object(_)) && s.get("team").is_some())?;
        validate_team(&said, min, max, &roles).ok().map(|m| (key, m))
    }).collect()
}

fn is_lead(members: &[TeamMember], want: &str) -> bool {
    members.iter().any(|m| m.role == "lead" && py_casefold(&m.seat) == want)
}

fn leads_from(all_teams: &[(String, Vec<TeamMember>)], seat: &str) -> BTreeSet<String> {
    if seat.is_empty() { return BTreeSet::new(); }
    let want = py_casefold(seat);
    all_teams.iter().filter(|(_, m)| is_lead(m, &want)).map(|(k, _)| k.clone()).collect()
}

fn roster_from(all_teams: &[(String, Vec<TeamMember>)], seat: &str) -> BTreeSet<String> {
    if seat.is_empty() { return BTreeSet::new(); }
    let want = py_casefold(seat);
    all_teams.iter().filter(|(_, m)| is_lead(m, &want)).flat_map(|(_, m)| roster(m)).collect()
}

fn memberships_from(all_teams: &[(String, Vec<TeamMember>)], seat: &str) -> BTreeSet<String> {
    if seat.is_empty() { return BTreeSet::new(); }
    let want = py_casefold(seat);
    all_teams.iter().filter(|(_, m)| roster(m).contains(&want)).map(|(k, _)| k.clone()).collect()
}

type TeamsList = Vec<(String, Vec<TeamMember>)>;
type TeamsCacheEntry = (Option<usize>, std::sync::Arc<TeamsList>);

thread_local! {
    /// Single-pass memo of `(registry_ptr, all_teams)` active only while a top-level
    /// `Scope::from_fold` or `write_scope` evaluates on this thread; restored on drop.
    static ACTIVE_TEAMS: std::cell::RefCell<Option<TeamsCacheEntry>> =
        const { std::cell::RefCell::new(None) };
}

fn reg_ptr_key(registry: Option<&Registry>) -> Option<usize> {
    registry.map(|r| std::ptr::from_ref(r) as usize)
}

struct TeamsGuard {
    prev: Option<Option<TeamsCacheEntry>>,
}

impl TeamsGuard {
    fn enter(registry: Option<&Registry>, lookup: &dyn Fn(&str) -> LookupResult) -> Self {
        let key = reg_ptr_key(registry);
        let already = ACTIVE_TEAMS.with(|slot| {
            slot.borrow().as_ref().is_some_and(|(k, _)| *k == key)
        });
        if already {
            return Self { prev: None };
        }
        let all = std::sync::Arc::new(teams(registry, lookup));
        let old = ACTIVE_TEAMS.with(|slot| slot.borrow_mut().replace((key, all)));
        Self { prev: Some(old) }
    }
}

impl Drop for TeamsGuard {
    fn drop(&mut self) {
        if let Some(old) = self.prev.take() {
            ACTIVE_TEAMS.with(|slot| *slot.borrow_mut() = old);
        }
    }
}

fn with_teams<T>(
    registry: Option<&Registry>,
    lookup: &dyn Fn(&str) -> LookupResult,
    f: impl FnOnce(&[(String, Vec<TeamMember>)]) -> T,
) -> T {
    let key = reg_ptr_key(registry);
    let cached = ACTIVE_TEAMS.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| std::sync::Arc::clone(v))
    });
    if let Some(all) = cached {
        return f(&all);
    }
    let all = teams(registry, lookup);
    f(&all)
}

pub fn leads(registry: Option<&Registry>, seat: &str, lookup: &dyn Fn(&str) -> LookupResult) -> BTreeSet<String> {
    if seat.is_empty() { return BTreeSet::new(); }
    with_teams(registry, lookup, |all_teams| leads_from(all_teams, seat))
}

pub fn roster_for(registry: Option<&Registry>, seat: &str, lookup: &dyn Fn(&str) -> LookupResult) -> BTreeSet<String> {
    if seat.is_empty() { return BTreeSet::new(); }
    with_teams(registry, lookup, |all_teams| roster_from(all_teams, seat))
}

pub fn memberships(registry: Option<&Registry>, seat: &str, lookup: &dyn Fn(&str) -> LookupResult) -> BTreeSet<String> {
    if seat.is_empty() { return BTreeSet::new(); }
    with_teams(registry, lookup, |all_teams| memberships_from(all_teams, seat))
}

pub fn write_scope(
    registry: Option<&Registry>,
    seat: &str,
    lookup: &dyn Fn(&str) -> LookupResult,
    product: &str,
    project: Option<&str>,
    key: Option<&str>,
) -> (bool, BTreeSet<String>) {
    if seat.is_empty() {
        return (false, BTreeSet::new());
    }
    let _teams_guard = TeamsGuard::enter(registry, lookup);
    let led = leads(registry, seat, lookup);
    let joined = if member_policy(lookup) { memberships(registry, seat, lookup) } else { BTreeSet::new() };
    if product == "fab" {
        return (project.is_some_and(|p| led.contains(p) || joined.contains(p)), BTreeSet::new());
    }
    if product != "fleet" || project.is_some() || !key.is_some_and(|k| SCOPED_KEYS.contains(&k)) {
        return (false, BTreeSet::new());
    }
    (!led.is_empty() || !joined.is_empty(), if !led.is_empty() { roster_for(registry, seat, lookup) } else { BTreeSet::new() })
}

fn shared_names_from(
    all_teams: &[(String, Vec<TeamMember>)],
    lookup: &dyn Fn(&str) -> LookupResult,
    catalog_path: &Path,
) -> Option<BTreeSet<String>> {
    let mut names = BTreeSet::from(["pool".to_string()]);
    names.extend(all_teams.iter().flat_map(|(_, m)| m.iter().map(|x| py_casefold(&x.family))));
    let pairs_res = lookup("capacity.provider_families");
    let pairs = pairs_res.policy_value().and_then(val::as_list)?;
    let families = match fleetd_infra::fs::read_regular(catalog_path) {
        Ok(bytes) => {
            let doc = val::loads_strict(std::str::from_utf8(&bytes).ok()?).ok()?;
            let Value::Object(_) = &doc else { return None };
            match doc.get("families") { None => Vec::new(), Some(Value::Object(f)) => f.clone(), Some(_) => return None }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return None,
    };
    names.extend(families.into_iter().map(|(f, _)| py_casefold(&f)));
    for word in pairs {
        if let Some((p, f)) = val::str_py(word).split_once('=') {
            names.insert(py_casefold(p.trim()));
            names.insert(py_casefold(f.trim()));
        }
    }
    Some(names)
}

pub fn shared_names(registry: Option<&Registry>, lookup: &dyn Fn(&str) -> LookupResult, catalog_path: &Path) -> Option<BTreeSet<String>> {
    with_teams(registry, lookup, |all_teams| shared_names_from(all_teams, lookup, catalog_path))
}

pub fn allowed_names(seat: &str, roster_seats: &BTreeSet<String>, shared: Option<&BTreeSet<String>>) -> BTreeSet<String> {
    let Some(shared) = shared else { return BTreeSet::new() };
    let mut names: BTreeSet<String> = roster_seats.iter().map(|n| py_casefold(n)).collect();
    if !seat.is_empty() { names.insert(py_casefold(seat)); }
    names.retain(|n| !shared.contains(n));
    names
}

pub fn out_of_scope(words: &[Value], names: &BTreeSet<String>) -> Vec<String> {
    let mut seen = Vec::new();
    for item in words {
        let text = val::str_py(item);
        let name = word_name(&text);
        if !name.is_some_and(|n| names.contains(&py_casefold(n))) {
            let token = match name { Some(n) => n.to_string(), None => text };
            if !seen.contains(&token) { seen.push(token); }
        }
    }
    seen
}

pub fn merge(current: &[Value], value: &[Value], names: &BTreeSet<String>) -> Result<Vec<Value>, Vec<String>> {
    let refused = out_of_scope(value, names);
    if !refused.is_empty() { return Err(refused); }
    let mut out: Vec<Value> = current.iter().filter_map(|item| {
        let text = val::str_py(item);
        let name = word_name(&text)?;
        (!names.contains(&py_casefold(name))).then_some(Value::Str(text))
    }).collect();
    out.extend(value.iter().map(val::str_py).filter(|t| word_name(t).is_some()).map(Value::Str));
    Ok(out)
}

pub fn scoped_capabilities(capabilities: &HashSet<String>) -> bool {
    let has = |cap: &str| capabilities.contains("*") || capabilities.contains(cap);
    has(SCOPED_CAP) && !has("settings.set")
}

pub fn refusal(key: &str, value: &Value, seat: &str, roster_seats: &BTreeSet<String>, shared: Option<&BTreeSet<String>>) -> Option<String> {
    if !SCOPED_KEYS.contains(&key) { return Some(fleet_wide_err(key)); }
    let Some(words) = val::as_list(value) else { return Some(format!("{BY_FAMILY} must be a list of words")) };
    let refused = out_of_scope(words, &allowed_names(seat, roster_seats, shared));
    (!refused.is_empty()).then(|| words_refused_err(key, seat, &refused))
}

fn outside_scope_err(key: &str) -> String {
    format!("{key} is outside this enrolled seat's authored project scope or {MEMBER_POLICY} is off; fleet-wide keys and foreign projects require their administrator")
}

fn fleet_wide_err(key: &str) -> String {
    format!("{key} is a fleet-wide settings key: {SCOPED_CAP} may write only {}, for this seat and its roster", SCOPED_KEYS.join(", "))
}

fn words_refused_err(key: &str, seat: &str, refused: &[String]) -> String {
    format!("{key} names {}, which is not this seat ({seat}) and not on its roster, or is a pool or family word that caps other seats too; {SCOPED_CAP} may write only its own seat's word and its roster seats' words", refused.join(", "))
}

/// Scope for a caller holding `settings.scoped_set` (without `settings.set`).
#[derive(Clone, Debug)]
pub struct Scope {
    pub seat: String,
    pub allowed_names: BTreeSet<String>,
    pub fleet_allowed: bool,
    pub projects: BTreeSet<String>,
}

impl Scope {
    /// Compute live fail-closed scope from `fold` over `registry.json`, `registry-authored.json`,
    /// `seat-catalog.json`, `seats.project_member_scoped_settings`, `project_state.*`, and `capacity.provider_families`.
    pub fn from_fold(fold: &Fold, seat: Option<&str>) -> Self {
        let Some(seat) = seat.filter(|s| !s.is_empty()) else { return Self::empty("") };
        let Some(fleet) = fold.fleet.as_ref() else { return Self::empty(seat) };
        let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
        let reg_path = abs(fleet.state_root.join("registry.json"));
        let auth_path = abs(fold.fab.as_ref().map_or_else(
            || fleet.state_root.join("registry-authored.json"),
            |f| f.state_root.join("registry-authored.json"),
        ));
        let registry = Registry::new(&reg_path, &auth_path).ok();
        let lookup_cache: std::cell::RefCell<std::collections::HashMap<String, LookupResult>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
        let lookup = |k: &str| {
            if let Some(hit) = lookup_cache.borrow().get(k) {
                return hit.clone();
            }
            let val = lookup_from_product(fleet, k);
            lookup_cache.borrow_mut().insert(k.to_string(), val.clone());
            val
        };
        let _teams_guard = TeamsGuard::enter(registry.as_ref(), &lookup);
        let (fleet_allowed, roster_seats) = write_scope(registry.as_ref(), seat, &lookup, "fleet", None, Some(BY_FAMILY));
        let led = leads(registry.as_ref(), seat, &lookup);
        let joined = if member_policy(&lookup) { memberships(registry.as_ref(), seat, &lookup) } else { BTreeSet::new() };
        let projects: BTreeSet<String> = led.union(&joined).cloned().collect();
        let allowed = if fleet_allowed {
            let cat_path = fleet.own_path.parent().unwrap_or(&fleet.state_root).join("seat-catalog.json");
            let shared = shared_names(registry.as_ref(), &lookup, &cat_path);
            allowed_names(seat, &roster_seats, shared.as_ref())
        } else {
            BTreeSet::new()
        };
        Self { seat: seat.to_string(), allowed_names: allowed, fleet_allowed, projects }
    }

    pub fn empty(seat: &str) -> Self {
        Self { seat: seat.to_string(), allowed_names: BTreeSet::new(), fleet_allowed: false, projects: BTreeSet::new() }
    }

    pub fn admits_name(&self, name: &str) -> bool { self.fleet_allowed && self.allowed_names.contains(&py_casefold(name)) }

    pub fn admits_fab_project(&self, project: &str) -> bool { self.projects.contains(project) }

    fn check_fleet_key(&self, product: &str, project: Option<&str>, key: &str) -> Result<(), String> {
        if product != "fleet" || project.is_some() || !self.fleet_allowed { return Err(outside_scope_err(key)); }
        if !SCOPED_KEYS.contains(&key) { return Err(fleet_wide_err(key)); }
        Ok(())
    }

    fn check_fab(&self, project: Option<&str>, key: &str, is_project_scoped: bool) -> Result<(), String> {
        if project.is_some_and(|p| self.admits_fab_project(p)) && is_project_scoped { Ok(()) } else { Err(outside_scope_err(key)) }
    }

    /// Pre-lock scope check for `settings.set` / `settings.cli_write`.
    pub fn preflight(&self, product: &str, project: Option<&str>, key: &str, is_project_scoped: bool, requested: &Value, drop_name: Option<&str>) -> Result<(), String> {
        if product == "fab" { return self.check_fab(project, key, is_project_scoped); }
        self.check_fleet_key(product, project, key)?;
        if let Some(name) = drop_name {
            return if self.admits_name(name) { Ok(()) } else { Err(words_refused_err(key, &self.seat, &[name.to_string()])) };
        }
        let Some(req_items) = val::as_list(requested) else { return Err(format!("{BY_FAMILY} must be a list of words")) };
        let refused = out_of_scope(req_items, &self.allowed_names);
        if refused.is_empty() { Ok(()) } else { Err(words_refused_err(key, &self.seat, &refused)) }
    }

    /// Lock-held write merge for `fleet` (`subagent_cap.by_family`) and `fab` project-scoped keys.
    pub fn merge_write_for(&self, product: &str, project: Option<&str>, key: &str, is_project_scoped: bool, standing: &Value, requested: &Value) -> Result<Value, String> {
        if product == "fab" {
            self.check_fab(project, key, is_project_scoped)?;
            return Ok(requested.clone());
        }
        self.check_fleet_key(product, project, key)?;
        let Some(req_items) = val::as_list(requested) else { return Err(format!("{BY_FAMILY} must be a list of words")) };
        merge(val::as_list(standing).unwrap_or(&[]), req_items, &self.allowed_names)
            .map(Value::Array)
            .map_err(|refused| words_refused_err(key, &self.seat, &refused))
    }

    /// Lock-held targeted `--drop NAME` for a scoped caller.
    pub fn drop_word_for(&self, product: &str, project: Option<&str>, key: &str, drop_name: &str, standing: &Value, default_words: &[Value]) -> Result<Value, String> {
        self.check_fleet_key(product, project, key)?;
        if !self.admits_name(drop_name) { return Err(words_refused_err(key, &self.seat, &[drop_name.to_string()])); }
        Ok(drop_word(standing, drop_name, default_words))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn default_policy_lookup(key: &str) -> LookupResult {
        match key {
            "project_state.share_min" => LookupResult::Qualified(Value::Int("0".into()), "default".into()),
            "project_state.share_max" => LookupResult::Qualified(Value::Int("100".into()), "default".into()),
            "project_state.team_roles" => LookupResult::Qualified(
                Value::Array(vec![
                    Value::Str("lead".into()),
                    Value::Str("builder".into()),
                    Value::Str("reviewer".into()),
                    Value::Str("checker".into()),
                ]),
                "default".into(),
            ),
            "capacity.provider_families" => LookupResult::Qualified(Value::Array(vec![]), "default".into()),
            MEMBER_POLICY => LookupResult::Qualified(Value::Bool(true), "default".into()),
            _ => LookupResult::Unavailable,
        }
    }

    #[test]
    fn member_policy_requires_literal_true_and_unqualified_source() {
        for ok in [
            LookupResult::Bare(Value::Bool(true)),
            LookupResult::Qualified(Value::Bool(true), "default".into()),
            LookupResult::Qualified(Value::Bool(true), "override".into()),
            LookupResult::Qualified(Value::Bool(true), "override: fixture".into()),
            LookupResult::Qualified(Value::Bool(true), "override diagnostic".into()),
        ] {
            assert!(member_policy(&|_| ok.clone()), "expected true for {ok:?}");
        }
        for bad in [
            LookupResult::Unavailable,
            LookupResult::Bare(Value::Bool(false)),
            LookupResult::Bare(Value::Null),
            LookupResult::Bare(Value::Int("1".into())),
            LookupResult::Bare(Value::Str("true".into())),
            LookupResult::Qualified(Value::Bool(false), "override".into()),
            LookupResult::Qualified(Value::Int("1".into()), "default".into()),
            LookupResult::Qualified(Value::Str("true".into()), "default".into()),
            LookupResult::Qualified(Value::Bool(true), "default (invalid override)".into()),
            LookupResult::Qualified(Value::Bool(true), "project: alpha".into()),
            LookupResult::Qualified(Value::Bool(true), "unknown".into()),
            LookupResult::Qualified(Value::Bool(true), String::new()),
        ] {
            assert!(!member_policy(&|_| bad.clone()), "expected false for {bad:?}");
        }
    }

    #[test]
    fn member_policy_calls_lookup_exactly_once() {
        let calls: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let ok = member_policy(&|k| {
            calls.borrow_mut().push(k.to_string());
            LookupResult::Qualified(Value::Bool(true), "default".into())
        });
        assert!(ok);
        assert_eq!(*calls.borrow(), vec![MEMBER_POLICY.to_string()]);
    }

    #[test]
    fn scoped_capabilities_distinguishes_scoped_set_from_settings_set_and_star() {
        let only_scoped: HashSet<String> = [SCOPED_CAP.to_string()].into_iter().collect();
        assert!(scoped_capabilities(&only_scoped));
        let both: HashSet<String> = [SCOPED_CAP.to_string(), "settings.set".to_string()].into_iter().collect();
        assert!(!scoped_capabilities(&both));
        let star: HashSet<String> = ["*".to_string()].into_iter().collect();
        assert!(!scoped_capabilities(&star));
        let none: HashSet<String> = ["session.open".to_string()].into_iter().collect();
        assert!(!scoped_capabilities(&none));
    }

    #[test]
    fn merge_and_out_of_scope_casefold_and_drop_none_sentinel() {
        let names: BTreeSet<String> = ["lead-a", "peer-b"].into_iter().map(str::to_string).collect();
        let current = vec![Value::Str("none".into()), Value::Str("other=2".into()), Value::Str("Lead-A=1".into())];
        let requested = vec![Value::Str("LEAD-A=5".into()), Value::Str("Peer-B=3".into())];
        let merged = merge(&current, &requested, &names).expect("merge ok");
        assert_eq!(merged, vec![Value::Str("other=2".into()), Value::Str("LEAD-A=5".into()), Value::Str("Peer-B=3".into())]);
        let bad = vec![Value::Str("other=1".into()), Value::Str("=9".into()), Value::Str("none".into()), Value::Str("other=2".into())];
        assert_eq!(out_of_scope(&bad, &names), vec!["other", "=9", "none"]);
    }

    #[test]
    fn shared_names_fails_closed_on_corrupt_catalog_or_bad_pairs() {
        let tmp = std::env::temp_dir().join(format!("g5-scoped-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let cat = tmp.join("seat-catalog.json");

        assert!(shared_names(None, &default_policy_lookup, &cat).expect("missing catalog ok").contains("pool"));
        std::fs::write(&cat, "not json").unwrap();
        assert!(shared_names(None, &default_policy_lookup, &cat).is_none());
        std::fs::write(&cat, r#"{"families": []}"#).unwrap();
        assert!(shared_names(None, &default_policy_lookup, &cat).is_none());
        std::fs::write(&cat, r#"{"families": {"DevinFlash": {}}}"#).unwrap();
        assert!(shared_names(None, &|_| LookupResult::Unavailable, &cat).is_none());

        let with_pairs = |k: &str| {
            if k == "capacity.provider_families" {
                LookupResult::Bare(Value::Array(vec![Value::Str(" OpenAI = Codex ".into())]))
            } else {
                default_policy_lookup(k)
            }
        };
        let got = shared_names(None, &with_pairs, &cat).expect("valid shared_names");
        for expected in ["pool", "devinflash", "openai", "codex"] {
            assert!(got.contains(expected), "missing {expected}");
        }
        let r: BTreeSet<String> = ["peer".to_string()].into_iter().collect();
        assert!(allowed_names("lead", &r, None).is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn write_scope_reads_teams_and_policy_once_per_call() {
        let tmp = std::env::temp_dir().join(format!("g5-scoped-single-pass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let reg_p = tmp.join("registry.json");
        let auth_p = tmp.join("registry-authored.json");
        std::fs::write(&reg_p, br#"{"version":1,"projects":{"proj":{"name":"proj","path":"/x/proj"}}}"#).unwrap();
        std::fs::write(
            &auth_p,
            br#"{"version":1,"projects":{"proj":{"path":"/x/proj","team":{"v":1,"members":[{"seat":"lead-a","family":"f1","role":"lead"},{"seat":"peer-b","family":"f2","role":"builder"}],"shares":{"f1":50,"f2":50}}}}}"#,
        )
        .unwrap();
        let reg = Registry::new(&reg_p, &auth_p).unwrap();
        let share_min_calls = RefCell::new(0usize);
        let lookup = |k: &str| {
            if k == "project_state.share_min" {
                *share_min_calls.borrow_mut() += 1;
            }
            default_policy_lookup(k)
        };
        let (allowed, roster_seats) = write_scope(Some(&reg), "lead-a", &lookup, "fleet", None, Some(BY_FAMILY));
        assert!(allowed);
        assert!(roster_seats.contains("lead-a"));
        assert!(roster_seats.contains("peer-b"));
        assert_eq!(*share_min_calls.borrow(), 1, "write_scope must fold teams once instead of 3x");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
