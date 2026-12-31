//! Every number here is read or said to be unread: a sum names how many seats it was read on, and a forecast needs both a
//! speed and a refill time, so a pool with neither says which one is missing.

use crate::backing::PageData;
use crate::look::{sheet, tab_on};
use crate::look_supply::{facts, folded, hours_words, left_bar, share, Fact};
use crate::pages_b2::{arr_field, bopt, form_link, fopt, qenc, qv, sopt, sv, uopt};
use crate::pages_ops_supply::{accounts_tab, age_phrase, break_identities, planned_burn, pool_words};
use crate::render::esc;
use crate::settings::ConsoleSettings;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

pub(crate) const TABS: &[(&str, &str)] = &[("now", "Now"), ("seats", "Agents"), ("accounts", "Accounts"), ("sources", "Sources")];
const SEATS_A_PAGE: usize = 15;
/// Where the table of the pools begins: what he may choose about them stands before it (crate::spend).
pub(crate) const POOLS: &str = r#"<div class="scroll"><table class="cols labelled pools">"#;

pub(crate) fn draw(data: &PageData, door: Option<&str>, query: &Map<String, Value>, settings: &ConsoleSettings, signed_in: bool) -> String {
    let on = if qv(query, "tab").is_empty() {
        if !qv(query, "project").is_empty() {
            "seats"
        } else if !qv(query, "accounts_page").is_empty() || !qv(query, "history_page").is_empty() {
            "accounts"
        } else {
            tab_on(TABS, query)
        }
    } else {
        tab_on(TABS, query)
    };
    let body = match on {
        "seats" => seats_tab(data, door, query),
        "accounts" => match data.facts.get("supply") {
            Some(s) => format!(r#"<p class="sub">Each account pool, {}.</p>{}"#, esc(&age_phrase(s, data)), accounts_tab(s, door, query, crate::signed::withheld(data))),
            None => unread_supply(&serde_json::Value::Null),
        },
        // The board names each pool and its account as the box knows them, so it is read only for a reader who signed in;
        // anybody else gets the line, and the board is never opened for him.
        "sources" if !signed_in => format!(r#"<p class="notice">{}</p>"#, crate::signed::SIGN_IN),
        "sources" => match token_board(settings, fleetd_infra::time::now_epoch()) {
            Ok(board) => sources_tab(&board),
            Err(why) => unread_token_board(&why),
        },
        _ => now_tab(data),
    };
    format!(r#"<section class="panel" data-view="capacity">{}{}</section>"#, crate::navplan::strip_on("capacity", crate::navplan::Here { route: "/capacity", on: Some(on), ..Default::default() }, true), sheet(on, &body))
}

/// The seats the page is about. An archived or gone seat is counted once, in one line, and is in no sum.
fn living(data: &PageData) -> (Vec<&Value>, usize) {
    let all = data.facts.get("records").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let live: Vec<&Value> = all.iter().filter(|r| !crate::live::is_inactive_seat(sopt(r, "state"))).collect();
    let left_out = all.len() - live.len();
    (live, left_out)
}

/// What a pool will do before it refills.
pub(crate) struct Outlook {
    pub left: Option<f64>,
    /// The left is a floor: some of its accounts did not read.
    floor: bool,
    pub(crate) whole: f64,
    rate: Option<f64>,
    refill_h: Option<f64>,
    /// What the account that refills next still holds: no more than this can go unused.
    refill_left: Option<f64>,
    /// Its meter is a wall that is up or down (Devin's free limit), not a share of anything: no speed can be read off it.
    flag: bool,
    /// It is to be used up before it refills, so a short one is no alarm.
    planned: bool,
}

impl Outlook {
    pub(crate) fn of(p: &Value) -> Outlook {
        let spent = sopt(p, "act") == Some("spent");
        let read = if spent { Some(0.0) } else { fopt(p, "left_pct") };
        let rows = arr_field(p, "draw");
        // Consider every account in the pool (drawn and walled/undrawn) plus the pool's fold/head next_reset_h,
        // choosing the soonest upcoming refill.
        let row_min_h = rows.iter().filter_map(|a| fopt(a, "reset_h")).reduce(f64::min);
        let pool_next_h = fopt(p, "next_reset_h");
        let refill_h = match (row_min_h, pool_next_h) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // Remaining pool-points held by the account(s) resetting at `refill_h`: drain those first.
        let refill_left = refill_h.and_then(|soonest| {
            let mut sum = 0.0;
            let mut matched = false;
            for a in rows {
                let Some(h) = fopt(a, "reset_h") else { continue };
                if (h - soonest).abs() <= 1e-3 {
                    matched = true;
                    let rem = fopt(a, "pool_pct")
                        .or_else(|| fopt(a, "left_pct").map(|l| l * fopt(a, "size").unwrap_or(1.0)))
                        .unwrap_or(0.0);
                    sum += rem.max(0.0);
                }
            }
            if matched { Some(sum) } else { fopt(p, "next_reset_left_pct") }
        });
        let flag = sopt(p, "meter") == Some("free");
        Outlook {
            flag,
            planned: planned_burn(p),
            left: read.or_else(|| fopt(p, "left_floor_pct")),
            floor: read.is_none(),
            whole: fopt(p, "capacity_pct").filter(|c| *c > 0.0).unwrap_or(100.0),
            rate: fopt(p, "actual_pct_per_h").or_else(|| fopt(p, "burn_pct_h")).filter(|_| !flag),
            refill_h,
            refill_left,
        }
    }

    /// Hours until it is empty at the speed it burns now; None when either did not read, or nothing burns.
    fn runs_out_h(&self) -> Option<f64> {
        let (left, rate) = (self.left?, self.rate.unwrap_or(0.0));
        if left <= 0.0 { Some(0.0) } else if rate > 0.0 && !self.floor { Some(left / rate) } else { None }
    }

    fn short(&self) -> bool {
        self.runs_out_h().is_some_and(|out| self.refill_h.is_none_or(|refill| out < refill))
    }

    /// The share that will go unused when the soonest-refilling account(s) refill:
    /// drain the soonest-refilling account(s) first rather than subtracting from later-refilling accounts.
    fn unused(&self) -> Option<f64> {
        let (left, rate, refill) = (self.left.filter(|_| !self.floor)?, self.rate?, self.refill_h?);
        let at_refill = self.refill_left.unwrap_or(left).min(left);
        Some((at_refill - rate.max(0.0) * refill).max(0.0))
    }

    /// The hours until a pool that will not last refills, None where that did not read; None at all for one that lasts, or
    /// that is to be used up.
    pub(crate) fn short_refill_h(&self) -> Option<Option<f64>> {
        let empty = self.left.is_some_and(|left| left <= 0.0);
        (empty || self.short() && !self.planned).then_some(self.refill_h)
    }

    fn left_cell(&self) -> String {
        let Some(left) = self.left else { return "not read".into() };
        format!("{}{}{:.0}%", left_bar(left, self.whole, self.short() && !self.planned), if self.floor { "at least " } else { "" }, share(left, Some(self.whole)))
    }

    fn out_cell(&self) -> String {
        match (self.left, self.rate, self.runs_out_h()) {
            (None, _, _) => "room not read".into(),
            (_, _, Some(h)) if h <= 0.0 => "empty now".into(),
            (_, None, _) => "speed not read".into(),
            (_, Some(r), _) if r <= 0.0 => "not in use".into(),
            (_, _, Some(h)) if self.short() => hours_words(h),
            (_, _, Some(_)) => "after it refills".into(),
            (_, _, None) => "not known: some accounts did not read".into(),
        }
    }

    fn unused_cell(&self) -> String {
        match self.unused().map(|u| share(u, Some(self.whole))) { None => "not known".into(), Some(u) if u < 0.5 => "none".into(), Some(u) => format!("about {u:.0}%") }
    }

    /// Worst first: what runs out before it refills, soonest first; what is empty; what did not read; what lasts.
    fn rank(&self) -> (u8, f64) {
        match self.runs_out_h() {
            Some(h) if h > 0.0 && self.short() => (0, h),
            Some(h) if h <= 0.0 => (1, self.refill_h.unwrap_or(f64::MAX)),
            _ if self.left.is_none() || self.rate.is_none() || self.floor => (2, 0.0),
            _ => (3, -self.unused().unwrap_or(0.0)),
        }
    }
}

fn unread_supply(supply: &Value) -> String {
    format!(r#"<p class="notice warn">The accounts did not read: {}.</p>"#, esc(sopt(supply, "why").unwrap_or("no reason was given")))
}

/// A Devin pool's name as a person says it; the account record keeps its own, which the row's title says.
pub(crate) fn short_pool_name(name: &str) -> String {
    let (name, free) = name.strip_suffix(" (free-limit meter)").map_or((name, false), |n| (n, true));
    let (pool, plan) = name.split_once(", Devin's status API reads plan ").map_or((name, ""), |(pool, plan)| (pool, plan));
    if free { format!("{pool}, free limit") } else if plan.is_empty() { pool.to_owned() } else { format!("{pool}, {plan}") }
}

/// How a pool is doing: the one word for it on Capacity and on Accounts, and the pill that says so. What its own
/// numbers say comes before the word its budget was given; a pool that is to be used up burns fast on purpose.
pub(crate) fn verdict(p: &Value) -> (&str, &'static str) {
    let o = Outlook::of(p);
    match o.rank().0 {
        0 if planned_burn(p) => ("being used up, as planned", "ok"),
        0 => ("burning too fast", "warn"),
        3 if p["weekly"] == true => ("on pace", "ok"),
        _ if o.flag && o.left.is_some_and(|l| l > 0.0) => ("speed not read", "unknown"),
        _ => match pool_words(p) {
            ("burning too fast", _) if o.rate.is_some_and(|r| r <= 0.0) && o.left.is_some_and(|l| l >= o.whole) => ("room to spare", "ok"),
            ("burning too fast", tone) if o.rate.is_some_and(|r| r <= 0.0) => ("ahead of its budget", tone),
            said => said,
        },
    }
}

/// Whether a pool is empty now: the one reading /capacity and Home's count of pools both take.
pub(crate) fn pool_empty(p: &Value) -> bool { Outlook::of(p).left.is_some_and(|left| left <= 0.0) }

/// What the soonest reset brings back: one account's room, not the pool's, where the pool has several.
fn next_refill(p: &Value) -> &'static str {
    if fopt(p, "accounts") == Some(1.0) { "it" } else { "its next account" }
}

/// The one sentence that answers "will they last".
fn lead(pools: &[(&Value, Outlook)], more: usize) -> String {
    let name = |p: &Value| break_identities(&short_pool_name(sopt(p, "name").unwrap_or("a pool")));
    let count = |rank: u8| pools.iter().filter(|(_, o)| o.rank().0 == rank).count();
    let many = |n: usize, one: &str, more: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {more}") };
    let mut out = String::from(r#"<p class="lead">"#);
    // The pool every seat of its family spends matters before one that only some seats spend.
    let short = |shared: bool| pools.iter().find(|(p, o)| o.rank().0 == 0 && (!shared || sopt(p, "scope") != Some("detail")));
    match short(true).or_else(|| short(false)) {
        Some((p, o)) => {
            let _ = write!(out, "At this pace <b>{}</b> runs out in about {}", name(p), hours_words(o.runs_out_h().unwrap_or(0.0)));
            match o.refill_h { Some(h) => { let _ = write!(out, "; {} refills in {}.", next_refill(p), hours_words(h)); } None => out.push_str("; when it refills did not read.") }
            if planned_burn(p) { out.push_str(" That is planned."); }
            let out_h = |o: &Outlook| o.runs_out_h().unwrap_or(f64::MAX);
            if let Some((q, first)) = pools.iter().filter(|(_, o)| o.rank().0 == 0).min_by(|a, b| out_h(&a.1).total_cmp(&out_h(&b.1))).filter(|(_, first)| out_h(first) < out_h(o)) {
                let _ = write!(out, " {}, which only some agents spend, runs out sooner: in about {}.", name(q), hours_words(out_h(first)));
            }
            match (count(1), more) {
                (0, 0) => {}
                (n, 0) => { let _ = write!(out, " {} empty now.", many(n, "pool is", "pools are")); }
                (0, m) => { let _ = write!(out, " {} under the table {} empty now.", many(m, "pool", "pools"), if m == 1 { "is" } else { "are" }); }
                (n, m) => { let _ = write!(out, " {n} of the pools below {} empty now, and {m} more under them.", if n == 1 { "is" } else { "are" }); }
            }
        }
        None => match pools.iter().find(|(_, o)| o.rank().0 == 1) {
            Some((p, o)) => {
                let _ = write!(out, "<b>{}</b> is empty now", name(p));
                match o.refill_h { Some(h) => { let _ = write!(out, "; {} refills in {}.", next_refill(p), hours_words(h)); } None => out.push_str("; when it refills did not read.") }
                if count(1) + more > 1 { let _ = write!(out, " {} pools are empty in all.", count(1) + more); }
            }
            None if pools.iter().any(|(_, o)| o.rank().0 == 3) => out.push_str("Every pool whose speed was read lasts until it refills."),
            None => out.push_str("No pool's speed was read, so how long they last is not known."),
        },
    }
    let partly = pools.iter().filter(|(_, o)| o.rank().0 == 2 && !o.flag).count();
    if partly > 0 { let _ = write!(out, " {} did not read in full.", many(partly, "pool", "pools")); }
    out.push_str("</p>");
    out
}

/// A sum over the agents that read, and how many those were. None when no agent read: a real 0 stays 0.
fn seat_sum(seats: &[&Value], key: &str) -> (Option<u64>, String) {
    let read: Vec<u64> = seats.iter().filter_map(|r| r.get(key).and_then(Value::as_u64)).collect();
    let note = format!("read on {} of {} agents on this list", read.len(), seats.len());
    ((!read.is_empty()).then(|| read.iter().sum()), note)
}

/// Net free lanes across living seats, never overcounting a shared pool.
fn free_lanes_sum(data: &PageData, seats: &[&Value]) -> (Option<u64>, String) {
    let read_n = seats.iter().filter(|r| r.get("room").and_then(Value::as_u64).is_some()).count();
    let note = format!("read on {read_n} of {} agents on this list", seats.len());
    if read_n == 0 { return (None, note); }
    if let Some(n) = data.facts.get("free_lanes").and_then(Value::as_u64) { return (Some(n), note); }
    let mut by_pool: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    let mut unpooled = 0i64;
    for r in seats {
        let Some(room) = r.get("room").and_then(Value::as_u64) else { continue };
        let over = r.get("overcommitted").and_then(Value::as_u64).unwrap_or(0) as i64;
        if let Some(pid) = sopt(r, "pool_id") {
            let entry = by_pool.entry(pid).or_default();
            entry.0 += room as i64;
            entry.1 += over;
        } else {
            unpooled += room as i64;
        }
    }
    let total = unpooled + by_pool.values().map(|(avail, over)| (avail - over).max(0)).sum::<i64>();
    (Some(total.max(0) as u64), note)
}

fn board_note(data: &PageData) -> String {
    if let Some(age_s) = data.facts.get("board_age_s").and_then(Value::as_f64) {
        let age = if age_s < 3600.0 { format!("{:.0} minutes", age_s / 60.0) } else { hours_words(age_s / 3600.0) };
        return format!(r#"<p class="notice">The agents were last read {age} ago; they are being read again now.</p>"#);
    }
    data.facts.get("board_why").and_then(Value::as_str).map_or_else(String::new, |why| format!(r#"<p class="notice warn">The agents did not read: {}.</p>"#, esc(why)))
}

fn now_tab(data: &PageData) -> String {
    let supply = data.facts.get("supply").unwrap_or(&serde_json::Value::Null);
    let (seats, _) = living(data);
    let (running, running_note) = seat_sum(&seats, "running");
    let (free_lanes, free_note) = free_lanes_sum(data, &seats);
    // No helper on a board that read: nothing to count, and "not read" would call that a fault.
    let counts = if seats.is_empty() && !data.facts.contains_key("board_why") { String::new() } else { facts(&[
        Fact { label: "helpers running", value: running, note: running_note, href: "/capacity?tab=seats".into(), warn: false },
        Fact { label: "more helpers can start", value: free_lanes, note: free_note, href: "/capacity?tab=seats".into(), warn: false },
    ]) };
    let numbers = counts + &free_beside_note(data) + r#"<p><a class="lone" href="/activity?by=lanes">History of the last 48 hours</a></p>"#;
    if sopt(supply, "state") != Some("ok") {
        return format!("{}{}{numbers}{}{}", unread_supply(supply), board_note(data), credit(data), beyond(data));
    }
    let mut pools: Vec<(&Value, Outlook)> = arr_field(supply, "pools").iter().map(|p| (p, Outlook::of(p))).collect();
    let place = |(p, o): &(&Value, Outlook)| { let (rank, h) = o.rank(); (rank, sopt(p, "scope") == Some("detail"), h) };
    pools.sort_by(|a, b| place(a).partial_cmp(&place(b)).unwrap_or(std::cmp::Ordering::Equal));
    if pools.is_empty() {
        let lead = if data.facts.get("own_servers").is_some_and(|own| own == true) { "Your agents use a model server of your own, so there is no AI account here." } else { "No AI account read yet." };
        return format!(r#"<p class="lead">{lead}</p>{}{numbers}{}{}"#, board_note(data), credit(data), beyond(data));
    }
    let rows: String = pools.iter().map(|(p, o)| {
        let (word, class) = verdict(p);
        let long = sopt(p, "name").unwrap_or("pool");
        let title = match sopt(p, "says").filter(|s| !s.is_empty()) { Some(says) => format!("{long}: {says}"), None => long.to_owned() };
        let only = if sopt(p, "scope") == Some("detail") { " <small>some agents only</small>" } else { "" };
        format!(
            r#"<tr><td class="prose" title="{}">{}{only}</td><td data-l="Left" class="nowrap">{}</td><td data-l="Runs out in">{}</td><td data-l="Refills in">{}</td><td data-l="Will go unused">{}</td><td data-l="Pace"><span class="pill {class}">{}</span></td></tr>"#,
            esc(&title), break_identities(&short_pool_name(long)), o.left_cell(), esc(&o.out_cell()),
            esc(&o.refill_h.map_or_else(|| "not read".into(), hours_words)), esc(&o.unused_cell()), esc(word),
        )
    }).collect();
    // Said once under the table: why a cell of it says "not read", and which agents are left out of the list.
    let mut why = String::new();
    if !seats.is_empty() { why.push_str(" Helper counts leave out archived agents and asleep ones not on this list."); }
    if pools.iter().any(|(_, o)| o.left.is_none()) { why.push_str(" Room not read: none of the pool's accounts gave a figure for what is left, so how long it lasts is not known."); }
    if pools.iter().any(|(_, o)| o.left.is_some() && o.rate.is_none() && !o.flag) { why.push_str(" Speed not read: the usage record holds no speed for that pool."); }
    if pools.iter().any(|(_, o)| o.flag) { why.push_str(" A free limit is only open or shut, so it has no speed."); }
    format!(
        r#"{}{}{numbers}{POOLS}<thead><tr><th>Pool</th><th>Left</th><th>Runs out in</th><th>Refills in</th><th>Will go unused</th><th>Pace</th></tr></thead><tbody>{rows}</tbody></table></div><p class="sub">Accounts {}. Refills in: when the next account of the pool refills.{why}</p>{}{}"#,
        lead(&pools, empty_beyond(data)), board_note(data), esc(&age_phrase(supply, data)), beyond(data), credit(data),
    )
}

/// The dollars agents spend on a key of their own: no pool holds them, so the table above says nothing of them.
fn credit(data: &PageData) -> String {
    let rows = data.facts.get("credit").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if rows.is_empty() { return String::new(); }
    let now = fleetd_infra::time::now_epoch();
    let left_of = |r: &Value| if sopt(r, "state") == Some("empty") { Some(0.0) } else { fopt(r, "left").map(|v| v.max(0.0)) };
    let unread = rows.iter().filter(|r| left_of(r).is_none()).count();
    let any_part = rows.iter().any(|r| sopt(r, "state") != Some("empty") && left_of(r).is_some() && fopt(r, "unread").is_some_and(|n| n > 0.0));
    let total_left: f64 = rows.iter().filter_map(left_of).sum();
    let total_budget: f64 = rows.iter().filter(|r| left_of(r).is_some()).filter_map(|r| fopt(r, "budget")).sum();
    let lines: String = rows.iter().map(|r| {
        // A request that did not price makes what was spent a floor, and what is left a ceiling.
        let part = fopt(r, "unread").is_some_and(|n| n > 0.0);
        let left = match (left_of(r), sopt(r, "state")) {
            (_, Some("empty")) => "empty, the vendor says".to_owned(),
            (Some(left), _) => format!("{}${left:.2}{}", if part { "at most " } else { "" }, if r["gated"] == true { ", held back now" } else { "" }),
            (None, _) => "not read".to_owned(),
        };
        let spent = match (fopt(r, "spent"), fopt(r, "budget")) {
            (Some(spent), Some(budget)) => format!("{}${spent:.2} of ${budget:.2}", if part { "at least " } else { "" }),
            _ => "not read".to_owned(),
        };
        let end = fopt(r, "end").map_or_else(|| "not read".to_owned(), |at| if at <= now { "ended".to_owned() } else { hours_words((at - now) / 3600.0) });
        format!(r#"<tr><td title="{}">{}</td><td data-l="Left">{left}</td><td data-l="Spent">{spent}</td><td data-l="Ends in">{end}</td></tr>"#, esc(sopt(r, "why").unwrap_or("")), esc(sopt(r, "seat").unwrap_or("?")))
    }).collect();
    let lead = if unread == rows.len() {
        format!("Balances not read ({unread} {}).", if unread == 1 { "agent" } else { "agents" })
    } else {
        let cap = if any_part { "At most " } else { "" };
        let but = if unread > 0 { format!(", {unread} not read") } else { String::new() };
        format!("{cap}${total_left:.2} left of ${total_budget:.2}{but}.")
    };
    format!(r#"<h2>API credits</h2><p>{lead}</p><div class="scroll"><table class="cols labelled"><thead><tr><th>Agent</th><th>Left</th><th>Spent</th><th>Ends in</th></tr></thead><tbody>{lines}</tbody></table></div><p class="sub">Dollars, counted by fleet from each agent's own requests; a vendor tells it only that a key is empty.</p>"#)
}

fn empty_beyond(data: &PageData) -> usize {
    let pools = data.facts.get("beyond").map_or(&[][..], |b| arr_field(b, "pools"));
    pools.iter().filter(|p| fopt(p, "left_pct").is_some_and(|l| l <= 0.0)).count()
}

/// The pools the table has no row for, in one folded line that says how many of them are empty.
fn beyond(data: &PageData) -> String {
    let pools = data.facts.get("beyond").map_or(&[][..], |b| arr_field(b, "pools"));
    let (read, unread): (Vec<&Value>, Vec<&Value>) = pools.iter().partition(|p| fopt(p, "left_pct").is_some());
    if pools.is_empty() { return String::new(); }
    let empty = empty_beyond(data);
    let name = |p: &Value| break_identities(sopt(p, "name").unwrap_or("a pool"));
    let rows: String = read.iter().map(|p| format!(r#"<tr><td>{}</td><td data-l="Left">{:.0}%</td><td data-l="Refills in">{}</td></tr>"#,
        name(p), share(fopt(p, "left_pct").unwrap_or(0.0), fopt(p, "capacity_pct")), fopt(p, "reset_h").map_or_else(|| "not read".to_owned(), hours_words))).collect();
    let table = if rows.is_empty() { rows } else { format!(r#"<div class="scroll"><table class="cols labelled"><thead><tr><th>Pool</th><th>Left</th><th>Refills in</th></tr></thead><tbody>{rows}</tbody></table></div>"#) };
    let rest = if unread.is_empty() { String::new() } else { format!(r#"<p class="sub">Not read: {}.</p>"#, unread.iter().map(|p| name(p)).collect::<Vec<_>>().join(", ")) };
    let line = format!("{} more pool{} with no speed read: {empty} empty, {} with room, {} not read", pools.len(), if pools.len() == 1 { "" } else { "s" }, read.len() - empty, unread.len());
    folded(&line, &(table + &rest))
}

fn free_beside_note(data: &PageData) -> String {
    let Some(doc) = data.facts.get("free_beside").filter(|v| !v.is_null()) else { return String::new() };
    let none: Vec<Value> = Vec::new();
    let hours = doc.get("hours").and_then(Value::as_array).unwrap_or(&none);
    let hours = hours.iter().filter_map(|h| {
        let (count, when) = (h.get("count").and_then(Value::as_u64)?, h.get("when").and_then(Value::as_str).unwrap_or(""));
        Some(format!("{when} {count}"))
    }).collect::<Vec<_>>().join(", ");
    if hours.is_empty() {
        return String::new();
    }
    let why = doc.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).map_or_else(String::new, |w| format!(" {w}"));
    folded("free places beside waiting work, last 12 hours", &format!("<p class=\"sub\">Minutes in each hour: {hours}{why}</p>"))
}

/// A number, or "not read" with its reason folded behind it.
fn cell(r: &Value, key: &str, why: &str) -> String {
    match r.get(key).and_then(Value::as_u64) {
        Some(n) => n.to_string(),
        None => match sopt(r, why).filter(|w| !w.is_empty()) { Some(w) => folded("not read", &format!("<p class=\"sub\">{}</p>", esc(w))), None => "not read".into() },
    }
}

fn seats_tab(data: &PageData, door: Option<&str>, query: &Map<String, Value>) -> String {
    let (seats, left_out) = living(data);
    if seats.is_empty() && data.facts.contains_key("board_why") { return board_note(data); }
    let wanted = qv(query, "project");
    let project = |r: &Value| sopt(r, "project").filter(|p| !p.is_empty()).unwrap_or("unassigned").to_owned();
    let mut by: BTreeMap<String, usize> = BTreeMap::new();
    for r in &seats { *by.entry(project(r)).or_default() += 1; }
    let chip = |on: bool, href: &str, words: &str| format!(r#"<a class="pill{}" href="{}">{}</a>"#, if on { " ok" } else { "" }, esc(href), esc(words));
    let mut chips = chip(wanted.is_empty(), "/capacity?tab=seats", &format!("all {} agents", seats.len()));
    for (p, n) in &by { chips.push_str(&chip(wanted == p, &format!("/capacity?tab=seats&project={}", qenc(p)), &format!("{p} {n}"))); }

    let asleep = |r: &&Value| sopt(r, "state").is_some_and(|w| w.eq_ignore_ascii_case("asleep") || w.eq_ignore_ascii_case("saved only"));
    let shown: Vec<&Value> = seats.into_iter().filter(|r| wanted.is_empty() || project(r) == wanted).collect();
    let (quiet, mut awake): (Vec<&Value>, Vec<&Value>) = shown.into_iter().partition(asleep);
    let room = |r: &Value| r.get("room").and_then(Value::as_u64);
    awake.sort_by(|a, b| room(b).cmp(&room(a)).then_with(|| project(a).cmp(&project(b))).then_with(|| sopt(a, "seat").cmp(&sopt(b, "seat"))));
    let change = |r: &Value| { let s = sopt(r, "seat").unwrap_or(""); form_link(door.filter(|_| !s.is_empty()), "cap", s, "Change") };
    let (page, nav) = crate::pages_b2::row_window(&awake, query, "page", "/capacity", SEATS_A_PAGE);
    let rows: String = page.iter().map(|r| {
        let state = match sopt(r, "state").filter(|s| !s.is_empty()) { Some(s) => esc(crate::pages_people_trace::state_shown(s, r)), None => folded("not read", &format!("<p class=\"sub\">{}</p>", esc(sopt(r, "state_why").unwrap_or("no reason was given")))) };
        let source = sopt(r, "cap_source").filter(|s| !s.is_empty()).map_or_else(String::new, |s| format!("<p class=\"sub\">{}</p>", esc(s)));
        let limit = match r.get("cap").and_then(Value::as_u64) {
            Some(n) => folded(&n.to_string(), &source),
            None if sopt(r, "cap_why").is_some_and(|w| !w.is_empty()) => cell(r, "cap", "cap_why"),
            None => folded("no limit", &source),
        };
        format!(
            r#"<tr><td>{}</td><td data-l="Free places">{}</td><td data-l="Running">{}</td><td data-l="Limit">{limit}</td><td data-l="State">{state}</td><td data-l="Project">{}</td><td data-l="Family">{}</td>{}</tr>"#,
            esc(sopt(r, "seat").unwrap_or("")), cell(r, "room", "room_why"), cell(r, "running", "running_why"), esc(&project(r)),
            esc(sopt(r, "family").unwrap_or(fleetd_seats::seatwords::UNKNOWN_WORD)), if door.is_some() { format!("<td>{}</td>", change(r)) } else { String::new() },
        )
    }).collect();
    let table = if rows.is_empty() { r#"<p class="sub">No agent is awake here.</p>"#.to_owned() } else {
        format!(r#"<div class="scroll"><table class="cols labelled"><thead><tr><th>Agent</th><th>Free places</th><th>Running</th><th>Limit</th><th>State</th><th>Project</th><th>Family</th>{}</tr></thead><tbody>{rows}</tbody></table></div>{nav}"#, if door.is_some() { "<th></th>" } else { "" })
    };
    let sleeping = if quiet.is_empty() { String::new() } else {
        let names: Vec<String> = quiet.iter().map(|r| format!("{} {}", esc(sopt(r, "seat").unwrap_or("")), change(r))).collect();
        folded(&format!("{} at rest or down: they take no places until they are woken", quiet.len()), &format!("<p>{}</p>", names.join(", ")))
    };
    let gone = if left_out == 0 { String::new() } else { format!(r#"<p class="sub">{left_out} archived or gone, not shown.</p>"#) };
    // The board leaves out an agent that has slept with no place in it; the Agents page counts that one too.
    let of = r#"<p class="sub">The agents on the list that shares out helpers. <a href="/seats?show=all">Agents</a> counts every agent, also those asleep and not on this list. Free places is not always limit less running: a share of an account, its pace or a rest can hold places back, and a helper that only waits for a machine takes none.</p>"#;
    // One limit for every agent of a kind, by the same form (crate::owner_forms).
    let families: std::collections::BTreeSet<&str> = living(data).0.iter().filter_map(|r| sopt(r, "family")).filter(|f| !f.is_empty()).collect();
    let all: String = families.iter().map(|f| form_link(door, "family-cap", f, &format!("all {f} agents"))).collect();
    let kinds = if all.is_empty() { all } else { format!(r#"<p class="sub">One limit together for{all}</p>"#) };
    format!(r#"{}<div class="chips">{chips}</div>{of}{kinds}{table}{sleeping}{gone}"#, board_note(data))
}


/// The board document, written every 5m by the box's `token-board.timer` under `console.node_history_dir`.
pub(crate) const TOKEN_BOARD_FILE: &str = "token-board.json";
const TOKEN_BOARD_MAX: u64 = 2 * 1024 * 1024;
/// A board older than this speaks of pools as they were, not as they are: it is refused whole.
const TOKEN_BOARD_STALE_S: f64 = 15.0 * 60.0;
/// One colour per builder tier in the lands-by-tier bars, from the console's own chart tokens.
const TIER_COLORS: [&str; 5] = ["var(--c-land)", "var(--c-build)", "var(--c-coord)", "var(--c-review)", "var(--c-other)"];

/// Where the board is read from, as the tab names its source.
pub(crate) fn token_board_path(settings: &ConsoleSettings) -> std::path::PathBuf {
    crate::node_history::dir(settings).join(TOKEN_BOARD_FILE)
}

/// The board, or why it did not read. A board that is absent, over the bound, not JSON, or older than 15m is an UNKNOWN:
/// its zeros would stand for pools that are simply not there.
pub(crate) fn token_board(settings: &ConsoleSettings, now: f64) -> Result<Value, String> {
    read_token_board(&token_board_path(settings), now)
}

fn read_token_board(path: &Path, now: f64) -> Result<Value, String> {
    let (bytes, cut) = fleetd_infra::fs::read_no_follow(path, TOKEN_BOARD_MAX, true).map_err(|_| "absent".to_owned())?;
    if cut {
        return Err("cut".into());
    }
    let board: Value = serde_json::from_slice(&bytes).map_err(|_| "shape".to_owned())?;
    let at = fopt(&board, "now").or_else(|| fleetd_infra::time::UtcTimestamp::parse_rfc3339(sv(&board, "generated")).map(|t| t.as_unix_f64()));
    match at {
        Some(t) if now - t > TOKEN_BOARD_STALE_S => Err("stale".into()),
        Some(_) if board.get("meters").is_some() => Ok(board),
        Some(_) => Err("shape".into()),
        None => Err("shape".into()),
    }
}

/// The reason a board did not read is named by its kind alone: the path it was sought at is this host's own.
fn unread_token_board(why: &str) -> String {
    let why = match why {
        "absent" => "it is not there",
        "cut" => "it is over the bound",
        "shape" => "it is not the board this page reads",
        "stale" => "it was written more than 15 minutes ago",
        _ => "it did not read",
    };
    format!(r#"<p class="notice warn">The token board did not read: {why}. Nothing on this tab is a zero — each is UNKNOWN until the box's token-board.timer writes {} again.</p>"#, esc(TOKEN_BOARD_FILE))
}

fn sources_tab(board: &Value) -> String {
    format!(
        "{}{}{}{}{}{}{}{}{}",
        sources_summary(board),
        unread_banner(board),
        meters_by_tier(board),
        lands_by_tier(board),
        unexplored_sources(board),
        true_faults(board),
        context_cost(board),
        old_quality(board),
        board_sources(board),
    )
}

/// Top compact summary for `/capacity?tab=sources`: five headline numbers, each read directly from the board or marked
/// "not read" (never a fabricated zero).
fn sources_summary(board: &Value) -> String {
    let meters_n = arr_field(board, "meters").len();
    let tiers_n = arr_field(board, "groups").len();
    let meters_card = format!(
        r#"<div class="fact"><b>{meters_n}</b><small>meters across {tiers_n} {}</small></div>"#,
        if tiers_n == 1 { "tier" } else { "tiers" }
    );

    let days = board.get("trend").and_then(|t| t.get("by_day")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let latest_day = days.iter().rev().find(|d| d.get("lands").and_then(Value::as_u64).is_some());
    let lands_card = match latest_day {
        Some(d) => format!(
            r#"<div class="fact"><b>{}</b><small>lands on {}</small></div>"#,
            d.get("lands").and_then(Value::as_u64).unwrap_or(0),
            esc(sv(d, "day"))
        ),
        None => r#"<div class="fact unread"><b>not read</b><small>today's lands</small></div>"#.to_owned(),
    };

    let faults_card = match board.get("true_faults") {
        Some(f) => match f.get("total").and_then(Value::as_u64) {
            Some(total) => {
                let stale = bopt(f, "stale");
                let note = if stale { "true faults (stale)" } else { "true faults" };
                format!(r#"<div class="fact{}"><b>{total}</b><small>{note}</small></div>"#, if stale { " warn" } else { "" })
            }
            None => r#"<div class="fact unread"><b>not read</b><small>true faults</small></div>"#.to_owned(),
        },
        None => r#"<div class="fact unread"><b>not read</b><small>true faults</small></div>"#.to_owned(),
    };

    let unexplored_n = arr_field(board, "unexplored").len();
    let unexplored_card = format!(
        r#"<div class="fact"><b>{unexplored_n}</b><small>unexplored {}</small></div>"#,
        if unexplored_n == 1 { "source" } else { "sources" }
    );

    let sources = arr_field(board, "sources");
    let unread_n = arr_field(board, "unread").iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).count();
    let sources_card = if sources.is_empty() {
        r#"<div class="fact unread"><b>not read</b><small>board sources</small></div>"#.to_owned()
    } else {
        let ok_n = sources.iter().filter(|s| bopt(s, "ok")).count();
        let warn = ok_n < sources.len() || unread_n > 0;
        let note = if unread_n > 0 { format!("sources ok ({unread_n} unread)") } else { "sources ok".to_owned() };
        format!(r#"<div class="fact{}"><b>{ok_n}/{}</b><small>{note}</small></div>"#, if warn { " warn" } else { "" }, sources.len())
    };

    format!(r#"<div class="facts">{meters_card}{lands_card}{faults_card}{unexplored_card}{sources_card}</div>"#)
}

fn unread_banner(board: &Value) -> String {
    let items: Vec<String> = arr_field(board, "unread").iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(esc).collect();
    if items.is_empty() { String::new() } else { format!(r#"<p class="notice warn">Unread sources: {}.</p>"#, items.join("; ")) }
}

/// Group 1: every meter under the tier it stands in, and the work its pool delivered (closed by default on tap).
fn meters_by_tier(board: &Value) -> String {
    let by_id: BTreeMap<&str, &Value> = arr_field(board, "meters").iter().filter_map(|m| sopt(m, "id").map(|id| (id, m))).collect();
    let groups = arr_field(board, "groups");
    if groups.is_empty() {
        return r#"<details><summary>Meters by tier <small>no tiers</small></summary><p class="sub">The board names no tiers.</p></details>"#.to_owned();
    }
    let mut body = String::new();
    let mut listed = 0usize;
    for g in groups {
        let (tier, ids) = (esc(sv(g, "tier")), arr_field(g, "meters"));
        listed += ids.len();
        let rows: String = ids.iter().filter_map(Value::as_str).filter_map(|id| by_id.get(id).copied().map(meter_row)).collect();
        let _ = write!(
            body,
            "<details><summary>{tier} — {} meters</summary><div class=\"scroll\"><table class=\"cols\"><tr><th>pool / account</th><th>left</th><th>mode</th><th>lanes</th><th>today</th><th>14d</th><th>cost</th><th>resets</th><th>next</th></tr>{rows}</table></div></details>",
            ids.len(),
            rows = rows,
        );
    }
    format!(
        "<details><summary>Meters by tier <small>{listed} meters, {} {}</small></summary>{body}</details>",
        groups.len(),
        if groups.len() == 1 { "tier" } else { "tiers" }
    )
}

fn meter_row(m: &Value) -> String {
    let account = sv(m, "account");
    let lanes = m.get("lanes");
    let lanes = match (lanes.and_then(|l| uopt(l, "used")), lanes.and_then(|l| uopt(l, "cap"))) {
        (Some(u), Some(c)) => format!("{u}/{c}"),
        _ => "not read".into(),
    };
    let work = m.get("work");
    let today = match work.and_then(|w| w.get("today")) {
        Some(t) => match (t.get("lands").and_then(Value::as_u64), t.get("of").and_then(Value::as_u64), fopt(t, "share")) {
            (Some(lands), Some(of), Some(share)) => format!("{lands} of {of} ({:.1}%)", share * 100.0),
            _ => "not read".into(),
        },
        None => "not read".into(),
    };
    let days = work.and_then(|w| fopt(w, "days")).unwrap_or(14.0);
    let delivered = work.and_then(|w| w.get("lands")).and_then(Value::as_u64).map_or_else(|| "not read".into(), |lands| format!("{lands} in {days}d"));
    let cost = m.get("cost").and_then(|c| sopt(c, "text")).unwrap_or("not declared");
    let resets = arr_field(m, "resets").iter().filter_map(|r| sopt(r, "kind")).collect::<Vec<_>>().join(", ");
    format!(
        "<tr><td class=\"seat\">{}<br><small>{}</small></td><td class=\"num\">{}</td><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
        esc(&format!("{} / {}", sv(m, "pool"), account)),
        esc(m.get("tier_why").and_then(Value::as_str).unwrap_or("no reason was given")),
        fopt(m, "left_pct").map_or_else(|| "not read".into(), |l| format!("{l:.0}%")),
        esc(sv(m, "board_mode")),
        lanes,
        today,
        delivered,
        esc(cost),
        esc(&if resets.is_empty() { "no reset named".into() } else { resets }),
        esc(sv(m, "next")),
    )
}

/// Group 2: what each builder tier landed, per day, over the board's own window (closed by default).
fn lands_by_tier(board: &Value) -> String {
    let days = board.get("trend").and_then(|t| t.get("by_day")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if days.is_empty() {
        return r#"<details><summary>Lands by builder tier, per day <small>none</small></summary><p class="sub">The board carries no daily lands.</p></details>"#.to_owned();
    }
    let mut tiers: Vec<&str> = Vec::new();
    for d in days {
        if let Some(map) = d.get("by_tier").and_then(Value::as_object) {
            for key in map.keys() {
                let tier = key.as_str();
                if !tiers.contains(&tier) { tiers.push(tier); }
            }
        }
    }
    let head: String = tiers.iter().enumerate().map(|(i, t)| format!(r#"<i style="background:{}"></i> {}"#, TIER_COLORS[i % TIER_COLORS.len()], esc(t))).collect();
    let mut rows = String::new();
    for d in days {
        let map = d.get("by_tier").and_then(Value::as_object);
        let mut bar = String::new();
        let mut shares = String::new();
        for (i, t) in tiers.iter().enumerate() {
            // A share the board left out is not a zero share: it did not read, and says so.
            let share = map.and_then(|m| m.get(*t)).and_then(|v| fopt(v, "share"));
            let _ = write!(bar, r#"<i style="width:{:.1}%;background:{}"></i>"#, share.unwrap_or(0.0) * 100.0, TIER_COLORS[i % TIER_COLORS.len()]);
            let _ = write!(shares, "{} ", match share { Some(s) => format!("{:.0}%", s * 100.0), None => "not read".to_owned() });
        }
        let _ = write!(
            rows,
            "<tr><td class=\"num\">{}</td><td class=\"num\">{}</td><td><i style=\"display:flex;height:8px;border-radius:4px;overflow:hidden;background:var(--line2)\">{bar}</i></td><td><small>{}</small></td></tr>",
            esc(sv(d, "day")),
            d.get("lands").and_then(Value::as_u64).map_or_else(|| "not read".to_owned(), |n| n.to_string()),
            shares.trim_end(),
        );
    }
    format!(
        "<details><summary>Lands by builder tier, per day <small>{} {}</small></summary><div class=\"chips\"><small>{head}</small></div><div class=\"scroll\"><table class=\"cols\"><tr><th>day</th><th>lands</th><th>share by tier</th><th></th></tr>{rows}</table></div></details>",
        days.len(),
        if days.len() == 1 { "day" } else { "days" }
    )
}

/// Group 3: the token sources not explored yet, in the order the board puts them (closed by default).
fn unexplored_sources(board: &Value) -> String {
    let rows = arr_field(board, "unexplored");
    if rows.is_empty() {
        return r#"<details><summary>Sources not explored <small>0</small></summary><p class="sub">The board names none.</p></details>"#.to_owned();
    }
    let mut body = String::from(r#"<div class="scroll"><table class="cols"><tr><th>#</th><th>source</th><th>tier guess</th><th>state</th><th>next</th><th>why</th></tr>"#);
    for (i, r) in rows.iter().enumerate() {
        let _ = write!(
            body,
            "<tr><td class=\"num\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><small>{}</small></td></tr>",
            r.get("priority").and_then(Value::as_u64).unwrap_or(i as u64 + 1),
            esc(sv(r, "name")),
            esc(sv(r, "tier_guess")),
            esc(sv(r, "state")),
            esc(sv(r, "next")),
            esc(sv(r, "why")),
        );
    }
    body.push_str("</table></div>");
    format!("<details><summary>Sources not explored <small>{}</small></summary>{body}</details>", rows.len())
}

/// Group 4: the faults one family's reader found in another family's work, per week (closed by default).
fn true_faults(board: &Value) -> String {
    let Some(faults) = board.get("true_faults") else {
        return r#"<details><summary>True faults found by family, per week <small>not read</small></summary><p class="sub">The board carries no fault counts.</p></details>"#.to_owned();
    };
    let mut inner = String::new();
    let stale = bopt(faults, "stale");
    if stale {
        let _ = write!(inner, r#"<p class="notice warn">These counts are stale: {}.</p>"#, esc(sv(faults, "stale_why")));
    }
    let rows = arr_field(faults, "rows");
    let total_str = faults.get("total").and_then(Value::as_u64).map_or_else(|| "not read".to_owned(), |n| format!("{n} total"));
    let summary_meta = if stale { format!("{total_str}, stale") } else { total_str };
    if rows.is_empty() {
        return format!(
            "<details><summary>True faults found by family, per week <small>{summary_meta}</small></summary>{inner}<p class=\"sub\">No fault was matched to a family this window.</p></details>"
        );
    }
    let mut body = String::from(r#"<div class="scroll"><table class="cols"><tr><th>week</th><th>reader family</th><th>author family</th><th>true faults</th></tr>"#);
    for r in rows {
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"num\">{}</td></tr>",
            esc(sv(r, "week")),
            esc(sv(r, "reader")),
            esc(sv(r, "author_family")),
            r.get("faults").and_then(Value::as_u64).map_or_else(|| "not read".to_owned(), |n| n.to_string()),
        );
    }
    body.push_str("</table></div>");
    let _ = write!(
        inner,
        "{body}<p class=\"sub\">{} in all; {} by authors no family claims. Last read {}.</p>",
        faults.get("total").and_then(Value::as_u64).map_or_else(|| "not read".to_owned(), |n| n.to_string()),
        faults.get("unmatched_author").and_then(Value::as_u64).map_or_else(|| "not read".to_owned(), |n| n.to_string()),
        esc(sv(faults, "last_at")),
    );
    format!("<details><summary>True faults found by family, per week <small>{summary_meta}</small></summary>{inner}</details>")
}

/// Group 5: what a request costs, and how much of it the proxy had to send again uncached (closed by default).
fn context_cost(board: &Value) -> String {
    let rows = arr_field(board, "context_cost");
    if rows.is_empty() {
        return r#"<details><summary>Context cost by proxy family <small>none</small></summary><p class="sub">The board carries no context cost.</p></details>"#.to_owned();
    }
    let mut body = String::from(r#"<div class="scroll"><table class="cols"><tr><th>family</th><th>requests</th><th>mean ctx</th><th>cache hit</th><th>uncached share</th><th>uncached</th></tr>"#);
    for r in rows {
        let _ = write!(
            body,
            "<tr><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            esc(sv(r, "family")),
            r.get("requests").and_then(Value::as_u64).map_or_else(|| "not read".to_owned(), |n| n.to_string()),
            fopt(r, "mean_ctx_k").map_or_else(|| "not read".to_owned(), |k| format!("{k:.1}k")),
            esc(sv(r, "cache_hit")),
            esc(sv(r, "uncached_share")),
            esc(sv(r, "uncached")),
        );
    }
    body.push_str("</table></div>");
    format!(
        "<details><summary>Context cost by proxy family <small>{} {}</small></summary>{body}</details>",
        rows.len(),
        if rows.len() == 1 { "family" } else { "families" }
    )
}

/// Folded legacy model-quality review benchmark rows from model-roles.json (moved from token-board.html).
fn old_quality(board: &Value) -> String {
    let rows = arr_field(board, "quality");
    if rows.is_empty() { return String::new(); }
    let usd = |r: &Value, k: &str| fopt(r, k).map_or_else(|| "not read".to_owned(), |v| format!("${v:.3}"));
    let mut body = String::from(r#"<div class="scroll"><table class="cols"><tr><th>model</th><th>role</th><th>found / key</th><th>false</th><th>$ / review</th><th>$ / defect</th><th>impression</th></tr>"#);
    for r in rows {
        let found = match (fopt(r, "found"), fopt(r, "key")) {
            (Some(f), Some(k)) => format!("{f} / {k}"),
            _ => "not read".to_owned(),
        };
        let fls = r.get("false").and_then(Value::as_u64).map_or_else(|| "not read".to_owned(), |n| n.to_string());
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{}</td><td class=\"num\">{found}</td><td class=\"num\">{fls}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td><small>{}</small></td></tr>",
            esc(sv(r, "subject")), esc(sv(r, "role")), usd(r, "usd_review"), usd(r, "usd_defect"), esc(sv(r, "impression")),
        );
    }
    body.push_str("</table></div>");
    format!("<details class=\"quiet\"><summary>Old model-quality ranking ({})</summary>{body}</details>", rows.len())
}

/// Folded upstream collector source health (omitting raw host file paths).
fn board_sources(board: &Value) -> String {
    let rows = arr_field(board, "sources");
    if rows.is_empty() { return String::new(); }
    let ok_n = rows.iter().filter(|s| bopt(s, "ok")).count();
    let mut body = String::from(r#"<div class="scroll"><table class="cols"><tr><th>source</th><th>status</th><th>note</th></tr>"#);
    for s in rows {
        let ok = bopt(s, "ok");
        let note = sopt(s, "why").or_else(|| sopt(s, "at")).unwrap_or("");
        let _ = write!(
            body,
            "<tr><td>{}</td><td><span class=\"pill {}\">{}</span></td><td><small>{}</small></td></tr>",
            esc(sv(s, "name")), if ok { "ok" } else { "warn" }, if ok { "ok" } else { "UNREAD" }, esc(note),
        );
    }
    body.push_str("</table></div>");
    format!("<details class=\"quiet\"><summary>Board sources ({ok_n}/{})</summary>{body}</details>", rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_planted_ledger_through_the_capacity_page_shows_one_and_a_row_without_waiting_reads_unknown() {
        let dir = std::env::temp_dir().join(format!("fleet-free-beside-14843-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let now = fleetd_infra::time::now_epoch();
        let row = |at: f64, run: i64, eff: i64, waiting: Value| {
            serde_json::json!({"at": at, "seats": [["s1", "alpha", "claude", run, eff, "turn 1"]], "unknown": [], "waiting": waiting})
        };
        let ledger = dir.join(".state").join(fleetd_bones::lanecap_sample::LEDGER);
        std::fs::write(
            &ledger,
            format!(
                "{}\n{}\n{}\n",
                row(now - 120.0, 3, 4, serde_json::json!({"alpha": 1})),
                row(now - 60.0, 4, 4, serde_json::json!({"alpha": 1})),
                row(now - 30.0, 3, 4, serde_json::Value::Null),
            ),
        )
        .unwrap();

        let facts = crate::live::free_beside_facts(&dir, &crate::settings::ConsoleSettings::default());
        let hours = facts["hours"].as_array().unwrap();
        let total: u64 = hours.iter().filter_map(|h| h["count"].as_u64()).sum();
        assert_eq!(total, 1, "alpha with a free place beside one waiting row shows 1: {facts}");
        let unknown: u64 = hours.iter().filter_map(|h| h["unknown"].as_u64()).sum();
        assert!(unknown >= 1, "the row whose waiting did not read says unknown, never 0: {facts}");

        let mut data = PageData { state: "ok".into(), sources: Vec::new(), facts: Default::default() };
        data.facts.insert("free_beside".into(), facts);
        let html = draw(&data, None, &Map::new(), &ConsoleSettings::default(), false);
        assert!(html.contains("free places beside waiting work, last 12 hours"), "the page must draw the line: {html}");
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn the_sources_tab_groups_a_meter_under_its_tier_and_escapes_what_the_board_says() {
        let board = serde_json::json!({"groups": [{"tier": "paced", "meters": ["codex pool / dev"]}, {"tier": "UNKNOWN", "meters": []}],
            "meters": [{"id": "codex pool / dev", "pool": "codex pool", "account": "dev@example.invalid", "left_pct": 97.0, "board_mode": "MIDDLE", "tier_why": "<b>x</b>", "next": "the operator may override", "cost": {"text": "$40/month"}, "lanes": {"used": 5, "cap": 12}, "work": {"lands": 3, "days": 14.0, "today": {"lands": 1, "of": 495, "share": 0.2}}, "resets": [{"kind": "5h"}]}],
            "trend": {"by_day": [{"day": "2026-12-30", "lands": 495, "by_tier": {"paced": {"share": 0.6}, "<b>y</b>": {}}}]},
            "unexplored": [{"name": "GitHub Copilot", "priority": 1, "tier_guess": "marginal", "state": "not set up yet", "next": "one assignment", "why": "the owner's example"}],
            "true_faults": {"rows": [{"week": "2026-W52", "reader": "anthropic", "author_family": "codex", "faults": 3}], "total": 3, "unmatched_author": 0, "last_at": "2026-12-30T11:29:22Z"},
            "context_cost": [{"family": "codex", "requests": 11419, "mean_ctx_k": 104.3, "cache_hit": "95.9%", "uncached_share": "4.1%", "uncached": "48.37M"}],
            "quality": [{"subject": "council-trio", "role": "longtail", "found": 16, "key": 16, "false": 1, "usd_review": 0.257, "usd_defect": 0.048, "impression": "<i>sharp</i>"}, {"subject": "half", "found": 6.5, "key": 16, "false": 1}],
            "unread": ["land ledger: <script>stale</script>"],
            "sources": [{"name": "capacity board", "read": "/home/op/tiers.json", "ok": true, "at": "2026-12-30T13:38:19Z"}, {"name": "land ledger", "ok": false, "why": "timeout"}]});
        let shown = sources_tab(&board);
        assert!(!shown.contains("<details open"), "every group on /capacity?tab=sources starts closed on mobile: {shown}");
        assert!(shown.contains("<div class=\"facts\">") && shown.contains("<b>495</b><small>lands on 2026-12-30</small>") && shown.contains("<b>1/2</b>"), "{shown}");
        assert!(shown.contains("<details><summary>Meters by tier ") && shown.contains("<details><summary>paced — 1 meters</summary>"), "{shown}");
        assert!(shown.contains("<details><summary>Lands by builder tier, per day ") && shown.contains("<details><summary>Sources not explored ") && shown.contains("<details><summary>True faults found by family, per week ") && shown.contains("<details><summary>Context cost by proxy family "), "{shown}");
        assert!(shown.contains("codex pool / dev@example.invalid") && shown.contains("1 of 495 (20.0%)") && shown.contains("3 in 14d"), "{shown}");
        assert!(shown.contains("GitHub Copilot") && shown.contains("anthropic") && shown.contains("104.3k"), "{shown}");
        assert!(shown.contains("Old model-quality ranking") && shown.contains("council-trio") && shown.contains("16 / 16") && shown.contains("6.5 / 16") && shown.contains("$0.257") && shown.contains("&lt;i&gt;sharp&lt;/i&gt;"), "{shown}");
        assert!(shown.contains("Unread sources:") && shown.contains("&lt;script&gt;stale&lt;/script&gt;") && shown.contains("Board sources (1/2)") && shown.contains("timeout") && !shown.contains("/home/op/tiers.json"), "{shown}");
        assert!(shown.contains("<details><summary>UNKNOWN"), "a tier the board leaves unknown stands closed: {shown}");
        assert!(!shown.contains("<b>x</b>") && shown.contains("&lt;b&gt;x&lt;/b&gt;"), "what the board says stands as text: {shown}");
        assert!(!shown.contains("<b>y</b>") && shown.contains("not read "), "a share the board left out is not a zero: {shown}");
    }

    #[test]
    fn a_board_that_did_not_read_leaves_the_tab_unknown_and_never_zero() {
        let dir = std::env::temp_dir().join(format!("fleet-token-board-17472-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = ConsoleSettings { node_history_dir: dir.to_string_lossy().into_owned(), ..Default::default() };
        let path = token_board_path(&settings);
        let now = fleetd_infra::time::now_epoch();
        assert_eq!(read_token_board(&path, now).unwrap_err(), "absent", "no board at all is UNKNOWN, never zero");
        std::fs::write(&path, serde_json::json!({"now": now - 3600.0}).to_string()).unwrap();
        assert_eq!(read_token_board(&path, now).unwrap_err(), "stale", "a board older than 15m is refused whole");
        std::fs::write(&path, serde_json::json!({"now": now}).to_string()).unwrap();
        assert_eq!(read_token_board(&path, now).unwrap_err(), "shape", "a board with no meters in it did not read");
        let big = std::fs::File::create(&path).unwrap();
        big.set_len(TOKEN_BOARD_MAX + 1).unwrap();
        drop(big);
        assert_eq!(read_token_board(&path, now).unwrap_err(), "cut", "a board over the bound names the bound, not absent");
        std::fs::write(&path, serde_json::json!({"now": now, "meters": []}).to_string()).unwrap();
        assert!(read_token_board(&path, now).is_ok(), "a board written now stands");
        let empty = PageData { state: "ok".into(), sources: Vec::new(), facts: Default::default() };
        let query = Map::from_iter([("tab".to_owned(), serde_json::json!("sources"))]);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        let gone = draw(&empty, None, &query, &settings, true);
        assert!(gone.contains("The token board did not read: it is not there.") && gone.contains("UNKNOWN") && !gone.contains(&dir.display().to_string()), "{gone}");
        // A reader who did not sign in is given the line, and the board is never opened for him.
        let stranger = draw(&empty, None, &query, &settings, false);
        assert!(stranger.contains(crate::signed::SIGN_IN) && !stranger.contains("Meters by tier"), "{stranger}");
    }

    #[test]
    fn the_agents_table_says_places_and_never_lanes() {
        let mut data = PageData { state: "ok".into(), sources: Vec::new(), facts: Default::default() };
        data.facts.insert("records".into(), serde_json::json!([{"seat": "a", "room": 1, "running": 0, "cap": 2}]));
        let html = seats_tab(&data, None, &Map::new());
        assert!(html.contains("Free places") && !html.contains("lanes") && !html.contains("Lanes"), "{html}");
    }
}
