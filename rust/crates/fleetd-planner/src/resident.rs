//! The resident that holds this duty's capacity reading for the spawn door: one read of the inputs, kept in memory and
//! answered by function call, recomputed when an input moves.

use crate::capacity::Inputs;
use crate::census::{Census, Knobs};
use crate::facts;
use crate::board::{HelpersReader, LiveReader};
use crate::pace::{self, Pace};
use crate::reading::{self, Room, MEMO_PREFIX};
use crate::settings::{Settings, OVERRIDES};
use fleetd_infra::wait::{Signal, Waiter, Waker};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;

/// One round's reading: the inputs as they read at `at`, and the plan-pace reading over them.
pub struct Held {
    pub at: f64,
    pub inputs: Inputs,
    pub knobs: pace::Knobs,
    pub pace: pace::Reading,
    /// The capacity reading's records: the pools, the seats' free-slots memos, the modes ledger's last rows.
    pub room: Room,
    /// When the held pool publication can still witness live branch execution (same predicate as `modes_sample_at`).
    pub publication_fresh_until: Option<f64>,
}

impl Held {
    /// Read every input at `at`; the plan-pace shelf moves from its cursors in `state`, and its family census asks
    /// `program` (duty 2's process census) which seats with no fresh memo are gone.
    fn read(root: &Path, at: f64, state: &mut Pace, program: Option<&LiveReader>, verdicts: Option<&LiveReader>) -> Held {
        let (mut inputs, shared) = Inputs::load_with_shared(root, at);
        let publication_fresh_until = shared
            .as_ref()
            .filter(|r| r.agy_doc.is_ok())
            .and_then(|r| r.publication_fresh_until.as_ref().ok().copied());
        if let Some(verdicts) = verdicts {
            inputs = inputs.with_verdicts(Arc::clone(verdicts));
        }
        let records: pace::Records = match &inputs.register {
            Ok(seats) => Ok(seats.iter().filter_map(|(n, s)| Some((n.clone(), s.record.clone()?))).collect()),
            Err(why) => Err(why.clone()),
        };
        // Settings that do not read read nothing under the defaults: the plan-pace reading says so (its knobs only format
        // the lines that say it), and so does every capacity record.
        let mut room = Room::load_with_shared(root, &inputs.settings, at, shared);
        let (knobs, pace) = match &inputs.settings {
            Ok(s) => {
                let knobs = pace::Knobs::of(root, s);
                let mut census = pace::Census {
                    dir: s.path(root, "planner.slots_dir"),
                    max_bytes: s.number("planner.slots_memo_max_bytes").unwrap_or_default() as u64,
                    stopped: Default::default(),
                };
                if let Some(program) = program {
                    let unproven: std::collections::BTreeSet<String> = records
                        .as_ref()
                        .map_or_else(|_| Default::default(), |r| census.unproven(r.keys().cloned(), at, &knobs).into_iter().collect());
                    let mut ask = unproven.clone();
                    ask.extend(reading::roster_asks(&inputs, &room, s));
                    if !ask.is_empty() {
                        let seats: Vec<String> = ask.into_iter().collect();
                        let gone = reading::proven_gone(program(&seats));
                        census.stopped = gone.iter().filter(|seat| unproven.contains(*seat)).cloned().collect();
                        room.gone = gone;
                    }
                }
                let pace = state.refresh(at, &knobs, &records, &census);
                (knobs, pace)
            }
            Err(why) => (pace::Knobs::of(root, &Settings::empty()), pace::Reading::unread(at, format!("settings unread ({why})"))),
        };
        if !room.gone.is_empty() {
            // The board's own window (`planpace.error_window_s` through Knobs::window_s), in whole minutes.
            let window_min = if knobs.window_s > 0.0 {
                ((knobs.window_s / 60.0).round() as i64).max(1)
            } else {
                crate::proxy429::DEFAULT_WINDOW_MIN
            };
            // Owned, because the closure outlives this call: `read` takes `&Path` and the Activity it returns lives in
            // the `Held` beside it.
            let reader_root: std::path::PathBuf = root.to_path_buf();
            inputs = inputs.with_activity(crate::capacity::gone_activity(
                room.gone.clone(),
                std::sync::Arc::new(move |seats: &[String], now: f64| {
                    crate::proxy429::activity_of(&reader_root, seats, now, window_min)
                }),
            ));
        }
        // The native door reads no pool: where Door B acts, each round tells it whose pool reading it may not trust.
        if let (Ok(s), Ok(seats)) = (&inputs.settings, &inputs.register) {
            if crate::doorb::Mode::On.anywhere(s) {
                inputs.pool_unsure = seats.iter().filter_map(|(name, seat)| {
                    let family = seat.family.as_deref().ok()?;
                    let why = crate::doorb::pool_reading_uncertain(&room, family, seat.project.as_deref(), publication_fresh_until, at, s)?;
                    Some((name.clone(), why))
                }).collect();
            }
        }
        Held { at, inputs, knobs, pace, room, publication_fresh_until }
    }

    /// The next instant this reading moves with no input moving: a standing word's or budget's end, a plan-pace row
    /// leaving its window or turning stale, or the pool publication crossing `fresh_until`.
    fn next_expiry(&self) -> Option<f64> {
        let s = self.inputs.settings.as_ref().ok();
        let memo = s.and_then(|s| self.room.next_expiry(s, self.at));
        let pub_expiry = self.publication_fresh_until.filter(|t| *t > self.at);
        [self.inputs.next_expiry(), self.pace.next_expiry, memo, pub_expiry].into_iter().flatten().reduce(f64::min)
    }
}

/// Serve a periodic tick's modes sample from `held` when its pool publication is still within its proven
/// `publication_fresh_until` window (`now <= until`), and fall back to a fresh disk read (`modes_sample_at`)
/// outside that window so expired publications clear quota identically to `pools::read_publication`.
pub fn modes_sample_for_tick(
    held: Option<&Held>,
    root: &Path,
    now: f64,
) -> Result<(std::collections::BTreeMap<String, crate::modes::Mode>, Option<f64>), String> {
    if let Some(held) = held.filter(|h| h.publication_fresh_until.is_some_and(|until| now <= until)) {
        return reading::modes_sample_from_held(&held.inputs, &held.room, held.publication_fresh_until, now);
    }
    reading::modes_sample_at(root, now)
}

/// The mode that rations `seat`'s family in `modes` (crate::modes `rationed`), its family and project off the held register;
/// Err names what did not read.
pub fn rationed(held: &Held, modes: &std::collections::BTreeMap<String, crate::modes::Mode>, seat: &str) -> Result<Option<crate::modes::Mode>, String> {
    let settings = held.inputs.settings.as_ref().map_err(|why| format!("settings unread: {why}"))?;
    let register = held.inputs.register.as_ref().map_err(|why| format!("the register did not read: {why}"))?;
    let own = register.get(seat).ok_or_else(|| format!("the register names no {seat}"))?;
    let family = own.family.as_deref().map_err(|why| why.to_string())?;
    crate::modes::rationed(modes, family, own.project.as_deref(), seat, settings)
}

/// The mode that rations each of `seats` at `now`, as `fleet capacity` prints it (`SIP`): one modes sample for them all.
pub fn rations(held: &Held, root: &Path, now: f64, seats: &[String]) -> std::collections::BTreeMap<String, Result<Option<String>, String>> {
    let sample = modes_sample_for_tick(Some(held), root, now);
    let read = |seat: &str| rationed(held, &sample.as_ref().map_err(Clone::clone)?.0, seat).map(|row| row.map(|r| r.mode));
    seats.iter().map(|seat| (seat.clone(), read(seat))).collect()
}

/// What the resident's thread and its readers share.
struct Shared {
    root: PathBuf,
    held: RwLock<Arc<Held>>,
    stop: AtomicBool,
    rounds: AtomicU64,
    /// The live census's incremental memos (stop-envelope cursors, shell owners), kept across calls.
    census: Mutex<Census>,
    /// The plan-pace shelf's cursors and rows and the kept targets, moved by each round.
    pace: Mutex<Pace>,
    /// Duty 2's process census, asked which seats are gone (the front's composition binds it; None: none proven gone).
    program: Option<LiveReader>,
    /// Duty 2's seat verdicts (the front's `live` reader): each spawn-reading row's liveness word.
    verdicts: Option<LiveReader>,
    /// Duty 2's count of the helpers fleet runs for a seat (None: none are started here).
    helpers: OnceLock<HelpersReader>,
}

impl Shared {
    /// Read every input once and hold the answer; readers keep the old one until the swap.
    fn round(&self) -> Arc<Held> {
        let at = now();
        let held = Arc::new(Held::read(&self.root, at, &mut self.pace.lock().unwrap_or_else(|p| p.into_inner()), self.program.as_ref(), self.verdicts.as_ref()));
        *self.held.write().unwrap_or_else(|p| p.into_inner()) = Arc::clone(&held);
        self.rounds.fetch_add(1, Ordering::SeqCst);
        held
    }

    fn held(&self) -> Arc<Held> {
        Arc::clone(&self.held.read().unwrap_or_else(|p| p.into_inner()))
    }
}

/// The resident: its held reading, and the thread that keeps it current.
pub struct Resident {
    shared: Arc<Shared>,
    waker: Option<Waker>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Why the thread could not watch, when it could not: the held reading then moves only on `refresh` and expiry.
    pub watch_why: Option<String>,
}

use fleetd_infra::time::now_epoch as now;

/// When a hook payload's `transcript_path` is absent or not an agy transcript (e.g. a `.db` path or
/// unknown hook field) while a fresh slots memo for the same seat/session holds a canonical agy
/// transcript, substitute that transcript path before running `Census::live` so the spawn hook
/// counts live agy subagents identically to `[fleet state]`.
fn canonical_census_payload<'a>(held: &Held, seat: &str, payload: &'a Value, at: f64) -> std::borrow::Cow<'a, Value> {
    let raw = payload
        .get("transcript_path")
        .and_then(Value::as_str)
        .or_else(|| payload.get("transcriptPath").and_then(Value::as_str));
    if raw.is_some_and(|p| crate::census::agy_transcript_of(p).is_some()) {
        return std::borrow::Cow::Borrowed(payload);
    }
    let sid = payload
        .get("session_id")
        .and_then(Value::as_str)
        .or_else(|| payload.get("conversationId").and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    let seat = if !seat.is_empty() {
        seat
    } else {
        payload.get("seat").and_then(Value::as_str).unwrap_or_default()
    };
    let Ok(memos) = held.room.memos.as_ref() else {
        return std::borrow::Cow::Borrowed(payload);
    };
    let max_age = held
        .inputs
        .settings
        .as_ref()
        .ok()
        .and_then(|s| s.number("stopguard.slots_memo_s"))
        .unwrap_or(300.0);
    let matches_memo = |m: &reading::Memo| -> Option<String> {
        if (at - m.at).abs() > max_age {
            return None;
        }
        let tp = m.transcript_path.as_deref()?;
        let norm = crate::census::agy_transcript_of(tp)?;
        if let Some(sid) = sid {
            if m.session_id.as_deref() != Some(sid) {
                return None;
            }
        } else if seat.is_empty() || m.name != seat {
            return None;
        }
        Some(norm)
    };
    let found = (!seat.is_empty())
        .then(|| memos.iter().find(|m| m.name == seat).and_then(matches_memo))
        .flatten()
        .or_else(|| sid.and_then(|_| memos.iter().find_map(matches_memo)));
    let Some(norm) = found else {
        return std::borrow::Cow::Borrowed(payload);
    };
    let mut patched = payload.clone();
    if let Value::Object(map) = &mut patched {
        map.insert("transcript_path".into(), Value::String(norm));
    }
    std::borrow::Cow::Owned(patched)
}

impl Resident {
    /// Compute round 0, then keep it current on a thread of its own. Returns after round 0, so the first call the front
    /// takes reads a held answer.
    pub fn start(root: &Path) -> Resident {
        Resident::start_with(root, None)
    }

    /// `start`, with duty 2's process census the plan-pace family census asks which memo-less seats are gone.
    pub fn start_with(root: &Path, program: Option<LiveReader>) -> Resident {
        Resident::start_full(root, program, None)
    }

    /// `start_with`, plus duty 2's seat verdicts, which the spawn reading's rows carry.
    pub fn start_full(root: &Path, program: Option<LiveReader>, verdicts: Option<LiveReader>) -> Resident {
        let init_settings = Settings::load(root).unwrap_or_else(|_| Settings::empty());
        let buffer = init_settings
            .spec()
            .usize(&fleetd_infra::settings_spec::planner::PLANNER_WATCH_BUFFER_BYTES);
        // The watches are taken BEFORE round 0 reads: a change after round 0's read is then always signalled, and one
        // before it is in round 0.
        let waiter = Waiter::new(buffer).map(|mut w| {
            for (dir, _) in watched_with(root, &init_settings)
                .into_iter()
                .chain(pace_watched_with(root, &init_settings))
                .chain(memo_watched_with(root, &init_settings))
            {
                if dir.is_dir() {
                    let _ = w.watch_dir(&dir);
                }
            }
            w
        });
        let mut state = Pace::default();
        let held = Held::read(root, now(), &mut state, program.as_ref(), verdicts.as_ref());
        let shared = Arc::new(Shared {
            root: root.to_path_buf(),
            held: RwLock::new(Arc::new(held)),
            stop: AtomicBool::new(false),
            rounds: AtomicU64::new(1),
            census: Mutex::new(Census::default()),
            pace: Mutex::new(state),
            program,
            verdicts,
            helpers: OnceLock::new(),
        });
        let (waker, thread, watch_why) = match waiter {
            Ok(waiter) => {
                let waker = waiter.waker();
                let s = Arc::clone(&shared);
                match std::thread::Builder::new()
                    .name("planner-resident".into())
                    .spawn(move || watch(&s, waiter))
                {
                    Ok(t) => (Some(waker), Some(t), None),
                    Err(e) => (None, None, Some(format!("no thread to watch on: {e}"))),
                }
            }
            Err(e) => (None, None, Some(format!("no inotify watch: {e}"))),
        };
        Resident {
            shared,
            waker,
            thread: Mutex::new(thread),
            watch_why,
        }
    }

    /// Recompute now, on the caller's thread (after this duty's own write, so its answer and the door agree at once).
    pub fn refresh(&self) {
        self.shared.round();
    }

    /// The held reading.
    pub fn held(&self) -> Arc<Held> {
        self.shared.held()
    }

    pub fn seat_px(&self, args: &Value) -> Option<f64> {
        let seat = args
            .as_str()
            .or_else(|| args.get("seat").and_then(Value::as_str))
            .unwrap_or_default();
        let held = self.held();
        held.inputs.settings.as_ref().ok()
            .map(|s| crate::ceilings::parked_x(s, Some(seat), held.inputs.family_of(seat).ok().as_deref()))
    }

    /// How many rounds have run (round 0 included).
    pub fn rounds(&self) -> u64 {
        self.shared.rounds.load(Ordering::SeqCst)
    }

    /// Hosted `capacity.read` for `rules/capacity_note.ts`: the fields `facts::capacity_note_read` keeps, with exact
    /// field parity to `capacity.read`.
    pub(crate) fn fact_for_capacity_note(&self, args: &Value, payload: &Value) -> Result<Value, String> {
        let held = self.held();
        let seat = args.as_str().unwrap_or_default();
        let at = now();
        let census = if payload.get("hook_event_name").and_then(Value::as_str) == Some("Stop") {
            Value::Null
        } else {
            self.lanes_live(&held, seat, payload, None, at)
        };
        Ok(facts::capacity_note_read(reading::read_for_capacity_note(
            &held.inputs,
            &held.room,
            &self.shared.root,
            seat,
            &census,
            at,
        )))
    }

    /// Bind duty 2's count of the helpers fleet runs for a seat.
    pub fn count_helpers(&self, read: HelpersReader) {
        let _ = self.shared.helpers.set(read);
    }

    /// The helpers fleet itself runs for `seat` now. Each holds one of the seat's lanes as its own subagent does, and the
    /// seat's session census cannot see it: whoever counts a seat's lanes adds this one number (the free-slots memo, so the
    /// free-lanes hint and the capacity board; the spawn door's census; lane-fill's sample and its launch).
    pub fn helpers(&self, seat: &str) -> Result<i64, String> {
        self.shared.helpers.get().map_or(Ok(0), |read| read(seat))
    }

    /// The live census of the session `payload` names, with the helpers fleet runs for its seat (`_fleet_seat`, the hook
    /// host's word, else the `seat` asked about). Settings or helpers that do not read count nothing (live UNKNOWN, said), never the defaults or a zero.
    fn lanes_live(&self, held: &Held, seat: &str, payload: &Value, enough: Option<u64>, at: f64) -> Value {
        let payload = canonical_census_payload(held, seat, payload, at);
        let payload = payload.as_ref();
        let unread = |reader: &str, what: &str, why: &str| json!({"live": null, "why": {"what": what, "how": format!("did not read ({why})"),
                                                                                       "reader": reader}, "parts": {}});
        let named = ["_fleet_seat", "seat"].iter().find_map(|key| payload.get(*key)?.as_str()).unwrap_or(seat);
        let record = held.inputs.register.as_ref().ok().and_then(|r| r.get(named)?.record.as_ref());
        let devin = crate::census::devin_live(record, payload);
        let is_devin = devin.is_some();
        let mut census = match held.inputs.settings.as_ref() {
            Ok(_) if is_devin => devin.unwrap_or_default(),
            Ok(s) => self.shared.census.lock().unwrap_or_else(|p| p.into_inner()).live(payload, enough, at, &Knobs::of(s)),
            Err(why) => return unread("settings", "the settings", why),
        };
        let seat = if is_devin { named } else { payload.get("_fleet_seat").and_then(Value::as_str).unwrap_or(seat) };
        let Some(own) = census["live"].as_i64().filter(|_| !seat.is_empty()) else { return census };
        match self.helpers(seat) {
            Ok(0) => {}
            Ok(helpers) => {
                census["live"] = json!(own + helpers);
                census["parts"]["helpers"] = json!(helpers);
                if let Some(working) = census["parts"]["working"].as_i64() {
                    census["parts"]["working"] = json!(working + helpers);
                }
            }
            Err(why) => return unread("helpers", "the helpers fleet started", &why),
        }
        census
    }

    /// `seat`'s living helpers at this moment, `(alive, waiting)`: the spawn door's own count (`subagents.live`), over the
    /// session `memo`, the seat's published count, names. For a start, which must not trust a count taken before the starts
    /// just let through; whoever only shows a number reads the published one. A memo that names no session keeps its own
    /// count of the seat's subagents, and the helpers fleet runs are always read anew.
    pub fn living(&self, seat: &str, memo: &reading::Memo, at: f64) -> Result<(i64, i64), String> {
        let session = memo.session_id.as_deref().unwrap_or_default();
        let devin = session.strip_prefix("devin:");
        if devin.is_none() && memo.transcript_path.is_none() {
            let own = memo.running.ok_or("its published count holds no number")? - memo.helpers;
            return Ok((own.max(0) + self.helpers(seat)?, memo.waiting.unwrap_or(0)));
        }
        let payload = json!({"session_id": devin.unwrap_or(session), "transcript_path": memo.transcript_path});
        self.alive_and_waiting(&self.held(), seat, &payload, at)
    }

    fn alive_and_waiting(&self, held: &Held, seat: &str, payload: &Value, at: f64) -> Result<(i64, i64), String> {
        let census = self.lanes_live(held, seat, payload, None, at);
        let alive = census["live"].as_i64().ok_or_else(|| {
            let why = |k: &str| census["why"][k].as_str().unwrap_or("the census");
            format!("{} {}", why("what"), why("how"))
        })?;
        Ok((alive, census["parts"]["waiting"].as_i64().unwrap_or(0)))
    }

    /// The hook chain's own state root, `<global>/.state/hooks` (fleetd-hooks hubcost `trap_root`, the root `hubcost.trap_env` hands the rules), where the spawn door keeps its book of starts.
    fn hooks_state_root(&self) -> std::path::PathBuf {
        self.shared.root.join(".state/hooks")
    }

    /// The places `seat` had taken when its agent's call `payload` asked to start a helper, as the native door counts them:
    /// the helpers alive then and the starts still on their way, this one and any later one left out.
    pub fn taken_before(&self, held: &Held, seat: &str, payload: &Value, at: f64) -> Result<i64, String> {
        let s = held.inputs.settings.as_ref().map_err(Clone::clone)?;
        let (alive, waiting) = self.alive_and_waiting(held, seat, payload, at)?;
        let parked_x = crate::ceilings::parked_x(s, Some(seat), held.inputs.family_of(seat).ok().as_deref());
        let cap = held.inputs.limit_today(seat).ok().and_then(|cap| cap.lanes()).map(|n| n as i64);
        // The hook chain keeps its book under its own state root, by `hooks_state_root` alone.
        let ttl = s.number(fleetd_infra::spawnreserve::TTL_KEY).unwrap_or(120.0);
        let takes = fleetd_infra::spawnreserve::takes(&self.hooks_state_root(), ttl, at)?;
        let own = payload["tool_use_id"].as_str();
        let asked = takes.iter().find(|take| Some(take.id.as_str()) == own).map_or(at, |take| take.at);
        let ahead = takes.iter().filter(|take| {
            Some(take.id.as_str()) != own && take.at <= asked && take.belongs_to(payload["session_id"].as_str(), Some(seat))
        });
        Ok(crate::ceilings::places_taken(cap, alive, Some(waiting), parked_x) + ahead.count() as i64)
    }

    /// One door fact by name, from the held reading, with its age; the live census is counted at the call, for the
    /// session the call's `payload` names, with the held settings. None for a name this duty does not serve.
    pub fn fact(&self, name: &str, args: &Value, payload: &Value) -> Option<Result<Value, String>> {
        if name == facts::PARENT {
            return Some(Ok(crate::census::caller_parent(payload)));
        }
        let held = self.held();
        let at = now();
        let seat = args
            .as_str()
            .or_else(|| args.get("seat").and_then(Value::as_str))
            .unwrap_or_default();
        let census = |enough: Option<u64>| self.lanes_live(&held, seat, payload, enough, at);
        if name == facts::CENSUS {
            return Some(Ok(census(args.get("enough").and_then(Value::as_u64))));
        }
        if name == facts::READ {
            return Some(Ok(reading::read(&held.inputs, &held.room, &self.shared.root, seat, &census(None), at)));
        }
        if name == facts::RESUMES {
            let payload = canonical_census_payload(&held, "", payload, at);
            let wakes = held.inputs.settings.as_ref().is_ok_and(|s| {
                self.shared.census.lock().unwrap_or_else(|p| p.into_inner()).resumes(payload.as_ref(), &Knobs::of(s))
            });
            return Some(Ok(wakes.into()));
        }
        if name == facts::FULL {
            return Some(Ok(self.nearly_full(&held, seat, canonical_census_payload(&held, "", payload, at).as_ref()).unwrap_or(Value::Null)));
        }
        let k = &held.knobs;
        let seat_px = held.inputs.settings.as_ref().ok()
            .map(|s| crate::ceilings::parked_x(s, Some(seat), held.inputs.family_of(seat).ok().as_deref()));
        let answer = match name {
            facts::PACE => pace::pace(&held.pace.held, seat, now(), k),
            facts::READING => pace::reading(&held.pace, seat, now(), k),
            facts::LINE => pace::line(args, k),
            facts::SUMMARY => Value::from(pace::summary(args)),
            facts::TOKENS => Value::from(pace::tokens(args)),
            facts::ERROR_PRESSURE => Value::from(pace::error_pressure(&args["own"], &args["tokens"], k)),
            facts::CAPACITY_LINE => Value::from(reading::line(args, seat_px)),
            facts::HOMED_WASTE => facts::homed_waste_for(&held.inputs, &held.room, seat, now())
                .map_or(Value::Null, Value::String),
            facts::SEAT_RECORD => held.inputs.register.as_ref().ok().and_then(|r| r.get(seat)?.record.clone()).unwrap_or_default(),
            _ => return facts::fact(&held.inputs, name, seat).map(|v| Ok(facts::aged(v, now() - held.at))),
        };
        Some(Ok(answer))
    }

    /// `{held, window, end}` when the helper the message wakes holds `subagent_cap.full_share` of its seat's window less the 20,000 tokens Claude Code keeps for a reply.
    fn nearly_full(&self, held: &Held, seat: &str, payload: &Value) -> Option<Value> {
        let settings = held.inputs.settings.as_ref().ok()?;
        let record = held.inputs.register.as_ref().ok()?.get(seat)?.record.as_ref()?.as_object()?;
        if record.get("harness").and_then(Value::as_str) != Some(fleetd_seats::recipe::CLAUDE_PROXY) {
            return None;
        }
        let words = settings.words("subagent_cap.full_share");
        let who = fleetd_infra::scoped_words::Who { seat: Some(seat), family: record.get("family").and_then(Value::as_str), tier: None };
        let share = fleetd_infra::scoped_words::pick(words.iter().map(String::as_str), who, fleetd_infra::scoped_words::fraction)?;
        let tokens = crate::census::Census::held_tokens(payload, &Knobs::of(settings))?;
        let (window, _) = fleetd_seats::duty::window_said(&self.shared.root, record, seat)?;
        let end = (share * (window - 20_000) as f64) as i64;
        (tokens as f64 >= share * (window - 20_000) as f64)
            .then(|| json!({"held": tokens, "window": window, "end": end}))
    }

    /// The session's live subagents by the spawn door's own count (`subagents.live`, under the held settings), and how
    /// many of them only wait for a machine (`census::Census::live_split`), or None when it did not read: what the free-slots
    /// memo writer recounts.
    pub fn live_split(&self, payload: &Value) -> Option<crate::census::LiveSplit> {
        let held = self.held();
        let s = held.inputs.settings.as_ref().ok()?;
        let at = now();
        let effective = canonical_census_payload(&held, "", payload, at);
        let mut k = Knobs::of(s).reserving(&self.hooks_state_root());
        k.shell_snapshot_s = k
            .shell_snapshot_s
            .max(s.number("stopguard.slots_shell_snapshot_s").unwrap_or_default());
        self.shared
            .census
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live_split(effective.as_ref(), at, &k)
    }

    /// The lane ledger's read for the session `payload` names (`census::Census::lanes`), or an UNKNOWN naming why the
    /// settings did not read. This is THE ONE reader `fleet q lanes` prints from, so a census budget that ran out is the
    /// same UNKNOWN line here as at the spawn door, never a zero.
    pub fn lanes(&self, payload: &Value) -> Value {
        let held = self.held();
        let read = |c: &mut crate::census::Census, now: f64, k: &Knobs| c.lanes(payload, now, k);
        match held.inputs.settings.as_ref() {
            Ok(s) => read(&mut self.shared.census.lock().unwrap_or_else(|p| p.into_inner()), now(), &Knobs::of(s)),
            Err(why) => serde_json::json!({"why": format!("settings unread ({why})"), "live": {"live": null}}),
        }
    }

    /// Each subagent of the session `payload` names, with its running verdict at `now` (`census::Census::running`, the
    /// ONE census `fleet q lanes` and the spawn door read), or UNKNOWN naming why it did not read.
    pub fn running(&self, payload: &Value, now: f64) -> Result<std::collections::BTreeMap<String, Option<bool>>, String> {
        let held = self.held();
        let s = held.inputs.settings.as_ref().map_err(|why| format!("settings unread ({why})"))?;
        self.shared.census.lock().unwrap_or_else(|p| p.into_inner()).running(payload, now, &Knobs::of(s))
    }

    /// Whose work `pid` in `room` is (`census::Census::name_pid`), over every session a lane memo counts.
    pub fn name_pid(&self, state_dir: &std::path::Path, asker: &str, pid: i64, room: &str, now: f64) -> Option<String> {
        let held = self.held();
        let k = Knobs::of(held.inputs.settings.as_ref().ok()?);
        let seats: Vec<(String, Value)> = std::fs::read_dir(state_dir)
            .ok()?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(reading::MEMO_PREFIX))
            .filter_map(|e| fleetd_infra::json::decode::<Value>(&fleetd_infra::filecache::read_bounded(&e.path(), 1 << 20).ok()?).ok())
            .filter_map(|memo| Some((memo["seat"].as_str()?.to_owned(), memo.get("subagents")?.clone())))
            .collect();
        self.shared.census.lock().unwrap_or_else(|p| p.into_inner()).name_pid(&seats, asker, pid, room, now, &k)
    }

    /// End the thread and wait for it.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(w) = &self.waker {
            let _ = w.wake();
        }
        if let Some(t) = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = t.join();
        }
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WatchEntry {
    Exact(std::ffi::OsString),
    Prefix(String),
    /// Matches `<seat>.json` register records (`capacity::read_register_at`), ignoring lock/log/tmp files.
    RegisterJson,
}

impl WatchEntry {
    fn matches(&self, name: &std::ffi::OsStr) -> bool {
        match self {
            WatchEntry::Exact(want) => want == name,
            WatchEntry::Prefix(prefix) => name.to_str().is_some_and(|n| n.starts_with(prefix)),
            WatchEntry::RegisterJson => name
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .is_some_and(crate::words::is_name),
        }
    }
}

type WatchList = Vec<(PathBuf, Option<Vec<WatchEntry>>)>;

/// The directories whose entries this duty reads, and the entry names that matter in each (None: every entry).
fn watched_with(root: &Path, s: &Settings) -> WatchList {
    // Which directories to watch, not a reading: settings that do not read watch the default places (the settings file's own
    // directory always), and every reading says them UNKNOWN until they read.
    let seats = crate::capacity::register_dir(root, s);
    let catalog = s.path(root, "planner.catalog_file");
    let mut out: WatchList = Vec::new();
    let mut add_in = |dir: PathBuf, entry: Option<WatchEntry>| {
        match out.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, entries)) => {
                if let (Some(entries), Some(e)) = (entries.as_mut(), entry) {
                    entries.push(e);
                } else {
                    *entries = None;
                }
            }
            None => out.push((dir, entry.map(|e| vec![e]))),
        }
    };
    let mut name_in = |dir: PathBuf, name: &std::ffi::OsStr| add_in(dir, Some(WatchEntry::Exact(name.to_owned())));
    name_in(root.to_path_buf(), std::ffi::OsStr::new(OVERRIDES));
    // Expiry wakes a held cut, but a fresh cut or early lift changes only the autoswitch record.
    for file in [
        s.path(root, "planner.pace_record"),
        s.path(root, "planner.modes_ledger"),
        crate::autoswitch::state_path(root, s),
        crate::agymeter::record_path(root, s),
    ] {
        if let (Some(dir), Some(name)) = (file.parent(), file.file_name()) {
            name_in(dir.to_path_buf(), name);
        }
    }
    if let (Some(dir), Some(name)) = (catalog.parent(), catalog.file_name()) {
        name_in(dir.to_path_buf(), name);
    }
    // The register's directory, and its own entry in its parent (so a register made after the start is seen).
    if let (Some(dir), Some(name)) = (seats.parent(), seats.file_name()) {
        name_in(dir.to_path_buf(), name);
    }
    add_in(seats, Some(WatchEntry::RegisterJson));
    out
}

/// The free-slots memos: every seat's memo writer restamps on its own hook events, so a memo that moved is read at most once per `planner.memo_round_floor_s` after the last round, never a round per write.
fn memo_watched_with(root: &Path, s: &Settings) -> WatchList {
    vec![(s.path(root, "planner.slots_dir"), Some(vec![WatchEntry::Prefix(MEMO_PREFIX.to_owned())]))]
}

/// The plan-pace inputs' directories: the collector's usage folder (every entry), the limits record's and the kept
/// targets' (their own names).
fn pace_watched_with(root: &Path, s: &Settings) -> WatchList {
    let k = pace::Knobs::of(root, s);
    let mut out = vec![(k.usage_dir.clone(), None)];
    // The usage folder's own entry in its parent too, so a folder made after the start is seen.
    for file in [&k.usage_dir, &k.limits_file, &k.state_file] {
        if let (Some(dir), Some(name)) = (file.parent(), file.file_name()) {
            out.push((dir.to_path_buf(), Some(vec![WatchEntry::Exact(name.to_owned())])));
        }
    }
    out
}

fn watch_sets(root: &Path, settings: &Result<Settings, String>) -> (WatchList, WatchList, WatchList) {
    let fallback;
    let s = match settings {
        Ok(s) => s,
        Err(_) => {
            fallback = Settings::empty();
            &fallback
        }
    };
    (watched_with(root, s), pace_watched_with(root, s), memo_watched_with(root, s))
}

/// `planner.memo_round_floor_s` under the held settings (0: a memo is read at once, the old behaviour).
fn memo_floor_s(held: &Held) -> f64 {
    let s = held.inputs.settings.as_ref().ok();
    s.and_then(|s| s.number("planner.memo_round_floor_s"))
        .filter(|f| f.is_finite() && *f > 0.0)
        .map_or(0.0, |f| f.min(86_400.0))
}

/// Whether a signal names an entry of one of `dirs`.
fn names(dirs: &[(PathBuf, Option<Vec<WatchEntry>>)], sig: &Signal) -> bool {
    match sig {
        Signal::Dir { dir, name, .. } => dirs.iter().any(|(d, entries)| {
            d == dir
                && match (entries, name) {
                    (None, _) | (_, None) => true,
                    (Some(entries), Some(n)) => entries.iter().any(|w| w.matches(n)),
                }
        }),
        Signal::Overflow => true,
        _ => false,
    }
}

/// The thread: watch every input directory that exists, wait for a change or the next expiry, recompute. A bursty input
/// is read at its floor past the last round, never once per write: a plan-pace input at `planpace.refresh_s` (the
/// collector appends in bursts), a free-slots memo at `planner.memo_round_floor_s`. Settings, register and catalog
/// changes are read at once.
fn watch(shared: &Shared, mut waiter: Waiter) {
    let (mut dirs, mut pace_dirs, mut memo_dirs) = watch_sets(&shared.root, &shared.held().inputs.settings);
    let mut pending: Option<f64> = None;
    loop {
        for (dir, _) in dirs.iter().chain(&pace_dirs).chain(&memo_dirs) {
            if !waiter.watching(dir) && dir.is_dir() {
                let _ = waiter.watch_dir(dir);
            }
        }
        let held = shared.held();
        let end = [held.next_expiry(), pending].into_iter().flatten().reduce(f64::min);
        let timeout = end.map(|end| {
            let secs = end - now();
            let clamped = if secs.is_finite() { secs.clamp(0.0, 86_400.0 * 365.0) } else { 0.0 };
            fleetd_infra::time::safe_duration_secs(clamped)
        });
        // A poll that fails cannot wait: the thread ends, and the held reading still answers with its age (and moves on
        // this duty's own writes).
        let Ok(signals) = waiter.wait(timeout) else {
            return;
        };
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        let timed_out = signals.is_empty() || end.is_some_and(|e| now() >= e);
        let moved = signals.iter().any(|sig| names(&dirs, sig));
        let paced = signals.iter().any(|sig| names(&pace_dirs, sig));
        let memo = signals.iter().any(|sig| names(&memo_dirs, sig));
        // The earliest floor among the bursty inputs that moved: one round then reads them all.
        let floor = [paced.then_some(held.knobs.refresh_s), memo.then(|| memo_floor_s(&held))]
            .into_iter()
            .flatten()
            .reduce(f64::min)
            .map(|f| held.at + f);
        if let (Some(floor), false, false) = (floor, moved, timed_out) {
            if now() < floor {
                pending = Some(pending.map_or(floor, |p| p.min(floor)));
                continue;
            }
        }
        if moved || paced || memo || timed_out {
            pending = None;
            let sets = fleetd_infra::dutyio::fold("planner-resident", || {
                let fresh = shared.round();
                // A settings change may move the register, the catalog or a plan-pace input to another directory;
                // reuse the Settings already loaded by this round instead of re-reading settings.json 3x.
                watch_sets(&shared.root, &fresh.inputs.settings)
            });
            (dirs, pace_dirs, memo_dirs) = sets;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::time::{Duration, Instant};

    /// A directory of this test's own. Named by a counter, never by the clock: the two tests start on two threads at
    /// once, and two reads of the f64 clock less than its step (about 0.24 us at today's epoch) apart named ONE directory,
    /// so each test renamed the other's settings file (job_0d6bd600027f3492a61cb240: NotFound at the rename, cap 2 where
    /// 0 was written).
    fn root() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("FRONT_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!("g5res-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("seats")).unwrap();
        fs::write(dir.join("seats/seat-a.json"), br#"{"family": "flash", "project": "p"}"#).unwrap();
        dir
    }

    fn put_words(root: &Path, words: &[&str]) {
        let doc = json!({"subagent_cap.by_family": words});
        let tmp = root.join("settings.json.tmp");
        fs::write(&tmp, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        fs::rename(tmp, root.join("settings.json")).unwrap();
    }

    fn cap_of(r: &Resident) -> Value {
        r.fact("subagent_cap.qualification", &json!("seat-a"), &Value::Null).unwrap().unwrap()["cap"].clone()
    }

    /// Wait until the held reading shows the change, bounded: the product never polls; this test waits on its own
    /// signal-driven rounds. It waits for the reading, not for a round count: a write that is not atomic signals more
    /// than once (the create, then the bytes), and the first round may read the file before its bytes are there.
    fn settle(r: &Resident, what: &str, shows: impl Fn(&Resident) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !shows(r) {
            assert!(Instant::now() < end, "after {} rounds the held reading does not show {what}", r.rounds());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_first_answer_is_held_before_start_returns_and_a_change_moves_it() {
        let root = root();
        put_words(&root, &["seat-a=0"]);
        let r = Resident::start(&root);
        assert!(r.watch_why.is_none(), "{:?}", r.watch_why);
        assert_eq!(cap_of(&r), json!(0), "round 0 is held when start returns");
        put_words(&root, &["seat-a=3"]);
        settle(&r, "an atomic replace of the settings (cap 3)", |r| cap_of(r) == json!(3));
        fs::write(root.join("seats/seat-b.json"), br#"{"family": "flash"}"#).unwrap();
        let class = "no budget: 1-lane class (subagent_cap.default=1)";
        let limit_b = |r: &Resident| r.fact("subagent_cap.limit", &json!("seat-b"), &Value::Null).unwrap().unwrap();
        settle(&r, "a seat written after start, in its 1-lane class", |r| limit_b(r)["source"] == class);
        let b = limit_b(&r);
        assert_eq!(b["source"], class, "{b}");
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_message_to_a_nearly_full_helper_of_a_local_seat_says_what_it_holds() {
        let root = root();
        for (seat, harness) in [("seat-q", "claude-proxy"), ("seat-c", "claude")] {
            fs::write(root.join(format!("seats/{seat}.json")), json!({"seat": seat, "family": "qwen4", "harness": harness}).to_string()).unwrap();
        }
        fs::write(root.join("settings.json"), json!({"compaction.seat_windows": ["seat-q=220000", "seat-c=220000"]}).to_string()).unwrap();
        let subs = root.join("chat/s1/subagents");
        fs::create_dir_all(&subs).unwrap();
        for (id, held) in [("full", 119_000), ("half", 118_000)] {
            let row = |n: i64| json!({"type": "assistant", "message": {"usage": {"input_tokens": 500, "cache_read_input_tokens": n, "output_tokens": 500}}});
            fs::write(subs.join(format!("agent-{id}.jsonl")), format!("{}\n{}\n{}\n{}\n", row(150_000), row(held), json!({"type": "assistant", "message": {"usage": {"input_tokens": 0, "output_tokens": 9}}}), json!({"type": "user", "message": {"content": "\"usage\""}}))).unwrap();
        }
        let r = Resident::start(&root);
        let full = |seat: &str, to: &str| r.fact(facts::FULL, &json!(seat), &json!({"transcript_path": root.join("chat/s1.jsonl"), "session_id": "s1", "tool_input": {"to": to}})).unwrap().unwrap();
        assert_eq!(full("seat-q", "full"), json!({"held": 120_000, "window": 220_000, "end": 120_000}), "0.60 of the window less 20,000 is 120,000");
        assert_eq!([full("seat-q", "half"), full("seat-q", "gone"), full("seat-c", "full")], [Value::Null, Value::Null, Value::Null], "under it, not read, a Claude seat");
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn configured_pace_state_wakes_the_immediate_watch() {
        let root = Path::new("/planner");
        let doc = json!({"autoswitch.state_file": "cuts.json"});
        let settings = Settings::from_doc(doc.as_object().unwrap().clone());
        let (dirs, _, _) = watch_sets(root, &Ok(settings));
        let changed = |name: &str| Signal::Dir { dir: root.join(".state"), name: Some(name.into()), settled: true };
        assert!(!names(&dirs, &changed("unrelated.json")));
        assert!(names(&dirs, &changed("cuts.json")));
    }

    /// Work per write is bounded: N free-slots memo writes inside `planner.memo_round_floor_s` of the last round are one round at the floor, never N.
    #[test]
    fn a_burst_of_memo_writes_is_one_round_at_the_floor() {
        let root = root();
        let doc = json!({"planner.memo_round_floor_s": 0.6});
        let tmp = root.join("settings.json.tmp");
        fs::write(&tmp, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        fs::rename(tmp, root.join("settings.json")).unwrap();
        fs::create_dir_all(root.join(".state")).unwrap();
        let r = Resident::start(&root);
        assert!(r.watch_why.is_none(), "{:?}", r.watch_why);
        let before = r.rounds();
        for i in 0..20 {
            let tmp = root.join(".state/.memo.tmp");
            fs::write(&tmp, fleetd_infra::json::encode(&json!({"v": 1, "at": i, "seat": "seat-a", "running": i})).unwrap()).unwrap();
            fs::rename(&tmp, root.join(".state").join(format!("{MEMO_PREFIX}seat-a.json"))).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(r.rounds(), before, "20 memo writes inside the floor ran rounds of their own");
        // Unrelated writes in the same directory keep the wait waking on signals; the floor still comes due.
        let stop = Arc::new(AtomicBool::new(false));
        let noise = {
            let (stop, path) = (Arc::clone(&stop), root.join(".state/unrelated.json"));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let _ = fs::write(&path, b"{}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        settle(&r, "the memos read at the floor, under unrelated writes", |r| r.rounds() > before);
        stop.store(true, Ordering::SeqCst);
        let _ = noise.join();
        std::thread::sleep(Duration::from_millis(100));
        assert!(r.rounds() - before <= 2, "{} rounds for one burst", r.rounds() - before);
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_old_reading_answers_with_its_age_and_never_refuses_to_answer() {
        let root = root();
        put_words(&root, &["seat-a=2"]);
        let r = Resident::start(&root);
        r.stop();
        // The watcher is gone: nothing will move the reading again. It still answers, with its age.
        std::thread::sleep(Duration::from_millis(20));
        let got = r.fact("subagent_cap.limit", &json!("seat-a"), &Value::Null).unwrap().unwrap();
        assert_eq!((got["limit"].clone(), got["source"].clone()), (json!(2), json!("seat word seat-a=")));
        assert!(got["age_s"].as_f64().unwrap() >= 0.02, "{got}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn wave3_start_clamps_huge_watch_buffer_and_memo_floor() {
        let root = root();
        let doc = json!({
            "planner.watch_buffer_bytes": 1e30,
            "planner.memo_round_floor_s": 1e30,
        });
        fs::write(root.join("settings.json"), fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let r = Resident::start(&root);
        let floor = memo_floor_s(&r.held());
        assert!(
            Duration::try_from_secs_f64(floor).is_ok() && floor <= 86_400.0,
            "memo_floor_s must stay bounded for Duration::from_secs_f64: {floor}"
        );
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn round_dedup_reads_settings_and_even_pace_once_with_identical_output() {
        let root = root();
        fs::create_dir_all(root.join(".state")).unwrap();
        // Pad settings.json (~60 KiB) and even-pace.json (~80 KiB) so duplicate reads show up cleanly in rchar.
        let settings_doc = json!({
            "subagent_cap.by_family": ["seat-a=4"],
            "planner.pace_record": ".state/even-pace.json",
            "autoswitch.agy_usage_record": "agy-usage.json",
            "x.pad": "s".repeat(60_000),
        });
        fs::write(root.join("settings.json"), fleetd_infra::json::encode(&settings_doc).unwrap()).unwrap();
        let pace_doc = json!({
            "at": 1_800_000_000.0,
            "rooms": [{
                "name": "claude-pool",
                "family": "anthropic",
                "provider": "anthropic",
                "scope": "shared",
                "state": "READ",
                "left_pct": 85.0,
                "capacity_pct": 100.0,
                "read_at": 1_800_000_000.0,
                "fresh_until": 1_800_003_600.0,
                "pad": "e".repeat(80_000),
            }]
        });
        fs::write(root.join(".state/even-pace.json"), fleetd_infra::json::encode(&pace_doc).unwrap()).unwrap();
        let agy_doc = json!({
            "v": 1,
            "at": 1_800_000_000.0,
            "bucket": "gemini-weekly",
            "accounts": [{
                "name": "acct1",
                "remaining": 0.9,
                "resets_at": 1_800_600_000.0,
                "group": "gemini",
                "why": null,
            }]
        });
        fs::write(root.join(".state/agy-usage.json"), fleetd_infra::json::encode(&agy_doc).unwrap()).unwrap();

        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        let at = 1_800_000_010.0;
        // Measure one deduplicated round + watch_sets refresh.
        let mut pace_state = Pace::default();
        let b0 = rchar();
        let held = Held::read(&root, at, &mut pace_state, None, None);
        let (d1, p1, m1) = watch_sets(&root, &held.inputs.settings);
        let delta = rchar().saturating_sub(b0);

        // Single pass reads ~60 KiB settings + ~80 KiB even-pace + tiny files (~150 KiB total).
        // Duplicate 4x settings (~240 KiB) + 2x even-pace (~160 KiB) would exceed 400 KiB.
        assert!(delta < 230_000, "deduped round + watch_sets read {delta} B (expected single read < 230 KiB)");
        assert!(!d1.is_empty() && !p1.is_empty() && !m1.is_empty());

        // Output matches uncached Inputs::load + Room::load identically.
        let uncached_inputs = Inputs::load(&root, at);
        let uncached_room = Room::load(&root, &uncached_inputs.settings, at);
        assert_eq!(held.inputs.agy_room, uncached_inputs.agy_room);
        assert_eq!(held.inputs.door("seat-a"), uncached_inputs.door("seat-a"));
        assert_eq!(
            held.room.pools.as_ref().map(|v| v.iter().map(|p| &p.name).collect::<Vec<_>>()),
            uncached_room.pools.as_ref().map(|v| v.iter().map(|p| &p.name).collect::<Vec<_>>()),
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_spawn_doors_census_counts_its_lane_takes() {
        let root = root();
        let session = format!("reserve-resident-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        fs::create_dir_all(parent.with_extension("").join("subagents")).unwrap();
        let payload = json!({"session_id": session, "transcript_path": parent.to_string_lossy()});
        // The shipped take life, so a slow walk never lets the take expire under the assertion.
        fs::write(root.join("settings.json"), fleetd_infra::json::encode(&json!({"subagent_cap.reservation_ttl_s": 120})).unwrap()).unwrap();
        let r = Resident::start(&root);
        assert_eq!(r.live_split(&payload).map(|n| n.live), Some(0), "nothing on disk, no take held");
        let path = fleetd_infra::spawnreserve::path(&root.join(".state/hooks"));
        let take = fleetd_infra::spawnreserve::Take {
            id: "toolu_r1".into(),
            at: now(),
            session: Some(session.clone()),
            seat: Some("seat-a".into()),
            root: None,
            rows: Vec::new(),
            kind: None,
        };
        fleetd_infra::spawnreserve::under_lock(&path, |takes| takes.insert(take.id.clone(), take)).unwrap();
        assert_eq!(r.live_split(&payload).map(|n| (n.live, n.waiting)), Some((1, 0)), "the held take is a lane the census cannot see on disk yet");
        // A helper fleet started for the seat holds a lane at the door too, and one that did not read is no zero.
        let helpers = Arc::new(Mutex::new(Ok(1)));
        let read = Arc::clone(&helpers);
        r.count_helpers(Arc::new(move |seat: &str| if seat == "seat-a" { read.lock().unwrap().clone() } else { Ok(0) }));
        let door = |seat: &str| {
            let mut payload = payload.clone();
            payload["_fleet_seat"] = json!(seat);
            r.fact(facts::CENSUS, &json!({"enough": 4}), &payload).unwrap().unwrap()["live"].clone()
        };
        assert_eq!((door("seat-a"), door("seat-b")), (json!(1), json!(0)));
        *helpers.lock().unwrap() = Err("the pane host did not read".to_owned());
        assert_eq!(door("seat-a"), Value::Null);
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    // danger: revert: without it the memo writer's per-recount /proc pass returns unseen — the front's top read-rate lever.
    #[test]
    fn the_memo_writers_count_stands_on_an_older_process_pass_than_the_doors() {
        let root = root();
        // The door's window sits under any count's own duration, so every count past the first pays a pass on the
        // old knobs; the memo's 30 s window reuses it. No sleeps: each old-knob count itself takes longer than the
        // door's window, so the next count finds the pass stale.
        let doc = json!({"subagent_cap.shell_snapshot_s": 0.0001, "stopguard.slots_shell_snapshot_s": 30});
        fs::write(root.join("settings.json"), fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let r = Resident::start(&root);
        let session = format!("memo-pass-{}", std::process::id());
        let transcript = root.join(format!("projects/p/{session}.jsonl"));
        let payload = json!({"session_id": session, "transcript_path": transcript.to_string_lossy()});
        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        // The first count pays the cold walks (registry, resume index); the memo's recounts are the warm ones.
        let _ = r.live_split(&payload);
        let mut read = 0u64;
        for _ in 0..8 {
            let before = rchar();
            let _ = r.live_split(&payload);
            read += rchar().saturating_sub(before);
        }
        assert!(read < 32 * 1024, "eight memo-writer counts inside their window read {read} B — each took a fresh /proc pass");
        // Control: the door's own count still takes a fresh pass inside the same gap, so a pass reads real bytes.
        let before = rchar();
        let _ = r.fact(facts::CENSUS, &json!({}), &payload);
        let door = rchar().saturating_sub(before);
        assert!(door > 4 * 1024, "control: one door count read only {door} B — the pass proves nothing");
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    // danger: refusal: a keyless Devin seat with fleet-launched helpers undercounts them and overshoots its cap
    #[test]
    fn devin_keyless_census_counts_fleet_helpers() {
        let root = root();
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(root.join("devin/cli")).unwrap();
        fs::write(
            root.join("seats/dv.json"),
            fleetd_infra::json::encode(&json!({
                "seat": "dv",
                "family": "devin",
                "project": "proj",
                "harness": "vendor-cli",
                "cli": "devin",
                "agent_cmd": format!("env XDG_DATA_HOME={} devin", root.display()),
            }))
            .unwrap(),
        )
        .unwrap();
        let con = rusqlite::Connection::open(root.join(fleetd_seats::devinstore::STORE)).unwrap();
        con.execute_batch(
            "create table message_nodes (session_id text, node_id integer, chat_message text);
             create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at integer);
             insert into message_nodes values ('s', 2, '{\"role\":\"assistant\",\"metadata\":{\"finish_reason\":\"tool_calls\"}}');
             insert into subagent_heads values ('s', 'h1', 2, 4000000000);",
        )
        .unwrap();
        let r = Resident::start(&root);
        r.count_helpers(Arc::new(|seat: &str| Ok(i64::from(seat == "dv"))));
        let got = r
            .fact(facts::CENSUS, &json!({"enough": 2}), &json!({"session_id": "s", "seat": "dv"}))
            .unwrap()
            .unwrap();
        assert_eq!(got["live"], json!(2), "keyless Devin census must add fleet helpers: {got}");
        assert_eq!(got["parts"]["helpers"], json!(1), "helpers part must be reported: {got}");
        r.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn watched_with_includes_agy_usage_record() {
        let root = root();
        let s = Settings::empty();
        let agy_path = crate::agymeter::record_path(&root, &s);
        let watched = watched_with(&root, &s);
        let found = watched.iter().any(|(dir, names)| {
            Some(dir.as_path()) == agy_path.parent()
                && match names {
                    None => true,
                    Some(list) => agy_path.file_name().is_some_and(|n| list.iter().any(|w| w.matches(n))),
                }
        });
        let _ = fs::remove_dir_all(root);
        assert!(found, "watched_with must watch agy-usage record {} so held modes stay fresh", agy_path.display());
    }

    #[test]
    fn modes_sample_from_held_matches_disk_read_with_zero_rchar() {
        let root = root();
        fs::create_dir_all(root.join(".state")).unwrap();
        let settings_doc = json!({
            "planner.pace_record": ".state/even-pace.json",
            "autoswitch.agy_usage_record": "agy-usage.json",
            "x.pad": "s".repeat(60_000),
        });
        fs::write(root.join("settings.json"), fleetd_infra::json::encode(&settings_doc).unwrap()).unwrap();
        let fresh_until = 1_800_003_600.0;
        let pace_doc = json!({
            "ts": 1_800_000_000.0,
            "fresh_until": fresh_until,
            "pools": [{
                "name": "example",
                "family": "sample",
                "scope": "shared",
                "state": "AHEAD",
                "quota_known": true,
                "remaining_pct": 96.0,
                "capacity_pct": 100.0,
                "ts": 1_800_000_000.0,
                "pad": "e".repeat(80_000),
            }]
        });
        fs::write(root.join(".state/even-pace.json"), fleetd_infra::json::encode(&pace_doc).unwrap()).unwrap();
        let agy_doc = json!({
            "v": 1,
            "at": 1_800_000_000.0,
            "bucket": "gemini-weekly",
            "accounts": [{
                "name": "acct1",
                "remaining": 0.9,
                "resets_at": 1_800_600_000.0,
                "group": "gemini",
                "why": null,
            }]
        });
        fs::write(root.join(".state/agy-usage.json"), fleetd_infra::json::encode(&agy_doc).unwrap()).unwrap();

        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        let at = 1_800_000_010.0;
        let mut pace_state = Pace::default();
        let held = Held::read(&root, at, &mut pace_state, None, None);
        assert_eq!(held.publication_fresh_until, Some(fresh_until), "real even-pace.json must expose Some(fresh_until)");
        assert!(
            held.next_expiry().is_some_and(|exp| exp <= fresh_until),
            "Held::next_expiry must schedule publication expiry ({fresh_until}), got {:?}",
            held.next_expiry()
        );

        let b0 = rchar();
        let (from_held, held_until) = modes_sample_for_tick(Some(&held), &root, at).expect("modes_sample_for_tick fresh");
        let held_delta = rchar().saturating_sub(b0);

        let (from_disk, disk_until) = reading::modes_sample_at(&root, at).expect("modes_sample_at fresh");
        assert_eq!(held_until, Some(fresh_until), "fresh window must carry Some(deadline)");
        assert_eq!(held_until, disk_until, "publication_fresh_until must match modes_sample_at");
        let summarize = |m: &std::collections::BTreeMap<String, crate::modes::Mode>| {
            m.iter().map(|(k, v)| (k.clone(), v.mode.clone(), v.lanes)).collect::<Vec<_>>()
        };
        assert!(from_held.contains_key("sample"), "named mode 'sample' must be present: {:?}", from_held.keys().collect::<Vec<_>>());
        assert_ne!(from_held["sample"].mode, "UNKNOWN", "fresh sample pool must not be UNKNOWN: {:?}", from_held["sample"]);
        assert_eq!(summarize(&from_held), summarize(&from_disk), "held modes must match disk modes");
        assert!(held_delta < 4096, "modes_sample_for_tick inside fresh window must do zero file reads (got {held_delta} B)");

        // After publication expiry WITHOUT any file writes: must fall back to modes_sample_at so quota clears identically.
        let expired_at = fresh_until + 1.0;
        let (expired_tick, expired_tick_until) =
            modes_sample_for_tick(Some(&held), &root, expired_at).expect("modes_sample_for_tick expired");
        let (expired_disk, expired_disk_until) =
            reading::modes_sample_at(&root, expired_at).expect("modes_sample_at expired");
        let _ = fs::remove_dir_all(root);

        assert_eq!(expired_tick_until, None, "expired publication must not witness a fresh window");
        assert_eq!(expired_tick_until, expired_disk_until);
        assert_eq!(
            summarize(&expired_tick),
            summarize(&expired_disk),
            "expired tick sample must match disk modes_sample_at without file writes"
        );
        assert_ne!(
            expired_tick["sample"].mode,
            from_held["sample"].mode,
            "expired sample pool must clear fresh quota mode ({:?} vs {:?})",
            expired_tick["sample"],
            from_held["sample"]
        );
    }

    /// danger: stuck: register_dir watch matching lock/log/tmp files wakes planner-resident every 5s
    #[test]
    fn register_dir_watch_ignores_locks_and_logs_while_matching_seat_records() {
        let root = root();
        let seats = root.join("fleetd-front").join("seats");
        fs::create_dir_all(&seats).unwrap();
        let s = Settings::empty();
        let dirs = watched_with(&root, &s);
        let sig = |name: &str| Signal::Dir {
            dir: seats.clone(),
            name: Some(std::ffi::OsString::from(name)),
            settled: true,
        };
        assert!(!names(&dirs, &sig("alpha.lifecycle.lock")), "lifecycle lock must not wake resident");
        assert!(!names(&dirs, &sig("alpha.helpers.json.lock")), "helpers lock must not wake resident");
        assert!(!names(&dirs, &sig("alpha.relaunch.log")), "relaunch log must not wake resident");
        assert!(!names(&dirs, &sig("alpha.json.tmp")), "temp file must not wake resident");
        assert!(names(&dirs, &sig("alpha.json")), "seat register record must wake resident");
        assert!(names(&dirs, &sig("seat_1-a.json")), "valid seat register record must wake resident");
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: Stop capacity.read walks the full session transcript even though owing_stop only reads seats_room
    #[test]
    fn stop_capacity_read_skips_transcript_census_while_pretooluse_keeps_it() {
        let root = root();
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(root.join(".state")).unwrap();
        fs::write(
            root.join("seats/seat-q.json"),
            fleetd_infra::json::encode(&json!({"seat": "seat-q", "family": "qwen4", "project": "fleet"})).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join(".state").join(format!("{MEMO_PREFIX}seat-q.json")),
            fleetd_infra::json::encode(&json!({"v": 1, "at": now(), "seat": "seat-q", "family": "qwen4", "running": 1, "limit": 4})).unwrap(),
        )
        .unwrap();
        let parent = root.join("chat/s-stop.jsonl");
        let subs = root.join("chat/s-stop/subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = "x".repeat(2_200_000);
        fs::write(&parent, format!("{}\n", json!({"type": "assistant", "message": {"content": pad}}))).unwrap();
        fs::write(
            subs.join("agent-a1.jsonl"),
            format!("{}\n", json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": pad}})),
        )
        .unwrap();
        let r = Resident::start(&root);
        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        let stop_payload = json!({
            "hook_event_name": "Stop",
            "session_id": "s-stop",
            "transcript_path": parent.to_string_lossy(),
        });
        let b0 = rchar();
        let stop_got = r.fact_for_capacity_note(&json!("seat-q"), &stop_payload).unwrap();
        let stop_delta = rchar().saturating_sub(b0);

        let pre_payload = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s-stop",
            "transcript_path": parent.to_string_lossy(),
        });
        let pre_got = r.fact_for_capacity_note(&json!("seat-q"), &pre_payload).unwrap();
        r.stop();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(stop_got["seats_room"], pre_got["seats_room"], "Stop must keep seats_room parity");
        assert_eq!(stop_got["limit"], pre_got["limit"], "Stop must keep limit parity");
        assert_eq!(stop_got["wall"], pre_got["wall"], "Stop must keep wall parity");
        assert!(pre_got["running"]["count"].is_i64(), "PreToolUse must still run live census: {pre_got}");
        assert!(
            stop_delta < 64 * 1024,
            "Stop capacity.read must not walk transcripts (read {stop_delta} B)"
        );
    }
}
