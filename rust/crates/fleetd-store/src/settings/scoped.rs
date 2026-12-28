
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
pub const KEEPER_AREAS: &str = "settings.area_keeper_areas";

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
        let resolved = catalog::resolve_words_override(entry, &default_val, &raw)
            .map_or(raw, |(v, _)| v);
        if let Some(why) = catalog::value_error(canon, &resolved, entry, Some(&fleet.state_root)) {
            return LookupResult::Qualified(default_val, format!("default (override refused: {why})"));
        }
        return LookupResult::Qualified(resolved, seen.until.map_or_else(|| "override".into(), |u| format!("override until {u}")));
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

/// Fail-closed check whether enrolled `seat` is the authored `role == "lead"` of `project`
/// according to `registry.json` + `registry-authored.json`. Ordinary team members return `false`.
pub(crate) fn leads_project(fold: &Fold, seat: &str, project: &str) -> bool {
    if seat.is_empty() || project.is_empty() { return false; }
    let Some(fleet) = fold.fleet.as_ref() else { return false };
    let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
    let reg_path = abs(fleet.state_root.join("registry.json"));
    let auth_path = abs(fold.fab.as_ref().map_or_else(
        || fleet.state_root.join("registry-authored.json"),
        |f| f.state_root.join("registry-authored.json"),
    ));
    let Ok(registry) = Registry::new(&reg_path, &auth_path) else { return false };
    let lookup = |k: &str| lookup_from_product(fleet, k);
    let all_teams = teams(Some(&registry), &lookup);
    leads_from(&all_teams, seat).contains(project)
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

/// Realm lookup bound by the front from `fleetd_seats::realms`: answers `true` iff `seat` is the
/// unambiguous, non-archived keeper of settings `area` (e.g. `"console"`).
pub type AreaKeeper = std::sync::Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// Area prefixes that are ALWAYS refused for area-keeper writes under `settings.scoped_set`:
/// rights/identity, guards/enforcement/doors, accounts/credentials/trust/proxies, money/billing/caps,
/// and owner-only/seat/host controls.
const EXCLUDED_AREA_PREFIXES: &[(&str, &str)] = &[
    // Rights / identity / roles / grants / auth / store / settings
    ("identity", "rights"),
    ("roles", "rights"),
    ("grants", "rights"),
    ("rights", "rights"),
    ("auth", "rights"),
    ("custody", "rights"),
    ("notary", "rights"),
    ("chat_signing", "rights"),
    ("units", "rights"),
    ("store", "rights"),
    ("settings", "rights"),
    ("override", "rights"),
    // Guards / enforcement / rules / doors / land / delete fences
    ("judge", "guard"),
    ("land", "guard"),
    ("landproj", "guard"),
    ("rules", "guard"),
    ("guard", "guard"),
    ("guards", "guard"),
    ("door", "guard"),
    ("doors", "guard"),
    ("spawn_door", "guard"),
    ("stop_guard", "guard"),
    ("stopguard", "guard"),
    ("tierguard", "guard"),
    ("hub_load_guard", "guard"),
    ("post_guard", "guard"),
    ("argv_guard", "guard"),
    ("legacy_fence", "guard"),
    ("deletefence", "guard"),
    ("delete", "guard"),
    ("edit_check", "guard"),
    ("quote_check", "guard"),
    ("constitution", "guard"),
    ("shared_checkout", "guard"),
    ("shared_ff", "guard"),
    ("ship", "guard"),
    // Accounts / credentials / secrets / trust / proxies
    ("account", "account"),
    ("accounts", "account"),
    ("autoswitch", "account"),
    ("proxy", "account"),
    ("proxydrift", "account"),
    ("proxywatch", "account"),
    ("proxyusage", "account"),
    ("proxyanswers", "account"),
    ("proxyaddr", "account"),
    ("proxy429", "account"),
    ("tool_secrets", "account"),
    ("secrets", "account"),
    ("credentials", "account"),
    ("cred", "account"),
    ("trust", "account"),
    ("agentmint", "account"),
    ("codexhomes", "account"),
    ("usageread", "account"),
    ("usagestated", "account"),
    ("vendorread", "account"),
    // Money / billing / cost / spend / budget / capacity / caps
    ("apicredit", "money"),
    ("moneyread", "money"),
    ("agentcost", "money"),
    ("tokencost", "money"),
    ("contextcost", "money"),
    ("hub_cost", "money"),
    ("billing", "money"),
    ("money", "money"),
    ("cost", "money"),
    ("spend", "money"),
    ("budget", "money"),
    ("budgets", "money"),
    ("codexbudget", "money"),
    ("brief_budget", "money"),
    ("spawn_budget", "money"),
    ("capacity", "money"),
    ("capacity_pool", "money"),
    ("subagent_cap", "money"),
    ("quota", "money"),
    ("tmp_quota", "money"),
    ("offpeak", "money"),
    ("burn", "money"),
    ("burnflags", "money"),
    ("evenpace", "money"),
    ("planpace", "money"),
    ("codexpace", "money"),
    ("claudepace", "money"),
    ("paceloop", "money"),
    ("pacefold", "money"),
    ("pace", "money"),
    ("poolfold", "money"),
    // Owner-only / seats / host-control / release
    ("owner", "rights"),
    ("owner_web", "rights"),
    ("owner_asks", "rights"),
    ("owner_directives", "rights"),
    ("web", "rights"),
    ("fleet_reboot", "rights"),
    ("fleet_drain", "rights"),
    ("deploy", "rights"),
    ("upgrades", "rights"),
    ("seats", "rights"),
    ("seat", "rights"),
    ("seatconfig", "rights"),
    ("seathooks", "rights"),
    ("seat_tools", "rights"),
    ("spawn", "rights"),
    ("launch", "rights"),
];

/// Defense-in-depth token exclusions inside an otherwise admissible area's key suffix (`rest`).
const EXCLUDED_KEY_TOKENS: &[(&str, &str)] = &[
    // Rights / auth / owner
    ("grant", "rights"), ("grants", "rights"), ("role", "rights"), ("roles", "rights"),
    ("rights", "rights"), ("right", "rights"), ("cap", "rights"), ("caps", "rights"),
    ("capability", "rights"), ("capabilities", "rights"), ("auth", "rights"), ("authn", "rights"),
    ("authz", "rights"), ("login", "account"), ("logins", "account"), ("owner", "rights"),
    ("admin", "rights"), ("sudo", "rights"), ("permit", "rights"), ("permission", "rights"),
    ("permissions", "rights"), ("promote", "rights"), ("allowlist", "guard"), ("denylist", "guard"),
    ("allow", "guard"), ("deny", "guard"), ("exempt", "guard"), ("exemption", "guard"),
    ("exemptions", "guard"), ("bypass", "guard"), ("override", "guard"), ("overrides", "guard"),
    // Guards / enforcement
    ("guard", "guard"), ("guards", "guard"), ("refuse", "guard"), ("refusal", "guard"),
    ("enforce", "guard"), ("fence", "guard"), ("veto", "guard"), ("block", "guard"),
    ("protected", "guard"), ("protect", "guard"),
    // Accounts / credentials / secrets / trust / TLS / bind / exec
    ("account", "account"), ("accounts", "account"), ("cred", "account"), ("creds", "account"),
    ("credential", "account"), ("credentials", "account"), ("secret", "account"), ("secrets", "account"),
    ("vault", "account"), ("password", "account"), ("passwd", "account"), ("cookie", "account"),
    ("cookies", "account"), ("oauth", "account"), ("signin", "account"), ("key", "account"),
    ("keys", "account"), ("cert", "account"), ("certs", "account"), ("tls", "account"),
    ("ssl", "account"), ("trust", "account"), ("trusted", "account"), ("bind", "guard"),
    ("port", "guard"), ("ports", "guard"), ("tailnet", "guard"), ("lan", "guard"),
    ("exe", "guard"), ("bin", "guard"), ("cmd", "guard"), ("argv", "guard"),
    // Money / billing
    ("money", "money"), ("billing", "money"), ("bill", "money"), ("cost", "money"),
    ("costs", "money"), ("spend", "money"), ("budget", "money"), ("budgets", "money"),
    ("usd", "money"), ("dollar", "money"), ("dollars", "money"), ("price", "money"),
    ("pricing", "money"), ("credit", "money"), ("credits", "money"), ("payg", "money"),
    ("payment", "money"), ("charge", "money"),
];

/// Fail-closed check whether canonical fleet key `canon` (with catalog `entry`) may EVER be
/// written by an area keeper under `settings.scoped_set`. Returns `Some((category, detail))` when
/// refused (rights, guard, account/credential/trust, money, or owner-only), or `None` when the
/// key is eligible for area-keeper ownership verification.
pub(super) fn area_key_refusal(canon: &str, entry: &Value) -> Option<(&'static str, String)> {
    if SCOPED_KEYS.contains(&canon) {
        return Some(("rights", format!("{canon} uses the roster word scope, not area-keeper scope")));
    }
    let Some((area, rest)) = canon.split_once('.') else {
        return Some(("rights", format!("{canon} has no area prefix")));
    };
    if let Some(auth) = entry.get("authority") {
        if let Some(req) = auth.get("write").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(("rights", format!("catalog authority requires {req}")));
        }
        if let Some(act) = auth.get("act").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(("rights", format!("catalog authority reserves act for {act}")));
        }
    }
    let area_low = area.to_ascii_lowercase();
    if let Some((_, cat)) = EXCLUDED_AREA_PREFIXES.iter().find(|(p, _)| *p == area_low) {
        return Some((*cat, format!("area prefix '{area}' is excluded from area-keeper writes")));
    }
    let rest_low = rest.to_ascii_lowercase();
    for phrase in ["write_routes", "off_seats", "seat_words"] {
        if rest_low.contains(phrase) {
            return Some(("guard", format!("key segment '{phrase}' is excluded from area-keeper writes")));
        }
    }
    let parts: Vec<&str> = rest_low
        .split(['.', '_'])
        .filter(|s| !s.is_empty())
        .collect();
    for (i, part) in parts.iter().enumerate() {
        if let Some((_, cat)) = EXCLUDED_KEY_TOKENS.iter().find(|(t, _)| t == part) {
            return Some((*cat, format!("key token '{part}' is excluded from area-keeper writes")));
        }
        if matches!(*part, "token" | "tokens") {
            let prev = i.checked_sub(1).and_then(|idx| parts.get(idx)).copied().unwrap_or("");
            if !matches!(prev, "max" | "prompt" | "output" | "completion" | "input" | "context") {
                return Some(("account", format!("key token '{part}' is excluded from area-keeper writes")));
            }
        }
    }
    None
}

/// Scope for a caller holding `settings.scoped_set` (without `settings.set`).
#[derive(Clone)]
pub struct Scope {
    pub seat: String,
    pub allowed_names: BTreeSet<String>,
    pub fleet_allowed: bool,
    pub projects: BTreeSet<String>,
    keeper_areas: BTreeSet<String>,
    area_keeper: Option<AreaKeeper>,
}

impl std::fmt::Debug for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope")
            .field("seat", &self.seat)
            .field("allowed_names", &self.allowed_names)
            .field("fleet_allowed", &self.fleet_allowed)
            .field("projects", &self.projects)
            .field("area_keeper", &self.area_keeper.is_some())
            .finish()
    }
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
        let open = lookup(KEEPER_AREAS);
        let words = open.unqualified().and_then(val::as_list).unwrap_or(&[]);
        let keeper_areas = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        Self { seat: seat.to_string(), allowed_names: allowed, fleet_allowed, projects, keeper_areas, area_keeper: None }
    }

    pub(super) fn with_area_keeper(mut self, area_keeper: Option<AreaKeeper>) -> Self {
        if !self.seat.is_empty() {
            self.area_keeper = area_keeper;
        }
        self
    }

    pub fn empty(seat: &str) -> Self {
        Self { seat: seat.to_string(), allowed_names: BTreeSet::new(), fleet_allowed: false, projects: BTreeSet::new(), keeper_areas: BTreeSet::new(), area_keeper: None }
    }

    pub fn admits_name(&self, name: &str) -> bool { self.fleet_allowed && self.allowed_names.contains(&py_casefold(name)) }

    pub fn admits_fab_project(&self, project: &str) -> bool { self.projects.contains(project) }

    /// Whether this enrolled seat unambiguously keeps the area of canonical fleet key `canon`, and
    /// `canon` passes the fail-closed exclusion gate. Returns `Ok(area)` on admission.
    pub(super) fn check_area_key(&self, product: &str, project: Option<&str>, canon: &str, entry: &Value) -> Result<String, String> {
        if product != "fleet" || project.is_some() || self.seat.is_empty() {
            return Err(outside_scope_err(canon));
        }
        if let Some((category, detail)) = area_key_refusal(canon, entry) {
            return Err(format!(
                "{canon} is a fleet-wide {category} key ({detail}): {SCOPED_CAP} may not write {category} keys"
            ));
        }
        let area = canon.split('.').next().unwrap_or("");
        if !self.keeper_areas.contains(area) {
            return Err(format!("{canon}: the area {area} is not open to its keeper ({KEEPER_AREAS}); a holder of settings.set opens it: fleet settings set {KEEPER_AREAS} --add {area} --because WHY"));
        }
        let kept = self.area_keeper.as_ref().is_some_and(|check| check(&self.seat, area));
        if kept {
            Ok(area.to_string())
        } else {
            Err(format!(
                "{canon} is a fleet-wide settings key outside {}'s kept area: {SCOPED_CAP} may write only keys of an area this seat keeps, or {}",
                self.seat,
                SCOPED_KEYS.join(", ")
            ))
        }
    }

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

    pub(super) fn preflight_entry(
        &self,
        target: (&str, Option<&str>, &str, &Value, bool),
        requested: &Value,
        drop_name: Option<&str>,
    ) -> Result<Option<String>, String> {
        let (product, project, key, entry, is_project_scoped) = target;
        if product == "fleet" && project.is_none() && !SCOPED_KEYS.contains(&key) && drop_name.is_none() {
            return self.check_area_key(product, project, key, entry).map(Some);
        }
        self.preflight(product, project, key, is_project_scoped, requested, drop_name).map(|()| None)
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

    pub(super) fn merge_write_entry(
        &self,
        target: (&str, Option<&str>, &str, &Value, bool),
        standing: &Value,
        requested: &Value,
    ) -> Result<(Value, Option<String>), String> {
        let (product, project, key, entry, is_project_scoped) = target;
        if product == "fleet" && project.is_none() && !SCOPED_KEYS.contains(&key) {
            let area = self.check_area_key(product, project, key, entry)?;
            return Ok((requested.clone(), Some(area)));
        }
        self.merge_write_for(product, project, key, is_project_scoped, standing, requested)
            .map(|v| (v, None))
    }

    /// Revert gate for `settings.scoped_set`: `--all`, `subagent_cap.by_family`, non-catalogued
    /// (dead/retired) keys, foreign/host-scoped `fab` keys, and non-kept or excluded fleet keys are
    /// refused fail-closed. Admits reverting project-scoped `fab` keys for authored projects (the same
    /// scope `set` allows) and single kept-area fleet keys (returning `key -> area` for area ledger
    /// attribution).
    pub(super) fn check_revert<'a>(
        &self,
        product: &str,
        project: Option<&str>,
        all: bool,
        keys: &[String],
        entry_of: impl Fn(&str) -> Option<(&'a str, &'a Value)>,
    ) -> Result<std::collections::HashMap<String, String>, String> {
        if all {
            return Err(format!(
                "{SCOPED_CAP} may not revert --all: name a key of an area this seat keeps"
            ));
        }
        if keys.is_empty() {
            return Err(format!(
                "{SCOPED_CAP} revert needs a key of an area this seat keeps"
            ));
        }
        let proj_flag = project.map(|p| format!(" --project {p}")).unwrap_or_default();
        let mut areas = std::collections::HashMap::with_capacity(keys.len());
        for k in keys {
            if SCOPED_KEYS.contains(&k.as_str()) {
                return Err(format!(
                    "{SCOPED_CAP} may not revert a whole key: a revert drops every word it holds, including seats outside this lead's roster; set the words it may write instead, or drop one seat with `fleet settings set {k} --drop NAME --because TEXT`"
                ));
            }
            let Some((canon, entry)) = entry_of(k) else {
                return Err(format!(
                    "{k} is not a catalogued area key writable under {SCOPED_CAP}: ending a retired or uncatalogued override requires settings.revert (`{product} settings revert {k}{proj_flag} --because TEXT`)"
                ));
            };
            if product == "fab" {
                let is_project_scoped = entry.get("scope").and_then(Value::as_str) == Some(catalog::PROJECT_SCOPE);
                self.check_fab(project, canon, is_project_scoped)?;
                continue;
            }
            let area = self.check_area_key(product, project, canon, entry)?;
            areas.insert(k.clone(), area);
        }
        Ok(areas)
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

    // danger: refusal: area_key_refusal must fail closed on every rights, guard, account, credential, trust, money, and authority-gated key.
    #[test]
    fn area_key_refusal_blocks_sensitive_categories_and_admits_area_tuning() {
        let plain = Value::Object(vec![]);
        let with_write_auth = Value::Object(vec![(
            "authority".to_string(),
            Value::Object(vec![("write".to_string(), Value::Str("identity.add".into()))]),
        )]);
        let with_owner_act = Value::Object(vec![(
            "authority".to_string(),
            Value::Object(vec![("act".to_string(), Value::Str("owner".into()))]),
        )]);
        let with_steers_nothing = Value::Object(vec![(
            "authority".to_string(),
            Value::Object(vec![("steers_nothing".to_string(), Value::Str("display only".into()))]),
        )]);

        assert!(area_key_refusal("console.voice_kokoro_url", &plain).is_none());
        assert!(area_key_refusal("console.voice_front_max_tokens", &plain).is_none());
        assert!(area_key_refusal("console.lands_shown", &with_steers_nothing).is_none());

        for (key, entry, want_cat) in [
            ("console.fabd_client_root", &with_write_auth, "rights"),
            ("console.host_name", &with_owner_act, "rights"),
            ("seats.role_grants", &plain, "rights"),
            ("identity.something", &plain, "rights"),
            ("judge.rungs", &plain, "guard"),
            ("land.bnw_lease", &plain, "guard"),
            ("console.write_routes", &plain, "guard"),
            ("autoswitch.account_copy_auto_send", &plain, "account"),
            ("accounts.unused_retired_days", &plain, "account"),
            ("console.tls_key", &plain, "account"),
            ("console.bearer_token", &plain, "account"),
            ("console.auth_token", &plain, "rights"),
            ("apicredit.budget", &plain, "money"),
            ("subagent_cap.default", &plain, "money"),
            (BY_FAMILY, &plain, "rights"),
            ("dotless", &plain, "rights"),
        ] {
            let got = area_key_refusal(key, entry);
            assert_eq!(got.as_ref().map(|(c, _)| *c), Some(want_cat), "key={key}: {got:?}");
        }
    }
}
