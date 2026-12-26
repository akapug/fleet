//! It composes readings the planner already holds: each account's own readings (its fold row's `trail`, the
//! antigravity logins' `weekly_meter.history`), and what ran: the TOKENS two passes already fold ([`publish`]:
//! Claude's transcripts, agentcost.rs; Codex's requests, codexbudget.rs), or, where none are recorded, the helpers
//! of the minute record. Burn follows tokens, so helper-hours are the weak unit, with a wider factor. The accounts
//! of one pool are judged together, by what they lost in sum: a transcript names no account, and a pool drawn in
//! turn loses on one meter at a time. The usual cost is the pool's own of 48 hours, held against the one noted
//! before them ([`LoopTest::noted`]): a meter that stays wrong agrees with itself after a day, never with what was
//! noted while it was right. The verdict rides the family's mode row (`Mode::loop_test`).

use crate::modes::family_word;
use crate::pools::Pool;
use crate::settings::Settings;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const HOUR: f64 = 3600.0;
/// The last hour is judged, or as much more as it takes to expect `least` percent, up to this.
const SPAN_MAX_S: f64 = 6.0 * HOUR;
const SPAN_STEP_S: f64 = 300.0;
/// The record of what ran misses at most this between two counts; past it that stretch is UNKNOWN.
const COUNT_GAP_S: f64 = 1200.0;
/// The usual cost needs this many stretches of its own; how far back a trail reaches.
const USUAL_MIN: usize = 3;
pub(crate) const TRAIL_S: f64 = 48.0 * HOUR;
/// A meter shows whole percents: what it shows is within half of one of what was lost.
const ROUNDING: f64 = 0.5;
/// A closed pool's usual cost is noted this often. A meter that is wrong for all of [`TRAIL_S`] makes its error its
/// own usual cost; the newest note from before those hours is what it is held against.
const NOTE_S: f64 = 6.0 * HOUR;

/// One reading of an account: (when, percent used, its reset).
pub(crate) type Reading = (f64, f64, Option<f64>);

/// What the loop test said of one pool: closed, open or unknown, and what it rests on.
#[derive(Clone, Debug, PartialEq, Default, serde::Serialize)]
pub struct LoopTest {
    /// `closed`, `open` or `unknown`.
    pub verdict: String,
    /// Why it is unknown or open; empty when closed.
    pub why: String,
    /// The accounts that lost something, by their place in the pool (1, 2, ...): never a login.
    pub accounts: Vec<usize>,
    /// Percent the helpers that ran should have cost, and percent the accounts lost, over `from`..`to`.
    pub expected_pct: Option<f64>,
    pub seen_pct: Option<f64>,
    pub from: Option<f64>,
    /// The minute of the newest reading.
    pub to: Option<f64>,
    /// What ran in that span, in `unit`: `million tokens`, or `helper-hours` (the weak unit).
    pub ran: Option<f64>,
    pub unit: &'static str,
    /// The pool's usual percent per unit, and the stretches it is the median of.
    pub usual: Option<f64>,
    pub usual_n: usize,
    /// The usual cost as it was noted, (when, percent per unit, unit): from the newest one older than [`TRAIL_S`] to now. An
    /// open pool notes nothing, so an error cannot become the yardstick by lasting.
    pub noted: Vec<(f64, f64, String)>,
    /// The last reading that said open: nothing is noted for [`NOTE_S`] after it.
    pub open_last: Option<f64>,
    /// The reading that first said open, while it stays open.
    pub open_since: Option<f64>,
    /// The size holds: unknown, or open on a second reading.
    pub holds: bool,
    /// The setting lets it hold (`on`); in shadow it only says so.
    pub acts: bool,
}

impl LoopTest {
    fn unknown(why: impl Into<String>) -> LoopTest {
        LoopTest { verdict: "unknown".into(), why: why.into(), holds: true, ..LoopTest::default() }
    }

    /// Whether the size may not move now.
    pub fn stops(&self) -> bool {
        self.holds && self.acts
    }

    /// Whether the ledger must hold this verdict (`last` is what it holds): the next pass, or the next start, reads its
    /// verdict, whether it holds, and the usual costs it noted.
    pub(crate) fn news(&self, last: &Value) -> bool {
        last["verdict"] != json!(self.verdict) || last["holds"] != json!(self.holds) || last["noted"] != json!(self.noted)
    }

    /// The one line for people: in shadow it says what it would do.
    pub fn said(&self) -> String {
        let who = match self.accounts.as_slice() {
            [] => "pool".to_owned(),
            [one] => format!("account {one}"),
            many => format!("accounts {}", many.iter().map(usize::to_string).collect::<Vec<_>>().join("+")),
        };
        let does = match (self.holds, self.acts) {
            (true, true) => "holding",
            (true, false) => "would hold (shadow)",
            (false, _) if self.verdict == "open" => "open once, the next reading decides",
            (false, _) => "closed",
        };
        match (self.expected_pct, self.seen_pct, self.from, self.to) {
            (Some(e), Some(seen), Some(from), Some(to)) => {
                let weak = (self.unit == HELPERS).then(|| "by helper-hours, the weak unit".to_owned());
                let notes: Vec<String> = Some(self.why.clone()).filter(|w| !w.is_empty()).into_iter().chain(weak).collect();
                let why = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join("; ")) };
                format!("{who}: expected {e:.0} percent, seen {seen:.0} in {:.1}h{why}: {does}", (to - from) / HOUR)
            }
            _ => format!("{who}: {}: {does}", self.why),
        }
    }
}

/// What the test reads by: how far seen may be from expected either way, and the fewest percent worth comparing.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cfg {
    pub factor: f64,
    pub least: f64,
    pub drop: f64,
    pub fresh_s: f64,
}

impl Cfg {
    /// The settings for `family`: `capacity.loop_test.by_meter` (`family=FACTOR:LEAST`) over the general ones, whose factor
    /// is the wider `weak_factor` where what ran is counted in helper-hours.
    pub(crate) fn of(family: &str, unit: &str, s: &Settings) -> Cfg {
        let num = |k: &str, d: f64| s.number(k).filter(|n| n.is_finite()).unwrap_or(d);
        let own = s.words("capacity.loop_test.by_meter").iter().find_map(|w| {
            let (head, rest) = w.split_once('=')?;
            let (factor, least) = rest.split_once(':')?;
            let number = |w: &str| w.trim().parse::<f64>().ok().filter(|n| n.is_finite());
            (family_word(head.trim(), s) == family).then(|| Some((number(factor)?, number(least)?))).flatten()
        });
        let factor = if unit == HELPERS { num("capacity.loop_test.weak_factor", 2.0) } else { num("capacity.loop_test.factor", 1.5) };
        let (factor, least): (f64, f64) = own.unwrap_or((factor, num("capacity.loop_test.least_pct", 3.0)));
        Cfg { factor: factor.max(1.0), least: least.max(1.0), drop: num("capacity.runway_min_refill_pct", 5.0),
              fresh_s: num("poolfold.fresh_s", 1200.0) }
    }
}

/// The tokens one source's fold counted: (start of a slot, its length, where they were spent, tokens), all of them from
/// `from` to `upto`. A place is a transcript's project folder (Claude) or a seat (Codex).
#[derive(Default)]
pub(crate) struct Spent {
    pub from: f64,
    pub upto: f64,
    pub slots: Vec<(f64, f64, String, f64)>,
}

type Published = BTreeMap<(PathBuf, &'static str), Arc<Spent>>;
static SPENT: Mutex<Published> = Mutex::new(BTreeMap::new());

/// A fold that caught up says what `family` spent: held in the process that folds, no file and no second scan.
pub(crate) fn publish(root: &Path, family: &'static str, spent: Spent) {
    SPENT.lock().unwrap_or_else(|p| p.into_inner()).insert((root.to_path_buf(), family), Arc::new(spent));
}

fn spent(root: &Path, family: &str) -> Option<Arc<Spent>> {
    let held = SPENT.lock().unwrap_or_else(|p| p.into_inner());
    held.iter().find(|((r, f), _)| r == root && *f == family).map(|(_, v)| Arc::clone(v))
}

/// Whose spending a pool's is: the seats and projects of a homed pool, or everybody but the `homed` ones.
pub(crate) struct Scope {
    /// Projects homed to a pool of their own, by their registry name, and their seats.
    pub projects: Vec<String>,
    pub seats: Vec<String>,
    /// Every registered project and its path.
    pub paths: Arc<Paths>,
    /// This pool is theirs (else it is the shared one).
    pub homed: bool,
}

/// (project, its path), as registry.json has them.
pub(crate) type Paths = Vec<(String, String)>;

/// The registry's projects, read again only when the file changed.
pub(crate) fn project_paths(root: &Path) -> Arc<Paths> {
    type Held = (PathBuf, std::time::SystemTime, Arc<Paths>);
    static HELD: Mutex<Option<Held>> = Mutex::new(None);
    let file = root.join("registry.json");
    let Ok(changed) = std::fs::metadata(&file).and_then(|m| m.modified()) else { return Arc::default() };
    let mut held = HELD.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, _, paths)) = held.as_ref().filter(|h| h.0 == file && h.1 == changed) {
        return Arc::clone(paths);
    }
    let doc = fleetd_infra::fs::read_no_follow(&file, 4 << 20, true).ok().and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok());
    let paths = doc.as_ref().and_then(|d| d["projects"].as_object()).into_iter().flatten()
        .filter_map(|(name, p)| Some((name.clone(), p["path"].as_str()?.trim_end_matches('/').to_owned()))).collect();
    let paths: Arc<Paths> = Arc::new(paths);
    *held = Some((file, changed, Arc::clone(&paths)));
    paths
}

impl Scope {
    /// Whether what was spent at `place`, a seat's name (Codex) or a transcript folder (Claude), is this pool's.
    fn holds(&self, place: &str) -> bool {
        let seat = self.seats.iter().any(|n| place == n || place.ends_with(&format!("-seats-{n}")));
        // The folder spells a whole path with dashes, so a name found in it proves nothing: the registered project with the
        // longest path that leads to it owns it, and that path is held part by part against the homed projects' own.
        let owner = || self.paths.iter().filter(|p| leads_to(&p.1, place)).max_by_key(|p| p.1.len());
        let ours = |path: &str| self.paths.iter().any(|(n, p)| self.projects.contains(n) && Path::new(path).starts_with(p));
        (seat || owner().is_some_and(|o| ours(&o.1))) == self.homed
    }
}

/// Whether `folder` spells `path`, or something under or beside it (`<path>-wt/LANE`), the way a transcript folder does.
fn leads_to(path: &str, folder: &str) -> bool {
    let path: String = path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    path.len() > 1 && folder.match_indices(&path).any(|(at, _)| {
        (at == 0 || folder[..at].ends_with('-')) && matches!(folder.as_bytes().get(at + path.len()), None | Some(b'-'))
    })
}

/// The verdict on `family`'s `rooms` as its mode row carries it, or None with `capacity.loop_test.mode` off.
#[allow(clippy::too_many_arguments)]
pub(crate) fn of(root: &Path, family: &str, rooms: &[&Pool], scope: &Scope, samples: &[(f64, f64)], last: &Value, s: &Settings, now: f64) -> Option<LoopTest> {
    let acts = match s.text("capacity.loop_test.mode").as_str() {
        "on" => true,
        "off" => return None,
        _ => false,
    };
    let ran = match spent(root, family) {
        Some(tokens) => Ran::tokens(&tokens, |place| scope.holds(place)),
        None => Ran::helpers(samples),
    };
    Some(LoopTest { acts, ..judge(&accounts(rooms), &ran, last, now, Cfg::of(family, ran.unit, s)) })
}

/// An account's readings as its fold row carries them: the first one, each that moved its level, and the last (with its
/// reset), over the last [`TRAIL_S`]. `[[at, used_pct], ..., [at, used_pct, reset_at]]`.
pub(crate) fn trail(pts: &[Reading], now: f64) -> Value {
    let near: Vec<&Reading> = pts.iter().filter(|p| p.0 <= now && now - p.0 <= TRAIL_S).collect();
    let mut out: Vec<Value> = Vec::new();
    let mut level = f64::NAN;
    for (i, p) in near.iter().enumerate() {
        if i + 1 == near.len() {
            out.push(json!([p.0.round(), p.1, p.2]));
        } else if p.1 != level {
            out.push(json!([p.0.round(), p.1]));
        }
        level = p.1;
    }
    Value::Array(out)
}

fn readings(rows: &Value) -> Vec<Reading> {
    rows.as_array().into_iter().flatten().filter_map(|r| Some((r[0].as_f64()?, r[1].as_f64()?, r[2].as_f64()))).collect()
}

/// An account as the pool lists it: what proves WHICH login it is (account key, account id, login digest) and its readings.
pub(crate) struct Listed {
    pub ids: Vec<String>,
    pub pts: Vec<Reading>,
}

/// The accounts of a family's paid pools, in the order the pools list them.
pub(crate) fn accounts(rooms: &[&Pool]) -> Vec<Listed> {
    let mut out = Vec::new();
    for p in rooms.iter().filter(|p| p.room.get("meter").and_then(Value::as_str) != Some(crate::modes::FREE_METER)) {
        if let Some(m) = p.room.get("weekly_meter").filter(|m| m["history"].is_array()) {
            let mut rows: Vec<Reading> = readings(&m["history"]).into_iter().map(|r| (r.0, 100.0 * (1.0 - r.1), None)).collect();
            if let Some(last) = rows.last_mut() {
                last.2 = m["reset"].as_f64();
            }
            let ids = p.room.get("account_id").into_iter().chain(p.room.get("login_digests").and_then(Value::as_array).into_iter().flatten());
            out.push(Listed { ids: proofs(ids), pts: rows });
        } else if let Some(rows) = p.room.get("fold").and_then(|f| f["accounts"].as_array()) {
            out.extend(rows.iter().map(|a| Listed { ids: proofs(a.get("key")), pts: readings(&a["trail"]) }));
        }
    }
    out
}

fn proofs<'a>(said: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    said.into_iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

const TOKENS: &str = "million tokens";
const HELPERS: &str = "helper-hours";

/// THE UNIT: what ran, added up over its record. What burn follows is this one struct's to say, and nothing else here
/// changes with it.
pub(crate) struct Ran {
    unit: &'static str,
    at: Vec<f64>,
    sum: Vec<f64>,
    /// The end of each stretch the record missed.
    gaps: Vec<(f64, f64)>,
}

impl Ran {
    /// The tokens spent where `mine` says so, each slot's spread evenly over it. A slot that began before the record counts
    /// by its part inside it; one that still runs holds only what was spent by now.
    fn tokens(spent: &Spent, mine: impl Fn(&str) -> bool) -> Ran {
        let mut rates: BTreeMap<i64, f64> = BTreeMap::new();
        let mut asked: BTreeMap<&str, bool> = BTreeMap::new();
        let (from, upto) = (spent.from.round() as i64, spent.upto.round() as i64);
        for (start, len, place, tokens) in &spent.slots {
            let (start, end) = (start.round() as i64, ((start + len).round() as i64).min(upto));
            if end > start.max(from) && *asked.entry(place).or_insert_with(|| mine(place)) {
                let rate = tokens / 1e6 / (end - start) as f64;
                *rates.entry(start.max(from)).or_default() += rate;
                *rates.entry(end).or_default() -= rate;
            }
        }
        rates.entry(upto).or_default();
        let mut ran = Ran { unit: TOKENS, at: vec![from as f64], sum: vec![0.0], gaps: Vec::new() };
        let (mut before, mut rate, mut sum) = (from, 0.0_f64, 0.0);
        for (at, change) in rates {
            sum += rate.max(0.0) * (at - before) as f64;
            (before, rate) = (at, rate + change);
            ran.at.push(at as f64);
            ran.sum.push(sum);
        }
        ran
    }

    /// Helper-hours, by the minute record's counts.
    fn helpers(samples: &[(f64, f64)]) -> Ran {
        let mut pts: Vec<(f64, f64)> = samples.iter().copied().filter(|(t, n)| t.is_finite() && n.is_finite() && *n >= 0.0).collect();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut ran = Ran { unit: HELPERS, at: Vec::with_capacity(pts.len()), sum: Vec::with_capacity(pts.len()), gaps: Vec::new() };
        for (i, p) in pts.iter().enumerate() {
            let more = if i == 0 { 0.0 } else {
                let before = pts[i - 1];
                if p.0 - before.0 > COUNT_GAP_S {
                    ran.gaps.push((before.0, p.0));
                }
                0.5 * (before.1 + p.1) * (p.0 - before.0) / HOUR
            };
            ran.at.push(p.0);
            ran.sum.push(ran.sum.last().copied().unwrap_or(0.0) + more);
        }
        ran
    }

    fn upto(&self, t: f64) -> f64 {
        let i = self.at.partition_point(|x| *x <= t);
        match (i.checked_sub(1), self.at.get(i)) {
            (None, _) => 0.0,
            (Some(b), None) => self.sum[b],
            (Some(b), Some(next)) => self.sum[b] + (self.sum[i] - self.sum[b]) * (t - self.at[b]) / (next - self.at[b]),
        }
    }

    /// The work run in `from`..`to`, None where the record does not cover it.
    fn between(&self, from: f64, to: f64) -> Option<f64> {
        let (first, last) = (*self.at.first()?, *self.at.last()?);
        let covered = first <= from + COUNT_GAP_S && last >= to - COUNT_GAP_S && !self.gaps.iter().any(|g| g.0 < to && g.1 > from);
        covered.then(|| self.upto(to) - self.upto(from))
    }
}

/// An account's losses (when seen, percent) and the readings on which it refilled.
fn moves(pts: &[Reading], drop: f64) -> (Vec<(f64, f64)>, Vec<f64>) {
    let (mut lost, mut refills) = (Vec::new(), Vec::new());
    let Some(mut level) = pts.first().map(|p| p.1) else { return (lost, refills) };
    for p in &pts[1..] {
        if p.1 < level - drop {
            refills.push(p.0);
            level = p.1;
        } else if p.1 > level {
            lost.push((p.0, p.1 - level));
            level = p.1;
        }
    }
    (lost, refills)
}

/// An account's readings in one judgement: its place in the pool, the readings, its losses and its refills.
struct Account {
    place: usize,
    ids: Vec<String>,
    pts: Vec<Reading>,
    lost: Vec<(f64, f64)>,
    refills: Vec<f64>,
}

impl Account {
    fn newest(&self) -> &Reading {
        &self.pts[self.pts.len() - 1]
    }

    fn lost_in(&self, from: f64, to: f64) -> bool {
        self.lost.iter().any(|l| l.0 > from && l.0 <= to)
    }
}

/// Two accounts that carry one proof of identity: one login listed twice. Equal readings are no proof, as two accounts
/// drawn evenly read alike.
fn twins(all: &[Account]) -> Option<(usize, usize)> {
    all.iter().enumerate().find_map(|(i, a)| all[i + 1..].iter().find(|b| a.ids.iter().any(|id| b.ids.contains(id))).map(|b| (a.place, b.place)))
}

/// The verdict on one pool at `now`: its `accounts`' readings against what `ran` on it, and `last`, the verdict its ledger
/// row holds (open counts once per reading), with the usual costs noted on it.
pub(crate) fn judge(accounts: &[Listed], ran: &Ran, last: &Value, now: f64, cfg: Cfg) -> LoopTest {
    let mut noted: Vec<(f64, f64, String)> = last["noted"].as_array().into_iter().flatten()
        .filter_map(|n| Some((n[0].as_f64()?, n[1].as_f64().filter(|u| *u > 0.0)?, n[2].as_str()?.to_owned()))).collect();
    let before = noted.iter().rev().find(|n| n.2 == ran.unit && now - n.0 > TRAIL_S).cloned();
    let mut out = verdict(accounts, ran, last, now, cfg, None);
    if let Some(usual) = out.usual.filter(|_| out.verdict == "closed") {
        if let Some((at, was, _)) = &before {
            // By the usual cost from before these hours too: a meter that turned wrong within them moves the median only
            // halfway first, and what it lost would close against that.
            let then = verdict(accounts, ran, last, now, cfg, Some(*was));
            if then.verdict == "open" || usual > cfg.factor * was || usual * cfg.factor < *was {
                let since = last["open_since"].as_f64().filter(|_| last["verdict"] == "open").or(out.to).unwrap_or(now);
                let ago = (now - at) / HOUR;
                let why = if usual > cfg.factor * was || usual * cfg.factor < *was {
                    format!("its usual cost is {:.1} times that of {ago:.0} hours ago, {usual:.4} against {was:.4} percent per {}",
                            usual / was, if ran.unit == TOKENS { "million tokens" } else { "helper-hour" })
                } else {
                    format!("{} by its usual cost of {ago:.0} hours ago", then.why)
                };
                out = LoopTest { verdict: "open".into(), why, usual: Some(usual), open_since: Some(since),
                                 holds: out.to.is_some_and(|to| to > since), ..if then.verdict == "open" { then } else { out } };
            } else if then.verdict == "unknown" {
                out = then;
            }
        } else {
            out.why = "agrees with its last 48 hours, but no usual cost from before them is noted yet".into();
            (out.verdict, out.holds) = ("unknown".into(), true);
        }
    }
    // The ledger is not written on every open pass, so an open row's own `open_last` may be hours old after a restart: the
    // pool was open until this reading.
    out.open_last = if out.verdict == "open" || last["verdict"] == "open" { out.to.or(Some(now)) } else { last["open_last"].as_f64() };
    if let Some(usual) = out.usual.filter(|_| out.verdict == "closed" || (before.is_none() && out.verdict == "unknown" && out.expected_pct >= Some(cfg.least))) {
        if out.open_last.is_none_or(|t| now - t >= NOTE_S) && !noted.iter().any(|n| n.2 == ran.unit && now - n.0 < NOTE_S) {
            noted.push((now.round(), usual, ran.unit.to_owned()));
        }
    }
    noted.retain(|n| n.2 != ran.unit || before.as_ref().is_none_or(|b| n.0 >= b.0));
    LoopTest { noted, ..out }
}

/// The verdict by the pool's last [`TRAIL_S`] alone, or by the usual cost `given`.
fn verdict(accounts: &[Listed], ran: &Ran, last: &Value, now: f64, cfg: Cfg, given: Option<f64>) -> LoopTest {
    let all: Vec<Account> = accounts.iter().enumerate().filter_map(|(i, listed)| {
        let mut pts: Vec<Reading> = listed.pts.iter().copied().filter(|p| p.0 <= now && now - p.0 <= TRAIL_S && p.1.is_finite()).collect();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (lost, refills) = moves(&pts, cfg.drop);
        (!pts.is_empty()).then_some(Account { place: i + 1, ids: listed.ids.clone(), pts, lost, refills })
    }).collect();
    if all.is_empty() {
        return LoopTest::unknown("no reading of any account");
    }
    // The newest minute every account that is being drawn was read: a later reading of an idle one says nothing of it.
    let drawn = all.iter().filter(|a| a.lost_in(now - 2.0 * HOUR, now)).map(|a| a.newest().0).reduce(f64::min);
    let to = drawn.unwrap_or_else(|| all.iter().map(|a| a.newest().0).fold(f64::NEG_INFINITY, f64::max));
    let hour = to - HOUR;
    let places = |from: f64| -> Vec<usize> { all.iter().filter(|a| a.lost_in(from, to)).map(|a| a.place).collect() };
    let unknown = |why: String| LoopTest { accounts: places(hour), to: Some(to), unit: ran.unit, ..LoopTest::unknown(why) };
    if now - to > cfg.fresh_s {
        return unknown(format!("last read {:.0} minutes ago", (now - to) / 60.0));
    }
    if let Some((a, b)) = twins(&all) {
        return unknown(format!("accounts {a} and {b} carry one identity, one login counted twice"));
    }
    if let Some(a) = all.iter().find(|a| a.refills.iter().any(|t| *t > hour)) {
        return unknown(format!("account {} refilled within the hour", a.place));
    }
    if let Some(a) = all.iter().find(|a| a.newest().2.is_some_and(|r| r <= now && now - r < SPAN_MAX_S)) {
        return unknown(format!("account {}'s refill is due and not read yet", a.place));
    }
    // An account that starts to lose after hours of none is the one we switched to.
    let switched = all.iter().find(|a| a.pts[0].0 < to - SPAN_MAX_S && a.lost_in(hour, to) && !a.lost_in(to - SPAN_MAX_S, hour));
    if let Some(a) = switched {
        return unknown(format!("switched to account {} within the hour", a.place));
    }
    let mut lost: Vec<(f64, f64)> = all.iter().flat_map(|a| a.lost.iter().copied()).filter(|l| l.0 <= to).collect();
    lost.sort_by(|a, b| a.0.total_cmp(&b.0));
    // The usual cost: each stretch in which the pool lost `least` percent, from one step of a meter to another, so no part
    // of a percent is guessed; the last hour is not its own yardstick.
    let (mut costs, mut from, mut sum) = (Vec::new(), None, 0.0);
    for (t, pct) in lost.iter().copied().filter(|l| l.0 <= hour) {
        let Some(start) = from else { from = Some(t); continue };
        sum += pct;
        if sum >= cfg.least {
            costs.extend(ran.between(start, t).filter(|n| *n > 0.0).map(|n| sum / n));
            (from, sum) = (Some(t), 0.0);
        }
    }
    costs.sort_by(f64::total_cmp);
    if ran.between(hour, to).is_none() {
        return unknown("what ran in the last hour was not counted".into());
    }
    if costs.len() < USUAL_MIN {
        return LoopTest { usual_n: costs.len(), ..unknown(format!("its usual cost rests on {} of {USUAL_MIN} stretches", costs.len())) };
    }
    let n = costs.len();
    let usual = given.unwrap_or(if n % 2 == 1 { costs[n / 2] } else { 0.5 * (costs[n / 2 - 1] + costs[n / 2]) });
    // The shortest stretch in which `least` percent are expected, never under the hour.
    let (mut start, mut done) = (hour, ran.between(hour, to).unwrap_or(0.0));
    while done * usual < cfg.least && to - start < SPAN_MAX_S {
        let Some(more) = ran.between(start - SPAN_STEP_S, to) else { break };
        (start, done) = (start - SPAN_STEP_S, more);
    }
    if let Some(a) = all.iter().find(|a| a.refills.iter().any(|t| *t > start)) {
        return unknown(format!("account {} refilled within the {:.1} hours it takes to see {:.0} percent", a.place, (to - start) / HOUR, cfg.least));
    }
    let expected = done * usual;
    let seen: f64 = lost.iter().filter(|l| l.0 > start).map(|l| l.1).sum();
    let out = LoopTest { accounts: places(start), expected_pct: Some(expected), seen_pct: Some(seen), from: Some(start), to: Some(to),
                         ran: Some(done), unit: ran.unit, usual: Some(usual), usual_n: n, ..LoopTest::default() };
    let over = seen - ROUNDING > cfg.factor * expected.max(cfg.least);
    if expected < cfg.least && !over {
        return LoopTest { verdict: "unknown".into(), why: format!("under {:.0} percent to see", cfg.least), holds: true, ..out };
    }
    if !over && seen + ROUNDING >= expected / cfg.factor {
        return LoopTest { verdict: "closed".into(), ..out };
    }
    let since = last["open_since"].as_f64().filter(|_| last["verdict"] == "open").unwrap_or(to);
    let times = if over { format!("{:.1} times too much", seen / expected.max(0.1)) } else { format!("{:.1} times too little", expected / seen.max(ROUNDING)) };
    LoopTest { verdict: "open".into(), why: times, open_since: Some(since), holds: to > since, ..out }
}

#[cfg(test)]
#[path = "looptest_tests.rs"]
mod tests;
