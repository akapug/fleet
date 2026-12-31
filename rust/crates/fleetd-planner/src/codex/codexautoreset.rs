//! A current codex budget reading selects at most one pooled member: `codexresetcore.decide` is
//! the whole policy (measured at 100% of the weekly window, more than `min_days_left` days to its
//! natural reset, a spendable credit, a usable vendor wall), and `codexresetcore.consume` is the
//! one vendor caller. Every pass names the member it would reset and why not now in
//! `.state/codex-autoreset.json`. Off (`codex.autoreset.enabled` false) reads nothing and spends
//! nothing.

use crate::codexreset as core;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::credhomes;
use crate::settings::Settings;

pub const STATE_NAME: &str = "codex-autoreset.json";
pub const BUDGET_NAME: &str = "codex-pool-budget.json";
pub const STATE_MAX_BYTES: u64 = 16 << 20;
const LOCK_WAIT: Duration = Duration::from_millis(500);
const LOCK_POLL: Duration = Duration::from_millis(20);

/// `Send` as `crate::codexreset` wants it, in an `Arc` so the pass can hand it on.
#[allow(clippy::type_complexity)]
pub type Transport = Arc<dyn Fn(&str, &str, Option<&str>, Option<&[u8]>) -> Result<(u16, Vec<u8>), String> + Send + Sync>;


const MIN_DAYS_LEFT: f64 = 3.0;
const STAGGER_MIN_HOURS: f64 = 24.0;

/// The explicit opt-in and guard thresholds, or None when disabled:
/// `(reset_floor_s, stagger_s)`.
pub fn settings(s: &Settings) -> Option<(f64, f64)> {
    if !s.flag("codex.autoreset.enabled") {
        return None;
    }
    Some((MIN_DAYS_LEFT * 86400.0, STAGGER_MIN_HOURS * 3600.0))
}

/// One native pooled credential bound to a member digest: `(member, access_token, account_id, email, plan)`.
pub fn native_accounts(root: &Path) -> Result<Vec<NativeAccount>, String> {
    let path = root.join("codex/state.json");
    let raw = match fleetd_infra::filecache::read_bounded(&path, STATE_MAX_BYTES) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("codex/state.json did not read ({e})")),
    };
    let doc: Value = fleetd_infra::json::decode(&raw).map_err(|e| format!("codex/state.json is not JSON ({e})"))?;
    let members = doc.get("members").and_then(Value::as_object).ok_or("codex/state.json has no members object")?;
    let mut out = Vec::new();
    for (name, m) in members {
        let Some(obj) = m.as_object() else { continue };
        if obj.get("disabled").and_then(Value::as_bool) == Some(true) || obj.get("type").and_then(Value::as_str).is_some_and(|t| t != "codex") {
            continue;
        }
        let idn = obj.get("identity").and_then(Value::as_object);
        let acct = idn.and_then(|i| i.get("account")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let user = idn.and_then(|i| i.get("user")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let email = idn.and_then(|i| i.get("email")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let plan = idn.and_then(|i| i.get("plan")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let token = obj.get("oauth").and_then(|o| o.get("access_token")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let Some(acct) = acct else { continue };
        let member = credhomes::member_id(Some(acct), user, None);
        out.push(NativeAccount {
            member,
            name: name.clone(),
            account: acct.to_owned(),
            token: token.map(str::to_owned),
            email: email.map(str::to_owned),
            plan: plan.map(str::to_owned),
        });
    }
    Ok(out)
}

/// The proxy's pooled credentials (`<planner.seats_dir>/codex/auth`, the directory the proxy serves and keeps refreshed),
/// read through the same policy-filtered census the budget pass reads (`legacy_census`): a withheld login never comes
/// back, a disabled or non-codex record is skipped, and twin files of one login (same account and user) count once, the
/// first that holds a token, as codexbudget's census folds them. Each is bound to its member digest like the snapshot's.
pub fn pooled_accounts(root: &Path, s: &Settings) -> Result<Vec<NativeAccount>, String> {
    let p = credhomes::paths(s, &s.path(root, "planner.seats_dir"), None);
    let census = crate::codexstore::Store::new(root).legacy_census(&p.codex_pool);
    if census.unknown() {
        return Err(format!("the proxy pool did not read ({})", census.error.as_deref().unwrap_or("unread")));
    }
    let truthy = |v: Option<&Value>| matches!(v, Some(Value::Bool(true))) || v.and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("true"));
    let mut out: Vec<NativeAccount> = Vec::new();
    for (name, rec) in census.records {
        let Some(Value::Object(obj)) = rec else { continue };
        if obj.get("type").and_then(Value::as_str) != Some("codex") || truthy(obj.get("disabled")) {
            continue;
        }
        let wrapped = json!({"tokens": Value::Object(obj.clone())});
        let (id, user) = (credhomes::identity(&wrapped), credhomes::user_id(&wrapped));
        let text = |k: &str| obj.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let Some(acct) = text("account_id").or(id.account_id) else { continue };
        let member = credhomes::member_id(Some(&acct), user.as_deref(), None);
        let token = text("access_token");
        if let Some(twin) = out.iter_mut().find(|a| a.member == member) {
            if twin.token.is_none() && token.is_some() {
                twin.token = token;
                twin.name = name;
            }
            continue;
        }
        out.push(NativeAccount { member, name, account: acct, token, email: text("email").or(id.email), plan: id.plan });
    }
    Ok(out)
}

/// The credentials the pass acts with, and one line saying where they came from. The proxy pool's credential serves
/// every member the pool names, since the proxy keeps it fresh. The native snapshot answers only for a member the
/// pool does not name. An unread pool falls back to the snapshot whole and says so.
pub fn acting_accounts(
    pooled: Result<Vec<NativeAccount>, String>,
    native: Result<Vec<NativeAccount>, String>,
) -> (Result<Vec<NativeAccount>, String>, String) {
    match (pooled, native) {
        (Ok(pool), Ok(snap)) => {
            let from_pool = pool.len();
            let mut out = pool;
            let extra: Vec<NativeAccount> = snap.into_iter().filter(|n| !out.iter().any(|p| p.member == n.member)).collect();
            let from_snap = extra.len();
            out.extend(extra);
            (Ok(out), format!("credentials: {from_pool} from the proxy pool, {from_snap} from the native snapshot (members the pool does not name)"))
        }
        (Ok(pool), Err(why)) => {
            let n = pool.len();
            (Ok(pool), format!("credentials: {n} from the proxy pool; the native snapshot did not read ({why})"))
        }
        (Err(why), Ok(snap)) => {
            let n = snap.len();
            (Ok(snap), format!("credentials: {n} from the native snapshot only; {why}"))
        }
        (Err(pool_why), Err(snap_why)) => (Err(format!("{snap_why}; {pool_why}")), String::new()),
    }
}

#[derive(Clone, Debug)]
pub struct NativeAccount {
    pub member: String,
    pub name: String,
    pub account: String,
    pub token: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,
}

/// The vendor base from `codexbudget.usage_url` (its `/usage` suffix dropped), or None when it is
/// not an https origin + path ending in `/usage`. An absent key is the shipped default
/// (settings.rs); an explicit empty string is no base, so the pass sends nothing.
pub fn url_base(s: &Settings) -> Option<String> {
    let url = s.text("codexbudget.usage_url");
    if !url.starts_with("https://") || url.contains(['?', '#']) || !url.ends_with("/usage") {
        return None;
    }
    Some(url.trim_end_matches("/usage").trim_end_matches('/').to_owned())
}

fn ledger_path(root: &Path) -> std::path::PathBuf {
    root.join(".state").join(core::LEDGER_NAME)
}

/// Budget readings from `.state/codex-pool-budget.json`: (ts, member_plans, rows), or None when unread.
pub fn read_budget(root: &Path) -> Option<(f64, Map<String, Value>, Vec<Value>)> {
    let raw = fleetd_infra::filecache::read_bounded(&root.join(".state").join(BUDGET_NAME), STATE_MAX_BYTES).ok()?;
    let doc: Value = fleetd_infra::json::decode(&raw).ok()?;
    let ts = doc.get("ts").and_then(Value::as_f64)?;
    let plans = doc.get("member_plans").and_then(Value::as_object)?.clone();
    let rows = doc.get("rows").and_then(Value::as_array)?.clone();
    Some((ts, plans, rows))
}

/// What one pass found and did.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// One line per member considered: the member named and either what was spent or why not now.
    pub lines: Vec<String>,
    pub spent: bool,
    pub member: Option<String>,
    /// What the owner is told: one notice per credit spent and one per empty week kept as it is.
    pub notices: Vec<Notice>,
    /// Each member judged, and whether its week is empty by the latest look at it.
    pub weeks: BTreeMap<String, bool>,
    /// The auth file a spent credit just refilled (its budget row's `file`): the proxywatch pass clears every proxy's
    /// quota cooldown on it (proxyquota.rs).
    pub refilled: Option<String>,
}

/// One notice to the owner. `reason` is why an empty week was left as it is, None for a spent credit. `key` names the one row
/// it makes: a spend by its redeem request, a held week by the account and the week it stands in. `provisional` marks the
/// reason a 429 alone gives (the vendor names no wall reason), which waits for the credit reading before it is told.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub member: String,
    pub reason: Option<String>,
    pub provisional: bool,
    pub key: String,
    pub text: String,
}

/// Where a notice goes: one row in the `seats` room, and the owner's digest.
#[allow(clippy::type_complexity)]
pub struct Sink<'a> {
    pub room: &'a str,
    pub post: &'a dyn Fn(&str, &str, &str) -> Result<(), String>,
    pub push: Option<&'a dyn Fn(&str, &str, &str, &str) -> bool>,
}

/// The push kind of a notice. `notify.phone_kinds` does not name it, so it waits in the digest and rings no phone.
const PUSH_KIND: &str = "notice";

/// The reasons that say nothing new: the cool-down follows fleet's own spend, and a ledger another pass holds is free again
/// at the next one.
fn passing(reason: &str) -> bool {
    matches!(reason, core::R_COOLDOWN | core::R_LEDGER_UNKNOWN | core::R_LEDGER_LOCKED)
}

/// How long a week held with only the 429's reason waits for the reset-credit reading before it is told with what is known.
const HELD_WAIT_S: f64 = 300.0;

/// An empty week kept as it is. The account and its weekly window alone tell the row apart, so a stronger reason for the
/// same week is the same row, not a second one; the reading's own reset time dates the week, so next week is a new row.
fn held_notice(member: &str, row: &Value, reason: &str, detail: &str) -> Notice {
    let week = core::weekly_window(row).and_then(|w| w.get("reset_at")).and_then(Value::as_f64).map_or(0, |at| (at / 86_400.0) as i64);
    Notice {
        member: member.to_owned(),
        reason: Some(reason.to_owned()),
        provisional: reason == core::R_REACHED_UNKNOWN,
        key: format!("codex-reset-held:{member}:{week}"),
        text: format!("[codex reset] account {} has used 100% of its week and no reset was spent on it: {detail}", short(member)),
    }
}

fn spent_notice(member: &str, request: &str, outcome: &str) -> Notice {
    Notice {
        member: member.to_owned(),
        reason: None,
        provisional: false,
        key: format!("codex-reset-spent:{member}:{request}"),
        text: format!("[codex reset] one reset credit was spent on account {}, which had used 100% of its week (the vendor answered {outcome})", short(member)),
    }
}

fn short(member: &str) -> String { member.chars().take(8).collect() }

/// The production `core::Send` without an `Arc`: hands out the `curl_send` function pointer.
#[allow(clippy::type_complexity)]
pub fn send() -> impl Fn(&str, &str, Option<&str>, Option<&[u8]>) -> Result<(u16, Vec<u8>), String> {
    core::curl_send
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate(
    root: &Path,
    k: &Settings,
    budget: &Value,
    send: &core::Send<'_>,
    now: f64,
    accounts: &[NativeAccount],
    base_url: Option<&str>,
) -> Report {
    let mut rep = Report::default();
    let Some((floor_s, stagger_s)) = settings(k) else {
        rep.lines.push("codex.autoreset is off (or its guard settings are invalid): nothing read, nothing spent".into());
        return rep;
    };
    let Some(base_url) = base_url else {
        rep.lines.push("codexbudget.usage_url names no https /usage base: nothing spent".into());
        return rep;
    };
    let Some(ts) = budget.get("ts").and_then(Value::as_f64).filter(|t| t.is_finite()) else {
        rep.lines.push("the budget reading carries no numeric ts: nothing spent".into());
        return rep;
    };
    let age_s = now - ts;
    if !age_s.is_finite() || !(0.0..=core::GATE_MAX_AGE_S).contains(&age_s) {
        rep.lines.push(format!("the budget reading is {:.0}s old, past the {:.0}s bound: nothing spent", age_s, core::GATE_MAX_AGE_S));
        return rep;
    }
    let Some(plans) = budget.get("member_plans").and_then(Value::as_object).filter(|p| !p.is_empty()) else {
        rep.lines.push("the budget carries no complete member_plans census: nothing spent".into());
        return rep;
    };
    if plans.values().any(|v| v.as_str().map(str::trim).is_none_or(str::is_empty)) {
        rep.lines.push("member_plans has a blank plan: nothing spent".into());
        return rep;
    }
    let Some(attempts) = core::read_attempts(&ledger_path(root)) else {
        rep.lines.push("the reset-attempt ledger did not read: nothing spent".into());
        return rep;
    };
    let mut by_member: std::collections::BTreeMap<&str, Vec<&NativeAccount>> = Default::default();
    for a in accounts {
        by_member.entry(a.member.as_str()).or_default().push(a);
    }
    // Each member is judged on its own reading. A login the budget did not read has none, so it is named and never reset; it
    // counts for the gap between two Pro refills, as a Pro one when its plan is not known.
    let mut peers = plans.clone();
    for (&member, logins) in &by_member {
        if plans.contains_key(member) { continue; }
        for a in logins {
            rep.lines.push(format!("login {} ({}): the budget has no reading of it, so it is left out", short(member), a.name));
        }
        // Only an unambiguous non-Pro reading may waive the gap. Never let file order decide it.
        let plan = match logins.as_slice() {
            [a] => a.plan.as_deref().map(str::trim).unwrap_or_default().to_ascii_lowercase(),
            _ => String::new(),
        };
        peers.insert(member.to_owned(), json!(match plan.as_str() { "team" | "plus" => plan.as_str(), _ => "pro" }));
    }
    let Some(rows) = budget.get("rows").and_then(Value::as_array) else {
        rep.lines.push("the budget carries no rows: nothing spent".into());
        return rep;
    };
    let mut row_by_member: std::collections::BTreeMap<String, &Value> = Default::default();
    for row in rows {
        let Some(r) = row.as_object() else { rep.lines.push("a budget row is not an object: nothing spent".into()); return rep; };
        let acct = r.get("account_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let user = r.get("user_id").and_then(Value::as_str);
        let Some(acct) = acct else { continue };
        let m = credhomes::member_id(Some(acct), user, None);
        if !plans.contains_key(&m) {
            continue;
        }
        if row_by_member.insert(m.clone(), row).is_some() {
            return Report { lines: vec![format!("member {} appears twice in the budget: nothing spent", short(&m))], ..Report::default() };
        }
    }
    // The pool probe writes codex-pool-budget.json on the full-pass period while this pass runs every
    // minute, so a member whose week sits at/near the soft ceiling — or that a standing stated Codex
    // weekly wall names — is re-read live once per pass before it is judged.
    let ceiling = 90.0;
    let (stated_rows, stated_why) = crate::stated::load_at(&crate::stated::path(root));
    if let Some(why) = stated_why {
        rep.lines.push(format!("the stated-usage ledger did not fully read ({why}): a walled member may go unrefreshed this pass"));
    }
    let walled: BTreeSet<String> = crate::stated::walls(&stated_rows, now, 100.0, crate::stated::ttl_s(k))
        .into_iter()
        .filter(|w| w.window == "weekly" && crate::stated::meter_family(&w.family, k) == "codex")
        .map(|w| w.account.trim().to_lowercase())
        .collect();
    for (member, _) in plans {
        if !row_by_member.contains_key(member) {
            continue;
        }
        let Some(&[acct]) = by_member.get(member.as_str()).map(Vec::as_slice).filter(|a| a.iter().all(|a| a.token.is_some())) else {
            rep.lines.push(format!("member {}: no single usable pooled credential: nothing spent", short(member)));
            continue;
        };
        let standing = row_by_member[member];
        let weekly_pct = core::weekly_window(standing).and_then(|w| w.get("used_percent")).and_then(Value::as_f64);
        let near = weekly_pct.is_some_and(|u| u >= ceiling);
        let walled_hit = [standing.get("email").and_then(Value::as_str), standing.get("account_id").and_then(Value::as_str)]
            .into_iter().flatten().any(|a| walled.contains(&a.trim().to_lowercase()));
        let mut fresh: Option<Value> = None;
        if weekly_pct.is_none_or(|u| u < core::WEEKLY_EXHAUSTED_PCT) && (near || walled_hit) {
            let why = if near { format!("its {:.0}s-old reading sits at/near the {:.0}% weekly ceiling", age_s, ceiling) }
                else { format!("a stated Codex weekly wall names it and its reading is {:.0}s old", age_s) };
            let mail = acct.email.as_deref().unwrap_or("?");
            match send(&format!("{base_url}/usage"), acct.token.as_deref().unwrap_or(""), Some(acct.account.as_str()), None) {
                Ok((200, body)) => match fleetd_infra::json::decode::<Value>(&body).ok()
                    .and_then(|d| crate::codexbudget::refresh_row(standing, &d, now, ceiling)) {
                    Some(r) => { fresh = Some(r); rep.lines.push(format!("member {} ({mail}): {why} — re-read live", short(member))); }
                    None => rep.lines.push(format!("member {} ({mail}): {why} — the fresh look did not read; the standing reading judges", short(member))),
                },
                Ok((code, _)) => rep.lines.push(format!("member {} ({mail}): {why} — the fresh look answered http_{code}; the standing reading judges", short(member))),
                Err(e) => rep.lines.push(format!("member {} ({mail}): {why} — the fresh look failed ({e}); the standing reading judges", short(member))),
            }
        }
        let row = fresh.as_ref().unwrap_or(standing);
        let my_attempts: Vec<Value> = core::attempts_for(&attempts, member).into_iter().cloned().collect();
        let decision = core::decide(Some(row), Some(if fresh.is_some() { 0.0 } else { age_s }), None, Some(&my_attempts), now, None, None,
                                    core::GATE_MAX_AGE_S, core::CONSUME_COOLDOWN_S, core::REFUSAL_FLOOR_S, core::REFUSAL_RUN_MAX, floor_s);
        let week_empty = core::weekly_window(row).and_then(|w| w.get("used_percent")).and_then(Value::as_f64).is_some_and(|u| u >= core::WEEKLY_EXHAUSTED_PCT);
        rep.weeks.insert(member.clone(), week_empty);
        if decision.action == core::NEED_CREDITS {
            let credit = core::list_credits(send, Some(base_url), acct.token.as_deref().unwrap_or(""), Some(acct.account.as_str()), core::TIMEOUT_S);
            let after = core::decide(Some(row), Some(age_s), Some(&credit), Some(&my_attempts), now, None, None,
                                     core::GATE_MAX_AGE_S, core::CONSUME_COOLDOWN_S, core::REFUSAL_FLOOR_S, core::REFUSAL_RUN_MAX, floor_s);
            if after.action == core::CONSUME {
                run_one(&mut rep, member, row, acct, after, attempts, &peers, stagger_s, now, send, base_url, root, age_s);
                return rep;
            }
            rep.lines.push(format!("member {} ({}): not now — {} ({})", short(member), acct.email.as_deref().unwrap_or("?"), after.detail, after.reason));
            if week_empty && !passing(after.reason) {
                rep.notices.push(held_notice(member, row, after.reason, &after.detail));
            }
            continue;
        }
        rep.lines.push(format!("member {} ({}): not now — {} ({})", short(member), acct.email.as_deref().unwrap_or("?"), decision.detail, decision.reason));
        if week_empty && !passing(decision.reason) {
            rep.notices.push(held_notice(member, row, decision.reason, &decision.detail));
        }
    }
    rep
}

#[allow(clippy::too_many_arguments)]
fn run_one(
    rep: &mut Report,
    member: &str,
    row: &Value,
    acct: &NativeAccount,
    decision: core::Decision,
    attempts: Vec<Value>,
    peers: &Map<String, Value>,
    stagger_s: f64,
    now: f64,
    send: &core::Send<'_>,
    base_url: &str,
    root: &Path,
    age_s: f64,
) {
    if let Some(hold) = core::autoreset_stagger(member, peers, Some(&attempts), now, stagger_s) {
        rep.lines.push(format!("member {} ({}): not now — {}", short(member), acct.email.as_deref().unwrap_or("?"), hold));
        rep.notices.push(held_notice(member, row, &hold, &hold));
        return;
    }
    // The reading is up to an hour old and the owner redeems by hand too: look at the account itself before spending.
    let week = match send(&format!("{base_url}/usage"), acct.token.as_deref().unwrap_or(""), Some(acct.account.as_str()), None) {
        Ok((200, body)) => fleetd_infra::json::decode::<Value>(&body).ok().and_then(|d| crate::codexbudget::weekly_used(&d, now)),
        _ => None,
    };
    if week.is_none_or(|used| used < core::WEEKLY_EXHAUSTED_PCT) {
        let found = week.map_or("did not read".to_owned(), |used| format!("says {used:.0}% of the week is used"));
        rep.lines.push(format!("member {} ({}): not now — a fresh look {found}; the reading of {:.0}s ago said it was spent", short(member), acct.email.as_deref().unwrap_or("?"), age_s));
        // A week that is not empty after all is nothing to tell.
        match week {
            Some(_) => { rep.weeks.insert(member.to_owned(), false); }
            None => rep.notices.push(held_notice(member, row, "fresh-look-unread", "the vendor's answer to a fresh look at the account did not read")),
        }
        return;
    }
    // One spender at a time, from the last look at the attempts to the settled row.
    let ledger = ledger_path(root);
    let held = fleetd_infra::fs::chain::lock(&ledger, Instant::now() + LOCK_WAIT, LOCK_POLL);
    if held.is_err() || core::read_attempts(&ledger).as_ref() != Some(&attempts) {
        rep.lines.push(format!("member {} ({}): not now — another pass is at the attempt ledger ({})", short(member), acct.email.as_deref().unwrap_or("?"), core::R_LEDGER_LOCKED));
        return;
    }
    let key = match (&decision.reuse_key, fleetd_infra::crypto::random_bytes::<16>()) {
        (Some(key), _) => key.clone(),
        (None, Ok(nonce)) => core::mint_key(&nonce),
        (None, Err(e)) => {
            rep.lines.push(format!("member {} ({}): not now — no key of its own could be made ({e})", short(member), acct.email.as_deref().unwrap_or("?")));
            rep.notices.push(held_notice(member, row, "no-request-key", &format!("no request key could be made ({e})")));
            return;
        }
    };
    let members = vec![member.to_owned()];
    let pending = core::attempt_row(&members, &key, core::OUTCOME_PENDING, core::AUTORESET, decision.reuse_key.is_some(), None, now, acct.email.as_deref());
    if let Some(p) = pending.as_ref() {
        if core::append_attempt(&ledger, p).is_err() {
            rep.lines.push(format!("member {} ({}): not now — the attempt ledger is not writable ({})", short(member), acct.email.as_deref().unwrap_or("?"), core::R_JOURNAL_UNWRITABLE));
            rep.notices.push(held_notice(member, row, core::R_JOURNAL_UNWRITABLE, "the attempt ledger is not writable"));
            return;
        }
    }
    let ans = core::consume(send, Some(base_url), acct.token.as_deref().unwrap_or(""), Some(acct.account.as_str()), &key, core::TIMEOUT_S);
    let settled = core::attempt_row(&members, &key, ans.outcome, core::AUTORESET, decision.reuse_key.is_some(), ans.note.as_deref(), now, acct.email.as_deref());
    if let Some(s) = settled {
        let _ = core::append_attempt(&ledger, &s);
    }
    let ok = core::SPENT_OUTCOMES.contains(&ans.outcome);
    rep.spent = ok;
    rep.member = Some(member.to_owned());
    rep.lines.push(format!(
        "member {} ({}): {} — vendor answered {}{}",
        short(member),
        acct.email.as_deref().unwrap_or("?"),
        if ok { "RESET SPENT" } else { "not now — no reset spent" },
        ans.outcome,
        if ok { ", recorded" } else { ", UNKNOWN is not a redeemed reset and retries reuse its key" }
    ));
    if ok {
        rep.refilled = row.get("file").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned);
    }
    rep.notices.push(if ok {
        rep.weeks.insert(member.to_owned(), false);
        spent_notice(member, &key, ans.outcome)
    } else {
        held_notice(member, row, ans.outcome, &format!("the vendor answered {}; a retry repeats the same request, so it cannot spend twice", ans.outcome))
    });
}

/// The resident pass: reads settings, budget and native store; when `codex.autoreset.enabled` is
/// on, evaluates one pass and writes `.state/codex-autoreset.json` (the record that names the
/// member it would reset and why not now). With a `sink`, each new notice goes once to the room and to the owner's digest;
/// a spend no door took is kept in that record and told by a later pass. Returns the report; never panics.
pub fn resident_pass(root: &Path, s: &Settings, now: f64, send: &core::Send<'_>, sink: Option<&Sink<'_>>) -> Report {
    let mut rep = Report::default();
    if settings(s).is_none() {
        return rep;
    }
    let Some((ts, plans, rows)) = read_budget(root) else {
        rep.lines.push("the codex budget reading did not read: nothing spent".into());
        let told = read_told(root, &mut rep);
        write_state(root, now, &rep, &told);
        return rep;
    };
    let budget = json!({"ts": ts, "member_plans": plans, "rows": rows});
    let (accounts, source) = acting_accounts(pooled_accounts(root, s), native_accounts(root));
    let base = url_base(s);
    rep = match accounts {
        Ok(a) => evaluate(root, s, &budget, send, now, &a, base.as_deref()),
        Err(why) => Report { lines: vec![format!("{why}: nothing spent")], ..Report::default() },
    };
    if !source.is_empty() {
        rep.lines.insert(0, source);
    }
    let mut told = read_told(root, &mut rep);
    tell(&rep, &mut told, sink, now);
    write_state(root, now, &rep, &told);
    rep
}

/// What the owner has been told: the week keys told per member whose week stands empty, when each
/// provisional (429-only) week first came into view, and the spends no door took yet.
#[derive(Clone, Debug, Default, PartialEq)]
struct Told {
    held: BTreeMap<String, BTreeSet<String>>,
    waited: BTreeMap<String, f64>,
    owed: Vec<Notice>,
}

fn read_told(root: &Path, rep: &mut Report) -> Told {
    let doc = match fleetd_infra::fs::read_regular(&root.join(".state").join(STATE_NAME)).map(|b| fleetd_infra::json::decode::<Value>(&b)) {
        Ok(Ok(doc)) => doc,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        // Telling a week twice is better than never, so the pass goes on and says it.
        _ => {
            rep.lines.push("what the owner was told before did not read: a week may be told again, and a spend still owed to a door is lost here (the attempt ledger holds it)".into());
            Value::Null
        }
    };
    let text = |row: &Value, key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    Told {
        held: doc["told"]["held"].as_object().into_iter().flatten().map(|(m, r)| (m.clone(), r.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect())).collect(),
        waited: doc["told"]["waited"].as_object().into_iter().flatten().filter_map(|(m, w)| Some((m.clone(), w.as_f64()?))).collect(),
        owed: doc["told"]["owed"].as_array().into_iter().flatten()
            .filter_map(|n| Some(Notice { member: text(n, "member")?, reason: None, provisional: false, key: text(n, "key")?, text: text(n, "text")? })).collect(),
    }
}

/// Tell what is new. A spend stays owed until both doors took it; a week kept as it is is told once —
/// the account and its weekly window alone tell the row apart, so a stronger reason for the same week
/// is the same row, not a second one. A week held with only the 429's reason waits `HELD_WAIT_S` for
/// the reset-credit reading before it is said with whatever is then known; a week that is no longer
/// empty forgets them.
fn tell(rep: &Report, told: &mut Told, sink: Option<&Sink<'_>>, now: f64) {
    told.held.retain(|member, _| rep.weeks.get(member) != Some(&false));
    told.waited.retain(|member, _| rep.weeks.get(member) != Some(&false));
    told.owed.extend(rep.notices.iter().filter(|n| n.reason.is_none()).cloned());
    let Some(sink) = sink else { return };
    // The room takes a key once, so a retry after the digest failed makes no second row.
    let took = |n: &Notice| (sink.post)(sink.room, &n.text, &n.key).is_ok()
        && sink.push.as_ref().is_none_or(|push| push(&n.text, PUSH_KIND, "proxywatch", "Codex reset"));
    told.owed.retain(|n| !took(n));
    for n in rep.notices.iter().filter(|n| n.reason.is_some()) {
        let told_week = told.held.get(&n.member).is_some_and(|weeks| weeks.contains(&n.key));
        if n.provisional {
            let first = *told.waited.entry(n.member.clone()).or_insert(now);
            if now - first < HELD_WAIT_S || told_week {
                continue;
            }
        } else if told_week {
            // A stronger reason for a week already told: the row stands, it is not a second notice.
            told.waited.remove(&n.member);
            continue;
        }
        if !took(n) {
            continue;
        }
        told.waited.remove(&n.member);
        told.held.entry(n.member.clone()).or_default().insert(n.key.clone());
    }
}

// writes: fleet's own
fn write_state(root: &Path, now: f64, rep: &Report, told: &Told) {
    let path = root.join(".state").join(STATE_NAME);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let owed: Vec<Value> = told.owed.iter().map(|n| json!({"member": n.member, "key": n.key, "text": n.text})).collect();
    let doc = json!({"v": 1, "ts": now, "spent": rep.spent, "member": rep.member, "lines": rep.lines, "told": {"held": told.held, "waited": told.waited, "owed": owed}});
    let bytes = fleetd_infra::json::encode(&doc).unwrap_or_default();
    let _ = fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o644 });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn fixture(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("codex-autoreset-{label}-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(root.join("codex")).unwrap();
        root
    }

    fn member_state(root: &Path, acct: &str, user: &str, token: &str, email: &str) {
        let m = credhomes::member_id(Some(acct), Some(user), None);
        let doc = json!({"version": 1, "members": {format!("{email}.json"): {"identity": {"account": acct, "user": user, "email": email, "plan": "pro"}, "oauth": {"access_token": token}, "disabled": false}}, "attempts": [], "imports": {}});
        std::fs::write(root.join("codex/state.json"), doc.to_string()).unwrap();
        let _ = m;
    }

    fn settings(enabled: bool) -> Settings {
        Settings::from_doc(serde_json::from_value(json!({"codex.autoreset.enabled": enabled})).unwrap())
    }

    fn budget(member: &str, row: Value) -> Value {
        let mut plans = Map::new();
        plans.insert(member.to_owned(), json!("pro"));
        json!({"ts": 1_797_000_000.0, "member_plans": plans, "rows": [row]})
    }

    fn weekly_row(used: f64, reset_after: f64, reached: Option<&str>) -> Value {
        let mut row = json!({"account_id": "acct-1", "user_id": "user-1", "email": "a@example.invalid", "plan": "pro",
            "state": if used >= 100.0 { "exhausted" } else { "ok" }, "status": if used >= 100.0 { "blocked" } else { "allowed" },
            "allowed": used < 100.0, "longest_pct": used,
            "reset_credits": {"available": 1, "applicable": 1, "bonus": 0},
            "windows": [{"label": "7d", "seconds": 604800, "used_percent": used, "reset_after_seconds": reset_after, "reset_at": 1_797_400_000},
                        {"label": "5h", "seconds": 18000, "used_percent": 10.0, "reset_after_seconds": 600, "reset_at": 1_797_100_000}]});
        if let Some(r) = reached { row["reached_type"] = json!(r); }
        row
    }


    #[test]
    fn a_stale_snapshot_token_does_not_hold_a_full_week_the_proxy_pool_can_reset() {
        let root = fixture("pooltoken");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        // The snapshot's credential for the member, stale.
        let snapshot = || Ok(vec![NativeAccount { member: member.clone(), name: "member-a.json".into(), account: "acct-1".into(),
            token: Some("tok-stale-11111".into()), email: None, plan: Some("pro".into()) }]);
        let pool = root.join("seats/codex/auth");
        std::fs::create_dir_all(&pool).unwrap();
        let fresh = "a.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF91c2VyX2lkIjoidXNlci0xIiwiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC0xIn19.fresh";
        std::fs::write(pool.join("codex-a.json"), json!({"type": "codex", "account_id": "acct-1",
            "access_token": fresh, "disabled": false}).to_string()).unwrap();
        let calls = Mutex::new(Vec::<String>::new());
        let send = |u: &str, t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            if t != fresh {
                return Ok((401, br#"{"detail":"unauthorized"}"#.to_vec()));
            }
            match body {
                None if u.ends_with("/usage") => Ok((200, usage_body(100))),
                None => Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec())),
                Some(b) => {
                    calls.lock().unwrap().push(String::from_utf8_lossy(b).into_owned());
                    Ok((200, br#"{"code": "reset"}"#.to_vec()))
                }
            }
        };
        let row = || weekly_row(100.0, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED));
        // The snapshot alone, as main acts: the listing is refused and the full week is held.
        let snap: Vec<NativeAccount> = snapshot().unwrap();
        let held = evaluate(&root, &settings(true), &budget(&member, row()), &send, 1_797_000_100.0, &snap, Some("https://chatgpt.com/backend-api/wham"));
        assert!(!held.spent && held.lines.iter().any(|l| l.contains(core::R_CREDITS_UNREAD)), "{held:?}");
        // The acting set takes the pool's credential for that member, so the same week is reset.
        let (accounts, source) = acting_accounts(pooled_accounts(&root, &settings(true)), snapshot());
        let accounts = accounts.unwrap();
        assert_eq!(accounts.len(), 1, "one credential per member: {accounts:?}");
        assert_eq!(accounts[0].token.as_deref(), Some(fresh));
        assert!(source.contains("1 from the proxy pool, 0 from the native snapshot"), "{source}");
        let rep = evaluate(&root, &settings(true), &budget(&member, row()), &send, 1_797_000_200.0, &accounts, Some("https://chatgpt.com/backend-api/wham"));
        assert!(rep.spent, "{rep:?}");
        assert_eq!(calls.lock().unwrap().len(), 1, "exactly one consume call");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_member_the_pool_does_not_name_keeps_its_snapshot_credential_and_a_disabled_pool_login_is_not_offered() {
        let root = fixture("poolmix");
        let snapshot = Ok(vec![NativeAccount { member: credhomes::member_id(Some("acct-9"), Some("user-9"), None), name: "z.json".into(),
            account: "acct-9".into(), token: Some("tok-snap-99999".into()), email: None, plan: Some("team".into()) }]);
        let pool = root.join("seats/codex/auth");
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(pool.join("codex-off.json"), json!({"type": "codex", "account_id": "acct-1", "access_token": "a.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF91c2VyX2lkIjoidXNlci0xIiwiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC0xIn19.fresh",
            "disabled": true}).to_string()).unwrap();
        let (accounts, source) = acting_accounts(pooled_accounts(&root, &settings(true)), snapshot);
        let accounts = accounts.unwrap();
        assert_eq!(accounts.iter().map(|a| a.account.as_str()).collect::<Vec<_>>(), vec!["acct-9"], "{accounts:?}");
        assert!(source.contains("0 from the proxy pool, 1 from the native snapshot"), "{source}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_full_week_with_three_days_left_spends_one_credit_and_records_the_key() {
        let root = fixture("spend");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let row = weekly_row(100.0, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED));
        let calls = Mutex::new(Vec::<String>::new());
        let send = |u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            match body {
                None if u.ends_with("/usage") => Ok((200, usage_body(100))),
                None => Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec())),
                Some(b) => {
                    calls.lock().unwrap().push(String::from_utf8_lossy(b).into_owned());
                    Ok((200, br#"{"code": "reset"}"#.to_vec()))
                }
            }
        };
        let accounts = native_accounts(&root).unwrap();
        let rep = evaluate(&root, &settings(true), &budget(&member, row), &send, 1_797_000_100.0, &accounts, Some("https://chatgpt.com/backend-api/wham"));
        assert!(rep.spent, "{rep:?}");
        assert_eq!(calls.lock().unwrap().len(), 1, "exactly one consume call");
        let rows = core::read_attempts(&ledger_path(&root)).unwrap();
        assert_eq!(rows.len(), 2, "pending row written first, then settled: {rows:?}");
        assert_eq!(rows[0]["outcome"], core::OUTCOME_PENDING);
        assert_eq!(rows[0]["redeem_request_id"], rows[1]["redeem_request_id"], "same key on the settled row");
        assert_eq!(rows[1]["outcome"], core::OUTCOME_RESET);
        // A second pass does not spend again.
        let rep2 = evaluate(&root, &settings(true), &budget(&member, weekly_row(100.0, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED))), &send, 1_797_000_200.0, &accounts, Some("https://chatgpt.com/backend-api/wham"));
        assert!(!rep2.spent, "{rep2:?}");
        assert_eq!(calls.lock().unwrap().len(), 1, "none twice");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The vendor's usage answer with the week at `used` percent.
    fn usage_body(used: i64) -> Vec<u8> {
        json!({"rate_limit": {"allowed": used < 100, "limit_reached": used >= 100,
            "primary_window": {"used_percent": 10, "limit_window_seconds": 18000, "reset_at": 1_797_100_000},
            "secondary_window": {"used_percent": used, "limit_window_seconds": 604800, "reset_at": 1_797_400_000}},
            "rate_limit_reached_type": if used >= 100 { json!(core::RATE_LIMIT_REACHED) } else { Value::Null }}).to_string().into_bytes()
    }

    #[test]
    fn a_week_that_is_not_empty_is_never_reset_though_the_five_hour_window_refuses() {
        // The five-hour window is full, so the vendor refuses the account, and 8% of its week is left.
        let root = fixture("nearwall");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let mut row = weekly_row(92.0, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED));
        row["allowed"] = json!(false);
        row["windows"][1]["used_percent"] = json!(100.0);
        let calls = Mutex::new(0);
        let send = |u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            if body.is_some() { *calls.lock().unwrap() += 1; return Ok((200, br#"{"code": "reset"}"#.to_vec())); }
            if u.ends_with("/usage") { return Ok((200, usage_body(92))); }
            Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec()))
        };
        let rep = evaluate(&root, &settings(true), &budget(&member, row), &send, 1_797_000_100.0, &native_accounts(&root).unwrap(), Some("https://vendor.invalid/wham"));
        assert!(!rep.spent && *calls.lock().unwrap() == 0, "{rep:?}");
        assert!(rep.lines.iter().any(|l| l.contains("weekly-not-exhausted")), "{rep:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_week_refilled_since_the_reading_is_not_reset_again() {
        // The owner redeemed by hand after the budget was read: the reading still says 100%, the vendor says 3%. An answer
        // that does not read spends nothing either.
        for answer in [Ok((200u16, usage_body(3))), Ok((200, b"{}".to_vec())), Ok((503, Vec::new())), Err("no route".to_owned())] {
            let root = fixture("refilled");
            let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
            member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
            let calls = Mutex::new(0);
            let send = |u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
                if body.is_some() { *calls.lock().unwrap() += 1; return Ok((200, br#"{"code": "reset"}"#.to_vec())); }
                if u.ends_with("/usage") { return answer.clone(); }
                Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec()))
            };
            let row = weekly_row(100.0, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED));
            let rep = evaluate(&root, &settings(true), &budget(&member, row), &send, 1_797_000_100.0, &native_accounts(&root).unwrap(), Some("https://vendor.invalid/wham"));
            assert!(!rep.spent && *calls.lock().unwrap() == 0, "{answer:?}: {rep:?}");
            assert!(core::read_attempts(&ledger_path(&root)).unwrap().is_empty(), "nothing was attempted: {rep:?}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A login the budget never read has no reading to act on: it is named and left alone, and it stops nobody else.
    #[test]
    fn a_login_the_budget_does_not_know_is_left_out_and_holds_nobody_back() {
        for (refilled, plan, duplicate, spent) in [
            (false, "pro", None, true),
            (true, "pro", None, false),
            (true, " Pro ", None, false),
            (true, "unknown", None, false),
            (true, "", None, false),
            (true, "team", None, true),
            (true, "pro", Some("plus"), false),
            (true, "plus", Some("pro"), false),
            (true, "plus", None, true),
        ] {
            let root = fixture("stranger");
            let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
            let stranger = credhomes::member_id(Some("acct-2"), Some("user-2"), None);
            let login = |n: u8| json!({"identity": {"account": format!("acct-{n}"), "user": format!("user-{n}"), "plan": "pro"}, "oauth": {"access_token": format!("tok-{n}")}});
            let mut store = json!({"version": 1, "members": {"known.json": login(1), "stranger.json": login(2)}, "attempts": [], "imports": {}});
            store["members"]["stranger.json"]["identity"]["plan"] = json!(plan);
            if let Some(other) = duplicate {
                store["members"]["twin.json"] = login(2);
                store["members"]["twin.json"]["identity"]["plan"] = json!(other);
            }
            std::fs::write(root.join("codex/state.json"), store.to_string()).unwrap();
            if refilled {
                let row = core::attempt_row(std::slice::from_ref(&stranger), "key-2", core::OUTCOME_RESET, core::AUTORESET, false, None, 1_796_996_400.0, None).unwrap();
                std::fs::write(ledger_path(&root), format!("{row}\n")).unwrap();
            }
            let calls = Mutex::new(Vec::new());
            let send = |u: &str, t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
                assert_eq!(t, "tok-1", "the stranger's login is never used");
                if body.is_some() { calls.lock().unwrap().push(()); return Ok((200, br#"{"code": "reset"}"#.to_vec())); }
                if u.ends_with("/usage") { return Ok((200, usage_body(100))); }
                Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec()))
            };
            let row = weekly_row(100.0, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED));
            let rep = evaluate(&root, &settings(true), &budget(&member, row), &send, 1_797_000_100.0, &native_accounts(&root).unwrap(), Some("https://vendor.invalid/wham"));
            assert_eq!((rep.spent, calls.lock().unwrap().len()), (spent, usize::from(spent)), "{rep:?}");
            assert!(rep.lines.iter().any(|l| l.contains(&format!("{} (stranger.json)", short(&stranger))) && l.contains("left out")), "{rep:?}");
            // The owner's gap between two Pro refills still counts a refill of the login left out.
            assert_eq!(rep.lines.iter().any(|l| l.contains("other-pro-refill-stagger")), !spent, "{plan:?} {duplicate:?}: {rep:?}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_pass_that_finds_another_one_spending_does_nothing() {
        let root = fixture("twopasses");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let ledger = ledger_path(&root);
        let held = fleetd_infra::fs::chain::lock(&ledger, std::time::Instant::now(), std::time::Duration::from_millis(5)).unwrap();
        let calls = Mutex::new(0);
        let send = |u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            if body.is_some() { *calls.lock().unwrap() += 1; return Ok((200, br#"{"code": "reset"}"#.to_vec())); }
            if u.ends_with("/usage") { return Ok((200, usage_body(100))); }
            Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec()))
        };
        let row = weekly_row(100.0, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED));
        let rep = evaluate(&root, &settings(true), &budget(&member, row), &send, 1_797_000_100.0, &native_accounts(&root).unwrap(), Some("https://vendor.invalid/wham"));
        assert!(!rep.spent && *calls.lock().unwrap() == 0, "{rep:?}");
        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn none_on_an_unknown_reading_or_a_five_hour_wall() {
        let root = fixture("nospend");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let send = |_u: &str, _t: &str, _a: Option<&str>, _b: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> { panic!("no vendor call expected") };
        let accounts = native_accounts(&root).unwrap();
        let unknown = json!({"account_id": "acct-1", "user_id": "user-1", "state": "unknown", "status": "unreadable", "longest_pct": null, "windows": []});
        let r1 = evaluate(&root, &settings(true), &budget(&member, unknown), &send, 1_797_000_100.0, &accounts, Some("https://chatgpt.com/backend-api/wham"));
        assert!(!r1.spent && r1.lines.iter().any(|l| l.contains("member") && l.contains("not now")), "{r1:?}");
        let five_h = json!({"account_id": "acct-1", "user_id": "user-1", "state": "exhausted", "longest_pct": 100.0, "allowed": false, "reached_type": core::RATE_LIMIT_REACHED,
            "reset_credits": {"available": 1, "applicable": 1}, "windows": [{"label": "5h", "seconds": 18000, "used_percent": 100.0, "reset_after_seconds": 600, "reset_at": 1_797_100_000}]});
        let r2 = evaluate(&root, &settings(true), &budget(&member, five_h), &send, 1_797_000_100.0, &accounts, Some("https://chatgpt.com/backend-api/wham"));
        assert!(!r2.spent, "{r2:?}");
        // A spent 5h reading with an ok weekly one is not a reset either.
        let mut ok_week = weekly_row(41.0, 5.0 * 86400.0, None);
        ok_week["windows"][1]["used_percent"] = json!(100.0);
        ok_week["windows"][1]["reset_at"] = json!(1_797_100_000);
        let r3 = evaluate(&root, &settings(true), &budget(&member, ok_week), &send, 1_797_000_100.0, &accounts, Some("https://chatgpt.com/backend-api/wham"));
        assert!(!r3.spent, "{r3:?}");
        assert!(core::read_attempts(&ledger_path(&root)).unwrap().is_empty(), "no ledger row when nothing was attempted");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_pass_names_the_member_and_why_not_now_when_off_or_healthy() {
        let root = fixture("names");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let doc = budget(&member, weekly_row(41.0, 5.0 * 86400.0, None));
        std::fs::write(root.join(".state/codex-pool-budget.json"), doc.to_string()).unwrap();
        let send = |_u: &str, _t: &str, _a: Option<&str>, _b: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> { panic!("no call") };
        let rep = resident_pass(&root, &settings(true), 1_797_000_100.0, &send, None);
        assert!(!rep.spent);
        assert!(rep.lines.iter().any(|l| l.contains(&member[..8]) && l.contains("weekly-not-exhausted")), "{rep:?}");
        let state: Value = serde_json::from_slice(&std::fs::read(root.join(".state/codex-autoreset.json")).unwrap()).unwrap();
        assert_eq!(state["spent"], false);
        assert!(state["lines"].as_array().unwrap().iter().any(|l| l.as_str().unwrap().contains(&member[..8])));
        // Off: reads nothing, writes nothing.
        std::fs::remove_file(root.join(".state/codex-autoreset.json")).unwrap();
        let off = resident_pass(&root, &settings(false), 1_797_000_100.0, &send, None);
        assert!(off.lines.is_empty() && !root.join(".state/codex-autoreset.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The room rows and digest pushes a pass made; a door in `down` refuses. The room takes each key once, as the chat does.
    #[derive(Default)]
    struct Doors { rows: Mutex<Vec<(String, String)>>, pushes: Mutex<Vec<(String, String)>>, down: Mutex<&'static str> }

    impl Doors {
        fn pass(&self, root: &Path, now: f64, send: &core::Send<'_>) -> Report {
            let post = |room: &str, text: &str, key: &str| {
                assert_eq!(room, "seats");
                if *self.down.lock().unwrap() == "room" { return Err("down".to_owned()); }
                let mut rows = self.rows.lock().unwrap();
                if !rows.iter().any(|(k, _)| k == key) { rows.push((key.to_owned(), text.to_owned())); }
                Ok(())
            };
            let push = |text: &str, kind: &str, source: &str, _title: &str| {
                assert_eq!(source, "proxywatch");
                if *self.down.lock().unwrap() == "push" { return false; }
                self.pushes.lock().unwrap().push((kind.to_owned(), text.to_owned()));
                true
            };
            resident_pass(root, &settings(true), now, send, Some(&Sink { room: "seats", post: &post, push: Some(&push) }))
        }
        fn counts(&self) -> (usize, usize) { (self.rows.lock().unwrap().len(), self.pushes.lock().unwrap().len()) }
    }

    /// A pool of one account whose week the budget reads at `used` percent, and what the vendor answers.
    fn pool(label: &str, used: f64) -> PathBuf {
        let root = fixture(label);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        reads(&root, 1_797_000_000.0, used, 1_797_400_000);
        root
    }

    fn reads(root: &Path, ts: f64, used: f64, reset_at: i64) {
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        let mut row = weekly_row(used, 5.0 * 86400.0, Some(core::RATE_LIMIT_REACHED));
        row["windows"][0]["reset_at"] = json!(reset_at);
        let mut doc = budget(&member, row);
        doc["ts"] = json!(ts);
        std::fs::write(root.join(".state/codex-pool-budget.json"), doc.to_string()).unwrap();
    }

    fn vendor(week: i64, credits: i64) -> Box<core::Send<'static>> {
        Box::new(move |u, _, _, body| Ok((200, match body {
            None if u.ends_with("/usage") => usage_body(week),
            None => json!({"available_count": credits, "credits": vec![json!({"status": "available", "is_supported_by_plan": true}); credits as usize]}).to_string().into_bytes(),
            Some(_) => br#"{"code": "reset"}"#.to_vec(),
        })))
    }

    /// Each spend is told once in the room and once in the digest, under a kind no phone rings for, and the next spend of the
    /// same account, a week on, is told too.
    #[test]
    fn every_spent_credit_is_told_once_and_rings_no_phone() {
        let (root, doors) = (pool("told-spend", 100.0), Doors::default());
        assert!(doors.pass(&root, 1_797_000_100.0, &vendor(100, 1)).spent);
        assert_eq!(doors.counts(), (1, 1));
        assert!(doors.rows.lock().unwrap()[0].1.contains("one reset credit was spent"), "{:?}", doors.rows.lock().unwrap());
        let phone = phone_kinds();
        assert!(doors.pushes.lock().unwrap().iter().all(|(kind, _)| !phone.contains(kind)), "{:?} rings a phone: {phone:?}", doors.pushes.lock().unwrap());
        assert!(!doors.pass(&root, 1_797_000_200.0, &vendor(100, 1)).spent);
        assert_eq!(doors.counts(), (1, 1), "a later pass says nothing");
        let week = 1_797_000_100.0 + 7.0 * 86400.0;
        reads(&root, week, 100.0, 1_797_400_000 + 7 * 86400);
        assert!(doors.pass(&root, week + 100.0, &vendor(100, 1)).spent);
        assert_eq!(doors.counts(), (2, 2), "the next spend is its own notice");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn phone_kinds() -> Vec<String> {
        let shipped: Value = serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../../fleetd-store/src/settings/shipped_fleet.json"))).unwrap();
        fn find<'v>(v: &'v Value, key: &str) -> Option<&'v Value> {
            v.as_object()?.iter().find_map(|(k, v)| if k == key { Some(v) } else { find(v, key) })
        }
        find(&shipped, "notify.phone_kinds").unwrap()["default"].as_array().unwrap().iter().map(|k| k.as_str().unwrap().to_owned()).collect()
    }

    /// A spend that a door did not take is told by a later pass, and the room gets it once.
    #[test]
    fn a_spend_no_door_took_is_told_later_and_once() {
        for (down, rows) in [("room", 0), ("push", 1)] {
            let (root, doors) = (pool(down, 100.0), Doors::default());
            *doors.down.lock().unwrap() = down;
            assert!(doors.pass(&root, 1_797_000_100.0, &vendor(100, 1)).spent);
            assert_eq!(doors.counts(), (rows, 0), "{down} is down");
            *doors.down.lock().unwrap() = "";
            doors.pass(&root, 1_797_000_200.0, &vendor(100, 1));
            doors.pass(&root, 1_797_000_300.0, &vendor(100, 1));
            assert_eq!(doors.counts(), (1, 1), "{down} is back");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A spent week is told once for its week: the 429's reason alone waits up to five minutes for the
    /// reset-credit reading, then says it once with what is known; a stronger reason later is not a
    /// second notice, the actual reset is a separate notice, and the next week is a new one.
    #[test]
    fn spent_week_waits_for_the_reason_and_tells_it_once() {
        let t = 1_797_000_100.0;
        for resolves in [true, false] {
            let (root, doors) = (pool("held-window-reason", 100.0), Doors::default());
            let path = root.join(".state/codex-pool-budget.json");
            let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            doc["rows"][0].as_object_mut().unwrap().remove("reached_type");
            std::fs::write(&path, doc.to_string()).unwrap();
            doors.pass(&root, t, &vendor(100, 0));
            assert_eq!(doors.counts(), (0, 0), "wait for a stronger reason");
            doors.pass(&root, t + 59.0, &vendor(100, 0));
            assert_eq!(doors.counts(), (0, 0));
            if resolves {
                reads(&root, t + 60.0, 100.0, 1_797_400_000);
                doors.pass(&root, t + 60.0, &vendor(100, 0));
            } else {
                doors.pass(&root, t + 299.0, &vendor(100, 0));
                assert_eq!(doors.counts(), (0, 0));
                doors.pass(&root, t + 300.0, &vendor(100, 0));
            }
            assert_eq!(doors.counts(), (1, 1));
            let first = doors.rows.lock().unwrap()[0].1.clone();
            assert!(first.contains(if resolves { "no spendable reset credit" } else { "vendor names no reason" }), "{first}");
            reads(&root, t + 360.0, 100.0, 1_797_400_000);
            doors.pass(&root, t + 360.0, &vendor(100, 0));
            assert_eq!(doors.counts(), (1, 1), "a stronger reason is not a second notice");
            assert_eq!(doors.rows.lock().unwrap()[0].1, first);
            assert!(doors.pass(&root, t + 420.0, &vendor(100, 1)).spent);
            assert_eq!(doors.counts(), (2, 2), "the actual reset is a separate notice");
            let next = t + 7.0 * 86400.0;
            reads(&root, next, 100.0, 1_797_400_000 + 7 * 86400);
            doors.pass(&root, next, &vendor(100, 0));
            assert_eq!(doors.counts(), (3, 3), "the next week is separate");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A week kept as it is is told once for its week: not each pass, not after a budget that did not
    /// read, and not when another reason comes back; next week's is a new one.
    #[test]
    fn an_empty_week_left_alone_is_told_once_for_its_week() {
        let (root, doors) = (pool("told-held", 100.0), Doors::default());
        let unread = |u: &str, _: &str, _: Option<&str>, _: Option<&[u8]>| Ok((if u.ends_with("/usage") { 200 } else { 503 }, usage_body(100)));
        doors.pass(&root, 1_797_000_100.0, &vendor(100, 0));
        assert_eq!(doors.counts(), (1, 1));
        assert!(doors.rows.lock().unwrap()[0].1.contains("no spendable reset credit"), "{:?}", doors.rows.lock().unwrap());
        doors.pass(&root, 1_797_000_200.0, &vendor(100, 0));
        doors.pass(&root, 1_797_000_300.0, &unread);
        assert_eq!(doors.counts(), (1, 1), "a new reason is not a second notice");
        let kept = std::fs::read(root.join(".state/codex-pool-budget.json")).unwrap();
        std::fs::write(root.join(".state/codex-pool-budget.json"), "{").unwrap();
        doors.pass(&root, 1_797_000_400.0, &vendor(100, 0));
        std::fs::write(root.join(".state/codex-pool-budget.json"), kept).unwrap();
        doors.pass(&root, 1_797_000_500.0, &vendor(100, 0));
        doors.pass(&root, 1_797_000_600.0, &unread);
        assert_eq!(doors.counts(), (1, 1), "no reason is told again");
        let week = 1_797_000_100.0 + 7.0 * 86400.0;
        reads(&root, week, 12.0, 1_797_400_000 + 7 * 86400);
        doors.pass(&root, week + 100.0, &vendor(12, 0));
        reads(&root, week + 200.0, 100.0, 1_797_400_000 + 7 * 86400);
        doors.pass(&root, week + 300.0, &vendor(100, 0));
        assert_eq!(doors.counts(), (2, 2), "next week's empty week is told");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A record of what was told that does not read is said in the pass's lines, and the pass writes a good one.
    #[test]
    fn a_told_record_that_does_not_read_is_said_and_written_anew() {
        let (root, doors) = (pool("told-torn", 100.0), Doors::default());
        let said = |rep: &Report| rep.lines.iter().any(|l| l.contains("told before did not read"));
        assert!(!said(&doors.pass(&root, 1_797_000_100.0, &vendor(100, 0))), "an absent record is no fault");
        std::fs::write(root.join(".state").join(STATE_NAME), "{").unwrap();
        assert!(said(&doors.pass(&root, 1_797_000_200.0, &vendor(100, 0))));
        let after = doors.counts();
        assert!(!said(&doors.pass(&root, 1_797_000_300.0, &vendor(100, 0))));
        assert_eq!(doors.counts(), after, "the new record holds the reason");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A fresh look that finds the week not empty, whatever percentage it finds, is nothing to tell; one that did not read is.
    #[test]
    fn a_week_found_not_empty_is_never_told_as_empty() {
        let (root, doors) = (pool("told-fresh", 100.0), Doors::default());
        for (i, week) in [3, 4, 99].into_iter().enumerate() {
            assert!(!doors.pass(&root, 1_797_000_100.0 + i as f64, &vendor(week, 1)).spent);
        }
        assert_eq!(doors.counts(), (0, 0), "{:?}", doors.rows.lock().unwrap());
        let blind = |u: &str, _: &str, _: Option<&str>, _: Option<&[u8]>| Ok((200, if u.ends_with("/usage") { b"{}".to_vec() } else {
            br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec() }));
        for now in [1_797_000_200.0, 1_797_000_300.0] { doors.pass(&root, now, &blind); }
        assert_eq!(doors.counts(), (1, 1), "{:?}", doors.rows.lock().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The pool probe reads on the full-pass period while this pass runs every minute: a member whose
    /// week sits at/near `codexbudget.soft_ceiling_pct` is re-read live once per pass, so a 99% that
    /// became 100% spends within the pass, not an hour later.
    #[test]
    fn a_near_reading_is_re_read_and_a_fresh_full_week_spends_one_credit() {
        let root = fixture("reread-spend");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let calls = Mutex::new(Vec::<String>::new());
        let send = |u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            match body {
                None if u.ends_with("/usage") => { calls.lock().unwrap().push(u.to_owned()); Ok((200, usage_body(100))) }
                None => Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec())),
                Some(b) => { calls.lock().unwrap().push(String::from_utf8_lossy(b).into_owned()); Ok((200, br#"{"code": "reset"}"#.to_vec())) }
            }
        };
        // The standing reading is 17 minutes old at 99% of the week; the vendor now says 100%.
        let rep = evaluate(&root, &settings(true), &budget(&member, weekly_row(99.0, 5.0 * 86400.0, None)),
                           &send, 1_797_000_100.0, &native_accounts(&root).unwrap(), Some("https://vendor.invalid/wham"));
        assert!(rep.spent, "{rep:?}");
        let calls = calls.lock().unwrap();
        assert_eq!(calls.iter().filter(|c| c.ends_with("/usage")).count(), 2, "one re-read plus the consume path's own fresh look: {calls:?}");
        assert_eq!(calls.iter().filter(|c| !c.ends_with("/usage")).count(), 1, "one consume: {calls:?}");
        assert!(rep.lines.iter().any(|l| l.contains("re-read live")), "{rep:?}");
        drop(calls);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same re-read that finds the week under the ceiling spends nothing and asks once.
    #[test]
    fn a_near_reading_re_read_that_finds_the_week_under_is_not_spent() {
        let root = fixture("reread-under");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let calls = Mutex::new(0);
        let send = |u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            if body.is_some() { panic!("no consume"); }
            if u.ends_with("/usage") { *calls.lock().unwrap() += 1; return Ok((200, usage_body(40))); }
            panic!("no credits read: the week is not spent")
        };
        let rep = evaluate(&root, &settings(true), &budget(&member, weekly_row(95.0, 5.0 * 86400.0, None)),
                           &send, 1_797_000_100.0, &native_accounts(&root).unwrap(), Some("https://vendor.invalid/wham"));
        assert!(!rep.spent && *calls.lock().unwrap() == 1, "{rep:?}");
        assert!(rep.lines.iter().any(|l| l.contains("re-read live")), "{rep:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A standing stated Codex weekly wall names the account its own text resets: the member is re-read
    /// even when its pool reading sits under the ceiling, and a fresh full week spends.
    #[test]
    fn a_stated_codex_weekly_wall_re_reads_the_member_it_names() {
        let root = fixture("reread-wall");
        let member = credhomes::member_id(Some("acct-1"), Some("user-1"), None);
        member_state(&root, "acct-1", "user-1", "tok-12345678", "a@example.invalid");
        let row = crate::stated::make_row("codex", "a@example.invalid", "weekly", 100.0, Some(1_797_400_000.0),
                                          1_797_000_000.0, "owner", "test", &[], None).unwrap();
        let mut bytes = fleetd_infra::json::encode(&row).unwrap();
        bytes.push(b'\n');
        std::fs::write(crate::stated::path(&root), &bytes).unwrap();
        let calls = Mutex::new(Vec::<String>::new());
        let send = |u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            match body {
                None if u.ends_with("/usage") => { calls.lock().unwrap().push(u.to_owned()); Ok((200, usage_body(100))) }
                None => Ok((200, br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec())),
                Some(b) => { calls.lock().unwrap().push(String::from_utf8_lossy(b).into_owned()); Ok((200, br#"{"code": "reset"}"#.to_vec())) }
            }
        };
        let rep = evaluate(&root, &settings(true), &budget(&member, weekly_row(41.0, 5.0 * 86400.0, None)),
                           &send, 1_797_000_100.0, &native_accounts(&root).unwrap(), Some("https://vendor.invalid/wham"));
        assert!(rep.spent, "{rep:?}");
        assert!(rep.lines.iter().any(|l| l.contains("stated Codex weekly wall") && l.contains("re-read live")), "{rep:?}");
        assert_eq!(calls.lock().unwrap().iter().filter(|c| c.ends_with("/usage")).count(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A synthetic transport that answers a spent week with a spendable credit and records every URL.
    fn url_send<'a>(calls: &'a Mutex<Vec<String>>) -> Box<core::Send<'a>> {
        Box::new(move |u, _t, _a, body| {
            calls.lock().unwrap().push(u.to_owned());
            Ok((200, match body {
                None if u.ends_with("/usage") => usage_body(100),
                None => br#"{"available_count":1,"credits":[{"status":"available","is_supported_by_plan":true}]}"#.to_vec(),
                Some(_) => br#"{"code": "reset"}"#.to_vec(),
            }))
        })
    }

    #[test]
    fn an_absent_usage_url_is_the_shipped_base_and_a_blank_one_sends_nothing() {
        // The unit read: absent is the shipped default, blank is no base, a valid opt-in is unchanged.
        assert_eq!(url_base(&Settings::empty()), Some("https://chatgpt.com/backend-api/wham".to_owned()));
        let blank = Settings::from_doc(serde_json::from_value(json!({"codexbudget.usage_url": ""})).unwrap());
        assert_eq!(url_base(&blank), None, "an explicit empty override is no base");
        let opt_in = Settings::from_doc(serde_json::from_value(json!({"codexbudget.usage_url": "https://vendor.invalid/api/usage"})).unwrap());
        assert_eq!(url_base(&opt_in), Some("https://vendor.invalid/api".to_owned()));

        // The pass read on a full week with a spendable credit, through the resident entry.
        let root = pool("blank-url", 100.0);
        let calls = Mutex::new(Vec::<String>::new());
        let send = url_send(&calls);
        let blank = Settings::from_doc(serde_json::from_value(json!({
            "codex.autoreset.enabled": true, "codexbudget.usage_url": ""})).unwrap());
        let rep = resident_pass(&root, &blank, 1_797_000_100.0, &send, None);
        assert!(!rep.spent, "{rep:?}");
        assert!(calls.lock().unwrap().is_empty(), "a blank usage address sends nothing: {:?}", calls.lock().unwrap());
        assert!(rep.lines.iter().any(|l| l.contains("names no https /usage base")), "{rep:?}");
        let _ = std::fs::remove_dir_all(&root);

        // Absent key: the shipped base carries the pass end to end.
        let root = pool("absent-url", 100.0);
        let calls = Mutex::new(Vec::<String>::new());
        let send = url_send(&calls);
        let rep = resident_pass(&root, &settings(true), 1_797_000_100.0, &send, None);
        assert!(rep.spent, "{rep:?}");
        let urls = calls.lock().unwrap();
        assert!(!urls.is_empty());
        assert!(urls.iter().all(|u| u.starts_with("https://chatgpt.com/backend-api/wham")), "{urls:?}");
        drop(urls);
        let _ = std::fs::remove_dir_all(&root);

        // A valid opt-in base is used unchanged.
        let root = pool("optin-url", 100.0);
        let calls = Mutex::new(Vec::<String>::new());
        let send = url_send(&calls);
        let opt_in = Settings::from_doc(serde_json::from_value(json!({
            "codex.autoreset.enabled": true, "codexbudget.usage_url": "https://vendor.invalid/api/usage"})).unwrap());
        let rep = resident_pass(&root, &opt_in, 1_797_000_100.0, &send, None);
        assert!(rep.spent, "{rep:?}");
        let urls = calls.lock().unwrap();
        assert!(!urls.is_empty());
        assert!(urls.iter().all(|u| u.starts_with("https://vendor.invalid/api")), "{urls:?}");
        drop(urls);
        let _ = std::fs::remove_dir_all(&root);
    }
}
