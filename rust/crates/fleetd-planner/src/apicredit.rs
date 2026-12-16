//! API-credit spend ceilings (`capacity.api_credit_budgets`): a seat that spends a dollar balance (an API key's prepaid
//! credits) gets 0 lanes and no wake once its banked allowance, or the balance itself, is under the reserve.
//!
//! THE CLASS (12-12, fleet-astra-api on the owner's OpenAI Pro grant: $23 until 12-15, then $200 a billing month, no payment
//! method, no auto-recharge): fleet priced every request (crate::tokencost) but nothing turned spend into a cap, so the only
//! backstop was the vendor's 429 `credit_balance_exhausted` at zero, which lands mid-row and wastes the row (gen3 had no
//! spend cap either; the pi-opus Anthropic key seat only priced requests). Report: fleet-gen5/astra-api-credits-1212.md (5).
//!
//! ONE WORD PER KEY, the key a seat name or a family word (a seat's own word stands over its family's):
//! `openai-api-astra=23@2026-12-12T18:31:00Z..2026-12-15T00:00:00Z,200/cycle@15,reserve=8`
//! - `<usd>@[<from>..]<until>` a first stage: this many dollars until `until` (a prorated grant), counted from `from`,
//!   else from one cycle before `until`;
//! - `<usd>/cycle@<day>` the budget of every billing cycle after it, reset on day-of-month `day` at 00:00Z (a day past
//!   a month's end resets on its last day);
//! - `reserve=<usd>` held back for the row in flight, so a row the gate admitted never meets the vendor's zero.
//!
//! THE SPEND is the key's priced tokens since the cycle start: the proxy-usage ledger's request rows (the ledger every proxy
//! reader folds), kept per key, model and UTC hour by a checkpointed fold, and priced at READ through THE one price function
//! (`tokencost::price` over `tokencost::model_price`), so a price word changed today reprices the cycle.
//!
//! THE PACE accrues an allowance once a day (what is left over the days left, counting today) and BANKS an unspent day up to
//! `capacity.api_credit_bank_days` days of it, so a row-sized burst fits (a busy Astra row costs more than one day's
//! $6.45 of a $200 month; a pure daily cap would never admit one). Spend draws the bank down, below zero on a burst.
//!
//! THE GATE is read at row start only, never mid-row: the spawn door (`capacity::Inputs::door` / `limit`) answers 0 lanes and
//! the idle-seat wake reads no free lane (`reading::headroom`) while the banked allowance or the balance left is under the
//! reserve. A key whose spend does not read (no ledger, an unpriced model in the cycle) is gated too: an unread meter is
//! never room. The capacity board prints one line per key.

use crate::settings::Settings;
use crate::tokencost;
use fleetd_infra::ledger_resume::{self, bits_json, bits_of, checkpoint_path, fold_kept_since, window_start, Checkpoint, LedgerCursor};
use fleetd_infra::time::{civil_from_days, days_from_civil, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const BUDGETS_KEY: &str = "capacity.api_credit_budgets";
pub const BANK_KEY: &str = "capacity.api_credit_bank_days";
/// The fold's checkpoint name under the ledger's `.state/capacity-board/`.
pub const CHECKPOINT: &str = "api-credit-spend";
const DAY: f64 = 86_400.0;
const HOUR: f64 = 3_600.0;
/// The bank when `capacity.api_credit_bank_days` does not read (its shipped default).
const BANK_DAYS: f64 = 7.0;

/// A first stage: `usd` until `until`, counted from `from` (None: one cycle before `until`).
#[derive(Clone, Debug, PartialEq)]
pub struct Stage {
    pub usd: f64,
    pub from: Option<f64>,
    pub until: f64,
}

/// One key's budget word, parsed.
#[derive(Clone, Debug, PartialEq)]
pub struct Budget {
    pub key: String,
    pub first: Option<Stage>,
    /// (dollars a cycle, the day of the month it resets on).
    pub per_cycle: Option<(f64, u32)>,
    pub reserve: f64,
}

fn usd(text: &str, what: &str) -> Result<f64, String> {
    text.trim().trim_start_matches('$').parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| format!("{what} {text:?} is not a dollar amount"))
}

fn instant(text: &str) -> Result<f64, String> {
    UtcTimestamp::parse_iso_utc(text).map(UtcTimestamp::as_unix_f64).ok_or_else(|| format!("{text:?} is not a UTC instant"))
}

/// Parse one `<key>=<term>,...` word (module doc), or say why it does not read.
pub fn parse(word: &str) -> Result<Budget, String> {
    let (key, terms) = word.split_once('=').ok_or_else(|| format!("{word:?} is not <key>=<terms>"))?;
    let key = key.trim();
    if key.is_empty() || !key.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')) {
        return Err(format!("{word:?}: {key:?} is not a seat or family word"));
    }
    let mut out = Budget { key: key.to_owned(), first: None, per_cycle: None, reserve: 0.0 };
    for term in terms.split(',').map(str::trim) {
        if let Some(r) = term.strip_prefix("reserve=") {
            out.reserve = usd(r, "reserve")?;
        } else if let Some((amount, day)) = term.split_once("/cycle@") {
            let day = day.trim().parse::<u32>().ok().filter(|d| (1..=31).contains(d))
                .ok_or_else(|| format!("{word:?}: cycle day {day:?} is not a day of the month (1-31)"))?;
            if out.per_cycle.replace((usd(amount, "cycle budget")?, day)).is_some() {
                return Err(format!("{word:?} names two per-cycle budgets"));
            }
        } else if let Some((amount, when)) = term.split_once('@') {
            let (from, until) = match when.split_once("..") {
                Some((f, u)) => (Some(instant(f)?), instant(u)?),
                None => (None, instant(when)?),
            };
            if from.is_some_and(|f| f >= until) {
                return Err(format!("{word:?}: the first stage ends before it starts"));
            }
            if out.first.replace(Stage { usd: usd(amount, "first-stage budget")?, from, until }).is_some() {
                return Err(format!("{word:?} names two first stages"));
            }
        } else {
            return Err(format!("{word:?}: the term {term:?} is not <usd>@<until>, <usd>/cycle@<day> or reserve=<usd>"));
        }
    }
    if out.first.is_none() && out.per_cycle.is_none() {
        return Err(format!("{word:?} names no budget (<usd>@<until> or <usd>/cycle@<day>)"));
    }
    Ok(out)
}

/// The UTC instant `day` of `(y, m)` begins, the day clamped to the month's last.
fn reset_at(y: i64, m: i64, day: u32) -> f64 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    let last = days_from_civil(ny, nm, 1) - days_from_civil(y, m, 1);
    (days_from_civil(y, m, i64::from(day).min(last)) as f64) * DAY
}

/// The resets around `t`: (the last at or before it, the next after it).
fn resets_around(t: f64, day: u32) -> (f64, f64) {
    let (y, m, _) = civil_from_days((t / DAY).floor() as i64);
    let this = reset_at(y, m, day);
    let step = |by: i64| {
        let k = y * 12 + (m - 1) + by;
        (k.div_euclid(12), k.rem_euclid(12) + 1)
    };
    if this <= t {
        let (ny, nm) = step(1);
        (this, reset_at(ny, nm, day))
    } else {
        let (py, pm) = step(-1);
        (reset_at(py, pm, day), this)
    }
}

/// One billing cycle: [start, end) and its budget; `stage` names which term set it.
#[derive(Clone, Debug, PartialEq)]
pub struct Cycle {
    pub start: f64,
    pub end: f64,
    pub usd: f64,
    pub stage: &'static str,
}

impl Budget {
    /// The cycle `now` falls in, or None once a first stage alone has ended (no budget: the key is spent).
    pub fn cycle(&self, now: f64) -> Option<Cycle> {
        if let Some(st) = self.first.as_ref().filter(|st| now < st.until) {
            let start = st.from.unwrap_or_else(|| match self.per_cycle {
                Some((_, day)) => resets_around(st.until - 1.0, day).0,
                None => st.until - 30.0 * DAY,
            });
            return Some(Cycle { start: start.min(now), end: st.until, usd: st.usd, stage: "first" });
        }
        let (usd, day) = self.per_cycle?;
        let (start, end) = resets_around(now, day);
        let start = self.first.as_ref().map_or(start, |st| start.max(st.until));
        Some(Cycle { start, end, usd, stage: "cycle" })
    }
}

// -- the spend fold ------------------------------------------------------------------------------------------------------

/// Tokens of one (key, model, UTC hour): the five kinds `tokencost::KINDS` names, the rows counted and the rows unread.
#[derive(Clone, Debug, Default, PartialEq)]
struct Cell {
    kinds: [f64; 5],
    requests: u64,
    unread: u64,
}

/// The proxy-usage ledger folded per watched key, model and hour since `floor`.
#[derive(Debug, Default)]
pub struct SpendFold {
    floor: f64,
    keys: BTreeSet<String>,
    cells: BTreeMap<(String, String, i64), Cell>,
}

impl SpendFold {
    fn new(floor: f64, keys: BTreeSet<String>) -> Self {
        Self { floor, keys, cells: BTreeMap::new() }
    }

    fn prune(&mut self, floor: f64) {
        let hour = (floor / HOUR).floor() as i64;
        self.cells.retain(|(_, _, h), _| *h >= hour);
        self.floor = self.floor.max(floor);
    }

    /// One ledger line: a request row of a watched seat or family, at or past the floor.
    pub fn fold_line(&mut self, line: &str) {
        // Most of the ledger is other seats' rows: a line that holds no watched key as a quoted string is not decoded.
        if !self.keys.iter().any(|k| line.contains(&format!("\"{k}\""))) {
            return;
        }
        let Ok(ev) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else { return };
        if ev["kind"].as_str() != Some("request") {
            return;
        }
        let Some(at) = tokencost::clock_of(&ev).filter(|at| *at >= self.floor) else { return };
        let (state, _) = tokencost::row_state(&ev);
        if state == "skipped" {
            return; // a failed request, an old row version, a row with no breakdown: none of its tokens is billed here
        }
        let model = ev["model"].as_str().unwrap_or("").to_owned();
        let kinds = tokencost::kinds_of(&ev["token_breakdown"]);
        let hour = (at / HOUR).floor() as i64;
        let mut hit: Vec<String> = Vec::new();
        for field in ["seat", "family"] {
            if let Some(k) = ev[field].as_str().filter(|k| self.keys.contains(*k) && !hit.iter().any(|h| h == k)) {
                hit.push(k.to_owned());
            }
        }
        for key in hit {
            let cell = self.cells.entry((key, model.clone(), hour)).or_default();
            if state == "unread" {
                cell.unread += 1;
                continue;
            }
            cell.requests += 1;
            for (i, k) in tokencost::KINDS.iter().enumerate() {
                cell.kinds[i] += kinds.get(k).copied().unwrap_or(0.0);
            }
        }
    }
}

impl Checkpoint for SpendFold {
    const KIND: &'static str = "api-credit-spend";

    fn save(&self) -> Value {
        let cells: Vec<Value> = self.cells.iter().map(|((k, m, h), c)| {
            json!([k, m, h, c.kinds.iter().map(|v| bits_json(*v)).collect::<Vec<_>>(), c.requests, c.unread])
        }).collect();
        json!({"floor": bits_json(self.floor), "keys": self.keys, "cells": cells})
    }

    fn load(doc: &Value) -> Option<Self> {
        let floor = bits_of(doc.get("floor")?)?;
        let keys = doc.get("keys")?.as_array()?.iter().map(|k| k.as_str().map(str::to_owned)).collect::<Option<BTreeSet<_>>>()?;
        let mut cells = BTreeMap::new();
        for row in doc.get("cells")?.as_array()? {
            let r = row.as_array()?;
            let kinds_v = r.get(3)?.as_array()?;
            let mut kinds = [0.0; 5];
            for (i, slot) in kinds.iter_mut().enumerate() {
                *slot = bits_of(kinds_v.get(i)?)?;
            }
            let cell = Cell { kinds, requests: r.get(4)?.as_u64()?, unread: r.get(5)?.as_u64()? };
            cells.insert((r.first()?.as_str()?.to_owned(), r.get(1)?.as_str()?.to_owned(), r.get(2)?.as_i64()?), cell);
        }
        Some(Self { floor, keys, cells })
    }

    /// Rows a trim dropped were already summed; the fold keeps them and only its cursor moves.
    fn rebase(&mut self, _dropped: u64) -> bool {
        true
    }
}

/// Fold what the ledger gained since the checkpoint for `keys` back to `floor`; a checkpoint whose floor is later or
/// that does not watch every key lacks rows this read counts and is folded again from the floor's window.
fn fold(root: &Path, floor: f64, keys: &BTreeSet<String>) -> Result<SpendFold, String> {
    let path = root.join(tokencost::LEDGER);
    if !path.is_file() {
        return Err(format!("the proxy-usage ledger {} is not there", path.display()));
    }
    let ckpt = checkpoint_path(&path, CHECKPOINT);
    let mut slot: Option<(LedgerCursor, SpendFold)> = ledger_resume::load(&ckpt);
    if slot.as_ref().is_some_and(|(_, f)| f.floor > floor || !keys.is_subset(&f.keys)) {
        slot = None;
    }
    let wanted = keys.clone();
    fold_kept_since(&path, &ckpt, &mut slot, window_start(Some(floor)), || SpendFold::new(floor, wanted),
                    |f, _, line| f.fold_line(line), |f| f.prune(floor))
        .map_err(|e| format!("the proxy-usage ledger {} did not fold: {e}", path.display()))?;
    slot.map(|(_, f)| f).ok_or_else(|| format!("the proxy-usage ledger {} did not fold", path.display()))
}

// -- the account -----------------------------------------------------------------------------------------------------------

/// One key's account this cycle.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub key: String,
    pub cycle: Cycle,
    pub spent: f64,
    pub remaining: f64,
    /// The allowance banked through today, less what was spent against it (negative after a burst).
    pub banked: f64,
    /// Today's accrual: what is left over the days left, counting today.
    pub daily: f64,
    pub reserve: f64,
    pub requests: u64,
    pub unread: u64,
    /// The gate's reason when the key may start no row.
    pub gated: Option<String>,
}

fn money(v: f64) -> String {
    if v < 0.0 { format!("-${:.2}", -v) } else { format!("${v:.2}") }
}

fn day_text(t: f64) -> String {
    UtcTimestamp::from_unix_parts(t.floor() as i64, 0).map_or_else(|| "UNKNOWN".into(), |s| {
        let full = s.format_utc_seconds();
        match full.strip_suffix("T00:00:00Z") {
            Some(day) => day.to_owned(),
            None => full,
        }
    })
}

/// The account of `b` at `now` over the folded cells, every cell priced by the current settings.
fn account(b: &Budget, f: &SpendFold, s: &Settings, now: f64, bank_days: f64) -> Result<Account, String> {
    let Some(cycle) = b.cycle(now) else {
        return Ok(Account { key: b.key.clone(), cycle: Cycle { start: now, end: now, usd: 0.0, stage: "ended" }, spent: 0.0,
                            remaining: 0.0, banked: 0.0, daily: 0.0, reserve: b.reserve, requests: 0, unread: 0,
                            gated: Some(format!("api credit {}: its only budget ended and no cycle follows it", b.key)) });
    };
    let setting = tokencost::setting_of(s);
    let rates = tokencost::ratios(Some(&setting));
    let days = ((cycle.end - cycle.start) / DAY).ceil().max(1.0) as usize;
    let mut per_day = vec![0.0; days];
    let (mut requests, mut unread, mut unpriced) = (0u64, 0u64, BTreeSet::new());
    for ((key, model, hour), cell) in &f.cells {
        let at = *hour as f64 * HOUR;
        if key != &b.key || at + HOUR <= cycle.start || at > now {
            continue;
        }
        requests += cell.requests;
        unread += cell.unread;
        if cell.requests == 0 {
            continue;
        }
        let tokens: Map<String, Value> = tokencost::KINDS.iter().zip(cell.kinds).map(|(k, v)| ((*k).to_owned(), json!(v))).collect();
        let price = tokencost::model_price(model, Some(&setting));
        match tokencost::price(&Value::Object(tokens), Some(rates), price.as_ref(), false).usd {
            Some(usd) => {
                let i = (((at - cycle.start) / DAY).floor().max(0.0) as usize).min(days - 1);
                per_day[i] += usd;
            }
            None => {
                unpriced.insert(if model.is_empty() { "(no model)".to_owned() } else { model.clone() });
            }
        }
    }
    if !unpriced.is_empty() {
        return Err(format!("requests this cycle on {} that {} does not price", unpriced.into_iter().collect::<Vec<_>>().join(", "),
                           tokencost::PRICES_KEY));
    }
    let today = (((now - cycle.start) / DAY).floor().max(0.0) as usize).min(days - 1);
    let (mut bank, mut spent, mut daily) = (0.0f64, 0.0f64, 0.0f64);
    for (i, spend) in per_day.iter().enumerate().take(today + 1) {
        daily = (cycle.usd - spent).max(0.0) / (days - i) as f64;
        bank = (bank + daily).min(bank_days * daily);
        bank -= spend;
        spent += spend;
    }
    let remaining = cycle.usd - spent;
    let gated = if remaining < b.reserve {
        Some(format!("api credit {}: {} left of {} is under the reserve {}", b.key, money(remaining), money(cycle.usd), money(b.reserve)))
    } else if bank < b.reserve {
        Some(format!("api credit {}: banked allowance {} is under the reserve {} (accrues {}/day)", b.key, money(bank),
                     money(b.reserve), money(daily)))
    } else {
        None
    };
    Ok(Account { key: b.key.clone(), cycle, spent, remaining, banked: bank, daily, reserve: b.reserve, requests, unread, gated })
}

fn bank_days(s: &Settings) -> f64 {
    s.number(BANK_KEY).filter(|d| d.is_finite() && *d >= 1.0).unwrap_or(BANK_DAYS)
}

fn floor_of(budgets: &[Budget], now: f64) -> f64 {
    budgets.iter().filter_map(|b| b.cycle(now)).map(|c| c.start).fold(now, f64::min)
}

/// Every configured key's account (or why it did not read), read once with the capacity inputs.
#[derive(Clone, Debug, Default)]
pub struct Credit {
    pub accounts: BTreeMap<String, Result<Account, String>>,
    /// Words that did not parse, each with why: said on the board, never a silent drop.
    pub unread_words: Vec<String>,
}

impl Credit {
    /// Read the budgets and the spend at `now`; no budget word reads nothing (the shipped default).
    pub fn load(root: &Path, s: &Settings, now: f64) -> Credit {
        let (budgets, unread_words) = budgets(s);
        if budgets.is_empty() {
            return Credit { accounts: BTreeMap::new(), unread_words };
        }
        let keys: BTreeSet<String> = budgets.iter().map(|b| b.key.clone()).collect();
        let folded = fold(root, floor_of(&budgets, now), &keys);
        let accounts = budgets.iter()
            .map(|b| (b.key.clone(), folded.as_ref().map_err(Clone::clone).and_then(|f| account(b, f, s, now, bank_days(s)))))
            .collect();
        Credit { accounts, unread_words }
    }

    /// The gate for a seat of `family`: its own key's, else its family's; None when no key names it or it may start a row.
    pub fn gate(&self, seat: &str, family: Option<&str>) -> Option<String> {
        let (key, got) = self.accounts.get_key_value(seat).or_else(|| family.and_then(|f| self.accounts.get_key_value(f)))?;
        match got {
            Ok(a) => a.gated.clone(),
            Err(why) => Some(format!("api credit {key} UNKNOWN ({why}): an unread meter is never room")),
        }
    }

    /// The capacity board's lines: one per key, and one per word that did not read.
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.accounts.iter().map(|(key, got)| match got {
            Ok(a) => format!("  api-credit {key}: {}/{} spent, {} banked allowance ({}/day, reserve {}), cycle resets {}{}{}",
                             money(a.spent), money(a.cycle.usd), money(a.banked), money(a.daily), money(a.reserve), day_text(a.cycle.end),
                             if a.unread > 0 { format!("; {} row(s) unread, not priced", a.unread) } else { String::new() },
                             a.gated.as_ref().map_or_else(String::new, |why| format!("; 0 lanes, no wake: {why}"))),
            Err(why) => format!("  api-credit {key}: UNKNOWN ({why}); 0 lanes, no wake: an unread meter is never room"),
        }).collect();
        out.extend(self.unread_words.iter().map(|why| format!("  api-credit word UNKNOWN ({BUDGETS_KEY}): {why}")));
        out
    }

    /// The board document's `api_credit` block.
    pub fn json(&self) -> Value {
        let accounts: Map<String, Value> = self.accounts.iter().map(|(k, got)| (k.clone(), match got {
            Ok(a) => json!({"state": "measured", "spent": a.spent, "budget": a.cycle.usd, "remaining": a.remaining, "banked": a.banked,
                            "daily": a.daily, "reserve": a.reserve, "cycle_start": a.cycle.start, "cycle_end": a.cycle.end,
                            "stage": a.cycle.stage, "requests": a.requests, "unread": a.unread, "gated": a.gated}),
            Err(why) => json!({"state": "UNKNOWN", "why": why, "gated": true}),
        })).collect();
        json!({"accounts": accounts, "unread_words": self.unread_words, "lines": self.lines()})
    }
}

/// The parsed budget words, one per key, and why each word that did not read did not.
fn budgets(s: &Settings) -> (Vec<Budget>, Vec<String>) {
    let (mut out, mut unread): (Vec<Budget>, Vec<String>) = (Vec::new(), Vec::new());
    for w in s.words(BUDGETS_KEY) {
        match parse(&w) {
            Ok(b) if out.iter().any(|x| x.key == b.key) => unread.push(format!("{w:?}: a second word for key {}", b.key)),
            Ok(b) => out.push(b),
            Err(why) => unread.push(why),
        }
    }
    (out, unread)
}
