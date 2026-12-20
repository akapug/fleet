//! API-credit spend ceilings (`capacity.api_credit_budgets`): a seat that spends a dollar balance (an API key's prepaid
//! credits) gets 0 lanes and no wake once its banked allowance, or the balance itself, is under the reserve.
//!
//! See THE FALLBACK below.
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
pub const DRAIN_KEY: &str = "capacity.api_credit_drain_days";
pub const FALLBACK_MODES_KEY: &str = "capacity.api_credit_fallback_modes";
/// The fold's checkpoint name under the ledger's `.state/capacity-board/`.
pub const CHECKPOINT: &str = "api-credit-spend";
const CHECKPOINT_V: u64 = 2;
const DAY: f64 = 86_400.0;
const HOUR: f64 = 3_600.0;
/// The bank when `capacity.api_credit_bank_days` does not read (its shipped default).
const BANK_DAYS: f64 = 7.0;
/// The drain window when `capacity.api_credit_drain_days` does not read (its shipped default).
const DRAIN_DAYS: usize = 3;
/// Maximum allowed orchestration cost as a fraction of drained API credit (10%).
pub const MAX_OVERHEAD_RATIO: f64 = 0.10;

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
    /// Optional seat or family keys whose drain-window spend counts as orchestration overhead for `key`.
    pub orchestrators: BTreeSet<String>,
    /// The family this key is the reserve of (`fallback_of=<family>`): held while that family has room (module doc).
    pub fallback_of: Option<String>,
}

fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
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
    if !valid_key(key) {
        return Err(format!("{word:?}: {key:?} is not a seat or family word"));
    }
    let mut out = Budget { key: key.to_owned(), first: None, per_cycle: None, reserve: 0.0, orchestrators: BTreeSet::new(), fallback_of: None };
    for term in terms.split(',').map(str::trim) {
        if let Some(r) = term.strip_prefix("reserve=") {
            out.reserve = usd(r, "reserve")?;
        } else if let Some(orch) = term.strip_prefix("orchestrator=") {
            let orch = orch.trim();
            if !valid_key(orch) {
                return Err(format!("{word:?}: orchestrator {orch:?} is not a seat or family word"));
            }
            if orch == key {
                return Err(format!("{word:?}: orchestrator {orch:?} cannot be the credit key itself"));
            }
            out.orchestrators.insert(orch.to_owned());
        } else if let Some(fam) = term.strip_prefix("fallback_of=") {
            let fam = fam.trim();
            if !valid_key(fam) {
                return Err(format!("{word:?}: fallback_of={fam} does not parse: it is not a family word"));
            }
            if fam == key {
                return Err(format!("{word:?}: fallback_of={fam} does not parse: it names the credit key itself"));
            }
            if let Some(first) = &out.fallback_of {
                return Err(format!("{word:?}: fallback_of={first} does not parse: the word names fallback_of twice (also {fam})"));
            }
            out.fallback_of = Some(fam.to_owned());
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
            return Err(format!("{word:?}: the term {term:?} is not <usd>@<until>, <usd>/cycle@<day>, reserve=<usd>, orchestrator=<key> or fallback_of=<family>"));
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

/// The proxy-usage ledger folded per watched key, model and hour since `floor`, alongside measured
/// orchestration spend attributed via explicit campaign tags (`drain_campaign` / `api_credit_campaign`)
/// or configured `orchestrator=<key>` seats/families.
#[derive(Debug, Default)]
pub struct SpendFold {
    floor: f64,
    keys: BTreeSet<String>,
    orchestrators: BTreeMap<String, BTreeSet<String>>,
    needles: Vec<String>,
    cells: BTreeMap<(String, String, i64), Cell>,
    campaign_cells: BTreeMap<(String, String, i64), Cell>,
    orch_cells: BTreeMap<(String, String, i64), Cell>,
}

fn build_needles(keys: &BTreeSet<String>, orchestrators: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    let mut all: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    for set in orchestrators.values() {
        for orch in set {
            all.insert(orch.as_str());
        }
    }
    all.into_iter().map(|k| format!("\"{k}\"")).collect()
}

fn record_cell(
    cells: &mut BTreeMap<(String, String, i64), Cell>,
    key: String,
    model: &str,
    hour: i64,
    state: &str,
    kinds: &BTreeMap<&'static str, f64>,
) {
    let cell = cells.entry((key, model.to_owned(), hour)).or_default();
    if state == "unread" {
        cell.unread += 1;
        return;
    }
    cell.requests += 1;
    for (i, k) in tokencost::KINDS.iter().enumerate() {
        cell.kinds[i] += kinds.get(k).copied().unwrap_or(0.0);
    }
}

fn save_cells(cells: &BTreeMap<(String, String, i64), Cell>) -> Vec<Value> {
    cells.iter().map(|((k, m, h), c)| {
        json!([k, m, h, c.kinds.iter().map(|v| bits_json(*v)).collect::<Vec<_>>(), c.requests, c.unread])
    }).collect()
}

fn load_cells(val: &Value) -> Option<BTreeMap<(String, String, i64), Cell>> {
    let mut cells = BTreeMap::new();
    for row in val.as_array()? {
        let r = row.as_array()?;
        let kinds_v = r.get(3)?.as_array()?;
        let mut kinds = [0.0; 5];
        for (i, slot) in kinds.iter_mut().enumerate() {
            *slot = bits_of(kinds_v.get(i)?)?;
        }
        let cell = Cell { kinds, requests: r.get(4)?.as_u64()?, unread: r.get(5)?.as_u64()? };
        cells.insert((r.first()?.as_str()?.to_owned(), r.get(1)?.as_str()?.to_owned(), r.get(2)?.as_i64()?), cell);
    }
    Some(cells)
}

impl SpendFold {
    fn new(floor: f64, keys: BTreeSet<String>, orchestrators: BTreeMap<String, BTreeSet<String>>) -> Self {
        let needles = build_needles(&keys, &orchestrators);
        Self {
            floor,
            keys,
            orchestrators,
            needles,
            cells: BTreeMap::new(),
            campaign_cells: BTreeMap::new(),
            orch_cells: BTreeMap::new(),
        }
    }

    fn prune(&mut self, floor: f64) {
        let hour = (floor / HOUR).floor() as i64;
        self.cells.retain(|(_, _, h), _| *h >= hour);
        self.campaign_cells.retain(|(_, _, h), _| *h >= hour);
        self.orch_cells.retain(|(_, _, h), _| *h >= hour);
        self.floor = self.floor.max(floor);
    }

    /// One ledger line: a request row of a watched seat, family, campaign, or orchestrator, at or past the floor.
    pub fn fold_line(&mut self, line: &str) {
        // Most of the ledger is other seats' rows: a line that holds no watched key or orchestrator as a quoted string is not decoded.
        if !self.needles.iter().any(|n| line.contains(n.as_str())) {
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
        let model = ev["model"].as_str().unwrap_or("");
        let kinds = tokencost::kinds_of(&ev["token_breakdown"]);
        let hour = (at / HOUR).floor() as i64;
        let seat = ev["seat"].as_str();
        let family = ev["family"].as_str();

        // Direct API-credit spend for watched budget keys.
        let mut hit: Vec<&str> = Vec::new();
        for candidate in [seat, family].into_iter().flatten() {
            if self.keys.contains(candidate) && !hit.contains(&candidate) {
                hit.push(candidate);
            }
        }
        for key in hit {
            record_cell(&mut self.cells, key.to_owned(), model, hour, state, &kinds);
        }

        // Measured orchestration spend: explicit campaign tag takes precedence over seat/family orchestrator
        // matching so a row matching both is counted at most once and never misattributed to another budget.
        let campaign = ev["drain_campaign"]
            .as_str()
            .or_else(|| ev["api_credit_campaign"].as_str())
            .filter(|k| self.keys.contains(*k));
        if let Some(target) = campaign {
            if seat != Some(target) && family != Some(target) {
                record_cell(&mut self.campaign_cells, target.to_owned(), model, hour, state, &kinds);
            }
        } else {
            for (budget_key, orch_set) in &self.orchestrators {
                let is_orch = seat.is_some_and(|s| orch_set.contains(s)) || family.is_some_and(|f| orch_set.contains(f));
                if is_orch {
                    record_cell(&mut self.orch_cells, budget_key.clone(), model, hour, state, &kinds);
                }
            }
        }
    }
}

impl Checkpoint for SpendFold {
    const KIND: &'static str = "api-credit-spend";

    fn save(&self) -> Value {
        json!({
            "v": CHECKPOINT_V,
            "floor": bits_json(self.floor),
            "keys": self.keys,
            "orchestrators": self.orchestrators,
            "cells": save_cells(&self.cells),
            "campaign_cells": save_cells(&self.campaign_cells),
            "orch_cells": save_cells(&self.orch_cells),
        })
    }

    fn load(doc: &Value) -> Option<Self> {
        if doc.get("v")?.as_u64()? != CHECKPOINT_V {
            return None;
        }
        let floor = bits_of(doc.get("floor")?)?;
        let keys = doc.get("keys")?.as_array()?.iter().map(|k| k.as_str().map(str::to_owned)).collect::<Option<BTreeSet<_>>>()?;
        let mut orchestrators = BTreeMap::new();
        for (k, v) in doc.get("orchestrators")?.as_object()? {
            let set = v.as_array()?.iter().map(|o| o.as_str().map(str::to_owned)).collect::<Option<BTreeSet<_>>>()?;
            orchestrators.insert(k.clone(), set);
        }
        let cells = load_cells(doc.get("cells")?)?;
        let campaign_cells = load_cells(doc.get("campaign_cells")?)?;
        let orch_cells = load_cells(doc.get("orch_cells")?)?;
        let needles = build_needles(&keys, &orchestrators);
        Some(Self { floor, keys, orchestrators, needles, cells, campaign_cells, orch_cells })
    }

    /// Rows a trim dropped were already summed; the fold keeps them and only its cursor moves.
    fn rebase(&mut self, _dropped: u64) -> bool {
        true
    }
}

/// Fold what the ledger gained since the checkpoint for `keys` and `orchestrators` back to `floor`; a checkpoint whose
/// floor is later, that does not watch every key, or whose orchestrator map changed is folded again from the floor's window.
fn fold(
    root: &Path,
    floor: f64,
    keys: &BTreeSet<String>,
    orchestrators: &BTreeMap<String, BTreeSet<String>>,
) -> Result<SpendFold, String> {
    let path = root.join(tokencost::LEDGER);
    if !ledger_resume::has_ledger(&path) {
        return Err(format!("the proxy-usage ledger {} is not there", path.display()));
    }
    let ckpt = checkpoint_path(&path, CHECKPOINT);
    let mut slot: Option<(LedgerCursor, SpendFold)> = ledger_resume::load(&ckpt);
    if slot.as_ref().is_some_and(|(_, f)| f.floor > floor || !keys.is_subset(&f.keys) || &f.orchestrators != orchestrators) {
        slot = None;
    }
    let wanted_keys = keys.clone();
    let wanted_orch = orchestrators.clone();
    fold_kept_since(&path, &ckpt, &mut slot, window_start(Some(floor)), || SpendFold::new(floor, wanted_keys, wanted_orch),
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
    /// Today's accrual: what is left over the days left, counting today (or all remaining inside the drain window).
    pub daily: f64,
    pub reserve: f64,
    /// Days remaining in this cycle or grant, counting today (0 when ended).
    pub days_left: usize,
    /// Balance above reserve unlocked for end-of-cycle drain (0.0 outside the drain window or when gated).
    pub drain_usd: f64,
    /// Measured cumulative orchestration USD attributed to this account's drain campaign.
    pub orchestration_usd: f64,
    /// Total API-credit value of the active drain campaign (`drained_in_window + drain_usd` while draining).
    pub drain_campaign_usd: f64,
    pub requests: u64,
    pub unread: u64,
    /// The gate's reason when the key may start no row.
    pub gated: Option<String>,
}

/// Enforce the `<= 10%` orchestration overhead cap (`orchestration_usd <= drained_usd * 0.10`).
/// Returns the exact ratio (clamped to `MAX_OVERHEAD_RATIO` at the IEEE-754 boundary) on `Ok` and
/// a clear cap-breach explanation on `Err`; fails closed on non-positive `drained_usd`, negative
/// `orchestration_usd`, or non-finite inputs.
pub fn overhead_within_cap(orchestration_usd: f64, drained_usd: f64) -> Result<f64, String> {
    if !drained_usd.is_finite() || drained_usd <= 0.0 {
        return Err(format!(
            "orchestration overhead cap breached: drained_usd ({drained_usd}) must be finite and positive"
        ));
    }
    if !orchestration_usd.is_finite() || orchestration_usd < 0.0 {
        return Err(format!(
            "orchestration overhead cap breached: orchestration_usd ({orchestration_usd}) must be finite and non-negative"
        ));
    }
    let max_allowed = drained_usd * MAX_OVERHEAD_RATIO;
    let ratio = orchestration_usd / drained_usd;
    if !max_allowed.is_finite() || !ratio.is_finite() || orchestration_usd > max_allowed {
        return Err(format!(
            "orchestration overhead cap breached: {} / {} = {:.2}% exceeds {:.2}% cap",
            money(orchestration_usd),
            money(drained_usd),
            ratio * 100.0,
            MAX_OVERHEAD_RATIO * 100.0
        ));
    }
    Ok(ratio.min(MAX_OVERHEAD_RATIO))
}

impl Account {
    /// Whether this account has expiring API credit unlocked for end-of-cycle drain.
    pub fn is_draining(&self) -> bool {
        self.gated.is_none() && self.drain_usd.is_finite() && self.drain_usd > 0.0
    }

    fn overhead_denominator(&self) -> f64 {
        if self.is_draining() { self.drain_campaign_usd.max(self.drain_usd) } else { 0.0 }
    }

    /// Maximum orchestration spend allowed under the 10% overhead cap for this account's drain campaign.
    pub fn max_orchestration_usd(&self) -> f64 {
        self.overhead_denominator() * MAX_OVERHEAD_RATIO
    }

    /// Verify `orchestration_usd` stays within the 10% cap of this account's drain campaign value.
    pub fn check_orchestration_overhead(&self, orchestration_usd: f64) -> Result<f64, String> {
        overhead_within_cap(orchestration_usd, self.overhead_denominator())
    }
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

fn price_cell(
    model: &str,
    cell: &Cell,
    setting: &dyn Fn(&str) -> Option<Value>,
    rates: tokencost::Ratios,
    unpriced: &mut BTreeSet<String>,
) -> f64 {
    if cell.requests == 0 {
        return 0.0;
    }
    let tokens: Map<String, Value> = tokencost::KINDS.iter().zip(cell.kinds).map(|(k, v)| ((*k).to_owned(), json!(v))).collect();
    let price = tokencost::model_price(model, Some(setting));
    match tokencost::price(&Value::Object(tokens), Some(rates), price.as_ref(), false).usd {
        Some(usd) => usd,
        None => {
            unpriced.insert(if model.is_empty() { "(no model)".to_owned() } else { model.to_owned() });
            0.0
        }
    }
}

/// The account of `b` at `now` over the folded cells, every cell priced by the current settings.
fn account(b: &Budget, f: &SpendFold, s: &Settings, now: f64, bank_days: f64, drain_days: usize) -> Result<Account, String> {
    let Some(cycle) = b.cycle(now) else {
        return Ok(Account { key: b.key.clone(), cycle: Cycle { start: now, end: now, usd: 0.0, stage: "ended" }, spent: 0.0,
                            remaining: 0.0, banked: 0.0, daily: 0.0, reserve: b.reserve, days_left: 0, drain_usd: 0.0,
                            orchestration_usd: 0.0, drain_campaign_usd: 0.0, requests: 0, unread: 0,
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
        let usd = price_cell(model, cell, &setting, rates, &mut unpriced);
        if cell.requests > 0 {
            let i = (((at - cycle.start) / DAY).floor().max(0.0) as usize).min(days - 1);
            per_day[i] += usd;
        }
    }
    let today = (((now - cycle.start) / DAY).floor().max(0.0) as usize).min(days - 1);
    let (mut bank, mut spent, mut daily) = (0.0f64, 0.0f64, 0.0f64);
    for (i, spend) in per_day.iter().enumerate().take(today + 1) {
        let days_left = days - i;
        let left_before = (cycle.usd - spent).max(0.0);
        daily = if drain_days > 0 && days_left <= drain_days {
            left_before
        } else {
            left_before / days_left as f64
        };
        bank = (bank + daily).min(bank_days * daily).min(left_before);
        bank -= spend;
        spent += spend;
    }
    let days_left = days - today;
    let remaining = cycle.usd - spent;
    let in_drain_window = drain_days > 0 && days_left <= drain_days;
    let drain_start_day = days.saturating_sub(drain_days);

    // Measure cumulative orchestration spend for this key's drain campaign from the same proxy-usage ledger:
    // - explicit campaign-tagged rows (`drain_campaign` / `api_credit_campaign`) across this cycle, plus
    // - configured `orchestrator=<key>` seat/family spend inside this cycle's drain window.
    let mut orchestration_usd = 0.0f64;
    for ((key, model, hour), cell) in &f.campaign_cells {
        let at = *hour as f64 * HOUR;
        if key != &b.key || at + HOUR <= cycle.start || at > now {
            continue;
        }
        unread += cell.unread;
        orchestration_usd += price_cell(model, cell, &setting, rates, &mut unpriced);
    }
    if in_drain_window {
        for ((key, model, hour), cell) in &f.orch_cells {
            let at = *hour as f64 * HOUR;
            if key != &b.key || at + HOUR <= cycle.start || at > now {
                continue;
            }
            let day_idx = (((at - cycle.start) / DAY).floor().max(0.0) as usize).min(days - 1);
            if day_idx < drain_start_day {
                continue;
            }
            unread += cell.unread;
            orchestration_usd += price_cell(model, cell, &setting, rates, &mut unpriced);
        }
    }
    if !unpriced.is_empty() {
        return Err(format!("requests this cycle on {} that {} does not price", unpriced.into_iter().collect::<Vec<_>>().join(", "),
                           tokencost::PRICES_KEY));
    }

    let base_gated = if remaining < b.reserve {
        Some(format!("api credit {}: {} left of {} is under the reserve {}", b.key, money(remaining), money(cycle.usd), money(b.reserve)))
    } else if bank < b.reserve {
        Some(format!("api credit {}: banked allowance {} is under the reserve {} (accrues {}/day)", b.key, money(bank),
                     money(b.reserve), money(daily)))
    } else {
        None
    };
    let unlockable_drain = if in_drain_window && base_gated.is_none() { (remaining - b.reserve).max(0.0) } else { 0.0 };
    let drained_in_window: f64 = if in_drain_window { per_day[drain_start_day..=today].iter().sum() } else { 0.0 };
    let campaign_value = if in_drain_window && base_gated.is_none() { drained_in_window + unlockable_drain } else { 0.0 };
    let (gated, drain_usd, drain_campaign_usd) = if let Some(why) = base_gated {
        (Some(why), 0.0, 0.0)
    } else if in_drain_window && (unlockable_drain > 0.0 || orchestration_usd > 0.0) {
        match overhead_within_cap(orchestration_usd, campaign_value) {
            Ok(_) => (None, unlockable_drain, campaign_value),
            Err(why) => (Some(format!("api credit {}: {why}", b.key)), 0.0, campaign_value),
        }
    } else {
        (None, 0.0, 0.0)
    };
    Ok(Account {
        key: b.key.clone(), cycle, spent, remaining, banked: bank, daily, reserve: b.reserve, days_left,
        drain_usd, orchestration_usd, drain_campaign_usd, requests, unread, gated,
    })
}

fn bank_days(s: &Settings) -> f64 {
    s.number(BANK_KEY).filter(|d| d.is_finite() && *d >= 1.0).unwrap_or(BANK_DAYS)
}

fn drain_days(s: &Settings) -> usize {
    s.number(DRAIN_KEY).filter(|d| d.is_finite() && *d >= 0.0).map_or(DRAIN_DAYS, |d| d.floor() as usize)
}

fn floor_of(budgets: &[Budget], now: f64) -> f64 {
    budgets.iter().filter_map(|b| b.cycle(now)).map(|c| c.start).fold(now, f64::min)
}

/// The modes a fallback key's family must read to open it, when `capacity.api_credit_fallback_modes` does not read.
const FALLBACK_MODES: [&str; 1] = ["WALLED"];

/// The mode words that open a fallback key (`capacity.api_credit_fallback_modes`, upper-cased; UNKNOWN never opens one).
fn fallback_modes(s: &Settings) -> Vec<String> {
    let got: Vec<String> = s.words(FALLBACK_MODES_KEY).iter().map(|w| w.trim().to_uppercase())
        .filter(|w| !w.is_empty() && w != "NONE" && w != "UNKNOWN").collect();
    if got.is_empty() { FALLBACK_MODES.iter().map(|m| (*m).to_owned()).collect() } else { got }
}

/// An instant as `YYYY-MM-DDTHH:MM:SSZ`.
fn instant_text(t: f64) -> String {
    UtcTimestamp::from_unix_parts(t.floor() as i64, 0).map_or_else(|| "UNKNOWN".into(), UtcTimestamp::format_utc_seconds)
}

/// A fallback key's family as the modes ledger's newest row for it reads (module doc, THE FALLBACK).
#[derive(Clone, Debug, PartialEq)]
pub enum FamilyVerdict {
    /// A mode the opening modes do not name (the mode word): the key stays held.
    Room(String),
    /// A mode the opening modes name, its recorded reset (if any) still ahead: the key opens, paced.
    Walled(String),
    /// An opening mode whose row's recorded reset has passed: the wall is unproven until a newer row, so the key is held.
    Stale { mode: String, reset: f64 },
    /// An opening mode the lane plan holds while a change to a mode that would not open the key waits its dwell
    /// (`pending_mode`): the wall is unproven, so the key is held.
    Pending { mode: String, pending: String },
    /// No row, UNKNOWN or an unread ledger (why): never room for spend, so the key stays held.
    Unread(String),
}

/// One `fallback_of=<family>` key's family and its verdict now.
#[derive(Clone, Debug, PartialEq)]
pub struct Fallback {
    pub family: String,
    pub verdict: FamilyVerdict,
    /// The modes that open the key (`capacity.api_credit_fallback_modes`).
    pub opens: Vec<String>,
}

impl Fallback {
    /// The family's verdict at `now` over the modes ledger's newest row per family (`rows`, keyed by `modes::family_word`).
    pub fn read(family: &str, rows: &Result<BTreeMap<String, Value>, String>, s: &Settings, now: f64) -> Fallback {
        let opens = fallback_modes(s);
        let verdict = match rows {
            Err(why) => FamilyVerdict::Unread(format!("the modes ledger did not read: {why}")),
            Ok(rows) => match rows.get(&crate::modes::family_word(family, s)) {
                None => FamilyVerdict::Unread(format!("no modes-ledger row names {family}")),
                Some(row) => match row["mode"].as_str().filter(|m| !m.is_empty()) {
                    None | Some("UNKNOWN") => FamilyVerdict::Unread(format!("its mode is UNKNOWN ({})",
                        row["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("no reason said"))),
                    // The ledger writes only on an edge, so a row's age is no heartbeat: a wall whose recorded reset has
                    // passed proves nothing until a newer row says it again.
                    // A held mode with a change pending (modetell's `pending_mode`) opens only if the change would too.
                    Some(m) if opens.iter().any(|o| o == m) => {
                        let pending = row["pending_mode"].as_str().filter(|p| !p.is_empty() && !opens.iter().any(|o| o == p));
                        match (pending, row["reset_at"].as_f64().filter(|r| r.is_finite() && now >= *r)) {
                            (Some(p), _) => FamilyVerdict::Pending { mode: m.to_owned(), pending: p.to_owned() },
                            (None, Some(reset)) => FamilyVerdict::Stale { mode: m.to_owned(), reset },
                            (None, None) => FamilyVerdict::Walled(m.to_owned()),
                        }
                    }
                    Some(m) => FamilyVerdict::Room(m.to_owned()),
                },
            },
        };
        Fallback { family: family.to_owned(), verdict, opens }
    }

    /// Why `key` may start no row while its family is not walled, or None once it is (the key's own pace then decides).
    pub fn held(&self, key: &str) -> Option<String> {
        let f = &self.family;
        let head = format!("api credit {key} held as {f}'s fallback");
        match &self.verdict {
            FamilyVerdict::Walled(_) => None,
            FamilyVerdict::Room(mode) if crate::modes::LOUD.contains(&mode.as_str()) => Some(format!(
                "{head}: {f} reads mode {mode}, which is not a wall ({FALLBACK_MODES_KEY} opens on {})", self.opens.join(", "))),
            FamilyVerdict::Room(mode) => Some(format!("{head}: {f} has room (mode {mode})")),
            FamilyVerdict::Stale { mode, reset } => Some(format!(
                "{head}: {f}'s {mode} row is past its recorded reset {}, so the wall is unproven until a newer row says {mode} again",
                instant_text(*reset))),
            FamilyVerdict::Pending { mode, pending } => Some(format!(
                "{head}: {f}'s {mode} is pending a change to {pending}, so the wall is unproven")),
            FamilyVerdict::Unread(why) => Some(format!("{head}: {f}'s verdict is unread ({why}), and an unread meter is never room for spend")),
        }
    }

    /// `armed` while held, `open` once the family walls.
    pub fn state(&self) -> &'static str {
        if matches!(self.verdict, FamilyVerdict::Walled(_)) { "open" } else { "armed" }
    }

    /// The board line's clause: armed (and why) or open (and the pace it opens at).
    fn clause(&self, a: Option<&Account>) -> String {
        let f = &self.family;
        match (&self.verdict, a) {
            (FamilyVerdict::Room(mode), _) if crate::modes::LOUD.contains(&mode.as_str()) =>
                format!("; armed: opens when {f} walls ({f} reads {mode}, not a wall)"),
            (FamilyVerdict::Room(mode), _) => format!("; armed: opens when {f} walls ({f} has room now, mode {mode})"),
            (FamilyVerdict::Stale { mode, reset }, _) =>
                format!("; armed: opens when {f} walls again (its {mode} row is past its recorded reset {})", instant_text(*reset)),
            (FamilyVerdict::Pending { mode, pending }, _) =>
                format!("; armed: opens when {f} walls ({f}'s {mode} is pending a change to {pending})"),
            (FamilyVerdict::Unread(why), _) => format!("; armed: opens when {f} walls ({f}'s verdict is unread: {why})"),
            (FamilyVerdict::Walled(mode), Some(a)) => format!("; open: {f} walled (mode {mode}); {} banked of {}/day, reserve {}",
                                                              money(a.banked), money(a.daily), money(a.reserve)),
            (FamilyVerdict::Walled(mode), None) => format!("; open: {f} walled (mode {mode})"),
        }
    }

    fn json(&self) -> Value {
        let (verdict, said) = match &self.verdict {
            FamilyVerdict::Room(m) => ("room", m.clone()),
            FamilyVerdict::Walled(m) => ("walled", m.clone()),
            FamilyVerdict::Stale { mode, reset } => ("stale", format!("{mode} past its recorded reset {}", instant_text(*reset))),
            FamilyVerdict::Pending { mode, pending } => ("pending", format!("{mode} pending a change to {pending}")),
            FamilyVerdict::Unread(w) => ("unread", w.clone()),
        };
        json!({"of": self.family, "state": self.state(), "verdict": verdict, "said": said, "opens": self.opens})
    }
}

/// Every configured key's account (or why it did not read), read once with the capacity inputs.
#[derive(Clone, Debug, Default)]
pub struct Credit {
    pub accounts: BTreeMap<String, Result<Account, String>>,
    /// Each `fallback_of=<family>` key's family verdict (module doc, THE FALLBACK).
    pub fallbacks: BTreeMap<String, Fallback>,
    /// Keys whose word names fallback_of= but does not parse, each with why: held at 0 lanes, never ungated.
    pub broken: BTreeMap<String, String>,
    /// Words that did not parse, each with why: said on the board, never a silent drop.
    pub unread_words: Vec<String>,
}

impl Credit {
    /// Read the budgets and the spend at `now`; no budget word reads nothing (the shipped default).
    pub fn load(root: &Path, s: &Settings, now: f64) -> Credit {
        let (budgets, unread_words, broken) = budgets(s);
        if budgets.is_empty() {
            return Credit { accounts: BTreeMap::new(), fallbacks: BTreeMap::new(), broken, unread_words };
        }
        // The modes ledger is read only when a key names a family to fall back for: the wake's fast headroom path reads
        // nothing more for a budget without one.
        let mut fallbacks = BTreeMap::new();
        if budgets.iter().any(|b| b.fallback_of.is_some()) {
            let rows = crate::reading::modes_ledger(root, s);
            for b in &budgets {
                if let Some(family) = &b.fallback_of {
                    fallbacks.insert(b.key.clone(), Fallback::read(family, &rows, s, now));
                }
            }
        }
        let keys: BTreeSet<String> = budgets.iter().map(|b| b.key.clone()).collect();
        let orchestrators: BTreeMap<String, BTreeSet<String>> = budgets
            .iter()
            .filter(|b| !b.orchestrators.is_empty())
            .map(|b| (b.key.clone(), b.orchestrators.clone()))
            .collect();
        let folded = fold(root, floor_of(&budgets, now), &keys, &orchestrators);
        let accounts = budgets.iter()
            .map(|b| (b.key.clone(), folded.as_ref().map_err(Clone::clone).and_then(|f| account(b, f, s, now, bank_days(s), drain_days(s)))))
            .collect();
        Credit { accounts, fallbacks, broken, unread_words }
    }

    /// No key reads and none is held: nothing here gates any seat.
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty() && self.broken.is_empty()
    }

    /// The key that names `seat` (its own, else its family's), read or held as broken.
    fn key_of<'a>(&self, seat: &'a str, family: Option<&'a str>) -> Option<&'a str> {
        [Some(seat), family].into_iter().flatten().find(|k| self.accounts.contains_key(*k) || self.broken.contains_key(*k))
    }

    /// The gate for a seat of `family`: its own key's, else its family's; None when no key names it or it may start a row.
    pub fn gate(&self, seat: &str, family: Option<&str>) -> Option<String> {
        let key = self.key_of(seat, family)?;
        if let Some(why) = self.broken.get(key) {
            return Some(why.clone());
        }
        if let Some(why) = self.fallbacks.get(key).and_then(|f| f.held(key)) {
            return Some(why);
        }
        match self.accounts.get(key)? {
            Ok(a) => a.gated.clone(),
            Err(why) => Some(format!("api credit {key} UNKNOWN ({why}): an unread meter is never room")),
        }
    }

    /// Whether a `fallback_of=` key names `seat` (its own key, else its family's, as [`Credit::gate`] binds it) and, if so,
    /// that gate whole: None when no fallback key names the seat, `Some(None)` while the key is open, `Some(Some(why))` while
    /// it is held (its family has room, its verdict is unread, its word does not parse, or its own pace gates it).
    pub fn fallback_gate(&self, seat: &str, family: Option<&str>) -> Option<Option<String>> {
        let key = self.key_of(seat, family)?;
        (self.fallbacks.contains_key(key) || self.broken.contains_key(key)).then(|| self.gate(seat, family))
    }

    /// The expiring API credit (`drain_usd`) unlocked for `seat` (its own key, else its family's), or `None` when not
    /// draining, gated, unread, or unnamed.
    pub fn drain_usd(&self, seat: &str, family: Option<&str>) -> Option<f64> {
        let key = self.key_of(seat, family)?;
        if self.broken.contains_key(key) || self.fallbacks.get(key).is_some_and(|f| f.held(key).is_some()) {
            return None;
        }
        match self.accounts.get(key)? {
            Ok(a) if a.is_draining() => Some(a.drain_usd),
            _ => None,
        }
    }

    /// The capacity board's lines: one per key, and one per word that did not read.
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.accounts.iter().map(|(key, got)| {
            let fallback = self.fallbacks.get(key);
            let held = fallback.and_then(|f| f.held(key));
            let clause = fallback.map_or_else(String::new, |f| f.clause(got.as_ref().ok()));
            match got {
            Ok(a) => format!("  api-credit {key}: {}/{} spent ({} left), {} banked allowance ({}/day, reserve {}), cycle resets {}{}{}{}{}",
                             money(a.spent), money(a.cycle.usd), money(a.remaining), money(a.banked), money(a.daily), money(a.reserve), day_text(a.cycle.end),
                             if a.drain_usd > 0.0 {
                                 if a.orchestration_usd > 0.0 {
                                     format!(", DRAIN {} expires in {}d (orch {}/{})", money(a.drain_usd), a.days_left,
                                             money(a.orchestration_usd), money(a.max_orchestration_usd()))
                                 } else {
                                     format!(", DRAIN {} expires in {}d", money(a.drain_usd), a.days_left)
                                 }
                             } else { String::new() },
                             if a.unread > 0 { format!("; {} row(s) unread, not priced", a.unread) } else { String::new() },
                             clause,
                             held.as_ref().or(a.gated.as_ref()).map_or_else(String::new, |why| format!("; 0 lanes, no wake: {why}"))),
            Err(why) => format!("  api-credit {key}: UNKNOWN ({why}){clause}; 0 lanes, no wake: an unread meter is never room"),
            }
        }).collect();
        out.extend(self.broken.iter().map(|(key, why)| format!("  api-credit {key}: 0 lanes, no wake: {why}")));
        out.extend(self.unread_words.iter().map(|why| format!("  api-credit word UNKNOWN ({BUDGETS_KEY}): {why}")));
        out
    }

    /// The board document's `api_credit` block.
    pub fn json(&self) -> Value {
        let mut accounts: Map<String, Value> = self.accounts.iter().map(|(k, got)| (k.clone(), match got {
            Ok(a) => {
                let overhead = a.check_orchestration_overhead(a.orchestration_usd).ok();
                json!({"state": "measured", "spent": a.spent, "budget": a.cycle.usd, "remaining": a.remaining, "banked": a.banked,
                       "daily": a.daily, "reserve": a.reserve, "days_left": a.days_left, "drain_usd": a.drain_usd,
                       "orchestration_usd": a.orchestration_usd,
                       "max_orchestration_usd": a.max_orchestration_usd(),
                       "overhead_ratio": overhead,
                       "overhead_cap": overhead.map(|_| MAX_OVERHEAD_RATIO),
                       "cycle_start": a.cycle.start, "cycle_end": a.cycle.end,
                       "stage": a.cycle.stage, "requests": a.requests, "unread": a.unread, "gated": a.gated})
            }
            Err(why) => json!({"state": "UNKNOWN", "why": why, "gated": true}),
        })).map(|(k, mut v)| {
            if let Some(f) = self.fallbacks.get(&k) {
                v["fallback"] = f.json();
                if let Some(why) = f.held(&k) {
                    v["gated"] = json!(why);
                }
            }
            (k, v)
        }).collect();
        for (k, why) in &self.broken {
            accounts.entry(k.clone()).or_insert_with(|| json!({"state": "UNKNOWN", "why": why, "gated": why}));
        }
        json!({"accounts": accounts, "unread_words": self.unread_words, "lines": self.lines()})
    }
}

/// The parsed budget words, one per key; why each word that did not read did not; and each key held because its word
/// names `fallback_of=` yet does not parse (a reserve whose condition is unread is never opened by dropping its gate).
fn budgets(s: &Settings) -> (Vec<Budget>, Vec<String>, BTreeMap<String, String>) {
    let (mut out, mut unread, mut broken): (Vec<Budget>, Vec<String>, BTreeMap<String, String>) = (Vec::new(), Vec::new(), BTreeMap::new());
    for w in s.words(BUDGETS_KEY) {
        match parse(&w) {
            Ok(b) if out.iter().any(|x| x.key == b.key) => unread.push(format!("{w:?}: a second word for key {}", b.key)),
            Ok(b) => out.push(b),
            Err(why) => {
                let key = w.split_once('=').map(|(k, _)| k.trim()).filter(|k| valid_key(k));
                let names_fallback = w.split_once('=').is_some_and(|(_, terms)| terms.split(',').any(|t| t.trim().starts_with("fallback_of")));
                if let (Some(key), true) = (key, names_fallback) {
                    broken.insert(key.to_owned(), format!("api credit {key} held: its word names fallback_of= but does not read ({why})"));
                }
                unread.push(why);
            }
        }
    }
    (out, unread, broken)
}
