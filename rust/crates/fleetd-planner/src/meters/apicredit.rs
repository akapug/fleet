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
//! the idle-seat wake reads no free lane (`reading::headroom_at`) while the banked allowance or the balance left is under the
//! reserve. A key whose spend does not read (no ledger, an unpriced model in the cycle) is gated too: an unread meter is
//! never room. The capacity board prints one line per key.
//!
//! THE VENDOR'S WORD beats the count: a request row (written by the gateway) the vendor refused for an empty balance, newer
//! than the key's last good request, puts the key at EMPTY until its next good request or its next cycle.

use crate::settings::Settings;
use crate::tokencost;
use fleetd_infra::ledger_resume::{self, bits_json, bits_of, checkpoint_path, fold_kept_since, window_start, Checkpoint, LedgerCursor};
use fleetd_infra::time::{civil_from_days, days_from_civil, UtcTimestamp};
use fleetd_seats::walldoor::CreditRest;
use fleetd_seats::health::{clock_day_hm, credit_empty};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const BUDGETS_KEY: &str = "capacity.api_credit_budgets";
/// A person's own word on when the last of a balance may be spent; 0 never unlocks it.
pub const DRAIN_KEY: &str = "capacity.api_credit_drain_days";
pub fn empty_seats(root: &Path, now: f64) -> BTreeMap<String, Option<CreditRest>> {
    let Ok(s) = Settings::load(root) else { return BTreeMap::new() };
    let Ok(register) = crate::capacity::read_register_with_front(root, &s) else { return BTreeMap::new() };
    let credit = Credit::load_with_register(root, &s, now, Some(&register));
    register.iter().filter_map(|(name, seat)| Some((name.clone(), credit.empty(name, seat.family.as_deref().ok())?))).collect()
}

/// The fold's checkpoint name under the ledger's `.state/capacity-board/`.
pub const CHECKPOINT: &str = "api-credit-spend";
const CHECKPOINT_V: u64 = 8;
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
    /// The vendor account this key spends and what that account held (`account=<name>:<usd>`): the board sums its keys.
    pub account: Option<(String, f64)>,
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
    let mut out = Budget { key: key.to_owned(), first: None, per_cycle: None, reserve: 0.0, orchestrators: BTreeSet::new(), fallback_of: None, account: None };
    for term in terms.split(',').map(str::trim) {
        if let Some(r) = term.strip_prefix("reserve=") {
            out.reserve = usd(r, "reserve")?;
        } else if let Some(account) = term.strip_prefix("account=") {
            let (name, amount) = account.split_once(':').filter(|(name, _)| valid_key(name)).ok_or_else(|| format!("{word:?}: account={account} is not <name>:<usd>"))?;
            out.account = Some((name.to_owned(), usd(amount, "account balance")?));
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

/// The kinds a cell sums: `tokencost::KINDS`, then the part of the cache writes kept an hour, which `tokencost::price` charges at
/// its own rate (Opus: $8 a million, not $5).
const SLOTS: [&str; 6] = ["uncached_input", "cached_input", "cache_write", "output_non_reasoning", "output_reasoning", HOUR_WRITES];
const HOUR_WRITES: &str = "cache_write_1h";

/// Tokens of one (key, model, UTC hour): the kinds `SLOTS` names, those of its long requests apart
/// (`tokencost::is_long`), the rows counted and the rows unread.
#[derive(Clone, Debug, Default, PartialEq)]
struct Cell {
    kinds: [f64; SLOTS.len()],
    long: [f64; SLOTS.len()],
    requests: u64,
    unread: u64,
    counted: Counted,
}

/// The ids of the rows one cell has summed.
type Counted = BTreeSet<String>;

/// The ids a saved cell holds, as a set.
fn ids_of(v: Option<&Value>) -> Counted {
    v.and_then(Value::as_array).map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

/// Rows arrive on completion but are dated at request start. A late success can fall between
/// two refusals: keep the times of the outstanding run, not just the first one we heard.
#[derive(Clone, Debug, Default, PartialEq)]
struct VendorWord {
    good: f64,
    empty: Vec<f64>,
}

impl VendorWord {
    fn hear(&mut self, at: f64, empty: bool) {
        if at <= self.good { return; }
        if empty {
            self.empty.push(at);
        } else {
            self.good = at;
            self.empty.retain(|t| *t > at);
        }
    }

    // One wall per attempt, not per row: duplicate refusals (even from a second seat) do not
    // move the deadline. Rows arrive out of order; at most four six-hour windows fit on day one.
    fn empty_rest(&self, first: f64, cycle: &Cycle, now: f64) -> (f64, f64) {
        let mut since = first;
        let cutoff = cycle.start + DAY;
        while self.good < cycle.start && since < cutoff {
            let retry = (since + 6.0 * HOUR).min(cutoff).min(cycle.end);
            let Some(next) = self.empty_since(retry, now) else { return (since, retry) };
            since = next;
        }
        (since, cycle.end)
    }

    fn empty_since(&self, start: f64, now: f64) -> Option<f64> {
        self.empty.iter().copied().filter(|t| (start..=now).contains(t)).min_by(f64::total_cmp)
    }

    fn refused_up_to(&self, now: f64) -> Option<f64> {
        self.empty.iter().copied().filter(|t| *t <= now).max_by(f64::total_cmp)
    }
}

/// The proxy-usage ledger folded per watched key, model and hour since each key's cycle start, alongside measured
/// orchestration spend attributed via explicit campaign tags (`drain_campaign` / `api_credit_campaign`)
/// or configured `orchestrator=<key>` seats/families.
#[derive(Clone, Debug, Default)]
pub struct SpendFold {
    starts: BTreeMap<String, f64>,
    orchestrators: BTreeMap<String, BTreeSet<String>>,
    seats: BTreeMap<String, String>,
    needles: Vec<String>,
    cells: BTreeMap<(String, String, i64), Cell>,
    campaign_cells: BTreeMap<(String, String, i64), Cell>,
    orch_cells: BTreeMap<(String, String, i64), Cell>,
    vendor: BTreeMap<String, VendorWord>,
}

fn build_needles(starts: &BTreeMap<String, f64>, orchestrators: &BTreeMap<String, BTreeSet<String>>, seats: &BTreeMap<String, String>) -> Vec<String> {
    let mut all: BTreeSet<&str> = starts.keys().map(String::as_str).collect();
    for set in orchestrators.values() {
        for orch in set {
            all.insert(orch.as_str());
        }
    }
    for (seat, family) in seats {
        if starts.contains_key(family) {
            all.insert(seat.as_str());
        }
    }
    all.into_iter().map(|k| format!("\"{k}\"")).collect()
}

/// Sum one row into its cell.
fn record_cell(
    cells: &mut BTreeMap<(String, String, i64), Cell>,
    key: String,
    model: &str,
    hour: i64,
    state: &str,
    kinds: &BTreeMap<&'static str, f64>,
    id: Option<&str>,
) {
    let cell = cells.entry((key, model.to_owned(), hour)).or_default();
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        if !cell.counted.insert(id.to_owned()) {
            return;
        }
    }
    if state == "unread" {
        cell.unread += 1;
        return;
    }
    cell.requests += 1;
    let sums = if tokencost::is_long(model, kinds) { &mut cell.long } else { &mut cell.kinds };
    for (i, k) in SLOTS.iter().enumerate() {
        sums[i] += kinds.get(k).copied().unwrap_or(0.0);
    }
}

fn save_cells(cells: &BTreeMap<(String, String, i64), Cell>) -> Vec<Value> {
    let bits = |sums: &[f64; SLOTS.len()]| sums.iter().map(|v| bits_json(*v)).collect::<Vec<_>>();
    cells.iter()
        .map(|((k, m, h), c)| json!([k, m, h, bits(&c.kinds), c.requests, c.unread, bits(&c.long), c.counted.iter().collect::<Vec<_>>()])).collect()
}

fn load_cells(val: &Value) -> Option<BTreeMap<(String, String, i64), Cell>> {
    let sums = |v: &Value| -> Option<[f64; SLOTS.len()]> {
        let mut out = [0.0; SLOTS.len()];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = bits_of(v.get(i)?)?;
        }
        Some(out)
    };
    let mut cells = BTreeMap::new();
    for row in val.as_array()? {
        let r = row.as_array()?;
        let cell = Cell { kinds: sums(r.get(3)?)?, long: sums(r.get(6)?)?, requests: r.get(4)?.as_u64()?, unread: r.get(5)?.as_u64()?,
                          counted: ids_of(r.get(7)) };
        cells.insert((r.first()?.as_str()?.to_owned(), r.get(1)?.as_str()?.to_owned(), r.get(2)?.as_i64()?), cell);
    }
    Some(cells)
}

impl SpendFold {
    fn new(starts: BTreeMap<String, f64>, orchestrators: BTreeMap<String, BTreeSet<String>>, seats: BTreeMap<String, String>) -> Self {
        let needles = build_needles(&starts, &orchestrators, &seats);
        Self {
            starts,
            orchestrators,
            seats,
            needles,
            cells: BTreeMap::new(),
            campaign_cells: BTreeMap::new(),
            orch_cells: BTreeMap::new(),
            vendor: BTreeMap::new(),
        }
    }

    /// Whole hours can be dropped on rollover, including their counted ids. A start moving
    /// backwards needs missing rows; a start cutting an existing cell needs its original rows.
    /// Keep the full key set for campaign precedence, even for a key whose budget ended.
    fn advance(&mut self, starts: &BTreeMap<String, f64>) -> bool {
        if &self.starts == starts {
            return true;
        }
        if starts.len() != self.starts.len() || starts.iter().any(|(k, start)| self.starts.get(k).is_none_or(|old| start < old)) {
            return false;
        }
        let mut split = false;
        for cells in [&mut self.cells, &mut self.campaign_cells, &mut self.orch_cells] {
            cells.retain(|(key, _, hour), _| {
                let start = starts[key];
                let at = *hour as f64 * HOUR;
                if at + HOUR <= start {
                    return false;
                }
                split |= at < start && start != self.starts[key];
                true
            });
        }
        if split {
            return false;
        }
        for (key, word) in &mut self.vendor { word.empty.retain(|at| *at >= starts[key]); }
        self.starts.clone_from(starts);
        true
    }

    /// Test the original timestamp before rounding to hours or recording a request id.
    fn in_cycle(&self, key: &str, at: f64) -> bool {
        self.starts.get(key).is_some_and(|start| at >= *start)
    }

    /// One ledger line: a request row of a watched seat, family, campaign, or orchestrator, at or past its start.
    pub fn fold_line(&mut self, line: &str) {
        // Most of the ledger is other seats' rows: a line that holds no watched key or orchestrator as a quoted string is not decoded.
        if !self.needles.iter().any(|n| line.contains(n.as_str())) {
            return;
        }
        let Ok(ev) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else { return };
        if ev["kind"].as_str() != Some("request") {
            return;
        }
        let Some(at) = tokencost::clock_of(&ev) else { return };
        let seat = ev["seat"].as_str();
        let family = seat.and_then(|s| self.seats.get(s)).map(String::as_str).or_else(|| ev["family"].as_str());

        // Direct API-credit spend for watched budget keys.
        let mut hit: Vec<&str> = Vec::new();
        for candidate in [seat, family].into_iter().flatten() {
            if self.in_cycle(candidate, at) && !hit.contains(&candidate) {
                hit.push(candidate);
            }
        }
        let failed = tokencost::truthy(ev.get("failed"));
        let empty = failed && credit_empty(ev["fail"]["body"].as_str().unwrap_or(""));
        if empty || !failed {
            for key in &hit {
                self.vendor.entry((*key).to_owned()).or_default().hear(at, empty);
            }
        }
        let (state, _) = tokencost::row_state(&ev);
        if state == "skipped" {
            return; // a failed request, an old row version, a row with no breakdown: none of its tokens is billed here
        }
        let model = ev["model"].as_str().unwrap_or("");
        let mut kinds = tokencost::kinds_of(&ev["token_breakdown"]);
        kinds.insert(HOUR_WRITES, ev["token_breakdown"]["input"]["cache_write_1h_tokens"].as_f64().unwrap_or(0.0).trunc());
        let hour = (at / HOUR).floor() as i64;
        let id = ev["id"].as_str().filter(|s| !s.is_empty());
        for key in hit {
            record_cell(&mut self.cells, key.to_owned(), model, hour, state, &kinds, id);
        }

        // Measured orchestration spend: explicit campaign tag takes precedence over seat/family orchestrator
        // matching so a row matching both is counted at most once and never misattributed to another budget.
        let campaign = ev["drain_campaign"]
            .as_str()
            .or_else(|| ev["api_credit_campaign"].as_str())
            .filter(|k| self.starts.contains_key(*k));
        if let Some(target) = campaign {
            if self.in_cycle(target, at) && seat != Some(target) && family != Some(target) {
                record_cell(&mut self.campaign_cells, target.to_owned(), model, hour, state, &kinds, id);
            }
        } else {
            for (budget_key, orch_set) in &self.orchestrators {
                let is_orch = seat.is_some_and(|s| orch_set.contains(s)) || family.is_some_and(|f| orch_set.contains(f));
                if is_orch && self.in_cycle(budget_key, at) {
                    record_cell(&mut self.orch_cells, budget_key.clone(), model, hour, state, &kinds, id);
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
            "starts": self.starts.iter().map(|(k, t)| (k.clone(), bits_json(*t))).collect::<Map<_, _>>(),
            "orchestrators": self.orchestrators,
            "seats": self.seats,
            "cells": save_cells(&self.cells),
            "campaign_cells": save_cells(&self.campaign_cells),
            "orch_cells": save_cells(&self.orch_cells),
            "vendor": self.vendor.iter().map(|(k, w)| (k.clone(), json!([bits_json(w.good), w.empty.iter().copied().map(bits_json).collect::<Vec<_>>()]))).collect::<Map<_, _>>(),
        })
    }

    fn load(doc: &Value) -> Option<Self> {
        if doc.get("v")?.as_u64()? != CHECKPOINT_V {
            return None;
        }
        let starts = doc.get("starts")?.as_object()?.iter()
            .map(|(k, t)| Some((k.clone(), bits_of(t)?))).collect::<Option<BTreeMap<_, _>>>()?;
        let mut orchestrators = BTreeMap::new();
        for (k, v) in doc.get("orchestrators")?.as_object()? {
            let set = v.as_array()?.iter().map(|o| o.as_str().map(str::to_owned)).collect::<Option<BTreeSet<_>>>()?;
            orchestrators.insert(k.clone(), set);
        }
        let seats = doc.get("seats")?.as_object()?
            .iter()
            .filter_map(|(seat, family)| family.as_str().map(|f| (seat.clone(), f.to_owned())))
            .collect();
        let cells = load_cells(doc.get("cells")?)?;
        let campaign_cells = load_cells(doc.get("campaign_cells")?)?;
        let orch_cells = load_cells(doc.get("orch_cells")?)?;
        let vendor = doc.get("vendor")?.as_object()?
            .iter()
            .map(|(k, w)| Some((k.clone(), VendorWord { good: bits_of(w.get(0)?)?, empty: w.get(1)?.as_array()?.iter().map(bits_of).collect::<Option<Vec<_>>>()? })))
            .collect::<Option<BTreeMap<_, _>>>()?;
        let needles = build_needles(&starts, &orchestrators, &seats);
        Some(Self { starts, orchestrators, seats, needles, cells, campaign_cells, orch_cells, vendor })
    }

    /// Rows a trim dropped were already summed; the fold keeps them and only its cursor moves.
    fn rebase(&mut self, _dropped: u64) -> bool {
        true
    }
}

const SPEND_FOLD_CACHE_CAP: usize = 8;

/// The earliest start bounds the cold seek only. Resume with the new starts before reading appends.
/// Keeps an in-memory cursor slot per ledger path so warm callers pay zero checkpoint reads when the ledger has not moved.
fn fold(
    root: &Path,
    s: &Settings,
    floor: f64,
    starts: BTreeMap<String, f64>,
    orchestrators: BTreeMap<String, BTreeSet<String>>,
    register: Option<&BTreeMap<String, crate::capacity::Seat>>,
) -> Result<SpendFold, String> {
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    type Entry = (PathBuf, LedgerCursor, SpendFold);
    static CACHE: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();

    let path = root.join(tokencost::LEDGER);
    if !ledger_resume::has_ledger(&path) {
        if let Ok(mut held) = CACHE.get_or_init(Default::default).lock() {
            held.retain(|(p, _, _)| p != &path);
        }
        return Err(format!("the proxy-usage ledger {} is not there", path.display()));
    }
    let seats = match register {
        Some(reg) => seat_families_from_register(reg),
        None => seat_families(root, s),
    };
    let ckpt = checkpoint_path(&path, CHECKPOINT);
    let cache = CACHE.get_or_init(Default::default);
    let mut slot: Option<(LedgerCursor, SpendFold)> = {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.iter().position(|(p, _, _)| p == &path).map(|i| {
            let (_, cur, fold) = held.remove(i);
            (cur, fold)
        })
    };
    if slot.is_none() {
        slot = ledger_resume::load(&ckpt);
    }
    if slot.as_mut().is_some_and(|(_, f)| f.orchestrators != orchestrators || f.seats != seats || !f.advance(&starts)) {
        slot = None;
    }
    fold_kept_since(&path, &ckpt, &mut slot, window_start(Some(floor)), || SpendFold::new(starts, orchestrators, seats),
                    |f, _, line| f.fold_line(line), |_| {})
        .map_err(|e| format!("the proxy-usage ledger {} did not fold: {e}", path.display()))?;
    match slot {
        Some((cur, f)) => {
            let out = f.clone();
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            fleetd_infra::filecache::hold_newest(&mut held, SPEND_FOLD_CACHE_CAP, (path, cur, f), |a, b| a.0 == b.0);
            Ok(out)
        }
        None => Err(format!("the proxy-usage ledger {} did not fold", path.display())),
    }
}

fn seat_families_from_register(register: &BTreeMap<String, crate::capacity::Seat>) -> BTreeMap<String, String> {
    register
        .iter()
        .filter_map(|(seat, seat_record)| seat_record.family.as_ref().ok().map(|family| (seat.clone(), family.clone())))
        .collect()
}

/// Each seat the register holds whose record names a family, as the authority on a ledger row's family. A register that
/// does not read, or a seat whose record names no family, holds nothing here: its rows keep the family word they carry.
fn seat_families(root: &Path, s: &Settings) -> BTreeMap<String, String> {
    crate::capacity::read_register_with_front(root, s)
        .map(|reg| seat_families_from_register(&reg))
        .unwrap_or_default()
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
    /// When the vendor began to refuse the key for an empty balance (module doc, THE VENDOR'S WORD): `remaining` is then 0.
    pub empty_since: Option<f64>,
    /// While the key's seats rest (the wall door): since when, and until when. To a first-day retry or renewal at EMPTY; else, with today's
    /// part spent (the bank under the reserve), to the next day's accrual.
    pub rest: Option<(f64, f64)>,
    pub refused_at: Option<f64>,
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
    let price = tokencost::model_price(model, Some(setting));
    // Each long request is past the step, so their sum is too, and is priced as one request.
    let usd = |sums: [f64; SLOTS.len()], request: bool| {
        let tokens: Map<String, Value> = SLOTS.iter().zip(sums).map(|(k, v)| ((*k).to_owned(), json!(v))).collect();
        tokencost::price(&Value::Object(tokens), Some(rates), price.as_ref(), request).usd
    };
    match usd(cell.kinds, false).zip(usd(cell.long, true)) {
        Some((base, long)) => base + long,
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
                            orchestration_usd: 0.0, drain_campaign_usd: 0.0, requests: 0, unread: 0, empty_since: None, rest: None,
                            refused_at: None,
                            gated: Some(format!("api credit {}: its only budget ended and no cycle follows it", b.key)) });
    };
    let setting = tokencost::setting_of(s);
    let rates = tokencost::ratios(Some(&setting));
    let days = ((cycle.end - cycle.start) / DAY).ceil().max(1.0) as usize;
    let mut per_day = vec![0.0; days];
    let (mut requests, mut unread, mut unpriced) = (0u64, 0u64, BTreeSet::new());
    // A row that names no model is priced as the key's latest one that does: one such row shut a whole key's gate. A
    // key with no named row stays unread.
    let usual = f.cells.keys().filter(|(k, m, _)| k == &b.key && !m.is_empty()).max_by_key(|(_, _, hour)| hour).map(|(_, m, _)| m);
    for ((key, model, hour), cell) in &f.cells {
        let at = *hour as f64 * HOUR;
        if key != &b.key || at + HOUR <= cycle.start || at > now {
            continue;
        }
        requests += cell.requests;
        unread += cell.unread;
        let priced_as = if model.is_empty() { usual.unwrap_or(model) } else { model };
        let usd = price_cell(priced_as, cell, &setting, rates, &mut unpriced);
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
    let vendor = f.vendor.get(&b.key);
    let empty_since = vendor.and_then(|w| w.empty_since(cycle.start, now));
    let remaining = if empty_since.is_some() { 0.0 } else { cycle.usd - spent };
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

    // THE DAY'S PART: a gate at row start alone held nobody back (one key spent $90 of an $18.60 day), so a family's
    // reserve aside, a key with its bank spent rests its seats until the next day adds to it.
    let day = cycle.start + today as f64 * DAY;
    let rest = empty_since.zip(vendor).map(|(at, word)| word.empty_rest(at, &cycle, now))
        .or_else(|| (bank < b.reserve && b.fallback_of.is_none()).then(|| (day, (day + DAY).min(cycle.end))));
    let base_gated = if let Some(at) = empty_since {
        Some(format!("api credit {}: the vendor says empty since {}", b.key, clock_day_hm(at)))
    } else if remaining < b.reserve {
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
        drain_usd, orchestration_usd, drain_campaign_usd, requests, unread, empty_since, rest,
        refused_at: rest.as_ref().and_then(|_| vendor.and_then(|w| w.refused_up_to(now))),
        gated,
    })
}

fn bank_days(_s: &Settings) -> f64 {
    BANK_DAYS
}

fn drain_days(s: &Settings) -> usize {
    s.number(DRAIN_KEY).filter(|d| d.is_finite() && *d >= 0.0).map_or(DRAIN_DAYS, |d| d.floor() as usize)
}

/// The modes a fallback key's family must read to open it; formerly `capacity.api_credit_fallback_modes`.
const FALLBACK_MODES: [&str; 1] = ["WALLED"];

/// The mode words that open a fallback key (upper-cased; UNKNOWN never opens one).
fn fallback_modes(_s: &Settings) -> Vec<String> {
    FALLBACK_MODES.iter().map(|m| (*m).to_owned()).collect()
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
                "{head}: {f} reads mode {mode}, which is not a wall (fallback opens on {})", self.opens.join(", "))),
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
    /// Each key whose word names its vendor account, with what that account held.
    pub shared: BTreeMap<String, (String, f64)>,
    /// Keys whose word names fallback_of= but does not parse, each with why: held at 0 lanes, never ungated.
    pub broken: BTreeMap<String, String>,
    /// Words that did not parse, each with why: said on the board, never a silent drop.
    pub unread_words: Vec<String>,
}

impl Credit {
    /// Read the budgets and the spend at `now`; no budget word reads nothing (the shipped default).
    pub fn load(root: &Path, s: &Settings, now: f64) -> Credit {
        Self::load_with_register(root, s, now, None)
    }

    /// [`Self::load`] reusing a seat register the caller already read (avoids a duplicate directory walk).
    pub(crate) fn load_with_register(
        root: &Path,
        s: &Settings,
        now: f64,
        register: Option<&BTreeMap<String, crate::capacity::Seat>>,
    ) -> Credit {
        let (budgets, unread_words, broken) = budgets(s);
        if budgets.is_empty() {
            return Credit { accounts: BTreeMap::new(), fallbacks: BTreeMap::new(), shared: BTreeMap::new(), broken, unread_words };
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
        // Ended keys still claim explicit campaign tags, but no longer accumulate spend.
        let starts: BTreeMap<_, _> = budgets.iter().map(|b| (b.key.clone(), b.cycle(now).map_or(f64::MAX, |c| c.start))).collect();
        let floor = starts.values().copied().fold(now, f64::min);
        let orchestrators: BTreeMap<String, BTreeSet<String>> = budgets
            .iter()
            .filter(|b| !b.orchestrators.is_empty())
            .map(|b| (b.key.clone(), b.orchestrators.clone()))
            .collect();
        let folded = fold(root, s, floor, starts, orchestrators, register);
        let accounts = budgets.iter()
            .map(|b| (b.key.clone(), folded.as_ref().map_err(Clone::clone).and_then(|f| account(b, f, s, now, bank_days(s), drain_days(s)))))
            .collect();
        let shared = budgets.iter().filter_map(|b| Some((b.key.clone(), b.account.clone()?))).collect();
        Credit { accounts, fallbacks, shared, broken, unread_words }
    }

    /// No key reads and none is held: nothing here gates any seat.
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty() && self.broken.is_empty()
    }

    /// The key that names `seat` (its own, else its family's), read or held as broken.
    fn key_of<'a>(&self, seat: &'a str, family: Option<&'a str>) -> Option<&'a str> {
        [Some(seat), family].into_iter().flatten().find(|k| self.accounts.contains_key(*k) || self.broken.contains_key(*k))
    }

    /// [`Account::rest`] of the key of a seat of `family`; `Some(None)` for a key read as open, None for an unread one and
    /// a seat no key names.
    pub fn empty(&self, seat: &str, family: Option<&str>) -> Option<Option<CreditRest>> {
        let a = self.accounts.get(self.key_of(seat, family)?)?.as_ref().ok()?;
        Some(a.rest.map(|(since, until)| CreditRest {
            since, until,
            retry_after_renewal: (a.empty_since.is_some() && until < a.cycle.end).then_some(since - a.cycle.start),
            refused_at: a.refused_at,
        }))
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

    pub fn remaining(&self, seat: &str, family: Option<&str>) -> Option<f64> {
        let key = self.key_of(seat, family)?;
        if self.broken.contains_key(key) {
            return None;
        }
        let own = self.accounts.get(key)?.as_ref().ok()?.remaining;
        let Some((name, held)) = self.shared.get(key) else { return Some(own) };
        let mut spent = 0.0;
        for (_, got) in self.accounts.iter().filter(|(k, _)| self.shared.get(*k).is_some_and(|(n, _)| n == name)) {
            spent += got.as_ref().ok()?.spent;
        }
        Some(own.min((*held - spent).max(0.0)))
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
        let mut out: Vec<String> = self.accounts.iter().filter(|(key, _)| !self.shared.contains_key(*key)).map(|(key, got)| {
            let fallback = self.fallbacks.get(key);
            let held = fallback.and_then(|f| f.held(key));
            let clause = fallback.map_or_else(String::new, |f| f.clause(got.as_ref().ok()));
            match got {
            Ok(Account { empty_since: Some(at), spent, cycle, .. }) =>
                format!("  api-credit {key}: EMPTY, the vendor says empty since {}; fleet counted {} of {}, cycle resets {}{clause}; 0 lanes, no wake",
                        clock_day_hm(*at), money(*spent), money(cycle.usd), day_text(cycle.end)),
            Ok(a) => format!("  api-credit {key}: {}/{} spent ({} left, counted by fleet, not read at the vendor), {} banked allowance ({}/day, reserve {}), cycle resets {}{}{}{}{}",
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
        // ONE ACCOUNT, ONE SUM: its keys spend the same dollars, so what is left is the account's and each key shows its part.
        for (name, held) in self.shared.values().map(|(name, held)| (name, *held)).collect::<BTreeMap<_, _>>() {
            let parts: Vec<_> = self.accounts.iter().filter(|(key, _)| self.shared.get(*key).is_some_and(|(n, _)| n == name)).collect();
            let spent: f64 = parts.iter().filter_map(|(_, got)| got.as_ref().ok()).map(|a| a.spent).sum();
            let unread = if parts.iter().any(|(_, got)| got.is_err()) { ", a key UNKNOWN" } else { "" };
            out.push(format!("  api-credit account {name}: {} of {} spent, {} left, counted by fleet{unread}", money(spent), money(held), money((held - spent).max(0.0))));
            out.extend(parts.iter().map(|(key, got)| match got {
                Ok(a) => format!("    {key}: {} of it{}", money(a.spent), a.empty_since.map_or_else(
                    || a.gated.as_ref().map_or_else(String::new, |why| format!("; 0 lanes, no wake: {why}")),
                    |at| format!("; EMPTY, the vendor says empty since {}; 0 lanes, no wake", clock_day_hm(at)))),
                Err(why) => format!("    {key}: UNKNOWN ({why}); 0 lanes, no wake"),
            }));
        }
        out.extend(self.broken.iter().map(|(key, why)| format!("  api-credit {key}: 0 lanes, no wake: {why}")));
        out.extend(self.unread_words.iter().map(|why| format!("  api-credit word UNKNOWN ({BUDGETS_KEY}): {why}")));
        out
    }

    /// The board document's `api_credit` block.
    pub fn json(&self) -> Value {
        let mut accounts: Map<String, Value> = self.accounts.iter().map(|(k, got)| (k.clone(), match got {
            Ok(a) => {
                let overhead = a.check_orchestration_overhead(a.orchestration_usd).ok();
                json!({"state": if a.empty_since.is_some() { "empty" } else { "measured" }, "empty_since": a.empty_since, "spent": a.spent, "budget": a.cycle.usd, "remaining": a.remaining, "banked": a.banked,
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
