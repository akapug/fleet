//! One JSON file per call lives under `<state_root>/voice-calls/<start>.json` (mode `0600`,
//! newest 3 kept: only those are read), atomically replaced at every step so a console restart mid-call loses nothing.
//! Code — not the small model's memory — owns:
//! - every sentence the owner spoke and every row spoken back (marked `heard` / `unheard` on cut-in);
//! - numbered items for each ask (`out | back | told | failed`), rendered under `THE CALL SO FAR`
//!   with `out` items first;
//! - items of the last two previous calls rendered under `EARLIER CALLS`;
//! - spoken-sentence deduplication (normalized without case/punctuation) so the model never loops;
//! - cut-in turn IDs so further rows of an interrupted answer stop emitting immediately.

use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use crate::voice_front::PAGE_BREAK;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Newest call sheet files retained under `<state_root>/voice-calls/`: more than are read, so that a call closed and
/// opened again a few times over is still whole when the lead is told of it.
const MAX_CALL_FILES: usize = 8;
/// A call opened again this soon after another is the same call to him: a dead spot, a tap.
const SAME_CALL_MS: u64 = 60_000;
/// Maximum file size accepted when reloading a persisted call sheet.
const MAX_CALL_FILE_BYTES: u64 = 512 * 1024;
/// Active call resume window across console restarts (30 minutes).
pub(crate) const RESUME_IDLE_MS: u64 = 30 * 60 * 1000;
/// Verbatim recent turns passed to the model (Contract §0a & §0e: last 20 turns word for word).
pub(crate) const PROMPT_VERBATIM_TURNS: usize = 20;
/// So many of the oldest rows leave the model's text at once.
const VERBATIM_STEP: usize = 12;
/// Number of previous calls summarized under `EARLIER CALLS`.
const EARLIER_CALLS_SHOWN: usize = 2;
/// What `add_item` answers is the item's number plus this for every call before: no call has so many items.
const CALL_STEP: usize = 100_000;
const NO_ITEM: usize = usize::MAX / 2;
/// Maximum length of a clipped item result kept on the call sheet.
const MAX_RESULT_CHARS: usize = 240;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HeardState {
    Pending,
    Heard,
    Unheard,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ItemState {
    Out,
    Back,
    Told,
    Failed,
    Changed,
}

/// Which way his words came in. It goes with them to every row they become: what he said on the phone is never his typed word.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TurnSource {
    #[default]
    Page,
    Phone,
}

impl TurnSource {
    /// Not written on a sheet: a sheet of the page, and one from before there was a phone, says nothing.
    fn is_page(&self) -> bool {
        *self == Self::Page
    }

    /// The origin of a row the voice writes in its own name about words from here: of a call it is on none of his rails.
    pub(crate) fn seat_origin(self) -> &'static str {
        match self {
            Self::Page => "web",
            Self::Phone => "voice-front",
        }
    }

    /// The origin of a row that carries his words from here.
    pub(crate) fn origin(self) -> &'static str {
        match self {
            Self::Page => "web",
            Self::Phone => fleetd_chat::needs_act::PHONE_ORIGIN,
        }
    }

    /// How the voice's own rows quote him.
    pub(crate) fn he_said(self) -> &'static str {
        match self {
            Self::Page => "He said",
            Self::Phone => "He said by phone",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CallTurn {
    pub role: String,
    pub row_id: String,
    pub turn_id: String,
    pub text: String,
    pub at_ms: u64,
    pub heard: HeardState,
    /// Unheard because he hung up before it was played to the end, and called again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hung_up: bool,
    /// Which way these words of his came in.
    #[serde(default, skip_serializing_if = "TurnSource::is_page")]
    pub via: TurnSource,
    /// The turn of his that this answer came back for. `turn_id` stays empty then: by it a cut into the opening line would
    /// take this row too, and "that" would mean both.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub answers: String,
}

impl CallTurn {
    /// Words he said to others while the line was open: of them the sheet keeps the time and the row, and no text.
    pub(crate) fn not_to_her(&self) -> bool {
        self.role == "user" && self.text.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CallItem {
    pub num: usize,
    pub about: String,
    pub what: String,
    pub lookup_key: String,
    pub when_ms: u64,
    pub state: ItemState,
    pub result: Option<String>,
    pub source: String,
    pub turn_id: String,
    pub row_id: Option<String>,
    /// The answer was read to him by code with nothing held back.
    #[serde(default)]
    pub read_whole: bool,
}

/// A question that was out when the console stopped.
pub(crate) struct OpenQuestion {
    pub item: usize,
    pub row_id: String,
    pub about: String,
    /// The Call window it was asked with.
    pub window: Option<String>,
    /// The private lane it was asked in; none: the room.
    pub room: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SentOrder {
    pub norm: String,
    pub when_ms: u64,
    /// Its row in the room; none while it is still being posted.
    #[serde(default)]
    pub row_id: Option<String>,
}

/// The words two orders are compared by. "Tell him to stop" names nobody, so said twice it may mean two: it has none.
/// By phone the same words are another order: neither stands for the other.
pub(crate) fn order_key(utterance: &str, via: TurnSource) -> String {
    let norm = normalize_sentence(utterance);
    let words: Vec<&str> = norm.split(' ').collect();
    let nobody = words.windows(2).any(|w| matches!(w[0], "tell" | "ask" | "let" | "have" | "to") && matches!(w[1], "him" | "her" | "them" | "it"));
    match via {
        _ if nobody || norm.is_empty() => String::new(),
        TurnSource::Page => norm,
        TurnSource::Phone => format!("phone|{norm}"),
    }
}

/// The agent he is on a straight line with: until he comes back, his words go to it and to nobody else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Line {
    pub seat: String,
    /// The name he hears for it.
    pub label: String,
    /// Which way he asked for it, and the Call window he asked with: words that come another way are not meant for it.
    pub via: TurnSource,
    pub window: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CallRecord {
    pub v: u8,
    pub id: String,
    pub started_ms: u64,
    pub updated_ms: u64,
    pub ended: bool,
    pub next_item: usize,
    pub turns: Vec<CallTurn>,
    pub items: Vec<CallItem>,
    #[serde(default)]
    pub quiet_turns: Vec<String>,
    #[serde(default)]
    pub recent_orders: Vec<SentOrder>,
    /// What was withheld of the answers since his last words, for "go on". It was not said, so it is no turn.
    #[serde(default)]
    pub rest: String,
    /// His words that came by a phone call: the row of each, and the Call window it came with. Without that window nothing more
    /// is posted for them, also not by the server after this one.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub by_call: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<Line>,
}

impl CallRecord {
    fn new(now_ms: u64) -> Self {
        Self {
            v: 1,
            id: format!("{now_ms:013}"),
            started_ms: now_ms,
            updated_ms: now_ms,
            ended: false,
            next_item: 1,
            turns: Vec::new(),
            items: Vec::new(),
            quiet_turns: Vec::new(),
            recent_orders: Vec::new(),
            rest: String::new(),
            by_call: Default::default(),
            line: None,
        }
    }
}

/// In-memory manager backed by `<state_root>/voice-calls/<start>.json`.
pub(crate) struct CallSheetStore {
    dir: PathBuf,
    current: Option<CallRecord>,
    cut_turns: HashSet<String>,
    /// Sources on the shared sheet that hung up before the last one. None is the page.
    closed_sources: HashSet<Option<String>>,
    /// Room row IDs posted and watched by THIS process (never double-watched by `resume_open_questions`).
    asked_here: HashSet<String>,
    /// In-flight `(call_id, item.num)` lookups started by THIS process (never failed as cut off by restart).
    lookups_here: HashSet<(String, usize)>,
    earlier_cache: String,
    /// The rows of his that came by a phone call and wait for their place on the sheet ([`CallRecord::by_call`]).
    coming: std::collections::HashMap<String, String>,
    /// How many calls this process has closed before the open one.
    calls_before: usize,
    /// The turns of his that this process has ended: no more is said to them.
    turns_over: HashSet<String>,
    /// When he last said something to her that she answers with silence ("hold on"): the page hears nothing of it.
    said_ms: Option<u64>,
}

impl CallSheetStore {
    pub(crate) fn open(state_root: &Path) -> Self {
        let dir = state_root.join("voice-calls");
        let now_ms = now_epoch_ms();
        let mut store = Self {
            dir,
            current: None,
            cut_turns: HashSet::new(),
            closed_sources: HashSet::new(),
            asked_here: HashSet::new(),
            lookups_here: HashSet::new(),
            earlier_cache: String::new(),
            coming: Default::default(),
            calls_before: 0,
            turns_over: HashSet::new(),
            said_ms: None,
        };
        store.restore_recent(now_ms);
        store
    }

    pub(crate) fn asked_here_snapshot(&self) -> HashSet<String> {
        self.asked_here.clone()
    }

    pub(crate) fn lookups_here_snapshot(&self) -> HashSet<(String, usize)> {
        self.lookups_here.clone()
    }

    /// Read the open call again from disk, as the server before this one left it, keeping what only this process knows.
    pub(crate) fn reload(&mut self) {
        self.current = None;
        self.restore_recent(now_epoch_ms());
    }

    fn restore_recent(&mut self, now_ms: u64) {
        let files = list_call_files(&self.dir);
        if let Some(newest) = files.first() {
            if let Some(mut rec) = read_call_file(newest) {
                // The server stopped before these were posted: nothing is on its way.
                rec.recent_orders.retain(|o| o.row_id.is_some());
                if now_ms.saturating_sub(rec.updated_ms) <= RESUME_IDLE_MS {
                    self.current = Some(rec);
                }
            }
        }
        self.earlier_cache = self.build_earlier_calls_text(now_ms);
    }

    /// Whether a call is open that the next words of his belong to.
    pub(crate) fn is_open(&self) -> bool {
        let now_ms = now_epoch_ms();
        self.current.as_ref().is_some_and(|rec| !rec.ended && now_ms.saturating_sub(rec.updated_ms) <= RESUME_IDLE_MS)
    }

    /// Ensure an active call exists (starting a new file if none is open or the previous one ended).
    pub(crate) fn ensure_active(&mut self, start_fresh: bool) -> &mut CallRecord {
        let now_ms = now_epoch_ms();
        if start_fresh || !self.is_open() {
            let mut id_ms = now_ms;
            if let Some(prev) = &self.current {
                if id_ms <= prev.started_ms {
                    id_ms = prev.started_ms + 1;
                }
            }
            let rec = CallRecord::new(id_ms);
            self.calls_before += usize::from(self.current.is_some());
            self.current = Some(rec);
            self.closed_sources.clear();
            self.cut_turns.clear();
            self.save();
            prune_old_call_files(&self.dir, MAX_CALL_FILES);
            self.earlier_cache = self.build_earlier_calls_text(now_ms);
        }
        self.current.as_mut().expect("active call record")
    }

    /// A call that ended less than [`SAME_CALL_MS`] ago, and was not yet told to the lead, is still this conversation.
    fn just_ended(&self) -> bool {
        self.current.as_ref().is_some_and(|rec| {
            rec.ended && now_epoch_ms().saturating_sub(rec.updated_ms) < SAME_CALL_MS && !told_marker(&self.dir, &rec.id).exists()
        })
    }

    /// He speaks again in such a call: it goes on, from the warm-up on, which comes before his words. What was still to
    /// be heard when he hung up counts as unheard.
    pub(crate) fn go_on(&mut self) {
        if !self.just_ended() {
            return;
        }
        let Some(rec) = self.current.as_mut() else { return };
        rec.ended = false;
        rec.updated_ms = now_epoch_ms();
        for turn in rec.turns.iter_mut().filter(|t| t.heard == HeardState::Pending) {
            (turn.heard, turn.hung_up) = (HeardState::Unheard, true);
        }
        self.save();
    }

    /// The call whose answers may still be his to hear: also one he hung up longer ago than it takes to begin a new one.
    fn to_hear(&self) -> Option<&CallRecord> {
        self.current.as_ref().filter(|rec| now_epoch_ms().saturating_sub(rec.updated_ms) <= RESUME_IDLE_MS)
    }

    /// What he hung up on, as long as he has said nothing since (a "hold on" aside): what is read to him when he asks.
    pub(crate) fn unheard_answer(&self) -> String {
        let Some(rec) = self.to_hear() else { return String::new() };
        let since = rec.turns.iter().rev().take_while(|t| t.role != "user" || t.not_to_her() || crate::voice_stream::is_hold_phrase(&t.text));
        let mut rows: Vec<&str> = since
            .filter(|t| (t.hung_up && t.heard == HeardState::Unheard || rec.ended && t.heard == HeardState::Pending) && !is_repeatable_phrase(&normalize_sentence(&t.text)))
            .map(|t| t.text.as_str())
            .collect();
        rows.reverse();
        rows.join(" ")
    }

    /// Answers of the call just dropped that did not sound to their end and he did not cut off: the program of a phone
    /// call keeps nothing of its own, so it asks, and tells them by itself as the page does. One he talks over there is
    /// not told again by itself, only when he asks ([`Self::unheard_answer`]).
    pub(crate) fn untold_rows(&self) -> Vec<String> {
        let Some(rec) = self.to_hear() else { return Vec::new() };
        let untold = rec.turns.iter().filter(|t| t.role == "assistant" && (t.heard == HeardState::Pending || t.hung_up && t.heard == HeardState::Unheard && !self.is_cut_in(&t.turn_id)));
        untold.map(|t| t.row_id.clone()).collect()
    }

    /// Where the voice's own words are written: an answer that lands after he hung up opens no new call, however late:
    /// an open sheet says he is on the line.
    fn own_sheet(&mut self) -> &mut CallRecord {
        if self.current.as_ref().is_some_and(|rec| rec.ended) {
            return self.current.as_mut().expect("the call that ended");
        }
        self.ensure_active(false)
    }

    /// The sheet can be shared. Closing one source must not hang up another source's line or end its sheet.
    pub(crate) fn close_source(&mut self, window: Option<&str>) {
        let Some(rec) = &self.current else { return };
        let sources: HashSet<_> = rec.turns.iter().filter(|t| t.role == "user").map(|t| rec.by_call.get(&t.row_id).cloned()).collect();
        self.closed_sources.insert(window.map(str::to_owned));
        self.closed_sources.retain(|source| sources.contains(source));
        if sources.is_subset(&self.closed_sources) && !rec.line.as_ref().is_some_and(|line| line.window.as_deref() != window) {
            self.end_call();
        } else {
            self.reset_source_line(window);
        }
    }

    pub(crate) fn open_source(&mut self, window: Option<&str>) {
        self.closed_sources.remove(&window.map(str::to_owned));
        self.reset_source_line(window);
    }

    fn reset_source_line(&mut self, window: Option<&str>) {
        if self.current.as_ref().and_then(|rec| rec.line.as_ref()).is_some_and(|line| line.window.as_deref() == window) {
            self.set_line(None);
        }
    }

    pub(crate) fn end_call(&mut self) {
        if let Some(rec) = self.current.as_mut() {
            if rec.turns.is_empty() && rec.items.is_empty() {
                // Opened and closed without a word: it must not push out a call that holds something.
                let _ = std::fs::remove_file(self.dir.join(format!("{}.json", rec.id)));
                self.current = None;
                return;
            }
            rec.ended = true;
            rec.line = None;
            rec.updated_ms = now_epoch_ms();
            self.save();
        }
    }

    /// The agent the words of his row `row_id`, which came by `via`, go straight to.
    pub(crate) fn line(&self, row_id: &str, via: TurnSource) -> Option<&Line> {
        let line = self.current.as_ref().filter(|_| self.is_open())?.line.as_ref()?;
        (line.via == via && line.window.as_ref() == self.window_of(row_id)).then_some(line)
    }

    pub(crate) fn has_line(&self) -> bool {
        self.is_open() && self.current.as_ref().is_some_and(|rec| rec.line.is_some())
    }

    /// None: he is back with the voice. A call that is over holds no line.
    pub(crate) fn set_line(&mut self, line: Option<Line>) {
        if let Some(rec) = self.current.as_mut().filter(|rec| !rec.ended && rec.line != line) {
            rec.line = line;
            self.touch();
        }
    }

    /// The oldest call that is over and whose lines were not yet taken: closed for a minute, or quiet for `quiet_ms`
    /// without a close. Sheets less than a minute apart are one call. It is claimed by a marker beside each sheet
    /// (`<id>.told`, made anew), so one server takes it, once, also over a restart. Empty: there is none.
    pub(crate) fn take_call_over(&mut self, now_ms: u64, quiet_ms: u64) -> Vec<CallRecord> {
        let mut calls: Vec<CallRecord> = Vec::new();
        for path in list_call_files(&self.dir).iter().rev() {
            if path.with_extension("told").exists() {
                continue;
            }
            let Some(rec) = read_call_file(path) else { continue };
            if calls.last().is_some_and(|last| rec.started_ms.saturating_sub(last.updated_ms) > SAME_CALL_MS) {
                if calls.last().is_some_and(|last| is_over(last, now_ms, quiet_ms)) {
                    break;
                }
                calls.clear();
            }
            calls.push(rec);
        }
        if !calls.last().is_some_and(|last| is_over(last, now_ms, quiet_ms)) {
            return Vec::new();
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        calls.retain(|rec| options.open(told_marker(&self.dir, &rec.id)).is_ok());
        // What he says from now on is a new call.
        if let Some(open) = self.current.as_mut().filter(|open| !open.ended && calls.iter().any(|rec| rec.id == open.id)) {
            open.ended = true;
            self.save();
        }
        calls
    }

    /// The calls on disk that are not yet told to the lead, oldest first, and the turns this process has ended.
    pub(crate) fn untold(&self) -> (Vec<CallRecord>, HashSet<String>) {
        let files = list_call_files(&self.dir);
        (files.iter().rev().filter(|path| !path.with_extension("told").exists()).filter_map(|path| read_call_file(path)).collect(), self.turns_over.clone())
    }

    pub(crate) fn turn_over(&mut self, row_id: &str) {
        self.turns_over.insert(row_id.to_owned());
    }

    /// Ok for the one server that gives the lead this line, once, also over a restart; `AlreadyExists` for every other.
    pub(crate) fn claim_line(&self, call: &str, row_id: &str) -> std::io::Result<()> {
        // fail-open-allow: it reads nothing: it makes the marker anew, and the caller gets the error.
        std::fs::OpenOptions::new().write(true).create_new(true).open(told_marker(&self.dir, &format!("{call}-{row_id}")))?;
        Ok(())
    }

    /// The lead could not be given this line: the next look takes it again.
    pub(crate) fn give_line_back(&self, call: &str, row_id: &str) {
        let _ = std::fs::remove_file(told_marker(&self.dir, &format!("{call}-{row_id}")));
    }

    /// Whether the open call holds this line of his; what the server before this one wrote is read first.
    pub(crate) fn holds(&mut self, row_id: &str) -> bool {
        let has = |store: &Self| store.current.as_ref().is_some_and(|rec| rec.turns.iter().any(|t| t.row_id == row_id));
        if !has(self) {
            self.reload();
        }
        has(self)
    }

    /// The lead could not be given these: they are taken again at the next look.
    pub(crate) fn give_call_back(&self, calls: &[CallRecord]) {
        for rec in calls {
            let _ = std::fs::remove_file(told_marker(&self.dir, &rec.id));
        }
    }

    pub(crate) fn record_owner_turn(&mut self, row_id: &str, text: &str, via: TurnSource) {
        let now_ms = now_epoch_ms();
        self.go_on();
        let window = self.coming.remove(row_id);
        self.closed_sources.remove(&window);
        let rec = self.ensure_active(false);
        rec.by_call.extend(window.map(|window| (row_id.to_owned(), window)));
        // Words found not to be for her were, after all.
        rec.quiet_turns.retain(|id| row_id.is_empty() || id != row_id);
        // Half a sentence that was nudged and is then answered stands once.
        rec.turns.retain(|t| t.role != "user" || row_id.is_empty() || t.row_id != row_id);
        rec.turns.push(CallTurn {
            role: "user".to_owned(),
            row_id: row_id.to_owned(),
            turn_id: row_id.to_owned(),
            text: text.to_owned(),
            at_ms: now_ms,
            heard: HeardState::Heard,
            hung_up: false,
            via,
            answers: String::new(),
        });
        rec.updated_ms = now_ms;
        self.save();
    }

    /// The row `row_id` of his came with the Call window `window`.
    pub(crate) fn came_by_call(&mut self, row_id: &str, window: &str) {
        self.coming.insert(row_id.to_owned(), window.to_owned());
    }

    /// The Call window his row `row_id` came with.
    pub(crate) fn window_of(&self, row_id: &str) -> Option<&String> {
        self.coming.get(row_id).or_else(|| self.current.as_ref()?.by_call.get(row_id))
    }

    pub(crate) fn record_front_row(&mut self, row_id: &str, turn_id: &str, text: &str) {
        let now_ms = now_epoch_ms();
        let rec = self.own_sheet();
        rec.turns.push(CallTurn {
            role: "assistant".to_owned(),
            row_id: row_id.to_owned(),
            turn_id: turn_id.to_owned(),
            text: text.to_owned(),
            at_ms: now_ms,
            heard: HeardState::Pending,
            hung_up: false,
            via: TurnSource::Page,
            answers: String::new(),
        });
        rec.updated_ms = now_ms;
        self.save();
    }

    /// An answer that came back later, for his turn `answers`.
    pub(crate) fn record_answer_back(&mut self, row_id: &str, answers: &str, text: &str) {
        self.record_front_row(row_id, "", text);
        if let Some(turn) = self.current.as_mut().and_then(|rec| rec.turns.last_mut()) {
            turn.answers = answers.to_owned();
        }
        self.save();
    }

    pub(crate) fn keep_rest(&mut self, rest: &str) {
        if rest.is_empty() {
            return;
        }
        let kept = &mut self.own_sheet().rest;
        if kept == PAGE_BREAK {
            kept.clear();
        }
        if !kept.is_empty() {
            kept.push(' ');
        }
        kept.push_str(rest);
        self.touch();
    }

    pub(crate) fn has_rest(&self) -> bool {
        self.is_open() && self.current.as_ref().is_some_and(|rec| !rec.rest.is_empty())
    }

    /// He speaks: the rest is his now if he asks for it, and out of date if he does not.
    pub(crate) fn take_rest(&mut self) -> String {
        if !self.has_rest() {
            return String::new();
        }
        let rest = self.current.as_mut().map(|rec| std::mem::take(&mut rec.rest)).unwrap_or_default();
        self.touch();
        rest
    }

    pub(crate) fn mark_row_heard(&mut self, row_id: &str) {
        let Some(rec) = self.current.as_mut() else {
            return;
        };
        let mut changed = false;
        for turn in rec.turns.iter_mut().rev() {
            if turn.row_id == row_id {
                if turn.heard != HeardState::Heard {
                    turn.heard = HeardState::Heard;
                    changed = true;
                }
                break;
            }
        }
        if changed {
            rec.updated_ms = now_epoch_ms();
            self.save();
        }
    }

    pub(crate) fn mark_cut_in(&mut self, turn_id: &str, cut_row_id: Option<&str>) {
        if !turn_id.is_empty() {
            self.cut_turns.insert(turn_id.to_owned());
        }
        let Some(rec) = self.current.as_mut() else {
            return;
        };
        let cut_rid = cut_row_id.filter(|s| !s.is_empty());
        // If turn_id was omitted (e.g. row without data-reply), derive it from the cut row itself.
        let effective_turn: String = if !turn_id.is_empty() {
            turn_id.to_owned()
        } else if let Some(cid) = cut_rid {
            rec.turns
                .iter()
                .rev()
                .find(|t| t.row_id == cid)
                .map(|t| t.turn_id.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        if !effective_turn.is_empty() {
            self.cut_turns.insert(effective_turn.clone());
        }
        let mut changed = false;
        let mut past_cut = cut_rid.is_none();
        for turn in &mut rec.turns {
            if turn.role != "assistant" {
                continue;
            }
            let exact_row = cut_rid.is_some_and(|cid| turn.row_id == cid);
            if exact_row {
                past_cut = true;
            }
            let same_turn = !effective_turn.is_empty() && turn.turn_id == effective_turn;
            if (exact_row || (same_turn && past_cut)) && turn.heard != HeardState::Heard {
                turn.heard = HeardState::Unheard;
                changed = true;
            }
        }
        if changed {
            rec.updated_ms = now_epoch_ms();
            self.save();
        }
    }

    pub(crate) fn is_cut_in(&self, turn_id: &str) -> bool {
        !turn_id.is_empty() && self.cut_turns.contains(turn_id)
    }

    pub(crate) fn add_item(
        &mut self,
        about: &str,
        what: &str,
        lookup_key: &str,
        turn_id: &str,
        row_id: Option<String>,
    ) -> usize {
        let now_ms = now_epoch_ms();
        let (call_id, num) = {
            // About a line of the call he has just closed, it stands on that sheet.
            let of_it = self.just_ended() && self.current.as_ref().is_some_and(|rec| rec.turns.iter().any(|t| t.row_id == turn_id));
            let rec = if of_it { self.own_sheet() } else { self.ensure_active(false) };
            let num = rec.next_item;
            rec.next_item += 1;
            let call_id = rec.id.clone();
            rec.items.push(CallItem {
                read_whole: false,
                num,
                about: clip_words(about, 6),
                what: clip_text(what, 120),
                lookup_key: lookup_key.to_owned(),
                when_ms: now_ms,
                state: ItemState::Out,
                result: None,
                source: String::new(),
                turn_id: turn_id.to_owned(),
                row_id: row_id.clone(),
            });
            rec.updated_ms = now_ms;
            (call_id, num)
        };
        // Record BEFORE saving to disk so a concurrent `resume_open_questions` that sees the saved file
        // is guaranteed to see this item in `asked_here`/`lookups_here` when it locks `rt.call`.
        match row_id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => {
                self.asked_here.insert(id.to_owned());
            }
            None => {
                self.lookups_here.insert((call_id, num));
            }
        }
        self.save();
        num + self.calls_before * CALL_STEP
    }

    /// The item, while its call is the open one: "1" alone names another thing once he has closed the call and opened the
    /// next. The answer to an older call's question is told and changes nothing here.
    fn item_mut(&mut self, item: usize) -> Option<&mut CallItem> {
        let num = item.checked_sub(self.calls_before * CALL_STEP)?;
        self.current.as_mut()?.items.iter_mut().find(|i| i.num == num)
    }

    /// Whether something he asked in this call went out to an agent.
    pub(crate) fn has_asked(&self) -> bool {
        self.current.as_ref().is_some_and(|rec| rec.items.iter().any(|i| i.row_id.is_some()))
    }

    /// How many answers of this call are still on their way; one that is out for longer than half an hour no longer counts.
    pub(crate) fn out_at(&self, now_ms: u64) -> usize {
        self.current.as_ref().map_or(0, |rec| rec.items.iter().filter(|i| i.state == ItemState::Out && now_ms.saturating_sub(i.when_ms) <= RESUME_IDLE_MS).count())
    }

    /// How long ago he last said something to her that she left without an answer by his wish.
    pub(crate) fn said_ago_ms(&self) -> Option<u64> {
        self.said_ms.map(|at| now_epoch_ms().saturating_sub(at))
    }

    /// After a start of the console: the questions that are still out, from the newest two sheets, for somebody has to wait
    /// for their answers. A look-up that was out ended with the old process and says so.
    #[cfg(test)]
    pub(crate) fn open_questions(&mut self) -> Vec<OpenQuestion> {
        self.open_questions_excluding(&HashSet::new())
    }

    /// Like [`Self::open_questions`], but leaves in-flight lookups owned by THIS process untouched and avoids
    /// rewriting the sheet on disk unless a cut-off prior-process lookup actually changed state.
    pub(crate) fn open_questions_excluding(&mut self, lookups_here: &HashSet<(String, usize)>) -> Vec<OpenQuestion> {
        let now_ms = now_epoch_ms();
        if let Some(rec) = self.current.as_mut() {
            let call_id = rec.id.clone();
            let mut changed = false;
            for item in rec.items.iter_mut().filter(|i| {
                i.state == ItemState::Out
                    && i.row_id.is_none()
                    && !lookups_here.contains(&(call_id.clone(), i.num))
            }) {
                item.state = ItemState::Failed;
                item.result = Some("cut off when the console started anew".to_owned());
                changed = true;
            }
            if changed {
                self.save();
            }
        }
        let mut open = Vec::new();
        let current = self.current.as_ref().map(|rec| rec.id.clone());
        for rec in list_call_files(&self.dir).iter().take(2).filter_map(|path| read_call_file(path)) {
            // An older call's item is none of the open one's.
            let base = if current.as_ref() == Some(&rec.id) { self.calls_before * CALL_STEP } else { NO_ITEM };
            for item in rec.items.into_iter().filter(|i| i.state == ItemState::Out && now_ms.saturating_sub(i.when_ms) <= RESUME_IDLE_MS) {
                if let Some(row_id) = item.row_id.filter(|id| !id.is_empty()) {
                    // By phone and with no window known, none stands.
                    let by_phone = rec.turns.iter().any(|t| t.row_id == item.turn_id && t.via == TurnSource::Phone);
                    let window = rec.by_call.get(&item.turn_id).cloned().or_else(|| by_phone.then(String::new));
                    // An item that is out has no source yet but the private lane it was asked in.
                    let room = Some(item.source).filter(|room| !room.is_empty());
                    open.push(OpenQuestion { item: base + item.num, row_id, about: item.about, window, room });
                }
            }
        }
        open
    }

    pub(crate) fn finish_item(
        &mut self,
        item: usize,
        state: ItemState,
        result: Option<&str>,
        source: &str,
    ) {
        if let Some(item) = self.item_mut(item) {
            item.state = state;
            item.result = result.map(|r| clip_text(r, MAX_RESULT_CHARS));
            if !source.is_empty() {
                item.source = source.to_owned();
            }
            self.touch();
        }
    }

    /// Close the newest `Out` item when the owner changes or drops a question (Contract §0f),
    /// so any late answer to that old item is never spoken back as the answer to the new one.
    pub(crate) fn close_latest_out_as_changed(&mut self) -> Option<usize> {
        let rec = self.current.as_mut()?;
        let item = rec.items.iter_mut().rev().find(|i| i.state == ItemState::Out)?;
        item.state = ItemState::Changed;
        item.result = Some("changed by him".to_owned());
        let num = item.num;
        rec.updated_ms = now_epoch_ms();
        self.save();
        Some(num)
    }

    /// Close an open `Out` item when `utterance` explicitly retracts/changes a question, or uses
    /// `"instead of"` specifically about that open item's topic (never an unrelated `"instead of"`).
    pub(crate) fn close_out_for_change(&mut self, utterance: &str) -> Option<usize> {
        if crate::voice_stream::is_question_change_or_drop(utterance) {
            return self.close_latest_out_as_changed();
        }
        if !crate::voice_stream::has_instead_of(utterance) {
            return None;
        }
        let rec = self.current.as_mut()?;
        let item = rec.items.iter_mut().rev().find(|i| {
            i.state == ItemState::Out
                && crate::voice_stream::instead_of_about(utterance, &i.about, &i.what)
        })?;
        item.state = ItemState::Changed;
        item.result = Some("changed by him".to_owned());
        let num = item.num;
        rec.updated_ms = now_epoch_ms();
        self.save();
        Some(num)
    }

    /// The words that changed this item were not said to her: it is still out.
    pub(crate) fn reopen_item(&mut self, item: usize) {
        if let Some(item) = self.item_mut(item).filter(|i| i.state == ItemState::Changed) {
            (item.state, item.result) = (ItemState::Out, None);
            self.touch();
        }
    }

    /// Mark an owner turn as intentionally quiet (e.g. `@quiet` or hold phrase) so a server restart
    /// does not treat it as an unanswered ask.
    pub(crate) fn mark_turn_quiet(&mut self, row_id: &str) {
        if row_id.is_empty() {
            return;
        }
        self.said_ms = Some(now_epoch_ms());
        let rec = self.ensure_active(false);
        if !rec.quiet_turns.iter().any(|id| id == row_id) {
            rec.quiet_turns.push(row_id.to_owned());
            rec.updated_ms = now_epoch_ms();
            self.save();
        }
    }

    /// The words of these rows of his were not said to her: each sheet that holds one keeps its id and time, and none of its words.
    pub(crate) fn forget_turns(&mut self, rows: &[String]) {
        let forget = |rec: &mut CallRecord| {
            let held: Vec<&mut CallTurn> = rec.turns.iter_mut().filter(|t| t.role == "user" && rows.contains(&t.row_id)).collect();
            let quiet: Vec<String> = held.iter().map(|t| t.row_id.clone()).filter(|id| !rec.quiet_turns.contains(id)).collect();
            let any = !held.is_empty();
            held.into_iter().for_each(|t| t.text.clear());
            rec.quiet_turns.extend(quiet);
            any
        };
        if self.current.as_mut().is_some_and(forget) {
            self.save();
        }
        // He hung up and began another call before it was found.
        let open = self.current.as_ref().map(|rec| rec.id.clone());
        for path in list_call_files(&self.dir).iter().take(2) {
            if let Some(mut rec) = read_call_file(path).filter(|rec| Some(&rec.id) != open.as_ref()) {
                if forget(&mut rec) {
                    self.write_sheet(&rec);
                }
            }
        }
    }

    /// True if `row_id` was intentionally quiet in this call or belonged to an already-ended call.
    pub(crate) fn is_turn_quiet_or_ended(&self, row_id: &str) -> bool {
        if row_id.is_empty() {
            return false;
        }
        if let Some(rec) = &self.current {
            if rec.quiet_turns.iter().any(|id| id == row_id) {
                return true;
            }
        }
        for path in list_call_files(&self.dir).into_iter().take(2) {
            let Some(rec) = read_call_file(&path) else { continue };
            if rec.quiet_turns.iter().any(|id| id == row_id) {
                return true;
            }
            if rec.ended && rec.turns.iter().any(|t| t.row_id == row_id) {
                return true;
            }
        }
        false
    }

    /// True if his last order was the same one, within `window_ms`, and nobody has answered it yet. Only the last counts:
    /// in "start, stop, start" the third is no repeat.
    pub(crate) fn has_recent_order(&self, norm: &str, window_ms: u64) -> bool {
        let last = self.current.as_ref().and_then(|rec| rec.recent_orders.last());
        !norm.is_empty() && last.is_some_and(|o| o.norm == norm && now_epoch_ms().saturating_sub(o.when_ms) <= window_ms)
    }

    /// The reserved order stands in the room as `row_id`.
    pub(crate) fn confirm_order(&mut self, norm: &str, row_id: &str) {
        let Some(rec) = self.current.as_mut() else { return };
        if let Some(order) = rec.recent_orders.iter_mut().rev().find(|o| o.norm == norm) {
            order.row_id = Some(row_id.to_owned());
            self.save();
        }
    }

    /// The order was answered: the same words from now on are a new order.
    pub(crate) fn settle_order(&mut self, row_id: &str) {
        let Some(rec) = self.current.as_mut() else { return };
        let before = rec.recent_orders.len();
        rec.recent_orders.retain(|o| o.row_id.as_deref() != Some(row_id));
        if rec.recent_orders.len() != before {
            self.save();
        }
    }

    /// Whether something of this turn of his stands in a room already, by the sheets on disk.
    pub(crate) fn went_out(&self, turn_id: &str) -> bool {
        list_call_files(&self.dir).iter().take(2).filter_map(|path| read_call_file(path)).any(|rec| rec.items.iter().any(|i| i.turn_id == turn_id && i.row_id.is_some()))
    }

    pub(crate) fn reserve_order(&mut self, norm: &str, window_ms: u64) -> bool {
        if norm.is_empty() {
            return true;
        }
        if self.has_recent_order(norm, window_ms) {
            return false;
        }
        let now_ms = now_epoch_ms();
        let rec = self.ensure_active(false);
        rec.recent_orders.retain(|o| now_ms.saturating_sub(o.when_ms) <= window_ms);
        rec.recent_orders.push(SentOrder { norm: norm.to_owned(), when_ms: now_ms, row_id: None });
        rec.updated_ms = now_ms;
        self.save();
        true
    }

    /// Release a reserved order when posting to the room failed, so a real retry can proceed.
    pub(crate) fn release_order(&mut self, norm: &str) {
        if norm.is_empty() {
            return;
        }
        if let Some(rec) = self.current.as_mut() {
            if let Some(pos) = rec.recent_orders.iter().rposition(|o| o.norm == norm) {
                rec.recent_orders.remove(pos);
                rec.updated_ms = now_epoch_ms();
                self.save();
            }
        }
    }

    pub(crate) fn is_item_changed(&mut self, item: usize) -> bool {
        self.item_mut(item).is_some_and(|i| i.state == ItemState::Changed)
    }

    pub(crate) fn is_item_out(&mut self, item: usize) -> bool {
        self.item_mut(item).is_some_and(|i| i.state == ItemState::Out)
    }

    pub(crate) fn mark_item_told(&mut self, item: usize) {
        if let Some(item) = self.item_mut(item).filter(|i| i.state == ItemState::Back) {
            item.state = ItemState::Told;
            self.touch();
        }
    }

    /// Told by code, word for word: with no rest kept, he has had all of it.
    pub(crate) fn mark_item_read(&mut self, item: usize) {
        let whole = !self.has_rest() || self.current.as_ref().is_some_and(|rec| rec.rest == PAGE_BREAK);
        self.mark_item_told(item);
        if let Some(item) = self.item_mut(item).filter(|i| i.state == ItemState::Told) {
            item.read_whole = whole;
            self.touch();
        }
    }

    fn touch(&mut self) {
        if let Some(rec) = self.current.as_mut() {
            rec.updated_ms = now_epoch_ms();
        }
        self.save();
    }

    /// Check whether an identical look-up is already in flight or just came back recently (Contract §0d #3).
    pub(crate) fn recent_lookup_result(&self, lookup_key: &str, max_age_ms: u64) -> Option<(&ItemState, Option<&str>)> {
        if lookup_key.is_empty() {
            return None;
        }
        let rec = self.current.as_ref()?;
        let now_ms = now_epoch_ms();
        rec.items.iter().rev().find_map(|item| {
            if item.lookup_key == lookup_key && now_ms.saturating_sub(item.when_ms) <= max_age_ms {
                match item.state {
                    ItemState::Out | ItemState::Back | ItemState::Told => {
                        Some((&item.state, item.result.as_deref()))
                    }
                    ItemState::Failed => None,
                    ItemState::Changed => None,
                }
            } else {
                None
            }
        })
    }

    /// Last `PROMPT_VERBATIM_TURNS` (20) turns of the active call, word for word (Contract §0a & §0e),
    /// excluding `exclude_row_id` (the current turn that goes in the final user message).
    pub(crate) fn recent_verbatim_messages(&self, exclude_row_id: Option<&str>) -> Vec<(String, String)> {
        let Some(rec) = &self.current else {
            return Vec::new();
        };
        let filtered: Vec<&CallTurn> = rec
            .turns
            .iter()
            .filter(|t| !t.not_to_her() && exclude_row_id.is_none_or(|ex| ex.is_empty() || t.row_id != ex))
            .collect();
        // The oldest go in steps: with one gone at every turn the text changes at its start, and the model reads all of it anew.
        let start = filtered.len().saturating_sub(PROMPT_VERBATIM_TURNS * 2).next_multiple_of(VERBATIM_STEP);
        filtered[start..]
            .iter()
            .map(|t| {
                let text = if t.hung_up && t.heard == HeardState::Unheard {
                    format!("{} [he hung up before he heard this]", t.text)
                } else if t.role == "assistant" && t.heard == HeardState::Unheard {
                    format!("{} [cut off before you heard the rest]", t.text)
                } else {
                    t.text.clone()
                };
                (t.role.clone(), text)
            })
            .collect()
    }

    /// What he said before the turn `turn_id`, newest first, word for word.
    pub(crate) fn he_said_before(&self, turn_id: &str, via: TurnSource) -> Vec<String> {
        let turns = self.current.as_ref().map(|c| c.turns.as_slice()).unwrap_or_default();
        turns.iter().rev().filter(|t| t.role == "user" && !t.not_to_her() && t.via == via && t.row_id != turn_id).take(6).map(|t| t.text.clone()).collect()
    }

    /// What he wanted in the turn before this one, when an agent has it and he was asked back on it: that row, and his words.
    pub(crate) fn asked_back_on(&self, turn_id: &str, via: TurnSource) -> Option<(String, String)> {
        let call = self.current.as_ref()?;
        let last = call.turns.iter().rfind(|t| t.role == "user" && !t.not_to_her() && t.row_id != turn_id).filter(|t| t.via == via)?;
        call.turns.iter().rfind(|t| t.role == "assistant" && t.turn_id == last.row_id).filter(|t| t.text.ends_with('?'))?;
        let row = call.items.iter().rev().filter(|i| i.turn_id == last.row_id).find_map(|i| i.row_id.clone().filter(|id| !id.is_empty()))?;
        Some((row, last.text.clone()))
    }

    /// The words of his that she asked about by `question`, when his turn `turn_id` is the first since then and nothing else was
    /// asked of him. News of an agent between the two changes nothing.
    pub(crate) fn asked_about(&self, question: &str, turn_id: &str) -> Option<String> {
        let turns = &self.current.as_ref()?.turns;
        let at = turns.iter().rposition(|t| t.role == "assistant" && t.text == question)?;
        let over = |t: &CallTurn| if t.role == "user" { t.row_id != turn_id && !t.not_to_her() } else { t.text.ends_with('?') };
        let about = turns.iter().find(|t| t.role == "user" && t.row_id == turns[at].turn_id && !t.not_to_her());
        about.filter(|_| !turns[at + 1..].iter().any(over)).map(|t| t.text.clone())
    }

    /// All that was spoken to him in this call, but for what he cut off.
    pub(crate) fn told_him(&self) -> String {
        let turns = self.current.iter().flat_map(|c| &c.turns).filter(|t| t.role == "assistant" && t.heard != HeardState::Unheard);
        turns.map(|t| t.text.as_str()).collect::<Vec<_>>().join(" ")
    }

    /// The last answer that was spoken to him, all its rows: what "that" means when he says it next. What he cut off is not in it.
    pub(crate) fn last_spoken(&self) -> Option<String> {
        let mut said = self
            .current
            .as_ref()?
            .turns
            .iter()
            .rev()
            .filter(|t| {
                if t.role != "assistant" || t.heard == HeardState::Unheard {
                    return false;
                }
                let norm = normalize_sentence(&t.text);
                !norm.is_empty() && !is_repeatable_phrase(&norm)
            });
        let last = said.next()?;
        let mut rows = vec![last.text.as_str()];
        // An answer that came back (look-up, lead) is one row and names no turn.
        if !last.turn_id.is_empty() {
            rows.extend(said.take_while(|t| t.turn_id == last.turn_id).map(|t| t.text.as_str()));
        }
        rows.reverse();
        Some(rows.join(" "))
    }

    /// Render `THE CALL SO FAR` for the END of the prompt (Contract §0a & §0e): `OUT` items first,
    /// with age and explicit anti-hallucination cue on unanswered items.
    pub(crate) fn format_call_so_far(&self) -> String {
        self.format_call_so_far_at(now_epoch_ms())
    }

    /// The same, with every age counted to `now_ms`.
    pub(crate) fn format_call_so_far_at(&self, now_ms: u64) -> String {
        let Some(rec) = &self.current else {
            return "nothing asked yet".to_owned();
        };
        if rec.items.is_empty() {
            return "nothing asked yet".to_owned();
        }
        let mut out_items: Vec<&CallItem> = rec
            .items
            .iter()
            .filter(|i| i.state == ItemState::Out)
            .collect();
        let mut done_items: Vec<&CallItem> = rec
            .items
            .iter()
            .filter(|i| i.state != ItemState::Out)
            .collect();
        out_items.sort_by_key(|i| i.num);
        done_items.sort_by_key(|i| i.num);

        let mut lines = Vec::new();
        if out_items.is_empty() {
            lines.push("NO ITEMS ARE OUT RIGHT NOW (do not say you are waiting on any lead or agent).".to_owned());
        }
        for item in out_items {
            let age = age_words(now_ms.saturating_sub(item.when_ms) / 1000);
            lines.push(format!(
                "{}. OUT since {age}: {} ({}) — not answered yet (say you have not heard back yet, nothing from memory)",
                item.num, item.what, item.about
            ));
        }
        for item in done_items.into_iter().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
            let tag = match item.state {
                ItemState::Back => "BACK",
                ItemState::Told => "TOLD",
                ItemState::Failed => "FAILED",
                ItemState::Changed => "CHANGED",
                ItemState::Out => "OUT",
            };
            let src = if item.source.is_empty() {
                String::new()
            } else {
                format!(" [from {}]", item.source)
            };
            let mut body = item.result.clone().unwrap_or_default();
            if item.read_whole && body.ends_with(['.', '!', '?']) {
                body.push_str(" (all of it was read to him)");
            }
            if body.is_empty() {
                lines.push(format!("{}. {tag}: {} ({}){src}", item.num, item.what, item.about));
            } else {
                lines.push(format!("{}. {tag}: {} — {body}{src}", item.num, item.what));
            }
        }
        lines.join("\n")
    }

    /// Cached `EARLIER CALLS` section (fixed for the duration of the current call so it can sit
    /// in the static prefix without busting KV cache!).
    pub(crate) fn earlier_calls_text(&self) -> &str {
        &self.earlier_cache
    }

    fn build_earlier_calls_text(&self, now_ms: u64) -> String {
        let cur_id = self.current.as_ref().map(|c| c.id.as_str()).unwrap_or("");
        let mut blocks = Vec::new();
        for path in list_call_files(&self.dir) {
            let Some(rec) = read_call_file(&path) else {
                continue;
            };
            if rec.id == cur_id || rec.items.is_empty() {
                continue;
            }
            let age = age_words(now_ms.saturating_sub(rec.started_ms) / 1000);
            let mut summary = Vec::new();
            for item in rec.items.iter().take(6) {
                let st = match item.state {
                    ItemState::Out => "out",
                    ItemState::Back => "back",
                    ItemState::Told => "told",
                    ItemState::Failed => "failed",
                    ItemState::Changed => "changed",
                };
                let res = item.result.as_deref().unwrap_or("");
                if res.is_empty() {
                    summary.push(format!("{}. {st}: {}", item.num, item.what));
                } else {
                    summary.push(format!("{}. {st}: {} -> {}", item.num, item.what, clip_text(res, 100)));
                }
            }
            blocks.push(format!("Call {age} ago: {}", summary.join("; ")));
            if blocks.len() >= EARLIER_CALLS_SHOWN {
                break;
            }
        }
        blocks.join("\n")
    }

    fn save(&self) {
        if let Some(rec) = &self.current {
            self.write_sheet(rec);
        }
    }

    fn write_sheet(&self, rec: &CallRecord) {
        if create_private_dirs(&self.dir).is_err() {
            return;
        }
        let path = self.dir.join(format!("{}.json", rec.id));
        let Ok(bytes) = serde_json::to_vec_pretty(rec) else {
            return;
        };
        if let Err(e) = replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }) {
            eprintln!("fleetd-console: voice call sheet save failed: {e}");
        }
    }
}

/// One row his door signed: the voice page played it to its end (`heard`) or his chat page of that agent's lane had it open
/// and visible (`seen`). Its id and the time, once each, for `fleetd_chat::ownerread::Told`.
pub(crate) fn note_sign(global_dir: &Path, row_id: &str, how: &str) -> Result<(), String> {
    if !fleetd_chat::render::is_row_id(row_id) { return Ok(()); }
    let path = fleetd_chat::ownerread::heard_path(global_dir);
    // Once per row: a row his door already signed is not signed again by the other door, nor by the same one twice.
    if fleetd_chat::ownerread::heard_marks(global_dir).0.iter().any(|(row, _, _)| row == row_id) { return Ok(()); }
    path.parent().map_or(Ok(()), |dir| create_private_dirs(dir).map_err(|e| e.to_string()))?;
    crate::owner_writes::append_jsonl_raw(&path, &serde_json::json!({"row": row_id, "at_ms": now_epoch_ms(), "how": how}))
}

pub(crate) fn open_signs(global_dir: &Path) -> Result<(), String> {
    let path = fleetd_chat::ownerread::heard_path(global_dir);
    if fleetd_chat::ownerread::heard_marks(global_dir).1.is_some() { return Ok(()); }
    path.parent().map_or(Ok(()), |dir| create_private_dirs(dir).map_err(|e| e.to_string()))?;
    crate::owner_writes::append_jsonl_raw(&path, &serde_json::json!({fleetd_chat::ownerread::SINCE_KEY: now_epoch_ms()}))
}

pub(crate) fn note_lane_call(state_root: &Path, seat: &str, event: &str) -> Result<(), String> {
    let (dir, now) = (state_root.join("voice-calls"), now_epoch_ms());
    let kept = sheets(&dir, true);
    let mut sheet: serde_json::Value = match kept.first().filter(|_| event != "open") {
        Some(path) => serde_json::from_slice(&fleetd_infra::fs::read_regular(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?,
        None if event == "open" => serde_json::json!({"v": 1, "id": format!("{now:013}-dm"), "seat": seat, "started_ms": now, "ended": false, "turns": 0}),
        None => return Ok(()),
    };
    if sheet["ended"] != false || sheet["seat"] != seat { return Ok(()); }
    sheet["updated_ms"] = now.into();
    sheet["ended"] = (event == "close").into();
    sheet["turns"] = (sheet["turns"].as_u64().unwrap_or(0) + u64::from(event == "turn")).into();
    create_private_dirs(&dir).map_err(|e| e.to_string())?;
    if event == "open" { kept.iter().for_each(|old| { let _ = std::fs::remove_file(old); }); }
    replace_atomic(&dir.join(format!("{}.json", sheet["id"].as_str().unwrap_or_default())), sheet.to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

/// The front's own sheets; a call in an agent's lane is none of its calls.
fn list_call_files(dir: &Path) -> Vec<PathBuf> { sheets(dir, false) }

fn sheets(dir: &Path, lane: bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "json") && p.to_string_lossy().ends_with("-dm.json") == lane)
        .collect();
    // Filenames are zero-padded epoch ms (`<start>.json`), so reverse lexicographic is newest first.
    paths.sort();
    paths.reverse();
    paths
}

fn read_call_file(path: &Path) -> Option<CallRecord> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_CALL_FILE_BYTES {
        return None;
    }
    let (bytes, truncated) = read_no_follow(path, MAX_CALL_FILE_BYTES, false).ok()?;
    if truncated {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn prune_old_call_files(dir: &Path, keep: usize) {
    for old in list_call_files(dir).into_iter().skip(keep) {
        let id = old.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        // The sheet and its markers.
        for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
            if path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(&id)) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn told_marker(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.told"))
}

fn is_over(rec: &CallRecord, now_ms: u64, quiet_ms: u64) -> bool {
    now_ms.saturating_sub(rec.updated_ms) >= if rec.ended { SAME_CALL_MS } else { quiet_ms }
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn age_words(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} s")
    } else if secs < 3600 {
        format!("{} min", secs / 60)
    } else if secs < 86_400 {
        format!("{} h", secs / 3600)
    } else {
        format!("{} d", secs / 86_400)
    }
}

pub(crate) fn normalize_sentence(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_repeatable_phrase(norm: &str) -> bool {
    matches!(
        norm,
        "one moment"
            | "go on im listening"
            | "go on i m listening"
            | "let me check"
            | "let me check that"
            | "checking now"
            | "asking the lead"
            | "sent"
            | "that is already on its way"
            | "i was restarted please say that again"
    )
}

/// The sentences of `text` that this turn has not said yet: the model may write one twice over. What was said in an earlier
/// turn is said again, for an answer he asks for again is whole.
pub(crate) fn unsaid_in(said: &[String], text: &str) -> String {
    let mut seen: HashSet<String> = said.iter().flat_map(|t| split_sentences_for_dedup(t)).map(|s| normalize_sentence(&s)).collect();
    let new = |sentence: &String| {
        let norm = normalize_sentence(sentence);
        norm.len() < 12 || seen.insert(norm)
    };
    split_sentences_for_dedup(text).into_iter().filter(new).collect::<Vec<_>>().join(" ")
}

pub(crate) fn split_sentences_for_dedup(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        cur.push(c);
        if matches!(c, '.' | '?' | '!') {
            let next = chars.get(i + 1).copied();
            let prev = if i > 0 { chars.get(i - 1).copied() } else { None };
            let decimal = c == '.'
                && prev.is_some_and(|p| p.is_ascii_digit())
                && next.is_some_and(|n| n.is_ascii_digit());
            if !decimal && next.is_none_or(char::is_whitespace) {
                let t = cur.trim().to_owned();
                if !t.is_empty() {
                    out.push(t);
                }
                cur.clear();
            }
        }
    }
    let rem = cur.trim().to_owned();
    if !rem.is_empty() {
        out.push(rem);
    }
    out
}

fn clip_words(s: &str, max_words: usize) -> String {
    s.split_whitespace().take(max_words).collect::<Vec<_>>().join(" ")
}

fn clip_text(s: &str, max_chars: usize) -> String {
    let clean = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let head: String = clean.chars().take(max_chars).collect();
    let sentence = head.match_indices(['.', '!', '?']).rfind(|(at, _)| head[at + 1..].starts_with(' '));
    match sentence {
        Some((at, _)) => head[..=at].to_owned(),
        None => {
            let words = head.rsplit_once(' ').map_or(head.as_str(), |(words, _)| words);
            format!("{}.", words.trim_end_matches([' ', '.', ',', ':', ';', '-', '—']))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_root(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "voice-call-sheet-{label}-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn call_sheet_persists_mode_0600_survives_restart_and_prunes_to_three() {
        let root = temp_root("persist");
        {
            let mut store = CallSheetStore::open(&root);
            store.record_owner_turn("u1", "How many things landed in the last hour?", TurnSource::Page);
            let n1 = store.add_item("landings last hour", "looked landed all", "landed:all", "u1", None);
            store.record_front_row("a1", "u1", "Let me check the landings.");
            store.mark_row_heard("a1");
            store.finish_item(n1, ItemState::Back, Some("51 landed (fleet 38)"), "lands");
            store.record_front_row("a2", "u1", "Fifty-one things landed in the last hour.");
            store.mark_item_told(n1);

            let files = list_call_files(&root.join("voice-calls"));
            assert_eq!(files.len(), 1);
            let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "call sheet must be mode 0600");
        }

        // Simulate console restart: reopening restores turns and items intact.
        let mut reopened = CallSheetStore::open(&root);
        let sheet = reopened.format_call_so_far();
        assert!(sheet.contains("1. TOLD: looked landed all") && sheet.contains("51 landed"), "{sheet}");
        let hist = reopened.recent_verbatim_messages(None);
        assert_eq!(hist.len(), 3, "{hist:?}");
        // Of more calls than are kept the newest stay; one in which nothing was said leaves none.
        for _ in 0..MAX_CALL_FILES + 2 {
            reopened.ensure_active(true);
            reopened.record_owner_turn("u", "Hello.", TurnSource::Page);
        }
        assert_eq!(list_call_files(&root.join("voice-calls")).len(), MAX_CALL_FILES);
        reopened.end_call();
        reopened.ensure_active(false);
        reopened.end_call();
        assert_eq!(list_call_files(&root.join("voice-calls")).len(), MAX_CALL_FILES - 1, "the two that are read stay");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: the late answer to a question of the last call is told as the answer to one of this call, or not at all
    #[test]
    fn an_answer_of_the_last_call_changes_no_item_of_this_one() {
        let root = temp_root("two-calls");
        let mut store = CallSheetStore::open(&root);
        let old = store.add_item("release date", "asked the lead", "", "u1", Some("row1".into()));
        store.end_call();
        let new = store.add_item("lander", "asked the seats expert", "", "u2", Some("row2".into()));
        assert_eq!(store.close_latest_out_as_changed(), Some(1), "he counts from one in every call");
        assert!(store.is_item_changed(new) && !store.is_item_changed(old), "the old answer is still told");
        store.finish_item(old, ItemState::Back, Some("Friday"), "lead");
        assert!(!store.format_call_so_far().contains("Friday"), "{}", store.format_call_so_far());
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: the console starts anew while the lead still thinks, and nobody waits for his answer any more
    #[test]
    fn the_questions_still_out_are_known_after_a_start() {
        let root = temp_root("open");
        let mut store = CallSheetStore::open(&root);
        store.add_item("release date", "asked the lead", "", "u1", Some("row1".into()));
        store.add_item("landings", "looked landed all", "landed:all", "u1", None);
        let told = store.add_item("lander", "asked the lead", "", "u2", Some("row3".into()));
        store.finish_item(told, ItemState::Told, Some("done"), "lead");
        let mut store = CallSheetStore::open(&root);
        let open = store.open_questions();
        assert_eq!(open.iter().map(|q| (q.row_id.as_str(), q.about.as_str())).collect::<Vec<_>>(), [("row1", "release date")]);
        store.finish_item(open[0].item, ItemState::Back, Some("Friday"), "lead");
        let sheet = store.format_call_so_far();
        assert!(sheet.contains("1. BACK") && sheet.contains("2. FAILED"), "{sheet}");
        store.end_call();
        assert_eq!(CallSheetStore::open(&root).open_questions().len(), 0, "an answered one is not asked for again");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: the server stops between keeping an order and posting it; he says it again and hears "on its way"
    #[test]
    fn an_order_that_was_never_posted_is_not_on_its_way_after_a_start() {
        let root = temp_root("order-start");
        let mut store = CallSheetStore::open(&root);
        assert!(store.reserve_order("tell the lead to hold the release", 60_000));
        assert!(!store.reserve_order("tell the lead to hold the release", 60_000), "the same words twice at once");
        let mut store = CallSheetStore::open(&root);
        assert!(store.reserve_order("tell the lead to hold the release", 60_000), "nothing was posted, so nothing is on its way");
        // Start, stop, start: the third is no repeat of the second.
        assert!(store.reserve_order("tell the lead to stop the release", 60_000));
        assert!(!store.has_recent_order("tell the lead to hold the release", 60_000));
        assert!(store.reserve_order("tell the lead to hold the release", 60_000));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: the call hangs up on the owner while the answer he asked for is on its way
    #[test]
    fn an_answer_on_its_way_holds_the_call_for_half_an_hour_and_no_longer() {
        let root = temp_root("quiet");
        let mut store = CallSheetStore::open(&root);
        let asked = store.add_item("release date", "asked the lead", "", "u1", Some("row1".into()));
        let (now, min) = (now_epoch_ms(), 60_000);
        assert_eq!([store.out_at(now + 12 * min), store.out_at(now + 31 * min)], [1, 0]);
        store.finish_item(asked, ItemState::Back, Some("Friday"), "lead");
        assert_eq!(store.out_at(now), 0, "it is back");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: an answer the dropped call never sounded is taken for heard by the next call of the app
    #[test]
    fn only_what_neither_sounded_to_its_end_nor_was_cut_off_is_untold() {
        let root = temp_root("untold");
        let mut store = CallSheetStore::open(&root);
        store.record_front_row("heard", "u1", "The first one.");
        store.mark_row_heard("heard");
        store.record_front_row("cut", "u2", "The one he talked over.");
        store.mark_cut_in("u2", Some("cut"));
        store.record_front_row("dropped", "u3", "The one the line took.");
        store.end_call();
        store.record_front_row("late", "u3", "The one that came after.");
        assert_eq!(store.untold_rows(), ["dropped", "late"]);
        store.go_on();
        assert_eq!(store.untold_rows(), ["dropped", "late"]);
        store.mark_cut_in("u3", Some("dropped"));
        assert!(store.untold_rows().is_empty(), "a hung-up answer cut off on the next call must not replay again");
        assert_eq!(store.unheard_answer(), "The one the line took. The one that came after.", "but it is told when he asks for it");
        store.record_front_row("later", "u4", "The one he had not heard yet.");
        store.end_call();
        store.current.as_mut().unwrap().updated_ms -= 2 * SAME_CALL_MS;
        assert_eq!(store.untold_rows(), ["later"], "called again after two minutes");
        assert!(store.unheard_answer().ends_with("The one he had not heard yet."), "{}", store.unheard_answer());
        store.record_front_row("minutes later", "u4", "The one that took its time.");
        assert!(!store.is_open(), "nobody is on the line");
        assert_eq!(store.untold_rows(), ["later", "minutes later"]);
        let _ = std::fs::remove_dir_all(&root);
        // A restart minutes after he hung up keeps the closed sheet: unheard answers stay hearable and late answers open no new call.
        let restart_root = temp_root("untold-restart");
        let mut s = CallSheetStore::open(&restart_root);
        s.record_front_row("later", "u4", "The one he had not heard yet.");
        s.end_call();
        s.current.as_mut().unwrap().updated_ms -= 2 * SAME_CALL_MS;
        s.record_front_row("minutes later", "u4", "The one that took its time.");
        s.current.as_mut().unwrap().updated_ms -= 2 * SAME_CALL_MS;
        s.save();
        let mut reopened = CallSheetStore::open(&restart_root);
        assert!(!reopened.is_open(), "closed sheet stays closed after restart");
        assert_eq!(reopened.untold_rows(), ["later", "minutes later"], "untold answers survive restart past SAME_CALL_MS");
        assert!(reopened.unheard_answer().ends_with("The one that took its time."), "{}", reopened.unheard_answer());
        reopened.record_front_row("after restart", "u4", "The one that landed after restart.");
        assert!(!reopened.is_open(), "late answer after restart opens no new call");
        assert_eq!(list_call_files(&restart_root.join("voice-calls")).len(), 1);
        assert_eq!(reopened.untold_rows(), ["later", "minutes later", "after restart"]);
        // Even past RESUME_IDLE_MS, a late answer on an ended sheet opens no new call.
        reopened.current.as_mut().unwrap().updated_ms -= 2 * RESUME_IDLE_MS;
        reopened.record_front_row("very late", "u4", "The one past the resume window.");
        assert!(!reopened.is_open(), "answer past RESUME_IDLE_MS opens no new call");
        assert_eq!(list_call_files(&restart_root.join("voice-calls")).len(), 1);
        let _ = std::fs::remove_dir_all(&restart_root);
    }

    #[test]
    fn call_so_far_lists_out_items_first_and_marks_unheard_on_cut_in() {
        let root = temp_root("cutin");
        let mut store = CallSheetStore::open(&root);
        store.record_owner_turn("u1", "Check lands", TurnSource::Page);
        let n1 = store.add_item("lands", "looked landed all", "landed:all", "u1", None);
        store.finish_item(n1, ItemState::Told, Some("51 landed"), "lands");
        let _n2 = store.add_item("lander tasks", "looked tasks lander", "tasks:lander", "u2", None);
        // An answer of an agent read to him whole, too long for its line: the line must not read as broken off.
        let long = format!("The kettle stops by itself. The gate shuts. {}The end.", "Forty small things changed in the shed. ".repeat(8));
        let n3 = store.add_item("report", "asked the lead", "", "u3", None);
        store.finish_item(n3, ItemState::Back, Some(&long), "lead");
        store.mark_item_read(n3);
        let sheet = store.format_call_so_far();
        let line = sheet.lines().find(|l| l.starts_with("3. TOLD:")).expect("the long line");
        assert!(!line.contains('…') && line.contains("in the shed. (all of it was read to him)"), "{line}");
        let pos_out = sheet.find("2. OUT since").expect("OUT item present");
        let pos_told = sheet.find("1. TOLD:").expect("TOLD item present");
        assert!(pos_out < pos_told, "OUT items must appear before completed items:\n{sheet}");
        assert!(sheet.contains("not answered yet"), "{sheet}");

        store.record_front_row("r1", "u1", "First sentence.");
        store.mark_row_heard("r1");
        store.record_front_row("r2", "u1", "Second sentence cut short.");
        store.mark_cut_in("u1", Some("r2"));
        assert!(store.is_cut_in("u1"));
        let msgs = store.recent_verbatim_messages(None);
        assert!(
            msgs.iter().any(|(_, t)| t.contains("Second sentence cut short.") && t.contains("[cut off")),
            "{msgs:?}"
        );
        // A long call: the text begins with the same row for twelve rows on end, and never holds more than forty.
        let mut starts: Vec<String> = Vec::new();
        for n in 0..90 {
            store.record_front_row(&format!("long{n}"), "u9", &format!("Row {n} of a long call."));
            let msgs = store.recent_verbatim_messages(None);
            assert!(msgs.len() <= PROMPT_VERBATIM_TURNS * 2, "{}", msgs.len());
            starts.push(msgs[0].1.clone());
        }
        starts.dedup();
        assert!(starts.len() <= 6, "the start moved {} times in 90 rows", starts.len());
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: filler like "Go on, I'm listening." replaces the substantive last answer as what "that" means
    #[test]
    fn last_spoken_skips_repeatable_filler_phrases() {
        let root = temp_root("last-spoken-filler");
        let mut store = CallSheetStore::open(&root);
        store.record_front_row("r0", "u0", "One moment.");
        store.mark_row_heard("r0");
        assert_eq!(store.last_spoken(), None, "filler-only call must not become \"that\"");

        store.record_front_row("r1", "u1", "The fleet lead says the release ships Friday.");
        store.mark_row_heard("r1");
        store.record_front_row("r2", "u2", "Go on, I'm listening.");
        store.mark_row_heard("r2");
        store.record_front_row("r3", "u3", "One moment.");
        store.mark_row_heard("r3");
        assert_eq!(
            store.last_spoken().as_deref(),
            Some("The fleet lead says the release ships Friday.")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
