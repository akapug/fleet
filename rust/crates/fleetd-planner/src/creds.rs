//! `fleet creds [--json]`: what each pool and each Claude login on this host has left, read from the records the
//! readers keep (gen3 fleetd/quotaverbs.py `creds`): the common capacity record's family pools, and the native usage
//! reader's record (`usage-reader.json`, fleetd/usageread.py). Names and numbers only: the record is read through a
//! whitelist of fields, so a credential a record carries can never reach an answer; credential values stay in their
//! vault. A window or pool that did not read is UNKNOWN with its reason, never a number.
//!
//! The pane host's longtail record (orcaread.rs, gen3 fleetd/orcaread.py `pools`, `held_out`, `summary`) gives the
//! longtail pools and the logins counted under no account, printed as gen3's `_longtail` and `_held_out` print them.
//!
//! Family modes are the same judgement the board uses (`modes::modes`): one row per resident family, MIDDLE/SIP/COAST
//! and the rest, from the pools this read already holds. Work per weekly point is still owed; the answer says so in
//! its `*_why` field rather than leaving it out silently. The provider meter catalogue's readers live in `meters` and
//! serve `provider_meters` here: keyspend, money, vendor and usage over their records, `board` over the pools this read
//! holds, and `capboard` over the key budgets of the register's seats (gen3 quotaverbs.py `creds` hands `meters.read` the
//! held pools' rooms and the seat rows).

use crate::pools::{read_pools, span, Pool};
use crate::{meters, orcaread};
use crate::settings::Settings;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::time::{age_dh, age_hm};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const USAGE: &str = "usage: fleet creds [--json]    family pools from the common capacity record; each Claude account \
this host holds: plan, each window's percent LEFT and its reset, and when it was read (UNKNOWN with why where it did not \
read)";

/// One Claude login's reading: only these fields leave the record.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub account: String,
    pub plan: Option<String>,
    /// (label, percent left or None, reset instant or None)
    pub windows: Vec<(String, Option<f64>, Option<f64>)>,
    pub read_at: Option<f64>,
    pub why: Option<String>,
    /// The seats the process census sees on the account (gen3 seats/ops.py `creds_verb`'s `seats_of`): None when the
    /// census is not bound to this verb, so the column reads UNREAD rather than claiming no seat is on it.
    pub seats: Option<Vec<String>>,
    /// The account's verdict from the one health-sweep judge (`usageread::judged_in_use`, task/13578): `unused` when no
    /// seat runs on it and its reading is past `accounts.unused_retired_days` (or it is outside the pool), `stale` when
    /// it breaks the alarm, and the other states as the sweep reads them. None when the record did not judge it.
    pub state: Option<String>,
}

impl Account {
    pub fn to_json(&self) -> Value {
        let windows: Vec<Value> = self.windows.iter()
            .map(|(label, left, reset)| json!({"label": label, "left_pct": left, "reset_at": reset})).collect();
        json!({"account": self.account, "short": short(&self.account), "plan": self.plan, "windows": windows,
               "read_at": self.read_at, "why": self.why, "seats": self.seats, "state": self.state,
               "seats_why": self.seats.is_none().then_some(SEATS_UNREAD_WHY)})
    }
}

/// The name a table prints for an address: its local part (gen3's fallback when the short table names none).
fn short(account: &str) -> &str { account.split('@').next().unwrap_or(account) }
fn fnum(v: &Value) -> Option<f64> { v.as_f64().filter(|n| n.is_finite()) }

/// gen3 cli_creds.rs `SEATS_UNREAD_WHY`, said for this front's own reason: the census exists (duty 2) but no reader is
/// bound to `fleet creds` here, so the column is UNREAD, never an empty list that claims no seat is on the account.
const SEATS_UNREAD_WHY: &str = "the process census is not bound to `fleet creds` on this front; `fleet seat list` names each seat's account";

/// (account email (casefolded) -> the seats the process census sees on it, how many Claude rows named no login) (gen3
/// seats/ops.py `creds_verb` + procs.py `account_of`): a Claude row's config home names its login through the home's own
/// identity file (`fleetd_seats::host::ratelimits::identity`, the same parse the usage reader's copies use). Rows of other
/// providers name a directory, never an address the accounts table holds, so only `claude` rows are read. The count is
/// what a reader that calls an account seatless (usageread.rs `seated_accounts`) must see as zero to trust the map. A
/// login-less row whose token `provider` (duty 2's `fleet who` fold, on the rows `live_rows_read` hands over) names
/// another provider is not counted: a proxy seat's Claude process spends that provider's tokens, so no Claude account
/// is missing from the map (12-13 15:43Z: four such seats kept the count at 4, and the unused-account cure never fired). A
/// row with no provider word, `UNKNOWN`, or the Claude provider is counted, as before.
pub(crate) fn account_seats(rows: &BTreeMap<String, Vec<Value>>) -> (BTreeMap<String, BTreeSet<String>>, usize) {
    let (mut out, mut unnamed): (BTreeMap<String, BTreeSet<String>>, usize) = (BTreeMap::new(), 0);
    let mut seen_homes: BTreeMap<&str, Option<String>> = BTreeMap::new();
    for (seat, procs) in rows {
        for row in procs.iter().filter(|r| r["cli"].as_str() == Some("claude")) {
            let email = row["home"].as_str().filter(|h| !h.is_empty()).and_then(|home| {
                seen_homes
                    .entry(home)
                    .or_insert_with(|| {
                        fleetd_seats::host::ratelimits::identity(Path::new(home)).map(|(e, _)| e.to_lowercase())
                    })
                    .clone()
            });
            match email {
                Some(email) => { out.entry(email).or_default().insert(seat.clone()); }
                None if spends_another_provider(row) => {}
                None => unnamed += 1,
            }
        }
    }
    (out, unnamed)
}

/// Whether a census row's token provider is named and is not the Claude family's (`usageread::NATIVE`).
fn spends_another_provider(row: &Value) -> bool {
    row["provider"].as_str().map(str::trim).is_some_and(|p| !p.is_empty() && p != "UNKNOWN" && p != crate::usageread::NATIVE)
}

/// The usage reader's accounts and the record they were read from, or why its record did not read (gen3 `load_record`: v 1,
/// an accounts object). The record rides along so `fleet creds` judges the same accounts with the sweep's own function.
pub fn read_accounts(path: &Path) -> Result<(Vec<Account>, Value), String> {
    let bytes = fleetd_infra::fs::read_regular(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "usage reader has not run (no usage-reader.json)".to_owned(),
        _ => format!("the usage reader's record did not read ({e})"),
    })?;
    let doc: Value = fleetd_infra::json::decode(&bytes)
        .map_err(|e| format!("the usage reader's record did not read ({e})"))?;
    let accounts = match doc["accounts"].as_object() {
        Some(a) if fleetd_infra::json::py_eq_int(doc.get("v"), 1) => a,
        _ => return Err("the usage reader's record is not its v1 shape".into()),
    };
    let mut out: Vec<Account> = accounts.iter().map(|(email, e)| Account {
        account: email.clone(),
        plan: e["tier"].as_str().map(str::to_owned),
        windows: e["gauges"].as_array().into_iter().flatten().map(|g| (
            g["label"].as_str().unwrap_or("?").to_owned(),
            fnum(&g["utilization"]).map(|u| ((100.0 - u * 100.0) * 10.0).round() / 10.0),
            fnum(&g["reset"]),
        )).collect(),
        read_at: fnum(&e["ok_at"]),
        why: e["why"].as_str().map(str::to_owned),
        seats: None,
        state: None,
    }).collect();
    out.sort_by(|a, b| a.account.cmp(&b.account));
    Ok((out, doc))
}

/// The usage pass's own clock, judged at the read (gen3 fleetd/passclock.py `items`: a timed pass is broken once its last
/// completion is older than `stack.hub.pass_stale_multiple` x its interval). The pass writes its record's `tick_at` on
/// every tick, so an older one names a pass its clock is not running, whatever its own last verdict said: on the hub 12-06
/// usage-reads-alarm.json read "ok" for half an hour while duty 5's clock was held and no tick ran, because that verdict is
/// written by the pass itself. None while the pass is off or its record names no tick.
pub fn reader_stalled(path: &Path, s: &Settings, now: f64) -> Option<String> {
    if !s.flag("usageread.enabled") { return None; }
    // fail-open-allow: the same record's read failure is already the header's reason (read_accounts on this path)
    let doc: Value = fleetd_infra::json::decode(&fleetd_infra::fs::read_regular(path).ok()?).ok()?;
    let at = fnum(&doc["tick_at"])?;
    let every = s.number("usageread.poll_s").unwrap_or(60.0).max(1.0);
    let multiple = s.number("stack.hub.pass_stale_multiple").unwrap_or(2.0).max(1.0);
    (now - at > multiple * every).then(|| {
        format!("STALLED: the usage pass last ran {} ago (every {}), so nothing is refreshing these readings", span(now - at), span(every))
    })
}

/// What the board and capboard meter readers read (gen3 quotaverbs.py `creds`: `rooms=pools["rooms"]`, `seat_rows` from
/// capboard.roster_seats): the pools this read holds, and the key budgets over the register's live seats with each seat's
/// provider. A register that does not read leaves the per-minute meters UNKNOWN naming why.
fn meter_inputs<'a>(call: &Verb, s: &Settings, pools: &'a [Pool], pools_why: Option<&str>, usage_slot: Option<&UsageSlot>) -> meters::Held<'a> {
    let mut held = meters::Held {
        rooms: pools_why.is_none().then(|| pools.iter().map(|p| &p.room).collect()),
        rooms_why: pools_why.map(str::to_owned),
        ..meters::Held::default()
    };
    match crate::capacity::read_register_with_gen5(call.state_root, s) {
        Ok(register) => {
            let (seats, providers) = register_seats(&register);
            held.providers = providers;
            let fold = match usage_slot {
                Some(m) => crate::usagefold::fold_minutes(call.state_root, s, call.now, &mut m.lock().unwrap_or_else(|p| p.into_inner())),
                None => crate::usagefold::fold_minutes(call.state_root, s, call.now, &mut None),
            };
            held.budgets = Some(crate::keybudget::read(call.state_root, s, &seats, fold.as_ref(), call.now));
        }
        Err(why) => held.seats_why = Some(format!("the seat register did not read ({why})")),
    }
    held
}

/// [`register_seats`]' answer: each live seat with its record, and each seat's provider.
pub(crate) type RegisterSeats = (Vec<(String, Option<Value>)>, BTreeMap<String, String>);

/// The register's live seats with their records, and each seat's `provider` (the catalogue `source` its key budget spends):
/// the seats the capboard reader's budgets and providers come from (gen3 read the chat roster's rows instead; divergence
/// duty10-capboard-seats-from-register).
pub(crate) fn register_seats(register: &BTreeMap<String, crate::capacity::Seat>) -> RegisterSeats {
    let seats: Vec<(String, Option<Value>)> = register.values().filter(|x| x.gone.is_none())
        .map(|x| (x.name.clone(), x.record.clone())).collect();
    let providers = seats.iter().filter_map(|(seat, rec)| {
        let provider = rec.as_ref()?["provider"].as_str().filter(|p| !p.is_empty())?;
        Some((seat.clone(), provider.to_owned()))
    }).collect();
    (seats, providers)
}

/// The minutes fold the capboard reader's key budgets read: the planner's resident slot when one is held (`serve_in`).
pub(crate) type UsageSlot = std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::usagefold::MinutesFold)>>;

pub fn serve(call: &Verb, args: &[String]) -> CliAnswer {
    serve_in(call, args, None)
}

pub(crate) fn serve_in(call: &Verb, args: &[String], usage_slot: Option<&UsageSlot>) -> CliAnswer {
    if args.first().is_some_and(|a| ["-h", "--help", "help"].contains(&a.as_str())) { return CliAnswer::out(0, vec![USAGE.into()]); }
    let as_json = args.first().is_some_and(|a| a == "--json");
    if let Some(word) = args.get(usize::from(as_json)) { return CliAnswer::refuse(2, format!("fleet creds: unknown word {word:?}\n{USAGE}")); }
    let s = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => return CliAnswer::refuse(1, format!("fleet creds: UNKNOWN: {why}")),
    };
    let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(&s, call.now));
    let (pools, pools_why) = match read_pools(
        &s.path(call.state_root, "planner.pace_record"), call.now,
        s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
        s.number("vendorread.max_age_s").unwrap_or(2400.0), Some(&says),
    ) { Ok(p) => (p, None), Err(why) => (Vec::new(), Some(why)) };
    let usage_record = meters::expand(&s.text("planner.usage_record"));
    let (mut accounts, record, reader) = match read_accounts(&usage_record) {
        Ok((a, record)) => {
            let last = a.iter().filter_map(|x| x.read_at).reduce(f64::max);
            let said = last.map_or("never".into(), |t| format!("{} ago", span(call.now - t)));
            let stalled = reader_stalled(&usage_record, &s, call.now).map_or(String::new(), |w| format!("; {w}"));
            (a, Some(record), format!("usage reader: last good reading {said}{stalled}"))
        }
        Err(why) => (Vec::new(), None, why),
    };
    // The seats column (gen3 seats/ops.py `creds_verb`): duty 2's live census rows, each Claude row's home naming its
    // login. An unbound census leaves every account's seats UNREAD, never an empty list.
    let census_rows = call.sources.rows.as_ref().map(|rows| rows());
    let seats_of = census_rows.as_ref().map(|rows| account_seats(rows).0);
    // The same judge and gate the health sweep uses (usageread::judged_in_use / seated_accounts), never a second rule
    // here: a census that did not read whole, or usageread.alarm_unused_accounts on, prints no UNUSED.
    let seated = census_rows.as_ref().and_then(crate::usageread::seated_accounts);
    let judged: BTreeMap<String, String> = record.as_ref().map(|record| {
        crate::usageread::judged_in_use(&s, Some(record), &BTreeMap::new(), seated.as_ref(), call.now)
            .into_iter().map(|(email, row)| (email.to_lowercase(), row["state"].as_str().unwrap_or_default().to_owned())).collect()
    }).unwrap_or_default();
    for a in &mut accounts {
        a.seats = seats_of.as_ref().map(|of| of.get(&a.account.to_lowercase()).map(|seats| seats.iter().cloned().collect()).unwrap_or_default());
        // The sweep calls an account idle from the pane host's proof, which this verb does not hold (actives is empty):
        // a pane-event reason judged STALE prints no state word here, as before, never a red the sweep would not say.
        // UNUSED is unaffected - it turns on the seat census, which this verb does have.
        a.state = judged.get(&a.account.to_lowercase()).cloned()
            .filter(|st| !(st == "stale" && a.why.as_deref().is_some_and(orcaread::pane_event_words)));
    }
    let held = meter_inputs(call, &s, &pools, pools_why.as_deref(), usage_slot);
    let (provider_meters, meters_why) = match meters::read(call.state_root, &s, call.now, &held) {
        Ok(rows) => (rows, None), Err(why) => (Vec::new(), Some(why)),
    };
    let longtail_rec = orcaread::load(call.state_root, &s);
    let (longtail, longtail_why) = orcaread::pools(longtail_rec.as_ref(), &s, call.now);
    let longtail_reader = orcaread::summary(&s, longtail_rec.as_ref(), call.now);
    let held_out = orcaread::held_out(longtail_rec.as_ref(), call.now);
    let (prev, budgets) = (BTreeMap::<String, Value>::new(), BTreeMap::<String, crate::words::Budget>::new());
    let family_modes = crate::modes::modes(&pools, &[], Ok(&prev), &budgets, &s, call.now);
    let family_modes_why = family_modes.is_empty().then(|| pools_why.clone().unwrap_or_else(|| "no current resident family mode".into()));
    if as_json {
        let modes_doc: serde_json::Map<String, Value> = family_modes.iter().map(|(k, m)| (k.clone(), m.to_json())).collect();
        let doc = json!({
            "at": call.now, "reader": reader, "accounts": accounts.iter().map(Account::to_json).collect::<Vec<_>>(),
            "family_pools": pools.iter().map(Pool::to_json).collect::<Vec<_>>(), "family_pools_why": pools_why,
            "provider_meters": provider_meters, "provider_meters_why": meters_why,
            "longtail": longtail, "longtail_reader": longtail_reader, "longtail_why": longtail_why,
            "held_out_logins": held_out, "family_modes": modes_doc, "family_modes_why": family_modes_why,
        });
        return CliAnswer::out(0, vec![String::from_utf8_lossy(&fleetd_infra::json::encode(&doc).unwrap_or_default()).into()]);
    }
    let mut out = Vec::new();
    match &pools_why {
        Some(why) => out.push(format!("family pools: UNKNOWN ({why})")),
        None => out.extend(std::iter::once("family pools:".to_owned()).chain(pools.iter().map(Pool::line))),
    }
    match &family_modes_why {
        Some(why) => out.push(format!("family modes: UNKNOWN ({why})")),
        None => out.extend(std::iter::once("family modes:".to_owned()).chain(family_modes.values().map(|m| m.line()))),
    }
    match &meters_why {
        Some(why) => out.push(format!("provider meters UNREAD ({why})")),
        None => out.extend(meters::lines(&provider_meters, call.now)),
    }
    out.push(format!("fleet creds ({} Claude account{}; {reader}):", accounts.len(), if accounts.len() == 1 { "" } else { "s" }));
    if !accounts.is_empty() {
        // gen3 cli_creds.rs's table: account, plan, each named window's percent LEFT and reset, the read's age, seats.
        out.push(format!("  {:<16} {:<8} {:<7} {:<12} {:<7} {:<12} {:<30} {:<6} {}",
            "account", "plan", "5h left", "5h reset", "7d left", "7d reset", "other windows (left, reset)", "read", "seats"));
        for a in &accounts {
            out.push(account_row(a, call.now));
            if let Some(why) = &a.why { out.push(format!("    {}: last read failed: {why}", short(&a.account))); }
        }
    }
    out.extend(held_out.iter().map(|h| held_out_line(h, call.now)));
    let families: BTreeSet<String> = pools.iter().filter(|p| p.scope.as_deref().is_none_or(|sc| sc == "shared"))
        .map(|p| crate::modes::family_word(p.provider.as_deref().unwrap_or(&p.family), &s)).collect();
    out.extend(longtail_lines(&s, &longtail, longtail_why.as_deref(), &longtail_reader, &families, call.now));
    CliAnswer::out(0, out)
}

/// A window's percent LEFT for the table: `90%`, `?` when the reading carried no utilization (gen3
/// cli_creds.rs `render_claude_account`'s `left_str`; the `*` observed mark has no gen5 reading yet).
fn left_str(left: Option<f64>) -> String { left.map_or_else(|| "?".into(), |l| format!("{l:.0}%")) }
fn truncate_chars(s: &str, max_chars: usize) -> String { s.chars().take(max_chars).collect() }

/// One Claude account's table row, gen3 cli_creds.rs `render_claude_account`'s fixed-width line: the account's short
/// name, its plan, the `5h` and `7d` windows' percent LEFT and reset, every other window as `label left reset`, the
/// read's age and the seats on it.
fn account_row(a: &Account, now: f64) -> String {
    let (mut wins, mut other_parts) = (BTreeMap::new(), Vec::new());
    for (label, left, reset) in &a.windows {
        if label != "5h" && label != "7d" { other_parts.push(format!("{label} {} {}", left_str(*left), reset_text(*reset, now))); }
        wins.insert(label.as_str(), (*left, *reset));
    }
    // gen3's `left_str`/`reset_text` take the window itself: no window reads `-`, a window with no utilization `?`.
    let cell = |label: &str| {
        let w = wins.get(label);
        (w.map_or_else(|| "-".into(), |(l, _)| left_str(*l)), reset_text(w.and_then(|(_, r)| *r), now))
    };
    let ((five_left, five_reset), (week_left, week_reset)) = (cell("5h"), cell("7d"));
    let read = a.read_at.map_or_else(|| "-".into(), |t| age_dh(now - t));
    // The sweep's verdict rides the read age (task/13578): only an account that is not fresh shows it, so the gen3
    // line for a fresh account stays byte for byte what it was (creds_blackbox's oracle line).
    let state = a.state.as_deref().filter(|st| *st != "fresh").map(|st| format!(" {}", st.to_uppercase())).unwrap_or_default();
    let read = format!("{read}{state}");
    let seats = match &a.seats {
        None => "UNREAD".to_string(),
        Some(seats) if seats.is_empty() => "-".into(),
        Some(seats) => seats.join(", "),
    };
    let other = if other_parts.is_empty() { "-".into() } else { truncate_chars(&other_parts.join(", "), 30) };
    format!(
        "  {:<16} {:<8} {:<7} {:<12} {:<7} {:<12} {:<30} {:<6} {seats}",
        truncate_chars(short(&a.account), 16), truncate_chars(a.plan.as_deref().unwrap_or("-"), 8),
        five_left, five_reset, week_left, week_reset, other, read,
    )
}

/// A used percent for a table: whole when whole, one decimal otherwise (gen3 quotaverbs `_used`).
fn used(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 { format!("{}%", v.round() as i64) } else { format!("{v:.1}%") }
}

/// `3h07m` to a reset inside a day, its UTC weekday and clock past it, `now` once passed (gen3 quotaverbs `_reset_text`).
fn reset_text(at: Option<f64>, now: f64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let Some(at) = at else { return "-".into() };
    let left = at - now;
    if left <= 0.0 { return "now".into(); }
    if left < 86400.0 { let s = left as i64; return format!("{}h{:02}m", s / 3600, s % 3600 / 60); }
    let (day, secs) = ((at / 86400.0).floor() as i64, at.rem_euclid(86400.0) as i64);
    format!("{} {:02}:{:02}Z", DAYS[day.rem_euclid(7) as usize], secs / 3600, secs % 3600 / 60)
}

/// One pane host login counted under no account, with its numbers and why (gen3 quotaverbs `_held_out`).
fn held_out_line(h: &Value, now: f64) -> String {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    let windows: Vec<String> = h["windows"].as_array().into_iter().flatten().map(|w| {
        format!("{} {} used, resets {}", text(&w["label"]), used(w["used_pct"].as_f64().unwrap_or(0.0)), reset_text(w["reset_at"].as_f64(), now))
    }).collect();
    let read = if !windows.is_empty() { windows.join(", ") } else if h["error"].is_string() { text(&h["error"]) } else { "no window read".into() };
    format!("{} login {} is counted under NO account ({read}): {}", text(&h["provider"]), text(&h["login"]), text(&h["why"]))
}

/// The pane host's diagnostics for the families the family pools do not show (gen3 quotaverbs `_longtail`).
fn longtail_lines(s: &Settings, pools: &[Value], why: Option<&str>, reader: &str, families: &BTreeSet<String>, now: f64) -> Vec<String> {
    if pools.is_empty() { return vec![format!("longtail (pane host): no reading ({})", why.unwrap_or(reader))]; }
    let mut shown: Vec<&Value> = pools.iter().filter(|p| {
        let word = p["provider"].as_str().or_else(|| p["family"].as_str()).unwrap_or_default();
        !families.contains(&crate::modes::family_word(word, s))
    }).collect();
    if shown.is_empty() { return Vec::new(); }
    shown.sort_by_key(|p| p["name"].as_str().unwrap_or_default().to_owned());
    let mut out = vec![
        format!("longtail (pane host; diagnostic only, not family capacity; {reader}):"),
        format!("  {:<22} {:<9} {:<7} {:<10} {:<12} {:<8} why", "family", "used", "window", "reset", "source", "age"),
    ];
    for p in shown {
        let used_text = p["used_pct"].as_f64().map_or_else(|| "-".into(), used);
        let window = p["window_min"].as_f64().filter(|w| *w != 0.0).map_or_else(|| "-".into(), |w| format!("{}h", orcaread::pct_g(w / 60.0)));
        let age = p["age_s"].as_f64().map_or_else(|| "-".into(), age_hm);
        out.push(format!("  {:<22} {used_text:<9} {window:<7} {:<10} {:<12} {age:<8} {}",
            truncate_chars(p["name"].as_str().unwrap_or_default(), 22), reset_text(p["reset_at"].as_f64(), now),
            truncate_chars(p["source"].as_str().unwrap_or_default(), 12), p["why"].as_str().unwrap_or("-")));
        for (member, reading) in p["member_readings"].as_object().into_iter().flatten() {
            let said = reading["used_pct"].as_f64().map_or_else(|| "-".into(), |u| format!("{} used", used(u)));
            let why = reading["why"].as_str().map_or_else(String::new, |w| format!(" ({w})"));
            out.push(format!("    {member}: {said}{why}"));
        }
    }
    out
}

#[cfg(test)]
mod v1_tests {
    use super::*;

    /// usageread.py load_record: `doc.get("v") != RECORD_V`, Python's equality, so 1.0 and true are version 1.
    #[test]
    fn a_record_whose_version_is_a_float_one_reads() {
        let path = std::env::temp_dir().join(format!("g5credsv1-{}.json", std::process::id()));
        for v in [serde_json::json!(1.0), serde_json::json!(true)] {
            std::fs::write(&path, serde_json::json!({"v": v, "accounts": {}}).to_string()).unwrap();
            assert!(read_accounts(&path).is_ok(), "v {v}");
        }
        std::fs::write(&path, serde_json::json!({"v": "1", "accounts": {}}).to_string()).unwrap();
        assert!(read_accounts(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_accounts_refuses_symlink_and_preserves_not_found() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("g5-creds-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let missing = read_accounts(&dir.join("usage-reader.json")).unwrap_err();
        assert!(missing.contains("usage reader has not run"), "{missing}");
        let real = dir.join("real.json");
        std::fs::write(&real, r#"{"v": 1, "accounts": {}}"#).unwrap();
        let link = dir.join("usage-reader.json");
        symlink(&real, &link).unwrap();
        let err = read_accounts(&link).unwrap_err();
        assert!(
            err.contains("did not read"),
            "symlinked usage-reader.json must fail closed: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
