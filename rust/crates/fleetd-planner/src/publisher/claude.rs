//! The Claude family's adapter (gen3 fleetd/pacefacts.py `Facts.claude`, `claude_read`, `claude_accounts`, `projected_failover`,
//! with fleetd/credhomes.py `measured` and the pane host's kept logins, fleetd/usageread.py `dormant`, `observed_words`
//! and `stand_in`): each Claude account the native usage history, the home census or the pane host names, read as gen3's
//! producer reads it, then bound to the pane host's live reading and the switch's saved evidence.
//!
//! THE FACTS (`ClaudeFacts::acquire`). The native usage history is folded by the body (`history::Native`: each
//! appended byte once, the rows of the last week and its band kept); the census reads each claude home's own identity record
//! (`quota.claude_homes`, `~/.claude`) and the logins the pane host keeps (`seats.orca_user_data`), never a token; the usage
//! reader's record says which accounts are dormant; the owner's observed readings stand in for a blind sensor; the switch's
//! state file holds its last candidates/choose projection. No vendor, process or pane host is asked.
//!
//! THE ACCOUNTS (`accounts`). Each account's 5h and weekly readings become its record (`read`), then the pane host's
//! live reading overlays it: a reading the host carries is the account's level now; one it does not carry leaves the
//! native reading AGED (shown, never authority), unless the account is idle in its pane inside `switchrule.idle_fresh_s`. The
//! switch's evidence (`crate::autoswitch::evidence`) says which members the switch may move onto and in what order.

use super::kernel::{self, bound_account, evidence_until, history_points, segment, window, HOUR, SHARED};
use super::{bind_plan, epoch_ts, measured_key, n, round, text, truthy, ts_epoch, Cfg, Point};
use crate::autoswitch::rule::{self as switch, Reading};
use crate::settings::Settings;
use fleetd_infra::time::{age_hm, span_hours};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const FAMILY: &str = "anthropic";
const LABEL: &str = "5h";
const WEEK_LABEL: &str = "7d";
const WINDOW_S: f64 = 5.0 * 3600.0;
const MIN_POINTS: usize = 3;
const MIN_SPAN_S: f64 = 20.0 * 60.0;
const WATCH_SPAN_S: f64 = 60.0 * 60.0;
const WATCH_PCT: f64 = 100.0;
const CLEAR_PCT: f64 = 90.0;
const TIGHT_PCT: f64 = 85.0;
const TIGHT_LEFT_S: f64 = 30.0 * 60.0;
const OK: &str = "OK";
const WATCH: &str = "WATCH";
const TIGHT: &str = "TIGHT";
const UNKNOWN: &str = "UNKNOWN";
const CLAUDE_V: u64 = 1;
/// gen3 burnread READ_STATUSES: a native row the probe read.
const READ_STATUSES: [&str; 2] = ["allowed", "blocked"];
/// gen3 usageread: the dormant verdict's word, the record's version, the observed reading's source.
const EXPIRED_EVERY_COPY: &str = "expired-token on every copy";
const OBSERVED: &str = "owner-observed";
const OBSERVED_KEY: &str = "capacity.observed_readings";
const WEEK_S: f64 = 7.0 * 86400.0;
const CLAUDE_JSON: &str = ".claude.json";
/// The pane host's two Claude account layouts, newest first (gen3 seats/hosts/orca.py ACCOUNT_LAYOUTS): (store dir, config
/// subdir, marker file, marker inside the config dir).
const ACCOUNT_LAYOUTS: [(&str, &str, &str, bool); 2] = [("claude-profiles", "home", "profile.json", false),
                                                         ("claude-accounts", "auth", ".orca-managed-claude-auth", true)];
const ACCOUNT_JSON: &str = "oauth-account.json";

fn pressed(state: &str) -> bool {
    state == WATCH || state == TIGHT
}

fn read_status(v: &Value) -> bool {
    let s = v.as_str().map_or_else(|| if v.is_null() { String::new() } else { v.to_string() }, str::to_owned);
    READ_STATUSES.iter().any(|r| s.starts_with(r))
}

/// gen3 `_hm`: an instant's `HH:MMZ`, or `?`.
fn hm(at: Option<f64>) -> String {
    match at.filter(|a| a.is_finite() && *a != 0.0) {
        Some(a) => {
            let ts = epoch_ts(a);
            ts.get(11..16).map_or_else(|| "?".into(), |hhmm| format!("{hhmm}Z"))
        }
        None => "?".into(),
    }
}

/// A path setting with `~` read as `user` (gen3's `user_home + spelled[1:]`), resolved as far as it exists.
pub fn expand(spelled: &str, user: &Path) -> PathBuf {
    let path = match spelled.strip_prefix('~') {
        Some(rest) => user.join(rest.trim_start_matches('/')),
        None => PathBuf::from(spelled),
    };
    real(&path)
}

/// Python's `os.path.realpath`: the resolved path, or the path as spelled when it does not resolve.
fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

// -- the switch rule's judgements (gen3 pacefacts `Rule`) -------------------------------------------------------------

/// The switch rule as the adapter reads it: the switch's own (`crate::autoswitch::rule::Rule`) with the two words it reads
/// as spelled (`switchrule.pool_plan`, case kept) and the idle bound.
pub struct Rule {
    pub sw: switch::Rule,
    pub pool_plan: String,
    pub idle_fresh_s: f64,
}

impl Rule {
    pub fn of(s: &Settings) -> Rule {
        Rule { sw: switch::Rule::of(s), pool_plan: s.text("switchrule.pool_plan"), idle_fresh_s: s.number("switchrule.idle_fresh_s").unwrap_or_default() }
    }

    /// gen3 `Rule.candidate`.
    #[allow(clippy::too_many_arguments)]
    fn candidate(&self, w: &Reading, idle: bool, stale: bool, pressed: bool, hard: bool, pool: bool, excluded: bool) -> bool {
        if !pool || excluded || w.locked.is_some() || w.session_percent.is_some_and(|s| s >= self.sw.session_room) {
            return false;
        }
        match w.percent {
            None => hard,
            Some(p) if p >= self.sw.week_room || (stale && p >= self.sw.stale_pct) => false,
            Some(_) => idle || !pressed,
        }
    }
}

fn snum(v: &Value) -> Option<f64> {
    v.as_f64().filter(|_| v.is_number())
}

fn reading_of(rec: &Value) -> Reading {
    Reading { percent: snum(&rec["weekly_pct"]), locked: rec["locked_reason"].as_str().filter(|r| !r.is_empty()).map(str::to_owned)
                  .or_else(|| truthy(&rec["locked_reason"]).then(|| rec["locked_reason"].to_string())),
              session_percent: snum(&rec["used_pct"]), ..Reading::default() }
}

/// gen3 `at_hard_wall`.
fn at_hard_wall(rule: &Rule, rec: &Value) -> Option<String> {
    rule.sw.hard(&reading_of(rec))
}

/// gen3 burnverbs `plan_actionable`.
fn plan_actionable(row: &Value, now: f64) -> bool {
    super::adapters::plan_actionable(row, now)
}

/// gen3 `switchable`: may the switch move the baseload home onto this account.
fn switchable(rule: &Rule, rec: &Value, now: f64) -> bool {
    if !truthy(&rec["pool"]) || rec["homed"] != true || !plan_actionable(rec, now) {
        return false;
    }
    rule.candidate(&reading_of(rec), rec["idle"] == true, truthy(&rec["idle_stale"]), rec["state"] != OK, false, true, truthy(&rec["excluded"]))
}

// -- the 5h and weekly reading (gen3 claudepace) ------------------------------------------------------------------------

fn same_window(cfg: &Cfg, prior: &Value, reset: Option<f64>) -> bool {
    let at = n(&prior["reset_at"]);
    at.is_some() && reset.is_some() && kernel::same_reset(cfg, at, reset)
}

fn latched(cfg: &Cfg, mut rec: Value, prior: &Value, now: f64) -> Value {
    let state = text(&rec["state"]);
    let same = prior["state"] == rec["state"] && (!pressed(&state) || same_window(cfg, prior, n(&rec["reset_at"])));
    rec["since"] = if same && truthy(&prior["since"]) { prior["since"].clone() } else { json!(now) };
    rec
}

/// gen3 pacecore `slope_of`: least-squares percent per hour.
fn slope_of(points: &[Point]) -> Option<f64> {
    if points.is_empty() {
        return None;
    }
    let len = points.len() as f64;
    let mt = points.iter().map(|p| p.0).sum::<f64>() / len;
    let mu = points.iter().map(|p| p.1).sum::<f64>() / len;
    let den: f64 = points.iter().map(|p| (p.0 - mt).powi(2)).sum();
    (den > 0.0).then(|| points.iter().map(|p| (p.0 - mt) * (p.1 - mu)).sum::<f64>() / den * HOUR)
}

/// gen3 `account_reading`: one account's 5h readings (oldest first) and its prior record -> its record.
fn account_reading(cfg: &Cfg, rule: &Rule, points: &[Point], now: f64, prior: &Value) -> Value {
    let mut rec = json!({"state": UNKNOWN, "why": null, "used_pct": null, "pct_per_hour": null, "projected_pct": null, "hit_at": null,
                         "reset_at": null, "measured_at": null, "points": 0, "span_s": 0, "idle": false, "no_window": false});
    let Some(&(at, used, reset)) = points.last() else {
        rec["why"] = json!("no reading of this account's 5h window");
        return latched(cfg, rec, prior, now);
    };
    rec["used_pct"] = json!(used);
    rec["reset_at"] = json!(reset);
    rec["measured_at"] = json!(at);
    let Some(reset) = reset else {
        if used == 0.0 {
            rec["no_window"] = json!(true);
            rec["idle"] = json!(now - at <= rule.sw.max_age_s);
            rec["why"] = json!(format!("no 5h window is open (unused since {})", hm(Some(at))));
        } else {
            rec["why"] = json!("the newest 5h reading carries no reset instant");
        }
        return latched(cfg, rec, prior, now);
    };
    if reset <= now {
        rec["why"] = json!(format!("the window reset at {} and no reading of the next one is in yet", hm(Some(reset))));
        return latched(cfg, rec, prior, now);
    }
    let window: Vec<Point> = segment(cfg, points).into_iter()
        .filter(|p| p.0 >= reset - WINDOW_S && p.2.is_some() && kernel::same_reset(cfg, p.2, Some(reset))).collect();
    let span = match (window.first(), window.last()) { (Some(a), Some(b)) => b.0 - a.0, _ => 0.0 };
    rec["points"] = json!(window.len());
    rec["span_s"] = json!(span as i64);
    let pace = if window.len() >= MIN_POINTS && span >= MIN_SPAN_S { slope_of(&window) } else { None };
    let mut projected = None;
    if let Some(pace) = pace {
        let p = used + pace * (reset - at).max(0.0) / HOUR;
        projected = Some(p);
        rec["pct_per_hour"] = json!(round(pace, 1));
        rec["projected_pct"] = json!(round(p, 1));
        let hit = if used >= 100.0 { Some(at) } else if pace > 0.0 { Some(at + (100.0 - used) / pace * HOUR) } else { None };
        rec["hit_at"] = json!(hit.filter(|h| *h <= reset));
    }
    let tight = used >= TIGHT_PCT && reset - now > TIGHT_LEFT_S;
    let held = (same_window(cfg, prior, Some(reset)) && pressed(prior["state"].as_str().unwrap_or_default())).then(|| prior["state"].clone());
    let minutes = (span / 60.0).floor() as i64;
    if tight {
        rec["state"] = json!(TIGHT);
    } else if held.is_some() && projected.is_none_or(|p| p >= CLEAR_PCT) {
        rec["state"] = held.unwrap_or_default();
    } else if projected.is_some_and(|p| p >= WATCH_PCT) && span >= WATCH_SPAN_S {
        rec["state"] = json!(WATCH);
    } else if let Some(p) = projected.filter(|p| *p >= WATCH_PCT) {
        rec["why"] = json!(format!("projects {p:.0}% at the reset from {minutes}m of readings; a WATCH waits for an hour of them"));
    } else if projected.is_none() {
        rec["why"] = json!(format!("{} reading(s) over {minutes}m in this window; a pace needs {MIN_POINTS} over at least {}m",
                                   window.len(), (MIN_SPAN_S / 60.0) as i64));
    } else {
        rec["state"] = json!(OK);
    }
    latched(cfg, rec, prior, now)
}

/// gen3 `_with_unopened`: `five` plus an idle point (at, 0, None) for each read row that answered gauges and no 5h gauge,
/// when no 5h window it knows of is still open at that instant.
fn with_unopened(mut five: BTreeMap<String, Vec<Point>>, rows: &[Value]) -> BTreeMap<String, Vec<Point>> {
    for row in rows {
        if !truthy(&row["account"]) || row["status"] != READ_STATUSES[0] {
            continue;
        }
        let Some(gauges) = row["gauges"].as_array() else { continue };
        if gauges.iter().any(|g| g["label"] == LABEL) {
            continue;
        }
        let Some(at) = ts_epoch(&row["probed_at"]) else { continue };
        let points = five.entry(text(&row["account"])).or_default();
        let i = points.partition_point(|p| p.0 <= at);
        if i > 0 && points[i - 1].2.is_some_and(|r| r > at) {
            continue;
        }
        points.insert(i, (at, 0.0, None));
    }
    five
}

/// gen3 `_tiers`: each account's newest `tier` word (None for a non-text one; a row without one forgets it).
fn tiers(rows: &[Value]) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    for row in rows.iter().filter(|r| truthy(&r["account"])) {
        let account = text(&row["account"]);
        match row.get("tier") {
            Some(t) => { out.insert(account, t.as_str().map(str::to_owned)); }
            None => { out.remove(&account); }
        }
    }
    out
}

/// gen3 `_last_rows`: each account's newest probe instant, and its newest row (two at one instant that disagree on the
/// reset counts or status are a conflict).
fn last_rows(rows: &[Value]) -> (BTreeMap<String, f64>, BTreeMap<String, (f64, Value)>) {
    let (mut out, mut newest): (BTreeMap<String, f64>, BTreeMap<String, (f64, Value)>) = (BTreeMap::new(), BTreeMap::new());
    for row in rows.iter().filter(|r| truthy(&r["account"])) {
        let account = text(&row["account"]);
        let at = ts_epoch(&row["probed_at"]).unwrap_or(0.0);
        let held = out.entry(account.clone()).or_insert(0.0);
        *held = held.max(at);
        let (held_at, held_row) = newest.get(&account).cloned().unwrap_or((f64::NEG_INFINITY, json!({})));
        if at >= held_at {
            let mut row = row.clone();
            if at == held_at && ["limit_resets_available", "fable_resets_available", "status"].iter().any(|k| row.get(*k) != held_row.get(*k)) {
                row["status"] = json!("conflicting reset observations");
            }
            newest.insert(account, (at, row));
        }
    }
    (out, newest)
}

/// gen3 pacecore `week_of`.
fn week_of(assumed: f64, used: Option<f64>, reset: Option<f64>, now: f64) -> Option<(f64, Option<f64>, bool)> {
    let used = used?;
    match reset {
        None => (used == 0.0).then_some((used, None, true)),
        Some(r) if r > now => Some((used, Some(r), true)),
        Some(_) => Some((assumed, None, false)),
    }
}

/// gen3 `week_reading`: one account's weekly readings -> its weekly fields.
fn week_reading(cfg: &Cfg, s: &Settings, points: &[Point], now: f64) -> Map<String, Value> {
    let mut rec: Map<String, Value> = ["weekly_pct", "weekly_reset_at", "weekly_at", "weekly_spent_pct", "weekly_spent_from", "weekly_basis",
                                       "weekly_refilled_at"].iter().map(|k| (k.to_string(), Value::Null)).collect();
    let Some(&(at, used, reset)) = points.last() else { return rec };
    let Some((pct, reset_at, spent)) = week_of(s.number("switchrule.reset_assumed_pct").unwrap_or_default(), Some(used), reset, now) else { return rec };
    rec.insert("weekly_pct".into(), json!(pct));
    rec.insert("weekly_reset_at".into(), json!(reset_at));
    rec.insert("weekly_at".into(), json!(at));
    rec.insert("weekly_basis".into(), json!(if spent { "measured" } else { "reset-since" }));
    rec.insert("weekly_refilled_at".into(), if spent { Value::Null } else { json!(reset) });
    if spent {
        let burn_s = s.number("claudepace.burn_window_s").unwrap_or_default();
        let window: Vec<Point> = segment(cfg, points).into_iter().filter(|p| p.0 >= now - burn_s && kernel::same_reset(cfg, p.2, reset)).collect();
        if let Some(first) = window.first() {
            rec.insert("weekly_spent_pct".into(), json!(round((used - first.1).max(0.0), 1)));
            rec.insert("weekly_spent_from".into(), json!(first.0));
        }
    }
    rec
}

/// gen3 `_week_pace`: one account's week burn over the dry window, or None.
fn week_pace(cfg: &Cfg, points: &[Point], now: f64, reset: &Value) -> Value {
    let mut points = points.to_vec();
    points.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let Some(last) = points.last().copied() else { return Value::Null };
    if !truthy(reset) || !kernel::same_reset(cfg, last.2, n(reset)) {
        return Value::Null;
    }
    let (word, secs) = (&cfg.dry_window.0, cfg.dry_window.1);
    let got = super::fold::window_pace(&points, now, word, secs, cfg.reset_tolerance_s, cfg.reset_drop_pct);
    if got["pct_per_h"].is_null() {
        return Value::Null;
    }
    json!({"pct_per_hour": got["pct_per_h"], "window": word, "floor": got["floor"], "used_pct": last.1, "at": last.0,
           "since": now - secs as f64, "points": points.len()})
}

/// gen3 burnread `account_identity`: WHO a native row measured: the address it answered as, else its label less `#home`.
fn account_identity(row: &Value) -> Value {
    let label = text(&row["account"]);
    let picked = [&row["answers_as"], &row["email"]].into_iter().find(|v| truthy(v)).cloned()
        .unwrap_or_else(|| json!(label.split('#').next().unwrap_or_default()));
    match picked.as_str() {
        Some(s) if s.contains('@') => json!(s.trim().to_lowercase()),
        _ => picked,
    }
}

fn identity_of(name: &str) -> String {
    text(&account_identity(&json!({"account": name})))
}

/// gen3 accountsread `mask_identity`: an address rendered as an identity.
fn mask_identity(value: &str) -> String {
    let is_email = value.split_whitespace().any(|w| {
        let Some((local, domain)) = w.rsplit_once('@') else { return false };
        let tld = domain.rsplit_once('.').map_or("", |d| d.1);
        !local.is_empty() && !local.contains('@') && domain.contains('.') && tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
    });
    if !is_email {
        return value.to_owned();
    }
    let (local, domain) = value.split_once('@').unwrap_or((value, ""));
    format!("{}\u{2026}@{domain}", local.chars().next().map_or("?".to_owned(), |c| c.to_string()))
}

/// gen3 `_switched`: the default home's account and its last switch.
fn switched(prior: &Value, key: Option<&str>, now: f64) -> (Value, Value) {
    let held = if prior["default"].is_object() { prior["default"].clone() } else { json!({}) };
    let mut last = if prior["switch"].is_object() { prior["switch"].clone() } else { Value::Null };
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        return (if held.as_object().is_some_and(|h| !h.is_empty()) { held } else { Value::Null }, last);
    };
    if truthy(&held["key"]) && held["key"] != key {
        last = json!({"at": now, "from": held["key"], "to": key});
    }
    let since = if held["key"] == key { held["since"].clone() } else { json!(now) };
    (json!({"key": key, "since": since}), last)
}

/// gen3 `recent_rows`: the last week's rows, and each account's newest read row (and newest row of any status) from the
/// `switchrule.reading_max_age_s` before that.
/// [(account, row index)]: each account's newest row of one kind.
type Newest = Vec<(String, usize)>;

fn recent_rows(rule: &Rule, rows: &[Value], now: f64) -> Vec<Value> {
    let floor = now - WEEK_S;
    let (mut older, mut latest): (Newest, Newest) = (Vec::new(), Vec::new());
    let mut recent = Vec::new();
    let put = |list: &mut Vec<(String, usize)>, account: String, i: usize| match list.iter_mut().find(|e| e.0 == account) {
        Some(e) => e.1 = i,
        None => list.push((account, i)),
    };
    for (i, row) in rows.iter().enumerate() {
        let at = ts_epoch(&row["probed_at"]).unwrap_or(0.0);
        if at >= floor {
            recent.push(row.clone());
        } else if at >= now - rule.sw.max_age_s {
            let account = text(&row["account"]);
            put(&mut latest, account.clone(), i);
            if read_status(&row["status"]) {
                put(&mut older, account, i);
            }
        }
    }
    let later = latest.iter().filter(|(a, i)| older.iter().find(|o| &o.0 == a).is_none_or(|o| o.1 != *i)).map(|(_, i)| rows[*i].clone());
    older.iter().map(|(_, i)| rows[*i].clone()).chain(later).chain(recent).collect()
}

/// gen3 usageread `dormant`: {address: (token_until, attempt_at)} of each account whose newest attempt, at most `fresh_s`
/// old, found every copy's token expired.
fn dormant(rec: &Value, now: f64, fresh_s: f64) -> BTreeMap<String, (f64, f64)> {
    rec["accounts"].as_object().into_iter().flatten().filter_map(|(email, e)| {
        if !e["why"].as_str().unwrap_or_default().starts_with(EXPIRED_EVERY_COPY) {
            return None;
        }
        let (until, attempt) = (n(&e["token_until"])?, n(&e["attempt_at"])?);
        (until <= attempt && attempt <= now && now - attempt <= fresh_s).then(|| (email.clone(), (until, attempt)))
    }).collect()
}

/// One owner-observed word (gen3 usageread `observed_words`).
#[derive(Clone, Debug)]
pub struct Observed {
    account: String,
    week_pct: f64,
    subs: BTreeMap<String, f64>,
    at: f64,
    word: String,
}

/// gen3 `observed_words(words, family)`: `family:account:week=P[,model=P...]@YYYY-MM-DDTHH:MM:SSZ`; a word that does not parse is
/// skipped.
fn observed_words(words: &[String], family: &str) -> Vec<Observed> {
    words.iter().filter_map(|word| {
        let word = word.trim();
        let (head, stamp) = word.rsplit_once('@')?;
        let at = (stamp.len() == 20 && stamp.ends_with('Z')).then(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp)).flatten()?.as_unix_f64();
        let (fam, rest) = head.split_once(':').unwrap_or((head, ""));
        let (account, meters) = rest.rsplit_once(':').unwrap_or(("", rest));
        if fam != family || account.is_empty() || meters.is_empty() {
            return None;
        }
        let mut pcts = BTreeMap::new();
        for part in meters.split(',') {
            let (name, value) = part.split_once('=')?;
            let pct: f64 = value.trim().parse().ok().filter(|p: &f64| p.is_finite() && (0.0..=100.0).contains(p))?;
            (!name.trim().is_empty()).then_some(())?;
            pcts.insert(name.trim().to_lowercase(), pct);
        }
        let week_pct = pcts.remove("week")?;
        Some(Observed { account: account.trim().to_owned(), week_pct, at, word: word.to_owned(),
                        subs: pcts.into_iter().map(|(k, v)| (format!("7d-{k}"), v)).collect() })
    }).collect()
}

/// gen3 usageread `account_key`: a login's measured key, or a key as it is.
fn account_key(name: &str) -> String {
    let name = name.trim();
    if name.starts_with("m-") { name.to_owned() } else { measured_key(name) }
}

/// gen3 usageread `stand_in`: the owner-observed reading of `ident` that stands in for the blind sensor, or None.
fn stand_in(words: &[Observed], ident: &str, last_good: Option<f64>, recorded_reset: Option<f64>, now: f64) -> Option<Value> {
    let legacy = |name: &str| format!("m-{}", &fleetd_infra::crypto::sha256_hex(name.as_bytes())[..16]);
    let mut mine: Vec<&Observed> = words.iter().filter(|w| {
        let (wa, id) = (w.account.trim(), ident.trim());
        !wa.is_empty() && !id.is_empty() && (account_key(wa) == account_key(id) || wa == legacy(ident))
    }).collect();
    mine.sort_by(|a, b| a.at.total_cmp(&b.at));
    let w = mine.last()?;
    if w.at > now || last_good.is_some_and(|g| g >= w.at) {
        return None;
    }
    let reset = recorded_reset.map(|r| if r > w.at { r } else { r + WEEK_S * (((w.at - r) / WEEK_S).floor() + 1.0) })?;
    if reset <= now {
        return None;
    }
    let age = (now - w.at).max(0.0);
    Some(json!({"week_pct": w.week_pct, "subs": w.subs, "at": w.at, "age_s": age, "reset_at": reset, "word": w.word, "source": OBSERVED,
                "says": format!("{OBSERVED}: read by the owner on the account's own page {} ago, at {} ({OBSERVED_KEY})", age_hm(age), epoch_ts(w.at))}))
}

// -- the census: the logins this machine holds (gen3 credhomes `measured` and the pane host's kept logins) --------------

const IDENTITY_CACHE_MAX: usize = 256;

type IdentityStamp = (u64, u64, u64, i64, i64, i64, i64);
type IdentityResult = (&'static str, Option<Value>);

/// Bounded, stat-keyed cache of parsed identity blocks (`oauthAccount` from ~300 KB `.claude.json` files, or small
/// `oauth-account.json` / `profile.json` docs). Keeps only the tiny extracted block (~400 B), never the full `.claude.json`.
#[derive(Default)]
pub struct IdentityCache {
    entries: Vec<((PathBuf, bool), IdentityStamp, IdentityResult)>,
}

impl IdentityCache {
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, Reading};
        let bytes: u64 = self
            .entries
            .iter()
            .map(|((p, _), _, (_, v))| {
                p.as_os_str().len() as u64 + v.as_ref().map_or(0, bytes_of) + 96
            })
            .sum();
        Reading::new(
            "planner.publisher.identities",
            "publisher/claude.rs:IdentityCache",
            "stat-keyed identity blocks (max 256)",
        )
        .entries(self.entries.len())
        .bytes(bytes)
    }

    fn get(&mut self, path: &Path, cfg: bool, stamp: IdentityStamp) -> Option<IdentityResult> {
        let pos = self.entries.iter().position(|((p, c), s, _)| *c == cfg && *s == stamp && p == path)?;
        let result = self.entries[pos].2.clone();
        if pos + 1 < self.entries.len() {
            let hit = self.entries.remove(pos);
            self.entries.push(hit);
        }
        Some(result)
    }

    fn insert(&mut self, path: PathBuf, cfg: bool, stamp: IdentityStamp, result: IdentityResult) {
        self.entries.retain(|((p, c), _, _)| !(*c == cfg && *p == path));
        while self.entries.len() >= IDENTITY_CACHE_MAX {
            self.entries.remove(0);
        }
        self.entries.push(((path, cfg), stamp, result));
    }
}

/// Streaming deserializer for `.claude.json`: validates the root is a JSON object and materializes ONLY `"oauthAccount"`,
/// skipping the ~299 KB of `projects` / `cachedStatsigGates` / `tipsHistory` with `IgnoredAny`.
enum ClaudeCfgDoc {
    NotObject,
    Object(Option<Value>),
}

impl<'de> serde::Deserialize<'de> for ClaudeCfgDoc {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ClaudeCfgDoc;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a JSON value") }
            fn visit_bool<E>(self, _: bool) -> Result<ClaudeCfgDoc, E> { Ok(ClaudeCfgDoc::NotObject) }
            fn visit_i64<E>(self, _: i64) -> Result<ClaudeCfgDoc, E> { Ok(ClaudeCfgDoc::NotObject) }
            fn visit_u64<E>(self, _: u64) -> Result<ClaudeCfgDoc, E> { Ok(ClaudeCfgDoc::NotObject) }
            fn visit_f64<E>(self, _: f64) -> Result<ClaudeCfgDoc, E> { Ok(ClaudeCfgDoc::NotObject) }
            fn visit_str<E>(self, _: &str) -> Result<ClaudeCfgDoc, E> { Ok(ClaudeCfgDoc::NotObject) }
            fn visit_unit<E>(self) -> Result<ClaudeCfgDoc, E> { Ok(ClaudeCfgDoc::NotObject) }
            fn visit_none<E>(self) -> Result<ClaudeCfgDoc, E> { Ok(ClaudeCfgDoc::NotObject) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ClaudeCfgDoc, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ClaudeCfgDoc::NotObject)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ClaudeCfgDoc, A::Error> {
                let mut oa = None;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "oauthAccount" {
                        oa = Some(map.next_value::<Value>()?);
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(ClaudeCfgDoc::Object(oa))
            }
        }
        d.deserialize_any(V)
    }
}

fn identity_stat(path: &Path, wall_now: f64) -> Option<(IdentityStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let stamp = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    Some((stamp, wall_now - changed >= 2.0))
}

/// gen3 credhomes `read_plain` and `identity_block`: (state, block) of one identity file: `absent`, `unread`, `notdict` or
/// `ok`; the block a `.claude.json`'s `oauthAccount` (`cfg`) or the document itself (`acct`).
fn identity_read(path: &Path, cfg: bool, max: u64, cache: &mut Option<&mut IdentityCache>, wall_now: f64) -> IdentityResult {
    let stat = identity_stat(path, wall_now);
    if let (Some(c), Some((stamp, true))) = (cache.as_deref_mut(), stat) {
        if let Some(hit) = c.get(path, cfg, stamp) {
            return hit;
        }
    }
    let result = match fleetd_infra::fs::read_no_follow(path, max, false)
        .ok()
        .and_then(|(bytes, _)| String::from_utf8(bytes).ok())
    {
        None => (if std::fs::symlink_metadata(path).is_ok() { "unread" } else { "absent" }, None),
        Some(text) if cfg => match serde_json::from_str::<ClaudeCfgDoc>(&text) {
            Ok(ClaudeCfgDoc::Object(oa)) => ("ok", oa.filter(Value::is_object)),
            Ok(ClaudeCfgDoc::NotObject) => ("notdict", None),
            Err(_) => ("unread", None),
        },
        Some(text) => match serde_json::from_str::<Value>(&text) {
            Ok(doc) => (if doc.is_object() { "ok" } else { "notdict" }, doc.is_object().then_some(doc)),
            Err(_) => ("unread", None),
        },
    };
    if let (Some(c), Some((stamp, true))) = (cache.as_deref_mut(), stat) {
        c.insert(path.to_path_buf(), cfg, stamp, result.clone());
    }
    result
}

/// gen3 credhomes `clean_email`: a normalized login address, or None.
fn clean_email(v: &Value) -> Option<String> {
    let email = v.as_str()?.trim().to_lowercase();
    let domain = email.rsplit_once('@').map(|d| d.1)?;
    (email.matches('@').count() == 1 && domain.contains('.') && !email.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
        && email.chars().any(char::is_alphanumeric)).then_some(email)
}

/// gen3 credhomes `plan_tier`: the human plan tier an oauthAccount block names.
fn plan_tier(oa: &Value) -> Option<String> {
    let word = |k: &str| oa[k].as_str().filter(|s| !s.is_empty()).unwrap_or_default().to_owned();
    let org = word("organizationType");
    let rl = [word("organizationRateLimitTier"), word("userRateLimitTier")].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    Some(if org == "claude_team" || word("seatTier").starts_with("team") { "Team" }
         else if rl.contains("max_20x") { "Max 20x" }
         else if rl.contains("max_5x") { "Max 5x" }
         else if org == "claude_max" { "Max" }
         else if org == "claude_pro" || rl.contains("pro") { "Pro" }
         else if org == "claude_enterprise" { "Enterprise" }
         else { return None }.to_owned())
}

fn claude_email(dir: &Path, max: u64, cache: &mut Option<&mut IdentityCache>, wall_now: f64) -> Option<String> {
    identity_read(&real(dir).join(CLAUDE_JSON), true, max, cache, wall_now).1.and_then(|oa| clean_email(&oa["emailAddress"]))
}

/// gen3 credhomes `_dedup_dirs`: each directory under `root`, resolved, in sorted order, once per inode.
fn dedup_dirs(root: &Path, seen: &mut BTreeSet<(u64, u64)>) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut names: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).collect();
    names.sort();
    names.into_iter().filter_map(|p| {
        let real = std::fs::canonicalize(&p).ok()?;
        let meta = std::fs::metadata(&real).ok().filter(std::fs::Metadata::is_dir)?;
        seen.insert((meta.dev(), meta.ino())).then_some(real)
    }).collect()
}

fn entries(root: &Path) -> std::io::Result<Vec<String>> {
    let mut out: Vec<String> = std::fs::read_dir(root)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    out.sort();
    Ok(out)
}

/// One account dir of the pane host's store (gen3 orca `_account_index` entry).
struct Entry {
    name: String,
    config: PathBuf,
    named: Option<String>,
    cfg_email: Option<String>,
    unread: Option<&'static str>,
    owner: Option<String>,
}

fn layout_files(config: &Path, layout: &(&str, &str, &str, bool)) -> (PathBuf, bool, Option<PathBuf>) {
    let acct = config.join(ACCOUNT_JSON);
    if layout.0 == "claude-profiles" && std::fs::symlink_metadata(&acct).is_err() {
        return (config.join(CLAUDE_JSON), true, None);
    }
    (acct, false, Some(config.join(CLAUDE_JSON)))
}

fn owner(layout: &(&str, &str, &str, bool), root: &Path, name: &str, config: &Path, max: u64, cache: &mut Option<&mut IdentityCache>, wall_now: f64) -> Option<String> {
    if layout.3 {
        let marker = config.join(layout.2);
        return fleetd_infra::fs::read_no_follow(&marker, max, false).ok().map(|(b, _)| String::from_utf8_lossy(&b).trim().to_owned());
    }
    identity_read(&root.join(name).join(layout.2), false, max, cache, wall_now).1.and_then(|d| d["accountId"].as_str().filter(|o| !o.is_empty()).map(str::to_owned))
}

type Index = Vec<(usize, Option<Vec<Entry>>)>;

fn account_index(root_dir: &Path, max: u64, cache: &mut Option<&mut IdentityCache>, wall_now: f64) -> Index {
    let mut out = Vec::new();
    for (li, layout) in ACCOUNT_LAYOUTS.iter().enumerate() {
        let root = root_dir.join(layout.0);
        let names = match entries(&root) {
            Ok(names) => names,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => { out.push((li, None)); continue; }
        };
        let mut found = Vec::new();
        for name in names {
            let config = root.join(&name).join(layout.1);
            let (ident, cfg, cfg_path) = layout_files(&config, layout);
            let (state, primary) = identity_read(&ident, cfg, max, cache, wall_now);
            if state == "unread" {
                found.push(Entry { name, config, named: None, cfg_email: None, unread: Some("ident"), owner: None });
                continue;
            }
            let (cfg_state, second) = cfg_path.map_or(("absent", None), |p| identity_read(&p, true, max, cache, wall_now));
            let owner = owner(layout, &root, &name, &config, max, cache, wall_now);
            found.push(Entry { named: primary.and_then(|p| clean_email(&p["emailAddress"])), cfg_email: second.and_then(|s| clean_email(&s["emailAddress"])),
                               unread: matches!(cfg_state, "unread" | "notdict").then_some("cfg"), owner, name, config });
        }
        out.push((li, Some(found)));
    }
    out
}

fn found(index: &Index, email: &str) -> bool {
    for (_, entries) in index {
        let Some(entries) = entries else { return false };
        let (mut hits, mut unread) = (Vec::new(), 0);
        for e in entries {
            if e.unread == Some("ident") {
                unread += 1;
            } else if e.named.as_deref() != Some(email) && e.cfg_email.as_deref() != Some(email) {
                unread += usize::from(e.unread == Some("cfg"));
            } else {
                hits.push(e.owner.as_deref() == Some(e.name.as_str()) && e.unread.is_none() && e.named.as_deref() == Some(email)
                          && !e.cfg_email.as_deref().is_some_and(|c| c != email));
            }
        }
        if hits.len() > 1 || (!hits.is_empty() && unread > 0) {
            return false;
        }
        if let Some(hit) = hits.first() {
            return *hit;
        }
        if unread > 0 {
            return false;
        }
    }
    false
}

/// gen3 orca `kept_logins`: each Claude login the pane host keeps one proven copy of, in its own order, once.
fn kept_logins(s: &Settings, user: &Path, max: u64, cache: &mut Option<&mut IdentityCache>, wall_now: f64) -> Vec<String> {
    let root_dir = expand(&s.text("seats.orca_user_data"), user);
    let index = account_index(&root_dir, max, cache, wall_now);
    let (mut out, mut seen) = (Vec::new(), BTreeSet::new());
    for (li, entries) in &index {
        for e in entries.iter().flatten() {
            if !e.config.is_dir() {
                continue;
            }
            let real_cfg = real(&e.config);
            let lay = ACCOUNT_LAYOUTS.iter().position(|ly| real_cfg.file_name().is_some_and(|f| f == ly.1)
                && real_cfg.parent().and_then(Path::parent).is_some_and(|d| d == real(&root_dir.join(ly.0)))).unwrap_or(1);
            let email = if lay == *li {
                e.named.clone().filter(|_| e.unread != Some("ident"))
            } else {
                let (ident, cfg, _) = layout_files(&e.config, &ACCOUNT_LAYOUTS[lay]);
                identity_read(&ident, cfg, max, cache, wall_now).1.and_then(|b| clean_email(&b["emailAddress"]))
            };
            let Some(email) = email.filter(|e| !e.is_empty()) else { continue };
            if !seen.insert(email.to_lowercase()) {
                continue;
            }
            if found(&index, &email) {
                out.push(email);
            }
        }
    }
    out
}

/// gen3 credhomes `measured`, the Claude rows: [(name, email)] of every Claude login this machine holds, named as the
/// quota rows key it (a claude home by the address its content names, else `unidentified#<dir>`; the default `~/.claude` when it
/// holds a login; each pane-host-kept login no home holds). The codex homes share the inode set and the names.
/// [(name, provider, email)]: the logins `measured` has named so far.
type Logins = Vec<(String, &'static str, Option<String>)>;

fn measured(s: &Settings, user: &Path, kept: &[(String, String)], max: u64, emails_by_dir: &BTreeMap<PathBuf, Option<String>>,
            cache: &mut Option<&mut IdentityCache>, wall_now: f64) -> Vec<(String, Option<String>)> {
    use std::os::unix::fs::MetadataExt;
    let (mut seen, mut rows, mut names): (BTreeSet<(u64, u64)>, Logins, BTreeSet<String>) = Default::default();
    let mut add = |rows: &mut Logins, name: String, provider: &'static str, home: Option<&Path>, email: Option<String>, host: &str| {
        let name = if names.contains(&name) {
            format!("{name}#{}", home.map_or_else(|| host.to_owned(), |h| h.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()))
        } else { name };
        names.insert(name.clone());
        rows.push((name, provider, email));
    };
    for home in dedup_dirs(&expand(&s.text("quota.claude_homes"), user), &mut seen) {
        let email = match emails_by_dir.get(&home) {
            Some(hit) => hit.clone(),
            None => claude_email(&home, max, cache, wall_now),
        };
        let name = email.clone().unwrap_or_else(|| format!("unidentified#{}", home.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()));
        add(&mut rows, name, FAMILY, Some(&home), email, "");
    }
    for home in dedup_dirs(&expand(&s.text("quota.codex_homes"), user), &mut seen) {
        let name = home.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        add(&mut rows, name, "codex", Some(&home), None, "");
    }
    for (rel, name, provider, authfile) in [(".claude", "(default-claude)", FAMILY, ".credentials.json"), (".codex", "(default-codex)", "codex", "auth.json")] {
        let real_dir = real(&user.join(rel));
        let Ok(meta) = std::fs::metadata(&real_dir) else { continue };
        let state = match std::fs::metadata(real_dir.join(authfile)) {
            Ok(_) => "present",
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "absent",
            Err(e) if e.raw_os_error() == Some(20) => "present",
            Err(_) => "unreadable",
        };
        if seen.contains(&(meta.dev(), meta.ino())) || state == "absent" {
            continue;
        }
        seen.insert((meta.dev(), meta.ino()));
        let email = if state == "unreadable" || provider != FAMILY {
            None
        } else {
            match emails_by_dir.get(&real_dir) {
                Some(hit) => hit.clone(),
                None => claude_email(&real_dir, max, cache, wall_now),
            }
        };
        add(&mut rows, name.to_owned(), provider, Some(&real_dir), email, "");
    }
    let held: BTreeSet<String> = rows.iter().filter(|r| r.1 == FAMILY).map(|r| r.2.clone().unwrap_or_default().to_lowercase()).collect();
    for (email, host) in kept {
        if !held.contains(&email.to_lowercase()) {
            add(&mut rows, email.clone(), FAMILY, None, Some(email.clone()), host);
        }
    }
    rows.into_iter().filter(|r| r.1 == FAMILY).map(|r| (r.0, r.2)).collect()
}

/// gen3 `Facts.census`: ({account: plan} of each claude home's own identity record, {homed address}).
fn census(s: &Settings, user: &Path, says: &BTreeMap<String, Option<String>>, max: u64, mut cache: Option<&mut IdentityCache>) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let wall_now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let kept: Vec<(String, String)> = kept_logins(s, user, max, &mut cache, wall_now).into_iter().map(|e| (e, "orca".to_owned())).collect();
    let mut plans: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut emails_by_dir: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut dirs = dedup_dirs(&expand(&s.text("quota.claude_homes"), user), &mut seen);
    dirs.push(real(&user.join(".claude")));
    for config in dirs {
        let oa = identity_read(&config.join(CLAUDE_JSON), true, max, &mut cache, wall_now).1;
        let email = oa.as_ref().and_then(|b| clean_email(&b["emailAddress"]));
        emails_by_dir.insert(config, email.clone());
        if let (Some(oa), Some(email)) = (oa, email) {
            plans.entry(email).or_insert_with(|| plan_tier(&oa));
        }
    }
    let (mut tiers, mut homed) = (BTreeMap::new(), BTreeSet::new());
    for (name, email) in measured(s, user, &kept, max, &emails_by_dir, &mut cache, wall_now) {
        if let Some(email) = email.filter(|e| !e.is_empty()) {
            homed.insert(email.to_lowercase());
            if let Some(Some(tier)) = plans.get(&email) {
                tiers.insert(name, tier.clone());
            }
        }
    }
    homed.extend(says.values().flatten().filter(|a| !a.is_empty()).cloned());
    (tiers, homed)
}

// -- the facts ----------------------------------------------------------------------------------------------------------

/// What one production read of the Claude family (gen3 `acquired["anthropic"]`).
pub struct ClaudeFacts {
    /// The reading (gen3 `claude_read`): {v, ts, accounts, baseline_capacity_weight, census_error, default, switch}.
    pub reading: Value,
    /// Each account's weekly points by its key.
    pub points: BTreeMap<String, Vec<Point>>,
    /// The owner's horizon for the Claude pool (gen3 burnverbs `load_horizon`), or Null.
    pub horizon: Value,
    /// The pane host's per-account readings (gen3 orcaread `account_readings`).
    pub orca: BTreeMap<String, Value>,
    pub observed: Vec<Observed>,
    /// The switch's saved candidates/choose projection and its proven answers (`autoswitch.state_file`).
    pub evidence: Value,
    pub proven: Value,
    /// The plan-inventory read the accounts bind under (`Ok` names the baseline, `Err` leaves it UNKNOWN).
    pub policies: Result<(), String>,
}

/// gen3 burnverbs `load_horizon`: the owner's horizon for the Claude pool while it is ahead, else None; {error} when it
/// will not read.
fn load_horizon(state: &Path, now: f64, max: u64) -> Value {
    let doc = match fleetd_infra::fs::read_no_follow(&state.join("pace-horizon.json"), max, false) {
        Ok((bytes, _)) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(doc) => doc,
            Err(_) => return json!({"error": "authored horizon unreadable/malformed"}),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Value::Null,
        Err(_) => return json!({"error": "authored horizon unreadable/malformed"}),
    };
    if !doc.is_object() {
        return json!({"error": "authored horizon malformed"});
    }
    let Some(rec) = doc.get(FAMILY) else { return Value::Null };
    let Some(at) = rec.is_object().then(|| n(&rec["at"])).flatten() else { return json!({"error": "authored horizon instant malformed"}) };
    if at <= now {
        let ts = epoch_ts(at);
        let stamp = ts
            .get(..16)
            .map_or_else(|| "?".into(), |s| format!("{}Z", s.replace('T', " ")));
        return json!({"error": format!("authored horizon expired {stamp}; `fleet burn horizon {FAMILY} --clear` retires it")});
    }
    if rec.get("max_pct_per_hour").is_some() && n(&rec["max_pct_per_hour"]).is_none_or(|r| r <= 0.0) {
        return json!({"error": "authored horizon rate malformed"});
    }
    let mut out = rec.clone();
    out["at"] = json!(at);
    out
}

impl ClaudeFacts {
    /// gen3 `Facts.claude`: the reading from the native history's window, the census, the dormant record and the prior
    /// `claude-pace5h.json`, with the pane host's readings, the observed words and the switch's evidence.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn acquire(root: &Path, user: &Path, s: &Settings, cfg: &Cfg, now: f64, native: &super::history::Native, orca: Option<&Value>,
                          policies: &Result<(), String>, identities: &std::sync::Mutex<IdentityCache>) -> ClaudeFacts {
        let rule = Rule::of(s);
        let max = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
        let state = root.join(".state");
        let doc = |name: &str| fleetd_infra::fs::read_no_follow(&state.join(name), max, false).ok()
            .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok());
        let rows = recent_rows(&rule, &native.rows(), now);
        let prior = doc("claude-pace5h.json").filter(Value::is_object).unwrap_or_else(|| json!({}));
        let says = native.homes();
        let (census, homed) = {
            let mut guard = identities.lock().unwrap_or_else(|e| e.into_inner());
            census(s, user, &says, max, Some(&mut guard))
        };
        let default_account = (s.text("claudepace.default_identity_source") == "probe")
            .then(|| says.get(&real(&user.join(".claude")).to_string_lossy().into_owned()).cloned().flatten()).flatten();
        let usage = fleetd_infra::fs::read_no_follow(&expand(&s.text("planner.usage_record"), user), max, false).ok()
            .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok()).filter(|d| d["v"] == 1 && d["accounts"].is_object()).unwrap_or(Value::Null);
        let dormant = dormant(&usage, now, cfg.max_age_s);
        let horizon = load_horizon(&state, now, max);
        let (reading, points) = read(cfg, &rule, s, &rows, now, &prior, census, None, default_account, Some(homed), policies, dormant);
        let switch = doc(&s.text("autoswitch.state_file")).filter(Value::is_object).unwrap_or_else(|| json!({}));
        ClaudeFacts {
            reading, points, horizon,
            orca: orca.map(|o| super::adapters::orca_readings(cfg, o, now)).unwrap_or_default(),
            observed: observed_words(&s.words(OBSERVED_KEY), FAMILY),
            evidence: switch["candidate_evidence"].clone(),
            proven: switch["switch_proven"].clone(),
            policies: policies.clone(),
        }
    }
}

/// gen3 `claude_read` (gen 1's claudepace.read): history plus the account inventory -> the pacing reading, and each
/// account's weekly points by its key. PURE.
#[allow(clippy::too_many_arguments)]
fn read(cfg: &Cfg, rule: &Rule, s: &Settings, rows: &[Value], now: f64, prior: &Value, census: BTreeMap<String, String>,
        census_error: Option<String>, default_account: Option<String>, homed: Option<BTreeSet<String>>, policies: &Result<(), String>,
        dormant: BTreeMap<String, (f64, f64)>) -> (Value, BTreeMap<String, Vec<Point>>) {
    let mut rows: Vec<Value> = rows.iter().filter(|r| r.is_object() && r["provider"].as_str().filter(|p| !p.is_empty()).unwrap_or(FAMILY) == FAMILY)
        .map(|r| { let mut r = r.clone(); r["account"] = account_identity(&r); r }).collect();
    let mut census: BTreeMap<String, String> = census.into_iter().filter(|(k, _)| !k.is_empty()).map(|(k, v)| (identity_of(&k), v)).collect();
    let mut homed: Option<BTreeSet<String>> = homed.map(|h| h.iter().map(|n| n.split('#').next().unwrap_or_default().to_lowercase()).collect());
    let before = if prior["accounts"].is_object() { prior["accounts"].clone() } else { json!({}) };
    let mut default_key = None;
    if let Some(default) = default_account.filter(|d| !d.trim().is_empty()) {
        let default = identity_of(&default);
        let named = default.trim().to_owned();
        default_key = Some(measured_key(&default));
        for r in rows.iter_mut().filter(|r| text(&r["account"]).to_lowercase() == "(default-claude)") {
            r["account"] = json!(named);
        }
        census = census.into_iter().map(|(k, v)| (if k.to_lowercase() == "(default-claude)" { named.clone() } else { k }, v)).collect();
        if let Some(h) = homed.as_mut().filter(|h| h.contains("(default-claude)")) {
            h.remove("(default-claude)");
            h.insert(named.to_lowercase());
        }
    }
    let five = with_unopened(history_points(&rows, LABEL, FAMILY, &READ_STATUSES), &rows);
    let weekly = history_points(&rows, WEEK_LABEL, FAMILY, &READ_STATUSES);
    let tiers = tiers(&rows);
    let (last, newest) = last_rows(&rows);
    let dormant: BTreeMap<String, (f64, f64)> = dormant.into_iter().map(|(k, v)| (identity_of(&k), v)).collect();
    let excluded: BTreeSet<String> = rule.sw.excluded.iter().map(|n| identity_of(n)).collect();
    let baseline_weight = s.get("claudepace.baseline_capacity_weight");
    let names: BTreeSet<String> = five.keys().chain(weekly.keys()).chain(tiers.keys()).chain(census.keys()).cloned().collect();
    let mut out = Map::new();
    for name in names {
        let points = five.get(&name).cloned().unwrap_or_default();
        let key = measured_key(&name);
        let mut rec = account_reading(cfg, rule, &points, now, &before[&key]);
        if rec["idle"] == true && last.get(&name).copied().unwrap_or(0.0) > n(&rec["measured_at"]).unwrap_or(0.0) {
            rec["idle"] = json!(false);
            rec["why"] = json!(format!("read idle at {}; a newer probe did not read it", hm(n(&rec["measured_at"]))));
        }
        rec["idle_stale"] = json!(rec["idle"] == true && now - n(&rec["measured_at"]).unwrap_or(0.0) > rule.idle_fresh_s);
        rec["label"] = json!(mask_identity(&name));
        let (at, row) = newest.get(&name).cloned().map_or((None, json!({})), |(a, r)| (Some(a), r));
        rec["last_probe_at"] = json!(at);
        rec["last_probe_status"] = row["status"].clone();
        let counts: Map<String, Value> = [("count", "limit_resets_available"), ("fable_count", "fable_resets_available")].iter()
            .filter(|(_, src)| row[*src].is_u64()).map(|(f, src)| (f.to_string(), row[*src].clone())).collect();
        rec["limit_resets"] = if !counts.is_empty() && at.is_some_and(|a| (0.0..=cfg.max_age_s).contains(&(now - a))) && read_status(&row["status"]) {
            let mut c = counts;
            c.insert("basis".into(), json!("provider"));
            c.insert("observed_at".into(), json!(at));
            Value::Object(c)
        } else { Value::Null };
        let mut week_points = weekly.get(&name).cloned().unwrap_or_default();
        for (k, v) in week_reading(cfg, s, &week_points, now) {
            rec[k] = v;
        }
        let plan: Option<String> = match tiers.get(&name) { Some(t) => t.clone(), None => census.get(&name).cloned() };
        let proven = name.contains('@') && rows.iter().any(|r| {
            let said = [&r["answers_as"], &r["email"], &r["account"]].into_iter().find(|v| truthy(v)).map_or_else(String::new, |v| v.as_str().map_or_else(|| v.to_string(), str::to_owned));
            said.split('#').next().unwrap_or_default().trim().to_lowercase() == name
        });
        rec["plan"] = json!(plan);
        let mut rec = bind_plan(&rec, json!(format!("{FAMILY}:{key}")), proven, policies, now, json!({"class": plan, "capacity_weight": baseline_weight}));
        let policy = rec["effective_plan"].clone();
        let state = text(&policy["state"]);
        let is_excluded = excluded.contains(&name);
        rec["excluded"] = json!(is_excluded);
        let planning = if state == "active" { policy["class"].as_str().map(str::to_owned) } else { plan.clone() };
        rec["pool"] = json!((planning.unwrap_or_default().starts_with(&rule.pool_plan) || state == "unknown") && !is_excluded && state != "excluded");
        rec["homed"] = homed.as_ref().map_or(Value::Null, |h| json!(h.contains(&name.to_lowercase())));
        if state == "active" {
            let old = &before[&key];
            let observed = if old["effective_plan"]["epoch"] == policy["epoch"] { n(&old["plan_observed_from"]) } else { None };
            let from = observed.unwrap_or(now);
            rec["plan_observed_from"] = json!(from);
            let floor = n(&policy["effective_from"]).unwrap_or(0.0).max(from);
            week_points.retain(|p| p.0 >= floor);
        }
        rec["week_pace"] = week_pace(cfg, &week_points, now, &rec["weekly_reset_at"]);
        rec["dormant"] = dormant.get(&name).map_or(Value::Null, |(until, attempt)| json!({"token_until": until, "attempt_at": attempt}));
        out.insert(key, rec);
    }
    let points: BTreeMap<String, Vec<Point>> = weekly.into_iter().map(|(name, ps)| (measured_key(name.split('#').next().unwrap_or_default()), ps)).collect();
    let (default, switch) = switched(prior, default_key.as_deref(), now);
    (json!({"v": CLAUDE_V, "ts": now, "accounts": out, "baseline_capacity_weight": baseline_weight, "census_error": census_error,
            "default": default, "switch": switch}), points)
}

// -- the accounts (gen3 `claude_accounts`) -------------------------------------------------------------------------

/// gen3 `dormant_carry`: the carry of a dormant account's last reading, or None.
fn dormant_carry(cfg: &Cfg, s: &Settings, rule: &Rule, rec: &Value, now: f64) -> Option<(Map<String, Value>, f64, String)> {
    let held = rec["dormant"].as_object()?;
    let at = n(&rec["weekly_at"])?;
    let (until, attempt) = (n(&held["token_until"])?, n(&held["attempt_at"])?);
    if until - at > s.number("usageread.dormant_gap_s").unwrap_or_default() || !(0.0..=rule.sw.max_age_s).contains(&(now - at)) {
        return None;
    }
    let mut fields = Map::new();
    if n(&rec["reset_at"]).is_some_and(|r| r <= now) {
        fields.insert("used_pct".into(), json!(0.0));
        fields.insert("reset_at".into(), Value::Null);
    }
    Some((fields, attempt + cfg.max_age_s, format!("carried from {}: no live token on this host since {}", hm(Some(at)), hm(Some(until)))))
}

/// gen3 pacecore `_valid_bank`: a typed native reset proof bound to the producing clock and policy epoch.
fn valid_bank(assumed: f64, proof: &Value, policy: &Value, now: f64) -> bool {
    let keys = ["bound_at", "observed_at", "closed_reset_at", "closed_used_pct", "assumed_used_pct"];
    if !policy.is_object() || proof.get("epoch").is_none() || proof.get("epoch_from").is_none() || proof["basis"] != "native-reset-since"
        || n(&proof["bound_at"]) != Some(now) || keys.iter().any(|k| n(&proof[*k]).is_none()) {
        return false;
    }
    let v = |k: &str| n(&proof[k]).unwrap_or_default();
    if !(0.0 <= v("observed_at") && v("observed_at") <= v("closed_reset_at") && v("closed_reset_at") <= now)
        || !(0.0..=100.0).contains(&v("closed_used_pct")) || !(0.0..=100.0).contains(&v("assumed_used_pct")) || proof["epoch"] != policy["epoch"] {
        return false;
    }
    if week_of(assumed, Some(v("closed_used_pct")), Some(v("closed_reset_at")), now) != Some((v("assumed_used_pct"), None, false)) {
        return false;
    }
    if !policy["confidence_until"].is_null() && n(&policy["confidence_until"]).is_none_or(|e| e <= now) {
        return false;
    }
    if policy["state"] == "baseline" {
        return proof["epoch_from"].is_null() && proof["epoch"].is_null();
    }
    let (start, effective) = (n(&proof["epoch_from"]), n(&policy["effective_from"]));
    policy["state"] == "active" && proof["epoch"].as_str().is_some_and(|e| !e.is_empty())
        && matches!((start, effective), (Some(st), Some(ef)) if ef <= st && st <= v("observed_at"))
}

/// gen3 pacecore `wall_evidence_until`.
fn wall_evidence_until(cfg: &Cfg, used: Option<f64>, reset: Option<f64>, now: f64) -> Option<f64> {
    let (used, reset) = (used?, reset?);
    (used >= 100.0 && reset > now && cfg.wall_evidence_until_reset).then_some(reset)
}

/// gen3 `claude_accounts`: THIS production's bound native facts adapted to account records, each member's paced series left
/// in `series`, and the switch's evidence read onto them.
pub fn accounts(cfg: &Cfg, facts: &mut super::Facts, now: f64) -> super::adapters::Adapted {
    let Some(data) = facts.claude.as_ref() else { return (vec![], Some("native watch-pass facts absent".into())) };
    let s = &cfg.settings;
    let rule = Rule::of(s);
    let assumed = s.number("switchrule.reset_assumed_pct").unwrap_or_default();
    let orca_max = s.number("orcaread.max_age_s").unwrap_or_default();
    let mut out: Vec<Value> = Vec::new();
    let mut series: Vec<(String, Vec<Point>)> = Vec::new();
    // The board's account list is the census's plus the autoswitch roster's (the pane host's kept logins), never the
    // census alone: a home the switch can move to still publishes when the file census lost its proven copy. The roster
    // row contributes its masked label, its measured key and its own live windows only -- never a token. Only a switch
    // target synthesizes: a host login the switch cannot move to (unswitchable in the evidence, in no candidate order)
    // is not a pool member, and printing it would fight the retired-meter rule (live 12-11: the host still carried
    // `claude:b…@ember.software`, evidence unswitchable, no pool holding it).
    let mut records: Vec<(String, Value)> = data.reading["accounts"].as_object().into_iter().flatten()
        .map(|(k, v)| (k.clone(), v.clone())).collect();
    let held: BTreeSet<String> = records.iter().map(|(k, _)| k.clone()).collect();
    let mut pool_keys: BTreeSet<String> = data.evidence["order"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    if let Some(key) = data.evidence["current"].as_str() { pool_keys.insert(key.to_owned()); }
    for (key, proven) in data.proven.as_object().into_iter().flatten() {
        if proven["switchable"] == true { pool_keys.insert(key.clone()); }
    }
    for (address, live) in &data.orca {
        if !address.starts_with("claude:") { continue; }
        let Some(key) = live["identity_key"].as_str().filter(|k| !k.is_empty()) else { continue };
        if held.contains(key) || !pool_keys.contains(key) { continue; }
        let plan = Some(rule.pool_plan.clone());
        let rec = json!({"label": address.trim_start_matches("claude:"), "homed": true, "excluded": false, "pool": true, "plan": plan});
        let baseline = json!({"class": plan, "capacity_weight": data.reading["baseline_capacity_weight"]});
        records.push((key.to_owned(), bind_plan(&rec, json!(format!("{FAMILY}:{key}")), true, &data.policies, now, baseline)));
    }
    for (key, native) in records.iter() {
        let homed_pool = cfg.homed_pools.contains_key(&(FAMILY.to_owned(), key.clone()));
        if native["homed"] == false || (native["excluded"] == true && !homed_pool) {
            continue;
        }
        let mut rec = native.clone();
        let live = data.orca.iter().find(|(k, v)| k.starts_with("claude:") && v["identity_key"] == key.as_str()).map(|(_, v)| v.clone()).unwrap_or_else(|| json!({}));
        let has_live = live.as_object().is_some_and(|l| !l.is_empty());
        let wins: BTreeMap<String, Value> = live["windows"].as_array().into_iter().flatten().map(|w| (text(&w["label"]), w.clone())).collect();
        let (week, short) = (wins.get(WEEK_LABEL).cloned().unwrap_or_else(|| json!({})), wins.get(LABEL).cloned().unwrap_or_else(|| json!({})));
        let has = |v: &Value| v.as_object().is_some_and(|o| !o.is_empty());
        let (has_week, has_short) = (has(&week), has(&short));
        let unopened = live["session_unopened"] == true && has_week;
        let weekly_at = n(&rec["weekly_at"]);
        // An idle account's reading stands as long as the switch counts it as room (switchrule.idle_fresh_s): nothing draws
        // it, so its level is its reading. 12-11 19:34Z the pane host's refresh spacing (orcaread.refresh_min_s 900, backing
        // off to orcaread.refresh_max_s) left cto@'s idle reading 38 minutes old, past orcaread.max_age_s, and the pool
        // summed 51% where hey@ and cto@ held 49% + 64%, while the switch still projected cto@ as its next target. One
        // freshness for an idle reading, the switch's and the pace's.
        // The idle proof is the host's own answer, so it holds only while the host is still asking: an answer older than the
        // widest spacing the host's refresh backs off to (orcaread.refresh_max_s) is a frozen record, never proof of idle.
        let idle_read = !has_week && live["active"] == false && live["quota_read_issue"].is_null()
            && crate::orcaread::pane_event(live.get("why"))
            && weekly_at.is_some_and(|w| (0.0..=rule.idle_fresh_s.max(orca_max)).contains(&(now - w)));
        if !idle_read {
            let mut aged = !has_week && weekly_at.is_some();
            let recorded = [&rec["weekly_reset_at"], &rec["weekly_refilled_at"]].into_iter().find(|v| truthy(v)).and_then(n);
            let seen = if has_week { None } else { stand_in(&data.observed, key, n(&rec["weekly_at"]), recorded, now) };
            if let Some(seen) = seen {
                aged = true;
                for (k, v) in [("weekly_pct", seen["week_pct"].clone()), ("weekly_reset_at", seen["reset_at"].clone()), ("weekly_at", seen["at"].clone()),
                               ("weekly_basis", json!("measured")), ("weekly_refilled_at", Value::Null), ("observed", seen.clone())] {
                    rec[k] = v;
                }
            }
            let source = if truthy(&rec["observed"]) { rec["observed"]["says"].clone() } else { live["source"].clone() };
            let why = if truthy(&live["why"]) { live["why"].clone() } else { rec["why"].clone() };
            let pick = |live_v: Value, held: &Value| if has_week { live_v } else if aged { held.clone() } else { Value::Null };
            rec["weekly_pct"] = pick(week["used_pct"].clone(), &rec["weekly_pct"]);
            rec["weekly_reset_at"] = pick(week["reset_at"].clone(), &rec["weekly_reset_at"]);
            rec["weekly_at"] = pick(live["observed_at"].clone(), &rec["weekly_at"]);
            if has_week || !aged { rec["weekly_basis"] = json!("measured"); }
            rec["weekly_aged"] = json!(aged);
            if has_week { rec["weekly_refilled_at"] = Value::Null; }
            rec["used_pct"] = if unopened { json!(0.0) } else { short["used_pct"].clone() };
            rec["reset_at"] = short["reset_at"].clone();
            rec["measured_at"] = if has_short || unopened { live["observed_at"].clone() } else { Value::Null };
            rec["idle"] = json!(unopened);
            rec["no_window"] = json!(unopened);
            rec["source"] = source;
            rec["why"] = why;
        }
        let policy = obj_of(&rec["effective_plan"]);
        let mut history = data.points.get(key).cloned().unwrap_or_default();
        if truthy(&rec["observed"]) {
            let o = &rec["observed"];
            history.push((n(&o["at"]).unwrap_or_default(), n(&o["week_pct"]).unwrap_or_default(), n(&o["reset_at"])));
            history.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        }
        let mut start = None;
        if policy["state"] == "active" {
            let st = n(&policy["effective_from"]).unwrap_or(0.0).max(n(&rec["plan_observed_from"]).filter(|v| *v != 0.0).unwrap_or(now));
            start = Some(st);
            history.retain(|p| p.0 >= st);
        }
        series.push((key.clone(), history.clone()));
        let (mut rate, mut why) = super::adapters::window_rate(cfg, &history, now);
        let carry = dormant_carry(cfg, s, &rule, &rec, now);
        if let Some((fields, _, carry_why)) = &carry {
            for (k, v) in fields { rec[k] = v.clone(); }
            (rate, why) = (Some(0.0), Some(carry_why.clone()));
        }
        let mut banked = Value::Null;
        let aged = rec["weekly_aged"] == true;
        if rec["weekly_basis"] == "reset-since" && !aged {
            (rate, why) = match &carry { Some((_, _, w)) => (Some(0.0), Some(w.clone())), None => (None, Some("the week reset; no post-reset burn measured".into())) };
            let point = history.last().copied();
            let proof = json!({"basis": "native-reset-since", "bound_at": now, "observed_at": point.map(|p| p.0), "closed_used_pct": point.map(|p| p.1),
                               "closed_reset_at": point.and_then(|p| p.2), "assumed_used_pct": rec["weekly_pct"], "epoch": policy["epoch"], "epoch_from": start});
            if valid_bank(assumed, &proof, &policy, now) && n(&rec["weekly_at"]) == point.map(|p| p.0) && rec["weekly_reset_at"].is_null() {
                banked = proof;
            }
        }
        let weekly_at = n(&rec["weekly_at"]);
        // An idle account's reading is evidence for as long as the idle bound above keeps it (nothing draws it).
        let weekly_max = if idle_read { rule.idle_fresh_s.max(cfg.max_age_s) } else { cfg.max_age_s };
        if banked.is_null() && carry.is_none() && weekly_at.is_none_or(|w| !(0.0..=weekly_max).contains(&(now - w))) {
            (rate, why) = (None, Some("weekly reading stale or absent".into()));
        }
        if aged && carry.is_none() {
            (rate, why) = (None, Some(format!("weekly reading aged: the pane host carries no week for this account now ({})",
                                              live["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("no window in its answer"))));
        }
        let label = rec["label"].as_str().filter(|l| !l.is_empty()).map_or_else(|| key.clone(), str::to_owned);
        let pool = if truthy(&rec["pool"]) { format!("claude {} pool", rule.pool_plan.to_lowercase()) }
                   else { format!("claude {} {label}", policy["class"].as_str().filter(|c| !c.is_empty()).unwrap_or("?").to_lowercase()) };
        let wall = at_hard_wall(&rule, &rec);
        let weekly_reset = n(&rec["weekly_reset_at"]);
        let (session_pct, session_reset) = (n(&rec["used_pct"]), n(&rec["reset_at"]));
        let session_clear = rec["idle"] == true || rec["no_window"] == true || session_pct.is_some_and(|p| (0.0..100.0).contains(&p))
            || matches!((session_reset, weekly_reset), (Some(sr), Some(wr)) if now < sr && sr <= wr);
        let probe_at = n(&rec["last_probe_at"]);
        let measured_fresh = |max: f64| n(&rec["measured_at"]).is_some_and(|m| (0.0..=max).contains(&(now - m)));
        let mut refill = !aged && rec["homed"] == true && rec["pool"] == true && probe_at.is_some_and(|p| (0.0..=now).contains(&p))
            && read_status(&rec["last_probe_status"]) && plan_actionable(&rec, now) && !truthy(&rec["locked_reason"]) && session_clear
            && n(&rec["weekly_pct"]) == Some(100.0) && weekly_at.is_some_and(|w| (0.0..=now).contains(&w)) && weekly_reset.is_some_and(|r| r > now);
        let mut usable = if rec["homed"] == false || wall.is_some() { Some(false) }
            else if rec["homed"] == true && (rec["idle"] == true || carry.is_some() || (measured_fresh(cfg.max_age_s) && n(&rec["used_pct"]).is_some())) { Some(true) }
            else { None };
        if !banked.is_null() {
            usable = if wall.is_some() { Some(false) } else if switchable(&rule, &rec, now) && measured_fresh(rule.sw.max_age_s) { Some(true) } else { None };
        }
        let age = if !banked.is_null() || rec["idle"] == true || carry.is_some() { rule.sw.max_age_s } else { weekly_max };
        let mut end = evidence_until(cfg, &[], now, n(&rec["measured_at"]), age);
        if banked.is_null() {
            let weekly_end = evidence_until(cfg, if carry.is_some() { &[] } else { &history }, now, n(&rec["weekly_at"]),
                                            if carry.is_some() { rule.sw.max_age_s } else { weekly_max });
            end = match (end, weekly_end) { (Some(a), Some(b)) => Some(a.min(b)), _ => None };
        }
        if let (Some((_, until, _)), Some(e)) = (&carry, end) { end = Some(e.min(*until)); }
        if aged && carry.is_none() { end = end.map(|e| e.min(now)); }
        if refill {
            if let Some(wall_end) = wall_evidence_until(cfg, n(&rec["weekly_pct"]), weekly_reset, now) {
                end = Some(end.map_or(wall_end, |e| e.max(wall_end)));
            }
            refill = end.is_some_and(|e| e > now);
        }
        let idle_end = n(&rec["measured_at"]).unwrap_or(0.0) + rule.idle_fresh_s;
        if rec["idle"] == true && idle_end > now {
            end = end.map(|e| e.min(idle_end.next_up()));
        }
        let mut week_win = window(&json!(WEEK_LABEL), n(&rec["weekly_pct"]), n(&rec["weekly_reset_at"]), rate, why);
        week_win["banked"] = banked;
        week_win["aged"] = json!(aged && carry.is_none());
        let mut short_rate = n(&rec["pct_per_hour"]);
        if let Some(st) = start {
            if n(&rec["measured_at"]).is_none_or(|m| m - n(&rec["span_s"]).unwrap_or(0.0) < st) { short_rate = None; }
        }
        let unopened = rec["idle"] == true || rec["no_window"] == true || carry.is_some();
        let mut short_win = window(&json!(LABEL), n(&rec["used_pct"]), n(&rec["reset_at"]), if unopened { Some(0.0) } else { short_rate },
                                   rec["why"].as_str().map(str::to_owned));
        short_win["unopened"] = json!(unopened);
        let is_current = live["active"] == true && !truthy(&live["why"]);
        let (mut last_usable, mut last_why) = (Value::Null, Value::Null);
        if aged && carry.is_none() && truthy(&rec["observed"]) {
            let last_wall = at_hard_wall(&rule, &json!({"weekly_pct": rec["weekly_pct"]}));
            last_usable = json!(last_wall.is_none());
            last_why = json!(last_wall);
        } else if aged && carry.is_none() {
            let last_wall = at_hard_wall(&rule, native);
            last_usable = if last_wall.is_some() { json!(false) }
                else if native["homed"] == true && n(&native["measured_at"]).is_some() && n(&native["used_pct"]).is_some() { json!(true) } else { Value::Null };
            last_why = json!(last_wall);
        }
        let reason = wall.clone().or_else(|| (rec["homed"] == false).then(|| "no live home".to_owned()));
        let mut acct = bound_account(&rec, &label, key, vec![week_win, short_win], &pool, usable, plan_actionable(&rec, now), reason, json!({}), vec![],
                                     None, Some(truthy(&rec["pool"])), end);
        for (k, v) in [("refill_eligible", json!(refill)), ("current", json!(is_current)), ("refilled_at", rec["weekly_refilled_at"].clone()),
                       ("observed_at", rec["weekly_at"].clone()),
                       ("source", if truthy(&rec["source"]) { rec["source"].clone() } else { json!("native quota history") }),
                       ("rotation_exit", json!(false)), ("last_usable", last_usable), ("last_unusable_why", last_why),
                       ("assumable", json!(aged && carry.is_none())), ("quota_read_issue", live["quota_read_issue"].clone()),
                       ("drawn", if has_live { json!(live["active"] == true) } else { Value::Null })] {
            acct[k] = v;
        }
        out.push(acct);
    }
    // The switch's evidence over this production's members (gen3 _switch_evidence: the reader the switch's own lane holds).
    let mut members: Vec<Map<String, Value>> = out.into_iter().map(|v| match v { Value::Object(m) => m, _ => Map::new() }).collect();
    crate::autoswitch::evidence::switch_evidence(s, &data.evidence, &mut members, now);
    let why = data.reading["census_error"].as_str().map(str::to_owned);
    for (key, history) in series {
        facts.series.insert(key, history);
    }
    (members.into_iter().map(Value::Object).collect(), why)
}

fn obj_of(v: &Value) -> Value {
    if v.is_object() { v.clone() } else { json!({}) }
}

/// gen3 `claude_base`: the base-load fact {key, at, source}: the pane host's active identity, else the default home's login
/// as this production probed it, else None.
pub fn base(facts: &ClaudeFacts, keys: &[&str]) -> Option<Value> {
    let live: Vec<&Value> = facts.orca.iter().filter(|(k, v)| k.starts_with("claude:") && v["active"] == true
        && v["identity_key"].as_str().is_some_and(|i| keys.contains(&i))).map(|(_, v)| v).collect();
    if let [v] = live.as_slice() {
        return Some(json!({"key": v["identity_key"], "at": n(&v["observed_at"]), "source": "the pane host's active account"}));
    }
    let held = &facts.reading["default"];
    held["key"].as_str().filter(|k| keys.contains(k))
        .map(|k| json!({"key": k, "at": n(&facts.reading["ts"]), "source": "the default home's login"}))
}

// -- the failover order between gauge fires (gen3 `projected_failover`) ---------------------------------------------------

/// gen3 `_carried_switch`: each account's last PROVEN switch answer.
fn carried_switch(proven: &Value, evidence: &Value) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = proven.as_object().into_iter().flatten().filter(|(_, v)| v.is_object()).map(|(k, v)| (k.clone(), v.clone())).collect();
    if let (Some(at), Some(order)) = (n(&evidence["at"]), evidence["order"].as_array()) {
        for key in order.iter().filter_map(Value::as_str) {
            if out.get(key).is_none_or(|v| n(&v["at"]).unwrap_or(0.0) < at) {
                out.insert(key.to_owned(), json!({"switchable": true, "why": null, "at": at, "until": null}));
            }
        }
    }
    out
}

/// gen3 `projected_failover`: the failover order between gauge fires, ranked by the switch's own rule over the pool's members
/// as it counts them now and each account's last proven switchability; None when live evidence answered, the scope is not
/// the shared pool, or `evenpace.assume_stale` is off.
pub fn projected_failover(cfg: &Cfg, p: &Value, facts: &ClaudeFacts, now: f64) -> Option<Value> {
    if truthy(&p["failover_basis"]) || p["scope"] != SHARED || !cfg.assume_stale {
        return None;
    }
    let s = &cfg.settings;
    let carried = carried_switch(&facts.proven, &facts.evidence);
    let limit = cfg.assume_stale_max_age_s;
    let fallback = s.words("switchrule.fallback_order");
    let named: BTreeMap<String, String> = fallback.iter().chain(s.words("switchrule.excluded_homes").iter())
        .map(|e| (measured_key(e.split('#').next().unwrap_or_default()), e.clone())).collect();
    let guessed: BTreeMap<String, &Value> = p["assumed"].as_array().into_iter().flatten().filter(|a| a.is_object()).map(|a| (text(&a["key"]), a)).collect();
    let mut rule = switch::Rule::of(s);
    rule.live_only = false;
    type Meta = Vec<(String, String, Value, Value, Value)>;
    let (mut rows, mut meta): (Vec<switch::Row>, Meta) = (vec![], vec![]);
    let (mut never, mut out, mut takeable): (Vec<Value>, Vec<Value>, usize) = (vec![], vec![], 0);
    for a in p["account_details"].as_array().into_iter().flatten() {
        if !a.is_object() || a["current"] == true {
            continue;
        }
        let (key, label) = (text(&a["member_key"]), a["label"].clone());
        takeable += usize::from(a["takeable"] == true);
        let rec = carried.get(&key);
        let at = rec.and_then(|r| n(&r["at"]));
        let mut note: Option<String> = None;
        match at {
            None => { never.push(label.clone()); note = Some("switch never proven".into()); }
            Some(at) if at > now => { never.push(label.clone()); note = Some("switch never proven".into()); }
            Some(at) if now - at > limit => {
                note = Some(format!("switch answer {} old, older than evenpace.assume_stale_max_age_s ({})", span_hours((now - at) / HOUR), span_hours(limit / HOUR)));
            }
            _ => {}
        }
        let until = rec.and_then(|r| n(&r["until"]));
        if let (None, Some(r), Some(at)) = (&note, rec, at) {
            if r["switchable"] != true {
                out.push(json!({"label": label, "why": format!("last proven unswitchable {} ago: {}", span_hours((now - at) / HOUR),
                                                               r["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("no reason recorded"))}));
                continue;
            }
            if until.is_some_and(|u| u <= now) {
                out.push(json!({"label": label, "why": format!("its refresh chain was proven only until {}", until.map(weekday_hm).unwrap_or_default())}));
                continue;
            }
        }
        let g = guessed.get(&key);
        let mut row = switch::Row { email: named.get(&key).cloned().unwrap_or_else(|| key.clone()), switchable: true, pool: true, ..switch::Row::default() };
        let kind = g.map_or(json!("measured"), |g| g["kind"].clone());
        if let Some(g) = g {
            row.basis = Some("remembered".into());
            row.reading_until = Some(n(&g["observed_at"]).unwrap_or(0.0) + rule.max_age_s);
            row.w = Some(Reading { percent: n(&g["used_pct"]), resets_at: n(&g["reset_at"]), ..Reading::default() });
        } else if let Some(pct) = n(&a["weekly_used_pct"]) {
            row.basis = Some(switch::MEASURED.into());
            row.w = Some(Reading { percent: Some(pct), resets_at: n(&a["reset_at"]), ..Reading::default() });
        } else {
            if !never.contains(&label) {
                out.push(json!({"label": label, "why": "the pool counts no quota for it"}));
            }
            continue;
        }
        let age = if note.is_some() { Value::Null } else { json!(now - at.unwrap_or(now)) };
        meta.push((key, text(&label), kind, age, json!(note)));
        rows.push(row);
    }
    let mut res = json!({"basis": "projected", "known": false, "why": null, "order": [], "never": never, "out": out});
    if takeable == 0 {
        res["why"] = json!("the pool counts no takeable account besides the current one");
        return Some(res);
    }
    res["known"] = json!(true);
    if rows.is_empty() {
        return Some(res);
    }
    switch::choose(&rule, &mut rows, false, now);
    let ok: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].ok && rows[i].switchable).collect();
    let (proven, unproven): (Vec<usize>, Vec<usize>) = ok.into_iter().partition(|&i| meta[i].4.is_null());
    let eligible: Vec<usize> = switch::reset_order(&proven, &rows, now, &fallback).into_iter().chain(switch::reset_order(&unproven, &rows, now, &fallback)).collect();
    res["order"] = json!(eligible.iter().map(|&i| json!({"label": meta[i].1, "key": meta[i].0, "kind": meta[i].2, "proven_age_s": meta[i].3, "note": meta[i].4})).collect::<Vec<_>>());
    let declined = (0..rows.len()).filter(|&i| !rows[i].ok && !res["never"].as_array().is_some_and(|nv| nv.contains(&json!(meta[i].1))))
        .map(|i| json!({"label": meta[i].1, "why": rows[i].why.clone().unwrap_or_else(|| "declined".into())})).collect::<Vec<_>>();
    if let Some(list) = res["out"].as_array_mut() { list.extend(declined); }
    Some(res)
}

fn weekday_hm(at: f64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let day = DAYS[((at / 86400.0).floor() as i64).rem_euclid(7) as usize];
    format!("{day} {}", hm(Some(at)))
}

/// gen3 `projected_switch_why`: the account rows' switch suffix with the carried answer and its age instead of "routing
/// candidate evidence stale".
pub fn projected_switch_why(p: &mut Value, projection: &Value) {
    let ranked: BTreeMap<String, &Value> = projection["order"].as_array().into_iter().flatten().map(|o| (text(&o["label"]), o)).collect();
    let outs: BTreeMap<String, Value> = projection["out"].as_array().into_iter().flatten().map(|o| (text(&o["label"]), o["why"].clone())).collect();
    let never: Vec<Value> = projection["never"].as_array().cloned().unwrap_or_default();
    for a in p["account_details"].as_array_mut().into_iter().flatten() {
        let why = text(&a["switch_why"]);
        if a["current"] == true || (!why.is_empty() && !why.starts_with("quota-only: routing candidate evidence")) {
            continue;
        }
        let label = text(&a["label"]);
        a["switch_why"] = if let Some(r) = ranked.get(&label) {
            if truthy(&r["note"]) { json!(format!("projected: {}", text(&r["note"]))) }
            else { json!(format!("projected: switch last proven {} ago, proven at the switch", span_hours(n(&r["proven_age_s"]).unwrap_or(0.0) / HOUR))) }
        } else if let Some(w) = outs.get(&label) {
            json!(format!("projected: not a target ({})", w.as_str().map_or_else(|| w.to_string(), str::to_owned)))
        } else if never.contains(&a["label"]) {
            json!("projected: switch never proven")
        } else { continue };
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn hm_does_not_panic_on_out_of_range_or_nan_epoch() {
        assert_eq!(hm(Some(-1e15)), "?");
        assert_eq!(hm(Some(1e20)), "?");
        assert_eq!(hm(Some(f64::NAN)), "?");
        assert_eq!(hm(Some(f64::INFINITY)), "?");
    }

    #[test]
    fn load_horizon_does_not_panic_on_out_of_range_expired_timestamp() {
        let dir = std::env::temp_dir().join(format!("g5-w3-claude-hor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let doc = json!({"anthropic": {"at": -1e15}});
        std::fs::write(dir.join("pace-horizon.json"), doc.to_string()).unwrap();

        let got = load_horizon(&dir, 1_700_000_000.0, 65_536);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got["error"].as_str().is_some_and(|e| e.contains("expired")), "expected expired error without panic: {got}");
    }
}
