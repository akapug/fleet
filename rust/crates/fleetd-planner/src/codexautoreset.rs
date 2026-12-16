//! The opt-in pooled-Codex weekly auto-reset, called by the existing resident proxywatch pass
//! (port of gen3 `fleetd/codexautoreset.py`, task/13938).
//!
//! A current codex budget reading selects at most one pooled member: `codexresetcore.decide` is
//! the whole policy (measured at 100% of the weekly window, more than `min_days_left` days to its
//! natural reset, a spendable credit, a usable vendor wall), and `codexresetcore.consume` is the
//! one vendor caller. Every pass names the member it would reset and why not now in
//! `.state/codex-autoreset.json`. Off (`codex.autoreset.enabled` false) reads nothing and spends
//! nothing.

use fleetd_infra::codexreset as core;
use fleetd_infra::fs::read_no_follow;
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

/// `Send` as `fleetd_infra::codexreset` wants it, in an `Arc` so the pass can hand it on.
#[allow(clippy::type_complexity)]
pub type Transport = Arc<dyn Fn(&str, &str, Option<&str>, Option<&[u8]>) -> Result<(u16, Vec<u8>), String> + Send + Sync>;

/// The production transport: `curl` with the URL and headers on stdin config.
pub fn curl() -> Transport {
    Arc::new(core::curl_send)
}

/// The explicit opt-in and bounded, finite guard settings, or None when disabled or invalid:
/// `(reset_floor_s, stagger_s)`.
pub fn settings(s: &Settings) -> Option<(f64, f64)> {
    if !s.flag("codex.autoreset.enabled") {
        return None;
    }
    let floor = s.number("codex.autoreset.min_days_left").unwrap_or(3.0);
    let stagger = s.number("codex.autoreset.stagger_min_hours").unwrap_or(24.0);
    if !(0.0..=7.0).contains(&floor) || !(0.0..=168.0).contains(&stagger) {
        return None;
    }
    Some((floor * 86400.0, stagger * 3600.0))
}

/// One native pooled credential bound to a member digest: `(member, access_token, account_id, email, plan)`.
pub fn native_accounts(root: &Path) -> Result<Vec<NativeAccount>, String> {
    let path = root.join("codex/state.json");
    let raw = match read_no_follow(&path, STATE_MAX_BYTES, false) {
        Ok((b, _)) => b,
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
/// not an https origin + path ending in `/usage`.
pub fn url_base(s: &Settings) -> Option<String> {
    let url = s.text("codexbudget.usage_url");
    let url = if url.is_empty() { "https://chatgpt.com/backend-api/wham/usage".to_owned() } else { url };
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
    let raw = read_no_follow(&root.join(".state").join(BUDGET_NAME), STATE_MAX_BYTES, false).ok()?.0;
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
    /// What the owner is told: one notice per credit spent and one per new reason that keeps an empty week as it is.
    pub notices: Vec<Notice>,
    /// Each member judged, and whether its week is empty by the latest look at it.
    pub weeks: BTreeMap<String, bool>,
}

/// One notice to the owner. `reason` is why an empty week was left as it is, None for a spent credit. `key` names the one row
/// it makes: a spend by its redeem request, a reason by the week it stands in.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub member: String,
    pub reason: Option<String>,
    pub key: String,
    pub text: String,
}

/// Where a notice goes: one row in the room `proxywatch.outbox_fyi_room` names, and the owner's digest.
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

/// An empty week kept as it is. The reading's own reset time dates the week, so next week's same reason is a new row.
fn held_notice(member: &str, row: &Value, reason: &str, detail: &str) -> Notice {
    let week = core::weekly_window(row).and_then(|w| w.get("reset_at")).and_then(Value::as_f64).map_or(0, |at| (at / 86_400.0) as i64);
    Notice {
        member: member.to_owned(),
        reason: Some(reason.to_owned()),
        key: format!("codex-reset-held:{member}:{reason}:{week}"),
        text: format!("[codex reset] account {} has used 100% of its week and no reset was spent on it: {detail}", short(member)),
    }
}

fn spent_notice(member: &str, request: &str, outcome: &str) -> Notice {
    Notice {
        member: member.to_owned(),
        reason: None,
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

/// `gen3 codexautoreset.evaluate`: one pass over `budget`, at most one spent credit, a notice row
/// for the member chosen (spent or refused) and a reason line for every other member considered.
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
    let ids: std::collections::BTreeSet<&str> = accounts.iter().map(|a| a.member.as_str()).collect();
    let plan_ids: std::collections::BTreeSet<&str> = plans.keys().map(String::as_str).collect();
    if ids != plan_ids {
        rep.lines.push(format!("the native credentials ({}) and the budget's member_plans ({}) do not name the same members: nothing spent", ids.len(), plan_ids.len()));
        return rep;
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
    for (member, _) in plans {
        if !row_by_member.contains_key(member) {
            continue;
        }
        let accts = &by_member[member.as_str()];
        if accts.len() != 1 || accts[0].token.is_none() {
            rep.lines.push(format!("member {}: no single usable pooled credential: nothing spent", short(member)));
            continue;
        }
        let acct = accts[0];
        let row = row_by_member[member];
        let my_attempts: Vec<Value> = core::attempts_for(&attempts, member).into_iter().cloned().collect();
        // No 429 is passed on: one that refuses the account says nothing about its week when a shorter window is full, and the
        // owner's rule is that an account is reset only when its week is completely empty.
        let decision = core::decide(Some(row), Some(age_s), None, Some(&my_attempts), now, None, None,
                                    core::GATE_MAX_AGE_S, core::CONSUME_COOLDOWN_S, core::REFUSAL_FLOOR_S, core::REFUSAL_RUN_MAX, floor_s);
        let week_empty = core::weekly_window(row).and_then(|w| w.get("used_percent")).and_then(Value::as_f64).is_some_and(|u| u >= core::WEEKLY_EXHAUSTED_PCT);
        rep.weeks.insert(member.clone(), week_empty);
        if decision.action == core::NEED_CREDITS {
            let credit = core::list_credits(send, Some(base_url), acct.token.as_deref().unwrap_or(""), Some(acct.account.as_str()), core::TIMEOUT_S);
            let after = core::decide(Some(row), Some(age_s), Some(&credit), Some(&my_attempts), now, None, None,
                                     core::GATE_MAX_AGE_S, core::CONSUME_COOLDOWN_S, core::REFUSAL_FLOOR_S, core::REFUSAL_RUN_MAX, floor_s);
            if after.action == core::CONSUME {
                run_one(&mut rep, member, row, acct, after, attempts, plans, stagger_s, now, send, base_url, root, age_s);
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
    plans: &Map<String, Value>,
    stagger_s: f64,
    now: f64,
    send: &core::Send<'_>,
    base_url: &str,
    root: &Path,
    age_s: f64,
) {
    if let Some(hold) = core::autoreset_stagger(member, plans, Some(&attempts), now, stagger_s) {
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
    let accounts = native_accounts(root);
    let base = url_base(s);
    rep = match accounts {
        Ok(a) => evaluate(root, s, &budget, send, now, &a, base.as_deref()),
        Err(why) => Report { lines: vec![format!("{why}: nothing spent")], ..Report::default() },
    };
    let mut told = read_told(root, &mut rep);
    tell(&rep, &mut told, sink);
    write_state(root, now, &rep, &told);
    rep
}

/// What the owner has been told: the reasons told per member whose week stands empty, and the spends no door took yet.
#[derive(Clone, Debug, Default, PartialEq)]
struct Told {
    held: BTreeMap<String, BTreeSet<String>>,
    owed: Vec<Notice>,
}

fn read_told(root: &Path, rep: &mut Report) -> Told {
    let doc = match fleetd_infra::fs::read_regular(&root.join(".state").join(STATE_NAME)).map(|b| fleetd_infra::json::decode::<Value>(&b)) {
        Ok(Ok(doc)) => doc,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        // Telling a reason twice is better than never, so the pass goes on and says it.
        _ => {
            rep.lines.push("what the owner was told before did not read: a reason may be told again, and a spend still owed to a door is lost here (the attempt ledger holds it)".into());
            Value::Null
        }
    };
    let text = |row: &Value, key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    Told {
        held: doc["told"]["held"].as_object().into_iter().flatten().map(|(m, r)| (m.clone(), r.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect())).collect(),
        owed: doc["told"]["owed"].as_array().into_iter().flatten()
            .filter_map(|n| Some(Notice { member: text(n, "member")?, reason: None, key: text(n, "key")?, text: text(n, "text")? })).collect(),
    }
}

/// Tell what is new. A spend stays owed until both doors took it; a reason is told once while the
/// member's week stands empty, and a week that is no longer empty forgets them.
fn tell(rep: &Report, told: &mut Told, sink: Option<&Sink<'_>>) {
    told.held.retain(|member, _| rep.weeks.get(member) != Some(&false));
    told.owed.extend(rep.notices.iter().filter(|n| n.reason.is_none()).cloned());
    let Some(sink) = sink else { return };
    // The room takes a key once, so a retry after the digest failed makes no second row.
    let took = |n: &Notice| (sink.post)(sink.room, &n.text, &n.key).is_ok()
        && sink.push.as_ref().is_none_or(|push| push(&n.text, PUSH_KIND, "proxywatch", "Codex reset"));
    told.owed.retain(|n| !took(n));
    for (n, reason) in rep.notices.iter().filter_map(|n| Some((n, n.reason.as_ref()?))) {
        if !told.held.get(&n.member).is_some_and(|r| r.contains(reason)) && took(n) {
            told.held.entry(n.member.clone()).or_default().insert(reason.clone());
        }
    }
}

fn write_state(root: &Path, now: f64, rep: &Report, told: &Told) {
    let path = root.join(".state").join(STATE_NAME);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let owed: Vec<Value> = told.owed.iter().map(|n| json!({"member": n.member, "key": n.key, "text": n.text})).collect();
    let doc = json!({"v": 1, "ts": now, "spent": rep.spent, "member": rep.member, "lines": rep.lines, "told": {"held": told.held, "owed": owed}});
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
            "secondary_window": {"used_percent": used, "limit_window_seconds": 604800, "reset_at": 1_797_400_000}}}).to_string().into_bytes()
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
        let send = |_u: &str, _t: &str, _a: Option<&str>, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            if body.is_some() { *calls.lock().unwrap() += 1; return Ok((200, br#"{"code": "reset"}"#.to_vec())); }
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
        let shipped: Value = serde_json::from_str(include_str!("../../fleetd-store/src/settings/shipped_fleet.json")).unwrap();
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

    /// An empty week kept as it is is told once per reason: not each pass, not after a budget that did not read, and not when
    /// the reason comes back; next week's is a new one.
    #[test]
    fn an_empty_week_left_alone_is_told_once_per_reason_and_week() {
        let (root, doors) = (pool("told-held", 100.0), Doors::default());
        let unread = |u: &str, _: &str, _: Option<&str>, _: Option<&[u8]>| Ok((if u.ends_with("/usage") { 200 } else { 503 }, usage_body(100)));
        doors.pass(&root, 1_797_000_100.0, &vendor(100, 0));
        assert_eq!(doors.counts(), (1, 1));
        assert!(doors.rows.lock().unwrap()[0].1.contains("no spendable reset credit"), "{:?}", doors.rows.lock().unwrap());
        doors.pass(&root, 1_797_000_200.0, &vendor(100, 0));
        doors.pass(&root, 1_797_000_300.0, &unread);
        assert_eq!(doors.counts(), (2, 2), "a new reason is told");
        let kept = std::fs::read(root.join(".state/codex-pool-budget.json")).unwrap();
        std::fs::write(root.join(".state/codex-pool-budget.json"), "{").unwrap();
        doors.pass(&root, 1_797_000_400.0, &vendor(100, 0));
        std::fs::write(root.join(".state/codex-pool-budget.json"), kept).unwrap();
        doors.pass(&root, 1_797_000_500.0, &vendor(100, 0));
        doors.pass(&root, 1_797_000_600.0, &unread);
        assert_eq!(doors.counts(), (2, 2), "neither reason is told again");
        let week = 1_797_000_100.0 + 7.0 * 86400.0;
        reads(&root, week, 12.0, 1_797_400_000 + 7 * 86400);
        doors.pass(&root, week + 100.0, &vendor(12, 0));
        reads(&root, week + 200.0, 100.0, 1_797_400_000 + 7 * 86400);
        doors.pass(&root, week + 300.0, &vendor(100, 0));
        assert_eq!(doors.counts(), (3, 3), "next week's empty week is told");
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
}
