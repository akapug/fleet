//! THE RULE (`verdict`, review-cured): over the last `seats.proxy_dead_window_s` of a seat's own proxy-usage rows (the
//! seat-health api fold's retained rows — an incremental cursor, never a ledger rescan), count requests, successes and
//! failures by class. A request fleet's own key gate answered is neither (the limiter doing its job).
//!   - WALL: at least `seats.proxy_dead_min_requests` requests, none succeeded, and the vendor's rate-limit or overload
//!     answers (`is_upstream_overload`) outnumber every other failure class at a floor — a tenth of the request minimum,
//!     at least 3 — so one stray 429 in a window of cancels is thin evidence, not a wall. A client cancel (499) is
//!     neither for nor against: it is the harness timing out a request the proxy was still retrying.
//!   - DEAD: as many requests, none succeeded, and the failures are another class (or the overload answers are too few
//!     or do not dominate). Said on the seat's api reading, never stated: a wall says "the account or service refuses
//!     it", which a 400 is not.
//!   - None otherwise: too few requests, or one went through.
//!
//! THE HOLD: a provider can throttle by HOLDING a request open (keepalives, no token) instead of answering 429. One
//! "Input tokens per minute limit exceeded" 429, then every ~513k-token request held until Claude Code cancelled it
//! at 339-360 s, for an hour: about four requests in the dead window, far under its request minimum, so the seat
//! read busy and nothing was walled. A held request is its own class (`fleetd_seats::health:: HOLD_CLASS`, counted
//! with the overload answers), and a window with no success, at least one hold and at least `seats.proxy_hold_min`
//! rate-limit, overload or hold answers outnumbering every other failure is a WALL whatever the request count. Its
//! words carry the provider's own (`ApiState::said`) and the until it gives: its Retry-After, else the next minute
//! boundary its per-minute limit documents. A wall it states is paged once to the seat's lead (`Page`).
//!
//! THE WALL (`state`): a WALL appends one programmatic row to the usage-stated ledger (`stated::append`, by `proxywall`,
//! account `proxy-dead`, family the seat, window 5h, 100% used) whose reset is one window ahead, or the proxy's own
//! Retry-After when later. Every stated-wall reader then holds the seat. It is RESTATED while the condition holds, once
//! the standing row is past half its window; a success at or after the wall's own read LIFTS it with a 0% row, written
//! only over a wall this writer stated (a person's or another reader's wall is theirs). A seat that stops sending under
//! its wall restates nothing, so its wall runs out after one window and the seat is tried again.
//!
//! WHAT IS PORTED HERE: `tally`, `verdict`, `words`, `state`, the `Reader.proxy_wall` composition (`proxy_wall`) over an
//! `ApiState` fold, `wall_clause` / `wall_clause_at` (the read-only clause hook bound into `healthtick::Bindings::api_wall`
//! so `fleet q seat-health` carries the `proxy dead` / `provider hold` clause on firing api readings), `annotate` — the
//! `doc["api"]["reading"] += "; " + dead["words"]` clause for an `ApiReading` — and the pass that hosts them (`WallPass`,
//! mounted on duty 5's clock beside the vendor-usage pass): sharing the seat-health Tick's single `ApiFold` over
//! `proxy-usage.jsonl` (`fleetd_seats::health_read::ApiFold`, checkpoint `seat-health-api-fold.ckpt`, never a duplicate
//! cursor or ledger rescan), the per-seat judgment, the stated-ledger write or lift, and the annotated api reading
//! emitted as a `seat.api` event.
//!
//! THE SWITCH: `seats.proxy_dead_wall` ships on (defaults.d/seats.json); false is the rollback — no row written or lifted.

use crate::settings::Settings;
use crate::stated;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::json::truthy;
use fleetd_infra::ledger_resume::{self, pace_this_thread};
use fleetd_seats::health::{
    is_provider_hold, is_upstream_overload, ledger_reading, ApiReading, ApiRow, ApiSettings, ApiState, LedgerInput, MainBinding,
};
use fleetd_seats::health_read::ApiFold;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const BY: &str = "proxywall";
pub const ACCOUNT: &str = "proxy-dead";
pub const WINDOW: &str = "5h";
/// `seats.proxy_dead_wall` — the rollback switch (ships on).
pub const ENABLED_KEY: &str = "seats.proxy_dead_wall";
/// `seats.proxy_dead_window_s` — the judged window, clipped to the api fold's own visibility.
pub const WINDOW_KEY: &str = "seats.proxy_dead_window_s";
/// `seats.proxy_dead_min_requests` — the request floor a judgment needs.
pub const MIN_KEY: &str = "seats.proxy_dead_min_requests";
/// The fewest rate-limit, overload or hold answers that wall a window holding a hold (THE HOLD).
pub const HOLD_MIN_KEY: &str = "seats.proxy_hold_min";
pub const CANCEL: &str = "499";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The vendor's rate limit or overload answered and nothing went through: state the wall.
    Wall,
    /// Requests failed but not on the rate-limit/overload class (or too thinly): say it on the api reading, never state.
    Dead,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Wall => "wall",
            Verdict::Dead => "dead",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// A wall row was written where none stood.
    Stated,
    /// A wall row was written over a standing wall of this writer's (past half its window).
    Restated,
    /// The standing wall still holds and is not yet due a restate (or the write deduped as unchanged).
    Standing,
    /// A 0% row was written over this writer's standing wall: a request went through.
    Lifted,
}

impl Action {
    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Stated => "stated",
            Action::Restated => "restated",
            Action::Standing => "standing",
            Action::Lifted => "lifted",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tally {
    /// Requests seen (a held/gate-answered row is not counted — it never reached the vendor).
    pub requests: u64,
    /// Requests that went through.
    pub ok: u64,
    /// Failures the vendor's rate limit or overload answered (`is_upstream_overload`).
    pub rate: u64,
    /// Client cancels (499): the harness gave up while the proxy retried — neutral.
    pub cancel: u64,
    /// Every other failure class.
    pub other: u64,
    /// Failures by status word ("429", "499", "400", "unknown-status"), sorted for `words`.
    pub classes: BTreeMap<String, u64>,
    /// The newest success's `at`, when one is in the window.
    pub last_ok: Option<f64>,
    /// Requests the provider held open with no token (THE HOLD); each is also counted in `rate`.
    pub holds: u64,
    /// The provider's own words on its newest rate-limit or overload answer in the window, and who said them.
    pub said: Option<String>,
    pub provider: Option<String>,
    /// When the provider says it lets the seat through again, and from what ("Retry-After" or its minute boundary).
    pub until: Option<(f64, &'static str)>,
}

pub fn tally(rows: &[ApiRow], floor: f64) -> Tally {
    let mut out = Tally::default();
    for row in rows {
        if row.at < floor || row.held {
            continue;
        }
        out.requests += 1;
        if !row.failed {
            out.ok += 1;
            out.last_ok = Some(out.last_ok.map_or(row.at, |l| l.max(row.at)));
            continue;
        }
        let raw = row
            .sign
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown-status");
        let status = raw.split(' ').next().unwrap_or(raw);
        *out.classes.entry(status.to_owned()).or_insert(0) += 1;
        if row.sign.as_deref().is_some_and(is_upstream_overload) {
            out.rate += 1;
            if is_provider_hold(row.sign.as_deref()) {
                out.holds += 1;
            }
        } else if status == CANCEL {
            out.cancel += 1;
        } else {
            out.other += 1;
        }
    }
    out
}

pub fn verdict(t: &Tally, min_requests: f64, hold_min: f64) -> Option<Verdict> {
    let min_u = if min_requests.is_finite() && min_requests >= 1.0 {
        min_requests.trunc() as u64
    } else {
        1
    };
    // THE HOLD: a held request is the provider's throttle, so the request minimum does not apply to it.
    let hold_u = if hold_min.is_finite() && hold_min >= 1.0 { hold_min.trunc() as u64 } else { 1 };
    if t.ok == 0 && t.holds > 0 && t.rate >= hold_u && t.rate > t.other {
        return Some(Verdict::Wall);
    }
    if t.requests < min_u || t.ok > 0 {
        return None;
    }
    let floor = (min_u / 10).max(3);
    if t.rate >= floor && t.rate > t.other {
        Some(Verdict::Wall)
    } else {
        Some(Verdict::Dead)
    }
}

pub fn words(t: &Tally, v: Option<Verdict>, window_s: f64) -> String {
    let mix = if t.classes.is_empty() {
        "none failed".to_owned()
    } else {
        t.classes
            .iter()
            .map(|(k, n)| format!("{k} x{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let said = format!(
        "{} of {} requests went through in {} min ({})",
        t.ok,
        t.requests,
        (window_s / 60.0).floor() as i64,
        mix
    );
    match v {
        Some(Verdict::Wall) if t.holds > 0 => {
            let who = t.provider.as_deref().unwrap_or("the provider");
            let words = t.said.as_deref().map_or_else(String::new, |w| format!("{who} said \"{w}\", then "));
            let until = t.until.map_or_else(String::new, |(at, from)| format!("; by its own terms its limit resets at {} ({from})", stated::stamp(at)));
            format!("provider hold: {said}; {words}{who} held {} request(s) open with no token until the client gave up{until}, so the seat is walled ({BY})", t.holds)
        }
        Some(Verdict::Wall) => format!(
            "proxy dead: {said}; the vendor's rate limit or overload, so the seat is walled ({BY})"
        ),
        Some(Verdict::Dead) => {
            if t.rate > t.other {
                format!("proxy dead: {said}; the rate-limit or overload answers are too few to wall on, so no wall is stated (the api sensor pages it)")
            } else if t.rate > 0 {
                format!("proxy dead: {said}; the rate-limit or overload answers do not dominate the other failures, so no wall is stated (the api sensor pages it)")
            } else {
                format!("proxy dead: {said}; not a rate-limit or overload class, so no wall is stated (the api sensor pages it)")
            }
        }
        None => said,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WallEffect {
    pub action: Option<Action>,
    pub why: Option<String>,
}

/// Pre-loaded `usage-stated.jsonl` snapshot for one pass over many seats: loads and folds `stated::newest` once
/// per tick instead of re-reading and re-parsing the full ledger per seat.
pub struct StatedSnapshot {
    rows_empty: bool,
    why: Option<String>,
    newest: BTreeMap<(String, String, String), stated::Reading>,
}

impl StatedSnapshot {
    pub fn load(root: &Path) -> Self {
        let (rows, why) = stated::load_at(&stated::path(root));
        let rows_empty = rows.is_empty();
        let newest = stated::newest(&rows)
            .into_iter()
            .map(|(k, r)| (k, r.clone()))
            .collect();
        Self { rows_empty, why, newest }
    }

    fn mine(&self, seat: &str) -> Option<&stated::Reading> {
        let key = (
            stated::family_word(seat),
            ACCOUNT.to_owned(),
            WINDOW.to_owned(),
        );
        self.newest
            .get(&key)
            .filter(|r| r.by.as_deref() == Some(BY))
    }
}

fn append_wall(
    root: &Path,
    settings: &Settings,
    seat: &str,
    reading: stated::RawReading,
    now: f64,
    note: &str,
    done: Action,
) -> WallEffect {
    match stated::append(
        root,
        settings,
        &[reading],
        seat,
        ACCOUNT,
        &[seat.to_owned()],
        "programmatic",
        BY,
        now,
        Some(note),
    ) {
        Ok(_) => WallEffect {
            action: Some(done),
            why: None,
        },
        Err(stated::Body::Unchanged(_)) => WallEffect {
            action: Some(Action::Standing),
            why: None,
        },
        Err(stated::Body::Refused(e)) => WallEffect {
            action: None,
            why: Some(format!("the proxy-dead wall did not write: Refused: {e}")),
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub fn state(
    root: &Path,
    settings: &Settings,
    seat: &str,
    t: &Tally,
    v: Option<Verdict>,
    now: f64,
    window_s: f64,
    retry_until: Option<f64>,
    loaded: Option<&StatedSnapshot>,
) -> WallEffect {
    let own;
    let snap = match loaded {
        Some(s) => s,
        None => {
            own = StatedSnapshot::load(root);
            &own
        }
    };
    if snap.why.is_some() && snap.rows_empty {
        return WallEffect { action: None, why: snap.why.clone() };
    }
    let mine = snap.mine(seat);
    let wall_pct = settings.number("usagestated.wall_pct").unwrap_or(100.0);
    let standing =
        mine.is_some_and(|m| m.used_pct >= wall_pct && m.resets_at.is_some_and(|r| r > now));
    if v == Some(Verdict::Wall) {
        // A wall past less than half its window still holds: restating it every pass would write a row a minute.
        if standing
            && mine
                .and_then(|m| m.resets_at)
                .is_some_and(|r| r - now > window_s / 2.0)
        {
            return WallEffect {
                action: Some(Action::Standing),
                why: None,
            };
        }
        let reset = (now + window_s).max(retry_until.unwrap_or(0.0));
        let mut note = words(t, v, window_s);
        if let Some(ru) = retry_until.filter(|r| *r != 0.0) {
            note = format!("{note}; Retry-After until {}", stated::stamp(ru));
        }
        let reading = stated::RawReading {
            window: WINDOW.to_owned(),
            used_pct: 100.0,
            resets_at: Some(reset),
            precision_s: None,
        };
        return append_wall(
            root,
            settings,
            seat,
            reading,
            now,
            &note,
            if standing {
                Action::Restated
            } else {
                Action::Stated
            },
        );
    }
    // The lift: a success at or after the wall's own read, over a wall THIS writer stated.
    if standing
        && t.last_ok.is_some()
        && mine.is_some_and(|m| t.last_ok.is_some_and(|lo| lo >= m.read_at))
    {
        let last_ok = t.last_ok.unwrap_or(now);
        let reading = stated::RawReading {
            window: WINDOW.to_owned(),
            used_pct: 0.0,
            resets_at: None,
            precision_s: None,
        };
        let note = format!(
            "lifted: a request went through at {}",
            stated::stamp(last_ok)
        );
        return append_wall(root, settings, seat, reading, now, &note, Action::Lifted);
    }
    WallEffect::default()
}

#[derive(Clone, Debug)]
pub struct ProxyWall {
    pub verdict: Option<Verdict>,
    pub words: String,
    pub action: Option<Action>,
    /// Why the ledger write or lift did not happen, when it did not.
    pub why: Option<String>,
    pub tally: Tally,
}

/// Pure read-only judgment over an already-folded `ApiState`: enabled check, fold-read check, window clipped to the
/// fold's visibility, tally, and verdict. Writes nothing to `usage-stated.jsonl`.
fn judge_fold(
    settings: &Settings,
    fold: &ApiState,
    fold_why: Option<&str>,
    seat: &str,
    now: f64,
) -> Option<(Tally, Option<Verdict>, f64)> {
    if !truthy(&settings.get(ENABLED_KEY)) {
        return None;
    }
    if fold_why.is_some() {
        return None;
    }
    let raw_window = settings
        .number(WINDOW_KEY)
        .filter(|w| w.is_finite() && *w > 0.0)
        .unwrap_or(900.0);
    let window = if fold.window_s.is_finite() && fold.window_s > 0.0 {
        raw_window.min(fold.window_s)
    } else {
        raw_window
    };
    let rows = fold.seats.get(seat).map(Vec::as_slice).unwrap_or(&[]);
    let mut t = tally(rows, now - window);
    t.said = fold.said.get(seat).filter(|(at, _)| *at >= now - window).map(|(_, w)| w.clone());
    t.provider = fold.provider.get(seat).cloned();
    t.until = Some(match fold.retry.get(seat).copied().filter(|r| *r > now) {
        Some(r) => (r, "its Retry-After"),
        None => (((now / 60.0).floor() + 1.0) * 60.0, "its per-minute limit's next minute; it sent no Retry-After"),
    });
    let v = verdict(&t, settings.number(MIN_KEY).unwrap_or(20.0), settings.number(HOLD_MIN_KEY).unwrap_or(2.0));
    Some((t, v, window))
}

/// Read-only `proxy dead` / `provider hold` clause for `seat` over an already-folded `ApiState` (returns `Some(words)`
/// when a `Wall` or `Dead` verdict holds at `now`, else `None`). Writes nothing to `usage-stated.jsonl` and sends no
/// page; bound into `fleetd_seats::healthtick::Bindings::api_wall` so `fleet q seat-health` carries the clause.
pub fn wall_clause(
    settings: &Settings,
    fold: &ApiState,
    fold_why: Option<&str>,
    seat: &str,
    now: f64,
) -> Option<String> {
    let (t, v, window) = judge_fold(settings, fold, fold_why, seat, now)?;
    v.map(|_| words(&t, v, window))
}

/// [`wall_clause`] loading `settings.json` from `root` (stat-cached in `Settings::load`).
pub fn wall_clause_at(
    root: &Path,
    fold: &ApiState,
    fold_why: Option<&str>,
    seat: &str,
    now: f64,
) -> Option<String> {
    let settings = Settings::load(root).ok()?;
    wall_clause(&settings, fold, fold_why, seat, now)
}

pub fn proxy_wall(
    root: &Path,
    settings: &Settings,
    fold: &ApiState,
    fold_why: Option<&str>,
    seat: &str,
    now: f64,
    loaded: Option<&StatedSnapshot>,
) -> Option<ProxyWall> {
    let (t, v, window) = judge_fold(settings, fold, fold_why, seat, now)?;
    let got = state(
        root,
        settings,
        seat,
        &t,
        v,
        now,
        window,
        fold.retry.get(seat).copied(),
        loaded,
    );
    Some(ProxyWall {
        verdict: v,
        words: words(&t, v, window),
        action: got.action,
        why: got.why,
        tally: t,
    })
}

pub fn annotate(reading: &mut ApiReading, dead: &ProxyWall) {
    if dead.verdict.is_some() {
        reading.text = format!("{}; {}", reading.text, dead.words);
    }
}

// -- the pass (the seat-health tick's `Reader.proxy_wall` step, hosted on duty 5's clock) ------------------------------

pub const API_WINDOW_S: f64 = 1800.0;
pub const LEDGER: &str = "proxy-usage.jsonl";

pub fn ledger_path(root: &Path) -> PathBuf {
    root.join(LEDGER)
}

/// The append stamp touched by the daily proxy-usage writer so `timer:pass:proxy-dead-wall` wakes on daily appends.
pub fn stamp_path(root: &Path) -> PathBuf {
    root.join(".state/proxy-usage.stamp")
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatedStamp {
    Missing,
    File(u64, u64, u64, i64, i64, i64, i64),
}

fn stated_stamp(path: &Path) -> Option<StatedStamp> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Some(StatedStamp::File(
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(StatedStamp::Missing),
        _ => None,
    }
}

struct PaceGuard;
impl Drop for PaceGuard {
    fn drop(&mut self) {
        pace_this_thread(0.0);
    }
}

pub struct WallPass {
    root: PathBuf,
    /// Shared seat-health `ApiFold` over `proxy-usage.jsonl` (`seat-health-api-fold.ckpt`), avoiding a duplicate fold
    /// and checkpoint cursor.
    fold: Arc<Mutex<ApiFold>>,
    /// The lead page a newly stated wall sends (None: no chat door is bound, so the wall is stated and not paged).
    page: Option<Page>,
    /// Last clean `usage-stated.jsonl` snapshot keyed by file identity, avoiding full re-reads when unchanged.
    stated: Option<(StatedStamp, StatedSnapshot)>,
    /// The last `seat.api` clause emitted per seat: the pass runs on every ledger append, so an unchanged verdict is
    /// said once, not once a request.
    emitted: BTreeMap<String, String>,
}

/// The pass's line in duty 5's book.
pub const PASS_DOC: &str = "the proxy-dead wall: shares seat-health's single ApiFold over proxy-usage.jsonl, \
                            runs per-seat wall judgment and stated-ledger writes/lifts, and feeds proxy dead / \
                            provider hold annotations into `fleet q seat-health` via wall_clause_at";

pub type Page = std::sync::Arc<dyn Fn(&str, &str, &str) -> Result<String, String> + Send + Sync>;

/// The page a newly stated wall sends its seat's lead: who is walled, the provider's words, and what to do. Said once a
/// wall: a standing or restated wall pages nothing, and a lift ends it.
pub fn page_text(seat: &str, words: &str) -> String {
    format!("[FYI] @{seat} reads WALLED: {words}. Its turn is held, not working. Hand its open rows on (`fab task handoff ID SEAT`) \
             or let it wait out the wall; a success lifts it. Said once for this wall.")
}

impl WallPass {
    pub fn new(root: &Path) -> WallPass {
        let (window_s, save_every_s) = Settings::load(root)
            .ok()
            .map(|s| {
                let w = s
                    .number("bones.seathealth.api_window_s")
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(API_WINDOW_S);
                let c = s
                    .number("bones.seathealth.checkpoint_every_s")
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(300.0);
                (w, c)
            })
            .unwrap_or((API_WINDOW_S, 300.0));
        WallPass {
            root: root.to_path_buf(),
            fold: Arc::new(Mutex::new(ApiFold::new(root, window_s, save_every_s))),
            page: None,
            stated: None,
            emitted: BTreeMap::new(),
        }
    }

    /// Share seat-health's `ApiFold` so `proxy-usage.jsonl` is folded once through one cursor and checkpoint.
    pub fn with_fold(mut self, fold: Arc<Mutex<ApiFold>>) -> WallPass {
        self.fold = fold;
        self
    }

    /// The pass with its lead page bound.
    pub fn with_page(mut self, page: Page) -> WallPass {
        self.page = Some(page);
        self
    }

    /// One pass at `now`: the fold's catch-up, then every retained seat judged.
    fn tick(&mut self, now: f64, ctx: &mut Ctx) -> Result<Vec<String>, String> {
        self.tick_at(now, |etype, key, data| ctx.emit(etype, key, data))
    }

    fn tick_at(
        &mut self,
        now: f64,
        mut emit: impl FnMut(&str, &str, Value),
    ) -> Result<Vec<String>, String> {
        let settings = Settings::load(&self.root)?;
        let path = ledger_path(&self.root);
        let has_ledger = ledger_resume::has_ledger(&path);
        let mut emitted_events: Vec<(String, Value)> = Vec::new();
        let mut to_page: Vec<(String, String, String)> = Vec::new();
        let mut said = Vec::new();
        {
            let mut guard = self.fold.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if has_ledger {
                pace_this_thread(
                    settings
                        .spec()
                        .number(&fleetd_infra::settings_spec::planner::SEATS_FACTS_COLD_FOLD_MB_S),
                );
                let _pace = PaceGuard;
                guard.read(now);
            } else {
                guard.look(now);
            }
            let fold_why = if !has_ledger {
                Some("no proxy-usage ledger".to_owned())
            } else {
                guard.why.clone()
            };
            if fold_why.is_some() {
                self.emitted.clear();
                return Ok(Vec::new());
            }
            let state = guard.state();
            self.emitted.retain(|seat, _| state.seats.contains_key(seat));
            if !truthy(&settings.get(ENABLED_KEY)) || state.seats.is_empty() {
                return Ok(Vec::new());
            }
            let stated_file = stated::path(&self.root);
            let stamp = stated_stamp(&stated_file);
            let fresh_stated = match (stamp, self.stated.as_ref()) {
                (Some(st), Some((cached_st, snap))) if *cached_st == st && snap.why.is_none() => None,
                _ => Some(StatedSnapshot::load(&self.root)),
            };
            let mut uncached_stated: Option<StatedSnapshot> = None;
            if let Some(snap) = fresh_stated {
                if let (Some(st), true) = (stamp, snap.why.is_none()) {
                    self.stated = Some((st, snap));
                } else {
                    self.stated = None;
                    uncached_stated = Some(snap);
                }
            }
            let stated_ref = uncached_stated
                .as_ref()
                .or_else(|| self.stated.as_ref().map(|(_, s)| s))
                .expect("stated snapshot loaded");
            let mut wrote_stated = false;
            for seat in state.seats.keys() {
                let Some(dead) = proxy_wall(
                    &self.root,
                    &settings,
                    state,
                    fold_why.as_deref(),
                    seat,
                    now,
                    Some(stated_ref),
                ) else {
                    continue;
                };
                if matches!(dead.action, Some(Action::Stated | Action::Restated | Action::Lifted)) {
                    wrote_stated = true;
                }
                collect_wall_outcome(
                    &mut self.emitted,
                    seat,
                    state,
                    &fold_why,
                    &dead,
                    now,
                    &mut emitted_events,
                    &mut to_page,
                    &mut said,
                );
            }
            if wrote_stated {
                self.stated = None;
            }
        }
        for (seat, payload) in emitted_events {
            emit("seat.api", &seat, payload);
        }
        if let Some(page) = self.page.as_ref() {
            for (seat, text, key) in to_page {
                said.push(match page(&seat, &text, &key) {
                    Ok(who) => format!("{seat}: wall paged to @{who}"),
                    Err(why) => format!("{seat}: wall not paged: {why}"),
                });
            }
        }
        Ok(said)
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_wall_outcome(
    emitted: &mut BTreeMap<String, String>,
    seat: &str,
    state: &ApiState,
    fold_why: &Option<String>,
    dead: &ProxyWall,
    now: f64,
    emitted_events: &mut Vec<(String, Value)>,
    to_page: &mut Vec<(String, String, String)>,
    said: &mut Vec<String>,
) {
    if dead.verdict.is_some() {
        let clause = format!(
            "{}|{}|{}",
            dead.verdict.map(|v| v.as_str()).unwrap_or(""),
            dead.action.map(|a| a.as_str()).unwrap_or(""),
            dead.words
        );
        if emitted.get(seat) != Some(&clause) {
            emitted.insert(seat.to_owned(), clause);
            let api_settings = ApiSettings::default();
            let mut reading = ledger_reading(
                seat,
                now,
                LedgerInput {
                    state,
                    why: fold_why.clone(),
                    main: MainBinding::Unbound,
                    settings: &api_settings,
                    provider_from_record: None,
                    posted_epoch: None,
                },
            );
            annotate(&mut reading, dead);
            emitted_events.push((
                seat.to_owned(),
                json!({
                    "seat": seat,
                    "verdict": dead.verdict.map(|v| v.as_str()),
                    "action": dead.action.map(|a| a.as_str()),
                    "reading": reading.text,
                    "unwell": reading.reading.is_unwell(),
                }),
            ));
        }
    } else {
        emitted.remove(seat);
    }
    if let Some(action) = dead.action {
        said.push(format!("{seat}: proxy-dead wall {}", action.as_str()));
    }
    if dead.action == Some(Action::Stated) {
        let key = format!("proxywall/{seat}/{}", now.floor() as i64);
        to_page.push((seat.to_owned(), page_text(seat, &dead.words), key));
    }
}

impl Body for WallPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx
            .now
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        match self.tick(now, ctx) {
            Ok(said) if said.is_empty() => Outcome::Unchanged,
            Ok(said) => {
                ctx.emit("proxy-dead", "wall", json!({"said": said}));
                Outcome::Changed
            }
            Err(e) => Outcome::Failed(e),
        }
    }
}

#[cfg(test)]
mod wave3_hardening_tests {
    use super::*;

    #[test]
    fn wave3_verdict_avoids_u64_to_i64_wrap_and_proxy_wall_rejects_negative_window() {
        let t = Tally {
            requests: u64::MAX,
            ok: 0,
            rate: u64::MAX,
            cancel: 0,
            other: 0,
            classes: BTreeMap::new(),
            last_ok: None,
            ..Default::default()
        };
        assert_eq!(
            verdict(&t, 20.0, 2.0),
            Some(Verdict::Wall),
            "u64::MAX requests/rate must not wrap negative via `as i64`"
        );

        let dir = std::env::temp_dir().join(format!("g5-pw-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut doc = serde_json::Map::new();
        doc.insert(ENABLED_KEY.into(), json!(true));
        doc.insert(WINDOW_KEY.into(), json!(-600.0));
        doc.insert(MIN_KEY.into(), json!(5));
        let s = Settings::from_doc(doc);
        let now = 1_800_000_000.0;
        let mut fold = ApiState::new(1800.0);
        let rows: Vec<ApiRow> = (0..10)
            .map(|i| ApiRow {
                at: now - 10.0 - i as f64,
                failed: true,
                sign: Some("429 rate_limit_error".to_owned()),
                size: None,
                session: None,
                held: false,
            })
            .collect();
        fold.seats.insert("seat-a".to_owned(), rows);
        let got = proxy_wall(&dir, &s, &fold, None, "seat-a", now, None)
            .expect("proxy_wall enabled");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            got.verdict,
            Some(Verdict::Wall),
            "negative proxy_dead_window_s must not drop all rows and fail open"
        );
    }
}
