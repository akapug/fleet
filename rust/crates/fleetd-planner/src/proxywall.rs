//! The proxy-dead wall — gen3 `fleetd/bones/proxywall.py` (commits 56d0d51c657e and its review cure 3b25fe6ce73e) and the
//! `Reader.proxy_wall` step of `fleetd/bones/seathealthread.py` (`Reader.__call__` runs it before every reading, so a wall
//! it states this pass is a hold the same pass's line reads).
//!
//! THE DEFECT (12-04, measured off the hub's proxy-usage ledger): Morph's Flash seat answered 0 of about 235 requests an
//! hour from 3am to 9:34am PT — about 50 `429 rate_limit_error "Service temporarily overloaded"` and the rest `499
//! context canceled` — while its pane and subagents read busy; no wall was stated and its rows moved only when a person
//! saw it.
//!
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
//! THE HOLD (12-11, subq-savant on api.subq.ai): a provider can throttle by HOLDING a request open (keepalives, no token)
//! instead of answering 429. One "Input tokens per minute limit exceeded" 429, then every ~513k-token request held until
//! Claude Code cancelled it at 339-360 s, for an hour: about four requests in the dead window, far under its request
//! minimum, so the seat read busy and nothing was walled. A held request is its own class (`fleetd_seats::health::
//! HOLD_CLASS`, counted with the overload answers), and a window with no success, at least one hold and at least
//! `seats.proxy_hold_min` rate-limit, overload or hold answers outnumbering every other failure is a WALL whatever the
//! request count. Its words carry the provider's own (`ApiState::said`) and the until it gives: its Retry-After, else
//! the next minute boundary its per-minute limit documents. A wall it states is paged once to the seat's lead (`Page`).
//!
//! THE WALL (`state`): a WALL appends one programmatic row to the usage-stated ledger (`stated::append`, by `proxywall`,
//! account `proxy-dead`, family the seat, window 5h, 100% used) whose reset is one window ahead, or the proxy's own
//! Retry-After when later. Every stated-wall reader then holds the seat. It is RESTATED while the condition holds, once
//! the standing row is past half its window; a success at or after the wall's own read LIFTS it with a 0% row, written
//! only over a wall this writer stated (a person's or another reader's wall is theirs). A seat that stops sending under
//! its wall restates nothing, so its wall runs out after one window and the seat is tried again.
//!
//! WHAT IS PORTED HERE: `tally`, `verdict`, `words`, `state`, the `Reader.proxy_wall` composition (`proxy_wall`) over an
//! `ApiState` fold, `annotate` — the `doc["api"]["reading"] += "; " + dead["words"]` clause for an `ApiReading` — and
//! the pass that hosts them (`WallPass`, mounted on duty 5's clock beside the vendor-usage pass): the seat-health api
//! fold over `proxy-usage.jsonl` (`fleetd_seats::health_read`'s rows and checkpoint shape, an incremental checkpointed cursor, never a ledger rescan), the per-seat
//! judgment, the stated-ledger write or lift, and the annotated api reading emitted as a `seat.api` event.
//!
//! WHAT HAS NO HOST YET (documented, not silently dropped):
//!   - THE PHANTOM-POOL SKIP (3b25fe6ce73e): gen3's `usagestated.pools()` skips rows whose `by == "proxywall"` — seat-health
//!     evidence, never a pool. `stated::pool_rows` is that skip and `stated::pools` reads through it; `merge_rooms`/
//!     `covered`/`_pool_word` (see `stated`'s module doc: they need vendorread.PROVIDERS and the burnread duty) remain owed.
//!   - THE WALL-DATED PARK: `fleet seat park` is unserved in gen5, so gen3's `Seats.pane_wall` stated-wall-first dating and
//!     the Rust park deferral (`cli_seat_park.rs`/`seatlive::stated_wall_names` → `cli.run.seat_park.stated_wall`) have no
//!     base here. `stated::seat_wall` and `stated::wall_text` are the readers the park verb will call.
//!   - THE SEAT-HEALTH READING SURFACE (corrected 12-14): gen3's `Reader.__call__` annotates the api reading inside the
//!     seat-health doc (`fleet q seat-health`, the doctor checks), and gen5 DOES build that surface — duty 2's Tick,
//!     `rust/crates/fleetd-seats/src/healthtick.rs` (`TICK` = `timer:kernel:tick:seat-health`, `PROJECTION` =
//!     `seat-health`; its `read_seat_api` is gen3's `Reader.api_reading` over `health_read`). The annotation is not on
//!     it: that surface lives in `fleetd-seats`, which this crate depends on and which never depends on this one, so the
//!     wall's tally cannot compose into its reading without a second copy of the wall beneath it. The clause rides this
//!     pass's own `seat.api` event instead (`fleet q events`), and the wall's hold is stated where every stated-wall
//!     reader already reads it — the usage-stated ledger.
//!
//! THE SWITCH: `seats.proxy_dead_wall` ships on (defaults.d/seats.json); false is the rollback — no row written or lifted.

use crate::settings::Settings;
use crate::stated;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::ledger_resume::{self, checkpoint_path, fold_resumed_since, pace_this_thread, LedgerCursor};
use fleetd_seats::health_read::fold_line;
use fleetd_seats::health::{
    is_provider_hold, is_upstream_overload, ledger_reading, ApiReading, ApiRow, ApiSettings, ApiState, LedgerInput, MainBinding,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use fleetd_infra::json::truthy;

/// The ledger writer's `by` tag (gen3 `BY`). Also the phantom-pool skip token `usagestated.pools()` will test.
pub const BY: &str = "proxywall";
/// The stated-ledger account the wall is written under (gen3 `ACCOUNT`).
pub const ACCOUNT: &str = "proxy-dead";
/// The stated-ledger window word the wall is written on (gen3 `WINDOW`).
pub const WINDOW: &str = "5h";
/// `seats.proxy_dead_wall` — the rollback switch (ships on).
pub const ENABLED_KEY: &str = "seats.proxy_dead_wall";
/// `seats.proxy_dead_window_s` — the judged window, clipped to the api fold's own visibility.
pub const WINDOW_KEY: &str = "seats.proxy_dead_window_s";
/// `seats.proxy_dead_min_requests` — the request floor a judgment needs.
pub const MIN_KEY: &str = "seats.proxy_dead_min_requests";
/// The fewest rate-limit, overload or hold answers that wall a window holding a hold (THE HOLD).
pub const HOLD_MIN_KEY: &str = "seats.proxy_hold_min";
/// A client's own cancel: the harness gave up on a request the proxy was still retrying — evidence neither way (gen3 `CANCEL`).
pub const CANCEL: &str = "499";

/// The judgment (gen3 `WALL`/`DEAD`/`None`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The vendor's rate limit or overload answered and nothing went through: state the wall.
    Wall,
    /// Requests failed but not on the rate-limit/overload class (or too thinly): say it on the api reading, never state.
    Dead,
}

impl Verdict {
    /// gen3's word for the verdict (`"wall"`/`"dead"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Wall => "wall",
            Verdict::Dead => "dead",
        }
    }
}

/// What `state` did to the ledger (gen3 `state`'s `action`; None is "nothing").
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
    /// gen3's word for the action.
    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Stated => "stated",
            Action::Restated => "restated",
            Action::Standing => "standing",
            Action::Lifted => "lifted",
        }
    }
}

/// `tally`'s answer: a seat's api-fold rows at or after `floor`, counted (gen3 `tally`).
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

/// gen3 `tally(rows, floor)`: the seat's retained api-fold rows (`_Api` rows) at or after `floor`; a row fleet's own
/// gate held (`row.held`) is skipped — the limiter doing its job is not the vendor's answer.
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
        if is_upstream_overload(row.sign.as_deref()) {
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

/// gen3 `verdict(t, min_requests)`: WALL, DEAD or None (this module's THE RULE). A wall also needs the overload class
/// at a floor — a tenth of the request minimum, at least 3 — so one stray 429 in a window of cancels is thin evidence,
/// not a wall (review of this lane). Cancels stay neutral; the floor counts only the overload answers.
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

/// gen3 `words(t, v, window_s)`: one clause a reading carries —
/// "0 of 61 requests went through in 15 min (429 x13, 499 x48)".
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

/// `state`'s answer (gen3 `{action, why}`): what the ledger write or lift did, or why it did not.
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

    /// This writer's newest stated row for the seat's wall key, `by == proxywall` only — a person's or another
    /// reader's wall is theirs (gen3 `_mine`).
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

/// One stated-ledger write and its gen3 outcome mapping: written -> `done`; deduped unchanged -> `standing` (gen3's
/// `except Unchanged`); refused -> said in `why`, never raised on the clock.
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

/// gen3 `state(global_dir, setting, seat, t, v, now, window_s, retry_until)`: write or lift the seat's wall (THE WALL).
/// A ledger that will not read or take the row is said in `why`, never raised.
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

/// `proxy_wall`'s answer (gen3 `dict(got, verdict=v, words=..., tally=t)`): the judgment, its clause, what the ledger
/// did, and the tally it read.
#[derive(Clone, Debug)]
pub struct ProxyWall {
    pub verdict: Option<Verdict>,
    /// The clause the api reading carries when a verdict is set (gen3 `words`).
    pub words: String,
    pub action: Option<Action>,
    /// Why the ledger write or lift did not happen, when it did not.
    pub why: Option<String>,
    pub tally: Tally,
}

/// gen3 `Reader.proxy_wall(seat, now)`: the enabled check, the fold-read check, the window clipped to the fold's
/// visibility (`fold.window_s` — a slow tick can leave the newest rows outside it for one pass, self-healing), the
/// tally, the verdict, and the wall write or lift. `fold_why` is the fold's own "did not read" reason: an unread fold
/// judges nothing (returns None, never a guessed verdict).
pub fn proxy_wall(
    root: &Path,
    settings: &Settings,
    fold: &ApiState,
    fold_why: Option<&str>,
    seat: &str,
    now: f64,
    loaded: Option<&StatedSnapshot>,
) -> Option<ProxyWall> {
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

/// gen3 `Reader.__call__`'s last lines: `doc["api"]["reading"] += "; " + dead["words"]` when the verdict is set. For the
/// composed seat-health pass this annotates the api reading `ledger_reading` produced; a `None` verdict says nothing.
pub fn annotate(reading: &mut ApiReading, dead: &ProxyWall) {
    if dead.verdict.is_some() {
        reading.text = format!("{}; {}", reading.text, dead.words);
    }
}

// -- the pass (the seat-health tick's `Reader.proxy_wall` step, hosted on duty 5's clock) ------------------------------

/// The api fold's retained window (gen3 `bones.seathealth.api_window_s` default 1800 — the same window
/// `fleetd_housekeeping::seat_health::seat_api_check` binds its `ApiState` to).
pub const API_WINDOW_S: f64 = 1800.0;
/// The proxy-usage ledger the wall judges, beneath the fleet global dir (gen3 `proxyusage.LEDGER`).
pub const LEDGER: &str = "proxy-usage.jsonl";
/// The fold's checkpoint name under `.state/capacity-board/` (ledger_resume's one checkpoint folder).
const FOLD_KIND: &str = "proxy-api-fold";

/// The ledger the pass watches (gen3 `proxyusage.LEDGER` under the fleet global dir).
pub fn ledger_path(root: &Path) -> PathBuf {
    root.join(LEDGER)
}


/// The proxy-dead wall pass on duty 5's clock (gen3 `Reader.proxy_wall` run before every seat-health reading): the api
/// fold over `proxy-usage.jsonl`, then `proxy_wall` per seat the fold retained — the stated-ledger wall write or lift,
/// and the annotated api reading as a `seat.api` event when a verdict is set. The reading surface it annotates is duty
/// 2's Tick, `rust/crates/fleetd-seats/src/healthtick.rs` (the `seat-health` projection `fleet q seat-health` reads),
/// which does not carry the wall's clause: that crate is below this one, so the clause rides the event (module doc). It
/// runs when the ledger gains bytes and once at mount.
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

pub struct WallPass {
    root: PathBuf,
    /// The lead page a newly stated wall sends (None: no chat door is bound, so the wall is stated and not paged).
    page: Option<Page>,
    /// The seat-health api fold's cursor and rows (`fleetd_seats::health_read`'s checkpoint shape), under this pass's own
    /// checkpoint name.
    slot: Option<(LedgerCursor, ApiState)>,
    /// When the checkpoint was last saved and at which cursor, so ticks within `bones.seathealth.checkpoint_every_s`
    /// avoid rewriting the full checkpoint on every proxy-usage append (matching `fleetd_seats::health_read::ApiFold`).
    saved: Option<(f64, LedgerCursor)>,
    /// Last clean `usage-stated.jsonl` snapshot keyed by file identity, avoiding full re-reads when unchanged.
    stated: Option<(StatedStamp, StatedSnapshot)>,
    /// The last `seat.api` clause emitted per seat: the pass runs on every ledger append, so an unchanged verdict is
    /// said once, not once a request.
    emitted: BTreeMap<String, String>,
}

/// The pass's line in duty 5's book. It names the reading surface the wall's clause belongs on and where that surface
/// is: gen3's `Reader.__call__` is duty 2's Tick in `rust/crates/fleetd-seats/src/healthtick.rs`, read as the
/// `fleet q seat-health` projection; the clause rides this pass's `seat.api` event because that crate sits below this
/// one (module doc).
pub const PASS_DOC: &str = "the proxy-dead wall: the seat-health api fold over proxy-usage.jsonl, the per-seat \
                            wall judgment, and the stated-ledger write or lift; the \
                            seat-health reading surface it annotates is duty 2's Tick \
                            (rust/crates/fleetd-seats/src/healthtick.rs, the `fleet q seat-health` projection), and the \
                            wall's clause rides this pass's `seat.api` event, not that reading";

fn row_ts(raw: &[u8]) -> Option<f64> {
    let row = fleetd_infra::json::decode::<Value>(raw).ok()?;
    row["ts"].as_f64().or_else(|| row["at"].as_f64()).filter(|t| t.is_finite())
}

/// The lead page (gen3 lanecap `walled_alert`'s lead copy): `(seat, text, key)` -> the seat paged, or why not. The front
/// binds it to the seat's lead (`fleetd_seats::lead::lead_for` over its register record) through duty 9's machine tell;
/// the key dedupes a redelivery.
pub type Page = std::sync::Arc<dyn Fn(&str, &str, &str) -> Result<String, String> + Send + Sync>;

/// The page a newly stated wall sends its seat's lead: who is walled, the provider's words, and what to do. Said once a
/// wall: a standing or restated wall pages nothing, and a lift ends it.
pub fn page_text(seat: &str, words: &str) -> String {
    format!("[FYI] @{seat} reads WALLED: {words}. Its turn is held, not working. Hand its open rows on (`fab task handoff ID SEAT`) \
             or let it wait out the wall; a success lifts it. Said once for this wall.")
}

impl WallPass {
    pub fn new(root: &Path) -> WallPass {
        WallPass { root: root.to_path_buf(), page: None, slot: None, saved: None, stated: None, emitted: BTreeMap::new() }
    }

    /// The pass with its lead page bound.
    pub fn with_page(mut self, page: Page) -> WallPass {
        self.page = Some(page);
        self
    }

    /// One pass at `now`: the fold's catch-up, then every retained seat judged. Answers what the ledger did, or why the
    /// fold did not read (an unread fold judges nothing, as gen3's `why` does).
    fn tick(&mut self, now: f64, ctx: &mut Ctx) -> Result<Vec<String>, String> {
        let settings = Settings::load(&self.root)?;
        let path = ledger_path(&self.root);
        let mut fold_why: Option<String> = None;
        if path.is_file() {
            let ckpt = checkpoint_path(&path, FOLD_KIND);
            if self.slot.is_none() {
                self.slot = ledger_resume::load(&ckpt);
            }
            let floor = now - API_WINDOW_S;
            pace_this_thread(settings.number("seats.facts_cold_fold_mb_s").unwrap_or(8.0));
            let folded = fold_resumed_since(
                &path,
                &mut self.slot,
                // A seek that cannot read is the fold's error (ledger_resume resets and counts it), never byte 0.
                |file, size| fleetd_infra::tail::seek_since(file, size, floor, 65_536, 64, row_ts),
                || ApiState::new(API_WINDOW_S),
                |s, _, line| fold_line(s, line),
            );
            pace_this_thread(0.0);
            match folded {
                Ok(_) => {
                    if let Some((cursor, state)) = self.slot.as_mut() {
                        state.prune(floor);
                        let save_every_s = settings
                            .number("bones.seathealth.checkpoint_every_s")
                            .unwrap_or(300.0)
                            .max(0.0);
                        let due = self.saved.is_none_or(|(at, c)| {
                            c != *cursor && (save_every_s == 0.0 || now - at >= save_every_s)
                        });
                        if due {
                            ledger_resume::save(&ckpt, cursor, &*state);
                            self.saved = Some((now, *cursor));
                        }
                    }
                }
                Err(e) => {
                    self.slot = None;
                    self.saved = None;
                    fold_why = Some(format!("the proxy-usage fold did not read: {e}"));
                }
            }
        } else {
            fold_why = Some("no proxy-usage ledger".to_owned());
        }
        let Some((_, state)) = self.slot.as_ref() else {
            return Ok(Vec::new());
        };
        if !truthy(&settings.get(ENABLED_KEY)) || fold_why.is_some() || state.seats.is_empty() {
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
        let mut said = Vec::new();
        let mut wrote_stated = false;
        let page = self.page.as_ref();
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
            if dead.action.is_some() {
                wrote_stated = true;
            }
            record_wall_outcome(
                &mut self.emitted,
                page,
                seat,
                state,
                &fold_why,
                &dead,
                now,
                ctx,
                &mut said,
            );
        }
        if wrote_stated {
            self.stated = None;
        }
        Ok(said)
    }
}

#[allow(clippy::too_many_arguments)]
fn record_wall_outcome(
    emitted: &mut BTreeMap<String, String>,
    page: Option<&Page>,
    seat: &str,
    state: &ApiState,
    fold_why: &Option<String>,
    dead: &ProxyWall,
    now: f64,
    ctx: &mut Ctx,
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
            ctx.emit(
                "seat.api",
                seat,
                json!({
                    "seat": seat,
                    "verdict": dead.verdict.map(|v| v.as_str()),
                    "action": dead.action.map(|a| a.as_str()),
                    "reading": reading.text,
                    "unwell": reading.reading.is_unwell(),
                }),
            );
        }
    } else {
        emitted.remove(seat);
    }
    if let Some(action) = dead.action {
        said.push(format!("{seat}: proxy-dead wall {}", action.as_str()));
    }
    if dead.action == Some(Action::Stated) {
        if let Some(page) = page {
            let key = format!("proxywall/{seat}/{}", now.floor() as i64);
            said.push(match page(seat, &page_text(seat, &dead.words), &key) {
                Ok(who) => format!("{seat}: wall paged to @{who}"),
                Err(why) => format!("{seat}: wall not paged: {why}"),
            });
        }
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
