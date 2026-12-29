//! - `events`: the typed event row (`BusEvent`) and stat-keyed `FileTail` with rotation/truncation `source.gap`, `SkipLine` accounting, and fault retry.
//! - `ratings`: self-healing loop outcome decoders, deduplication, horizon pruning, hand-remedy ownership join,
//!   rating counts, `fleet heal judge`, and `fleet q loops`.
//! - `latch`: LATCHED seat turn tracking (`LatchPoller`, `LatchState`, `ready`, `query`).
//! - `pulse`: single-line state synthesis (`pulse_line`) and its projection `fleet q pulse` (`mount_pulse`).
//! - `live`: release artifact commit helper (`release_commit`).

pub mod ratings;
pub use ratings::*;

use crate::clock::{hold, now_system_time, Body, Ctx, Mount, Outcome};
use crate::kernel::{clock_hm, secs, Kernel, State};
use crate::Bones;
use fleetd_infra::tail::{stat_key, StatKey};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};


/// One raw event produced by a source before the bus numbers it.
#[derive(Clone, Debug, PartialEq)]
pub struct RawEvent {
    pub etype: String,
    pub at: f64,
    pub key: String,
    pub data: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BusEvent {
    pub seq: u64,
    pub etype: String,
    pub at: f64,
    pub key: String,
    pub data: Value,
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadState {
    Never,
    Read,
    Absent,
    Unreadable,
}

impl ReadState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadState::Never => "never",
            ReadState::Read => "read",
            ReadState::Absent => "absent",
            ReadState::Unreadable => "unreadable",
        }
    }
}

/// Result of decoding one line in `FileTail`.
#[derive(Clone, Debug)]
pub enum DecodeAction {
    Events(Vec<RawEvent>),
    Skip(String),
    Fault(String),
}

/// Result of one bounded `FileTail` read slice.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PollSlice {
    pub events: Vec<RawEvent>,
    pub bytes_read: u64,
    pub remaining_bytes: u64,
}

impl PollSlice {
    pub fn has_more(&self) -> bool { self.remaining_bytes > 0 }
}

/// Optional cold-start seeker: given an open regular file, its byte size, and `now` (unix seconds),
/// returns a line-boundary byte offset to start reading from on a cold start or reset (clamped to `size`).
pub type ColdSeeker = Box<dyn Fn(&mut std::fs::File, u64, f64) -> std::io::Result<u64> + Send>;

/// A [`FileTail`]'s resume point at the one inode it last read (identity, byte offset, line and
/// decode gap), captured before a poll so a rotation that lands while a multi-read tail is between
/// its reads can still hand the exact position to the read the inode rotated into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorMark {
    pub(crate) identity: (u64, u64),
    pub(crate) offset: u64,
    pub(crate) line: u64,
    pub(crate) decode_gap: Option<((u64, u64), u64)>,
}

pub struct FileTail {
    pub name: String,
    pub path: PathBuf,
    pub offset: u64,
    pub identity: Option<(u64, u64)>,
    pub bytes_read: u64,
    pub read_state: ReadState,
    pub why: Option<String>,
    pub line: u64,
    pub skipped: u64,
    pub skip_why: Option<String>,
    decode_gap: Option<((u64, u64), u64)>,
    cold_seek: Option<ColdSeeker>,
    /// A cursor a sibling read rotated onto this tail's path, staged by the multi-read hand-off
    /// and consumed by the next poll: when the poll's own stat shows that inode here, the
    /// identity-change reset resumes at the mark instead of byte 0. Staging (rather than
    /// adopting up front) keeps the decision inside the same poll that observed the inode, so a
    /// rotation landing between the hand-off's check and this poll cannot reset to byte 0 and
    /// re-emit the file's already-read head.
    pub(crate) rotation_donor: Option<CursorMark>,
}

impl FileTail {
    pub fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            offset: 0,
            identity: None,
            bytes_read: 0,
            read_state: ReadState::Never,
            why: None,
            line: 0,
            skipped: 0,
            skip_why: None,
            decode_gap: None,
            cold_seek: None,
            rotation_donor: None,
        }
    }

    /// Attach a cold-start seeker used on first read or rotation/truncation reset to skip stale history.
    pub fn with_cold_seek(mut self, seek: ColdSeeker) -> Self {
        self.cold_seek = Some(seek);
        self
    }

    /// Unread bytes currently on disk past this tail's cursor (`0` if absent, unreadable, or at EOF).
    pub fn unread_bytes(&self) -> u64 {
        let Ok(Some(st)) = stat_key(&self.path) else { return 0 };
        if self.identity != Some((st.dev, st.ino)) || st.size < self.offset { st.size } else { st.size - self.offset }
    }

    /// This tail's resume point at its current inode, when it has read one.
    pub fn mark(&self) -> Option<CursorMark> {
        self.identity.map(|identity| CursorMark {
            identity,
            offset: self.offset,
            line: self.line,
            decode_gap: self.decode_gap,
        })
    }

    pub fn poll<F: FnMut(&str, f64) -> DecodeAction>(&mut self, now: f64, decode_line: F) -> Vec<RawEvent> {
        self.poll_bounded(now, u64::MAX, decode_line).events
    }

    /// Poll at most `max_bytes` of complete lines past `self.offset`, always making forward progress of at least
    /// one complete line if a single line exceeds `max_bytes`. Stops cleanly on incomplete trailing lines and
    /// decode faults; sets `remaining_bytes > 0` only when stopped by `max_bytes` with more bytes on disk.
    pub fn poll_bounded<F>(&mut self, now: f64, max_bytes: u64, decode_line: F) -> PollSlice
    where
        F: FnMut(&str, f64) -> DecodeAction,
    {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            self.read_state = ReadState::Unreadable;
            self.why = Some(format!("refusing symlink {}", self.path.display()));
            return PollSlice::default();
        }
        let st: StatKey = match stat_key(&self.path) {
            Ok(Some(k)) => k,
            Ok(None) => {
                self.read_state = ReadState::Absent;
                self.why = None;
                return PollSlice::default();
            }
            Err(e) => {
                self.read_state = ReadState::Unreadable;
                self.why = Some(format!("cannot stat {}: {e}", self.path.display()));
                return PollSlice::default();
            }
        };
        self.read_at(st, now, max_bytes, decode_line)
    }

    /// [`FileTail::poll_bounded`] once the path's stat said `st`. The path is opened again here, so a rotation in between
    /// opens another file than the one the cursor counts in: nothing is read that round, and the next poll finds the tail
    /// as this one did.
    fn read_at<F>(&mut self, st: StatKey, now: f64, max_bytes: u64, mut decode_line: F) -> PollSlice
    where
        F: FnMut(&str, f64) -> DecodeAction,
    {
        let ident = (st.dev, st.ino);
        let before = (self.identity, self.offset, self.line, self.decode_gap, self.rotation_donor);
        let mut out = Vec::new();
        let mut need_cold_seek = false;
        let staged = self.rotation_donor.take();
        if self.identity != Some(ident) || st.size < self.offset {
            // The inode this path named rotated: a staged donor resumes the sibling read's
            // cursor on it, so only its unread tail emits. Without one the reset is a real
            // rotation/truncation and the gap is reported as before.
            let donor = if self.identity != Some(ident) {
                staged.filter(|m| m.identity == ident && st.size >= m.offset)
            } else {
                None
            };
            if donor.is_none() && self.identity.is_some() {
                let why = if self.identity != Some(ident) {
                    "rotated".to_string()
                } else {
                    format!("truncated below offset {}", self.offset)
                };
                out.push(RawEvent {
                    etype: "source.gap".into(),
                    at: now,
                    key: format!("{}@{}", self.name, now as i64),
                    data: json!({"source": self.name, "why": why}),
                });
            }
            self.identity = Some(ident);
            self.offset = donor.map_or(0, |m| m.offset);
            self.line = donor.map_or(0, |m| m.line);
            self.decode_gap = donor.and_then(|m| m.decode_gap);
            need_cold_seek = donor.is_none() && self.cold_seek.is_some();
        }
        if st.size == self.offset {
            self.read_state = ReadState::Read;
            self.why = None;
            return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
        }
        let mut file = match fleetd_infra::fs::open_no_follow(
            &self.path,
            std::fs::OpenOptions::new().read(true),
            true,
        ) {
            Ok(f) => f,
            Err(e) => {
                self.read_state = ReadState::Unreadable;
                self.why = Some(format!("cannot read {}: {e}", self.path.display()));
                return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
            }
        };
        let Some(opened) = file.metadata().ok().filter(|m| m.is_file()) else {
            self.read_state = ReadState::Unreadable;
            self.why = Some(format!("cannot read {}: not a regular file", self.path.display()));
            return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
        };
        if (opened.dev(), opened.ino()) != ident {
            (self.identity, self.offset, self.line, self.decode_gap, self.rotation_donor) = before;
            return PollSlice::default();
        }
        if need_cold_seek {
            if let Some(seeker) = self.cold_seek.as_ref() {
                if let Ok(pos) = seeker(&mut file, st.size, now) {
                    self.offset = pos.min(st.size);
                }
            }
            if self.offset >= st.size {
                self.read_state = ReadState::Read;
                self.why = None;
                return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
            }
        }
        let start_offset = self.offset;
        let buf_cap = (max_bytes as usize).clamp(8 * 1024, 64 * 1024);
        let mut reader = BufReader::with_capacity(buf_cap, file);
        if let Err(e) = reader.seek(SeekFrom::Start(self.offset)) {
            self.read_state = ReadState::Unreadable;
            self.why = Some(format!("cannot read {}: {e}", self.path.display()));
            return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
        }
        let mut raw = Vec::new();
        let mut slice_bytes: u64 = 0;
        let mut hit_cap = false;
        loop {
            if slice_bytes > 0 && slice_bytes >= max_bytes {
                hit_cap = true;
                break;
            }
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(n) => {
                    if !raw.ends_with(b"\n") {
                        break;
                    }
                    let n_u64 = n as u64;
                    self.bytes_read += n_u64;
                    slice_bytes += n_u64;
                    let text = String::from_utf8_lossy(&raw);
                    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
                    match decode_line(trimmed, now) {
                        DecodeAction::Events(evs) => {
                            self.line += 1;
                            self.offset += n_u64;
                            self.decode_gap = None;
                            out.extend(evs);
                        }
                        DecodeAction::Skip(reason) => {
                            self.skipped += 1;
                            self.skip_why = Some(format!("line {}: {reason}", self.line + 1));
                            self.line += 1;
                            self.offset += n_u64;
                            self.decode_gap = None;
                        }
                        DecodeAction::Fault(err) => {
                            self.read_state = ReadState::Unreadable;
                            let why = format!(
                                "cannot decode {} at line {} (byte {}): {err}",
                                self.path.display(),
                                self.line + 1,
                                self.offset
                            );
                            self.why = Some(why.clone());
                            if self.decode_gap != Some((ident, self.offset)) {
                                out.push(RawEvent {
                                    etype: "source.gap".into(),
                                    at: now,
                                    key: format!("{}@{}", self.name, self.offset),
                                    data: json!({"source": self.name, "why": why}),
                                });
                                self.decode_gap = Some((ident, self.offset));
                            }
                            if st.size >= fleetd_infra::fs::COLD_FADVISE_BYTES && slice_bytes > 0 {
                                fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), start_offset, slice_bytes);
                            }
                            return PollSlice { events: out, bytes_read: slice_bytes, remaining_bytes: 0 };
                        }
                    }
                }
                Err(e) => {
                    self.read_state = ReadState::Unreadable;
                    self.why = Some(format!("cannot read {}: {e}", self.path.display()));
                    return PollSlice { events: out, bytes_read: slice_bytes, remaining_bytes: 0 };
                }
            }
        }
        if st.size >= fleetd_infra::fs::COLD_FADVISE_BYTES && slice_bytes > 0 {
            fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), start_offset, slice_bytes);
        }
        self.read_state = ReadState::Read;
        self.why = None;
        let remaining_bytes = if hit_cap {
            let len = reader.get_ref().metadata().map_or(st.size, |m| m.len());
            len.saturating_sub(self.offset)
        } else {
            0
        };
        PollSlice { events: out, bytes_read: slice_bytes, remaining_bytes }
    }
}


pub const LATCH_ENDED: &[&str] = &["IDLE", "ERRORED"];

#[derive(Clone, Debug, PartialEq)]
pub struct LatchTurn {
    pub seat: String,
    pub pid: u32,
    pub session: Option<String>,
    pub live_pid: Option<u32>,
    pub state: Option<String>,
    pub why: Option<String>,
    pub at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LatchEntry {
    pub pid: u32,
    pub since: f64,
    pub turn: Option<LatchTurn>,
}

#[derive(Clone, Debug, Default)]
pub struct LatchState {
    pub seats: BTreeMap<String, LatchEntry>,
}

impl LatchState {
    pub fn apply(&mut self, ev: &BusEvent) {
        let Some(d) = ev.data.as_object() else {
            return;
        };
        let Some(seat) = d.get("seat").and_then(Value::as_str) else {
            return;
        };
        let Some(pid) = d
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
        else {
            return;
        };
        match ev.etype.as_str() {
            "seat.latched" => {
                if self.seats.get(seat).is_none_or(|h| h.pid != pid) {
                    self.seats.insert(
                        seat.to_string(),
                        LatchEntry {
                            pid,
                            since: ev.at,
                            turn: None,
                        },
                    );
                }
            }
            "seat.unlatched" => {
                if self.seats.get(seat).is_some_and(|h| h.pid == pid) {
                    self.seats.remove(seat);
                }
            }
            "seat.turn" => {
                if let Some(held) = self.seats.get_mut(seat) {
                    if held.pid == pid {
                        held.turn = Some(LatchTurn {
                            seat: seat.to_string(),
                            pid,
                            session: d.get("session").and_then(Value::as_str).map(str::to_owned),
                            live_pid: d
                                .get("live_pid")
                                .and_then(Value::as_u64)
                                .and_then(|p| u32::try_from(p).ok()),
                            state: d.get("state").and_then(Value::as_str).map(str::to_owned),
                            why: d.get("why").and_then(Value::as_str).map(str::to_owned),
                            at: ev.at,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    pub fn ready(&self) -> Vec<String> {
        self.seats
            .iter()
            .filter_map(|(seat, r)| {
                let t = r.turn.as_ref()?;
                let ended = t.state.as_deref().is_some_and(|s| LATCH_ENDED.contains(&s));
                (ended && t.live_pid == Some(r.pid)).then(|| format!("{seat}@{}", r.pid))
            })
            .collect()
    }

    pub fn query(&self) -> Vec<String> {
        let ready_count = self.ready().len();
        let mut out = vec![format!(
            "latch: {} seat(s) LATCHED, {} at an ended turn",
            self.seats.len(),
            ready_count
        )];
        for (seat, r) in &self.seats {
            let state = r
                .turn
                .as_ref()
                .and_then(|t| t.state.as_deref())
                .unwrap_or("UNKNOWN");
            let why = r
                .turn
                .as_ref()
                .and_then(|t| t.why.as_deref())
                .filter(|w| !w.is_empty())
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            out.push(format!(
                "  {:<20} pid {:<8} since {}  turn {}{}",
                seat,
                r.pid,
                clock_hm(Some(r.since)),
                state,
                why
            ));
        }
        out
    }
}

#[derive(Clone, Debug, Default)]
pub struct SeatRegister {
    pub session: Option<String>,
    pub session_pid: Option<u32>,
    pub turn_stamp: Option<String>,
}

type LatchMark = (Option<String>, Option<u32>, Option<String>);
type LatchSeen = (LatchMark, Option<String>);

#[derive(Clone, Debug)]
pub struct LatchPoller {
    pub every_s: f64,
    next_at: f64,
    latched: BTreeMap<String, u32>,
    seen: BTreeMap<String, LatchSeen>,
    pub why: Option<String>,
}

impl LatchPoller {
    pub fn new(every_s: f64) -> Self {
        Self {
            every_s: every_s.max(1.0),
            next_at: 0.0,
            latched: BTreeMap::new(),
            seen: BTreeMap::new(),
            why: None,
        }
    }

    pub fn poll<D, R, T>(
        &mut self,
        now: f64,
        mut detect: D,
        mut seat_record: R,
        mut read_turn: T,
    ) -> Vec<RawEvent>
    where
        D: FnMut() -> Result<BTreeMap<String, u32>, String>,
        R: FnMut(&str) -> SeatRegister,
        T: FnMut(&str, f64) -> (Option<String>, Option<String>),
    {
        let mut out = Vec::new();
        let periodic = now >= self.next_at;
        if periodic {
            self.next_at = now + self.every_s.max(1.0);
            match detect() {
                Ok(found) => {
                    self.why = None;
                    for (seat, pid) in &self.latched {
                        if found.get(seat) != Some(pid) {
                            out.push(RawEvent {
                                etype: "seat.unlatched".into(),
                                at: now,
                                key: format!("{seat}@{pid}/off"),
                                data: json!({"seat": seat, "pid": pid}),
                            });
                            self.seen.remove(seat);
                        }
                    }
                    for (seat, pid) in &found {
                        if self.latched.get(seat) != Some(pid) {
                            out.push(RawEvent {
                                etype: "seat.latched".into(),
                                at: now,
                                key: format!("{seat}@{pid}"),
                                data: json!({"seat": seat, "pid": pid}),
                            });
                        }
                    }
                    self.latched = found;
                }
                Err(e) => {
                    self.why = Some(format!("the latch read failed: {e}"));
                }
            }
        }
        for (seat, pid) in &self.latched {
            let rec = seat_record(seat);
            let mark = (rec.session.clone(), rec.session_pid, rec.turn_stamp.clone());
            let prior = self.seen.get(seat).cloned();
            let same_mark = prior.as_ref().is_some_and(|(m, _)| m == &mark);
            let prior_ended = prior
                .as_ref()
                .and_then(|(_, s)| s.as_deref())
                .is_some_and(|s| LATCH_ENDED.contains(&s));
            if same_mark && !(periodic && !prior_ended) {
                continue;
            }
            let (state, why) = match rec.session.as_deref() {
                Some(sess) => read_turn(sess, now),
                None => (
                    None,
                    Some("its register record names no session".to_string()),
                ),
            };
            let unchanged =
                same_mark && prior.as_ref().and_then(|(_, s)| s.as_ref()) == state.as_ref();
            self.seen.insert(seat.clone(), (mark.clone(), state.clone()));
            if unchanged {
                continue;
            }
            let stamp = mark.2.as_deref().unwrap_or("-");
            out.push(RawEvent {
                etype: "seat.turn".into(),
                at: now,
                key: format!("{seat}@{pid}/{stamp}"),
                data: json!({
                    "seat": seat,
                    "pid": pid,
                    "session": rec.session,
                    "live_pid": rec.session_pid,
                    "state": state,
                    "why": why,
                }),
            });
        }
        out
    }
}


fn owed_now(id: &str, h: &crate::kernel::Held, now: SystemTime) -> bool {
    if id.starts_with("row-first-commit/") {
        h.state != crate::kernel::State::Discharged && h.deadline <= now
    } else {
        h.state == crate::kernel::State::Open
    }
}

#[derive(Clone, Debug, Default)]
pub struct PulseInput {
    pub main_clause: Option<String>,
    pub live_clause: Option<String>,
    pub land_clause: Option<String>,
    pub routes_clause: Option<String>,
    pub open_obligations: usize,
    pub seat_obligations: usize,
    pub seat_oldest: Option<(String, f64)>,
    /// The BNW watch's clause (bnw.rs `Watch::phrase`): the marked rows past their window or missed unread, else None.
    pub bnw_clause: Option<String>,
    pub mood_clause: Option<String>,
    pub unearned_checks: usize,
    pub promises_clause: Option<String>,
    pub goal_clause: Option<String>,
    pub burn_mode_clause: Option<String>,
    pub score_evidence: Vec<String>,
    pub ranked_breaches: Vec<String>,
    pub lowest_broken_lead: Option<String>,
}

pub fn pulse_line(input: &PulseInput, seat: Option<&str>) -> String {
    let clauses = [&input.main_clause, &input.live_clause, &input.land_clause, &input.routes_clause];
    let mut parts: Vec<String> = clauses.into_iter().flatten().cloned().collect();
    match seat {
        Some(_) if input.seat_obligations == 0 => {}
        Some(_) => match &input.seat_oldest {
            Some((id, since)) => parts.push(format!(
                "you owe {}: {id} (since {})",
                input.seat_obligations,
                clock_hm(Some(*since))
            )),
            None => parts.push(format!("you owe {}", input.seat_obligations)),
        },
        None => parts.push(format!("obligations: {} open", input.open_obligations)),
    }
    parts.extend(input.bnw_clause.clone());
    parts.extend(input.mood_clause.clone());
    if input.unearned_checks > 0 {
        parts.push(format!("unearned checks: {} open (fleet q heal)", input.unearned_checks));
    }
    parts.extend([&input.promises_clause, &input.goal_clause].into_iter().flatten().cloned());
    parts.extend(input.burn_mode_clause.as_ref().map(|b| format!("burn mode: {b}")));
    // The lead: the ranked breaches above target, then the lowest broken layer, then the score evidence.
    let above = (!input.ranked_breaches.is_empty()).then(|| format!("above target: {}", input.ranked_breaches.join("; ")));
    let evidence = (!input.score_evidence.is_empty()).then(|| format!("score evidence: {}", input.score_evidence.join("; ")));
    let lead = above.into_iter().chain(input.lowest_broken_lead.clone()).chain(evidence);
    lead.chain(parts).collect::<Vec<_>>().join(" · ")
}

/// A clause the pulse reads at its query instant (epoch seconds): None while its number is level or zero.
pub type Clause = Arc<dyn Fn(f64) -> Option<String> + Send + Sync>;

/// A seat-scoped clause the pulse reads for `(seat, now)`: None when disabled, non-lead, or unchanged.
pub type SeatClause = Arc<dyn Fn(Option<&str>, f64) -> Option<String> + Send + Sync>;

/// How often the `pulse` projection refreshes `<state_root>/.state/pulse.json` for prompt-time `[fleet state]`.
const PULSE_PUBLISH_INTERVAL: Duration = Duration::from_secs(30);

struct Pulse {
    kernel: Arc<Kernel>,
    bnw: Option<Clause>,
    mood: Arc<Mutex<Option<SeatClause>>>,
    pulse_path: PathBuf,
    last_line: Option<String>,
    last_owners: String,
}

impl Pulse {
    fn render(&self, seat: Option<&str>) -> String {
        // Each clause is read before the obligations: the bnw watch takes its own lock and then the kernel's.
        let now = secs(now_system_time());
        let bnw_clause = self.bnw.as_ref().and_then(|said| said(now));
        let mood_cb = hold(&self.mood).clone();
        let mood_clause = mood_cb.and_then(|said| said(seat, now));
        let held = hold(&self.kernel.held);
        let clock_now = now_system_time();
        let open: Vec<_> = held.iter().filter(|(_, h)| h.state != State::Discharged).collect();
        let seat_obligations = seat.map_or(0, |s| {
            open.iter()
                .filter(|(id, h)| h.owner == s && owed_now(id, h, clock_now))
                .count()
        });
        let seat_oldest = seat.and_then(|s| {
            open.iter()
                .filter(|(id, h)| h.owner == s && owed_now(id, h, clock_now))
                .min_by(|(ia, ha), (ib, hb)| ha.opened_at.cmp(&hb.opened_at).then_with(|| ia.cmp(ib)))
                .map(|(id, h)| (id.to_string(), secs(h.opened_at)))
        });
        let input = PulseInput {
            open_obligations: open.len(),
            seat_obligations,
            seat_oldest,
            bnw_clause,
            mood_clause,
            ..PulseInput::default()
        };
        pulse_line(&input, seat)
    }
}

impl Body for Pulse {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(PULSE_PUBLISH_INTERVAL);
        let line = self.render(None);
        let owners = {
            let held = hold(&self.kernel.held);
            let now = now_system_time();
            let mut per_owner: BTreeMap<String, (usize, String, f64)> = BTreeMap::new();
            for (id, h) in held.iter() {
                if h.state == State::Discharged || !owed_now(id, h, now) {
                    continue;
                }
                let since = secs(h.opened_at);
                let entry = per_owner.entry(h.owner.clone()).or_insert((0, String::new(), f64::MAX));
                entry.0 += 1;
                if since < entry.2 {
                    entry.1 = id.clone();
                    entry.2 = since;
                }
            }
            per_owner
                .into_iter()
                .map(|(owner, (count, oldest, since))| {
                    (owner, json!({"count": count, "oldest": oldest, "since": since}))
                })
                .collect::<BTreeMap<String, Value>>()
        };
        let owners_sig = serde_json::to_string(&owners).unwrap_or_default();
        if self.last_line.as_deref() == Some(line.as_str()) && self.last_owners == owners_sig && self.pulse_path.is_file() {
            return Outcome::Unchanged;
        }
        if let Some(parent) = self.pulse_path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                return Outcome::Failed(format!("pulse dir: {err}"));
            }
        }
        let doc = json!({
            "line": &line,
            "updated_at": secs(ctx.now),
            "owners": owners,
        });
        match crate::health_passes::atomic_write_json(&self.pulse_path, &doc, 0o644) {
            Ok(()) => {
                self.last_line = Some(line);
                self.last_owners = owners_sig;
                Outcome::Changed
            }
            Err(err) => Outcome::Failed(format!("pulse write: {err}")),
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let seat = args.iter().position(|a| a == "--seat").and_then(|i| args.get(i + 1)).map(String::as_str);
        Some(vec![self.render(seat)])
    }
}

/// Mount `fleet q pulse` on `bones` over the clauses given, and publish `<state_root>/.state/pulse.json`.
pub fn mount_pulse(bones: &Bones, bnw: Option<Clause>) -> Result<(), String> {
    let pulse_path = bones.state_root().join(".state").join("pulse.json");
    let body = Box::new(Pulse {
        kernel: Arc::clone(&bones.kernel),
        bnw,
        mood: bones.pulse_mood_cell(),
        pulse_path,
        last_line: None,
        last_owners: String::new(),
    });
    let doc = "one state line for the prompt inject [--seat S]".to_string();
    bones.project(
        "pulse",
        5,
        Mount { inputs: Vec::new(), due_in: Some(PULSE_PUBLISH_INTERVAL), at_start: true, doc, body },
    )
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn file_tail_refuses_symlink_target() {
        let dir = std::env::temp_dir().join(format!("g5-loops-tail-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.jsonl");
        let link = dir.join("link.jsonl");
        std::fs::write(&real, "line-one\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut tail = FileTail::new("sym-tail", &link);
        let slice = tail.poll_bounded(100.0, 4096, |line, at| {
            DecodeAction::Events(vec![RawEvent {
                etype: "hook.tail".into(),
                at,
                key: line.to_string(),
                data: json!({}),
            }])
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(tail.read_state, ReadState::Unreadable, "FileTail must refuse symlink");
        assert!(slice.events.is_empty(), "FileTail must emit no events from symlink target");
    }

    #[test]
    fn a_rotation_between_the_stat_and_the_open_tells_no_row_twice() {
        let dir = std::env::temp_dir().join(format!("g5-loops-tail-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.jsonl");
        let decode = |line: &str, at: f64| {
            DecodeAction::Events(vec![RawEvent { etype: "row".into(), at, key: line.to_string(), data: json!({}) }])
        };
        let rows = |slice: &PollSlice| slice.events.iter().filter(|e| e.etype == "row").map(|e| e.key.clone()).collect::<Vec<_>>();
        std::fs::write(&live, "a0\n").unwrap();
        let mut tail = FileTail::new("swap-tail", &live);
        assert_eq!(rows(&tail.poll_bounded(1.0, 4096, decode)), ["a0"]);
        std::fs::write(&live, "a0\na1\n").unwrap();
        let seen = stat_key(&live).unwrap().unwrap();
        std::fs::rename(&live, dir.join("live.jsonl.1")).unwrap();
        std::fs::write(&live, "b0\nb1\nb2\n").unwrap();
        let cursor = tail.mark();
        assert_eq!(tail.read_at(seen, 2.0, 4096, decode), PollSlice::default(), "another file was opened: nothing is read");
        assert_eq!(tail.mark(), cursor, "the hand-off still finds where the old file's unread rows begin");
        let next = tail.poll_bounded(3.0, 4096, decode);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(rows(&next), ["b0", "b1", "b2"]);
        assert_eq!(next.events[0].etype, "source.gap", "the rotation is told once, by the poll that read past it");
    }
}
