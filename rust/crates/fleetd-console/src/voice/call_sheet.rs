//! One JSON file per call lives under `<state_root>/voice-calls/<start>.json` (mode `0600`,
//! newest 3 kept: only those are read), atomically replaced at every step so a console restart mid-call loses nothing.
//! Code — not the small model's memory — owns:
//! - every sentence the owner spoke and every row spoken back (marked `heard` / `unheard` on cut-in);
//! - an item for each ask (`out | told | failed | changed`), so that its answer is waited for, also after a restart;
//! - cut-in turn IDs so further rows of an interrupted answer stop emitting immediately.

use super::call_record::{
    list_call_files, now_epoch_ms, prune_old_call_files, read_call_file, CallItem, CallRecord, CallTurn, CutReceipt, HeardState, ItemState,
    Line, OpenQuestion, SentOrder, TurnSource,
};
use super::heard::{is_hold_phrase, takes_it_back, CallKey};
use super::text::{clip_text, is_repeatable_phrase, normalize_sentence, single_line};
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::fs::{create_private_dirs, replace_atomic, LockGuard, ReplaceOptions};
use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LockResult, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Newest call sheet files retained under `<state_root>/voice-calls/`: more than are read, so that a call closed and
/// opened again a few times over is still whole when the lead is told of it, and one he speaks of weeks later is still there.
const MAX_CALL_FILES: usize = 200;
/// How long one console waits for the other to let go of the sheets.
const FILES_WAIT: Duration = Duration::from_secs(2);
/// A call opened again this soon after another is the same call to him: a dead spot, a tap.
const SAME_CALL_MS: u64 = 60_000;

/// Active call resume window across console restarts (30 minutes).
pub(crate) const RESUME_IDLE_MS: u64 = 30 * 60 * 1000;
/// Verbatim recent turns passed to the model (Contract §0a & §0e: last 20 turns word for word).
pub(crate) const PROMPT_VERBATIM_TURNS: usize = 20;
/// So many of the oldest rows leave the model's text at once.
const VERBATIM_STEP: usize = 12;
/// What `add_item` answers is the item's number plus this for every call before: no call has so many items.
const CALL_STEP: usize = 100_000;
const NO_ITEM: usize = usize::MAX / 2;
/// Maximum length of a clipped item result kept on the call sheet.
const MAX_RESULT_CHARS: usize = 240;
pub(crate) const CARD_YES_WINDOW_MS: u64 = 20_000;

#[derive(Clone, Debug)]
pub(crate) struct CardRead {
    pub id: String,
    pub rev: i64,
    pub at_ms: u64,
    /// The call it was read on: a yes of another call or of the page never rules it.
    pub call: CallKey,
}

#[derive(Clone, Debug)]
struct StagedCardRead {
    id: String,
    rev: i64,
    call: CallKey,
    prompt: String,
}

#[derive(Clone, Debug)]
struct AwaitingCardRead {
    id: String,
    rev: i64,
    call: CallKey,
    row_id: String,
}

/// The sheet as its users hold it.
pub(crate) struct Sheet(Mutex<CallSheetStore>);

pub(crate) struct Held<'a> {
    call: MutexGuard<'a, CallSheetStore>,
    _files: Option<LockGuard>,
}

impl Sheet {
    pub(crate) fn new(call: CallSheetStore) -> Self {
        Self(Mutex::new(call))
    }

    /// As [`Mutex::lock`]; a poisoned one is taken as it is.
    pub(crate) fn lock(&self) -> LockResult<Held<'_>> {
        let mut call = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // A lock that cannot be had keeps nobody from speaking.
        let files = LockGuard::exclusive_until(&call.dir.with_extension("lock"), Instant::now() + FILES_WAIT, Duration::from_millis(1)).ok();
        call.catch_up();
        Ok(Held { call, _files: files })
    }
}

impl Deref for Held<'_> {
    type Target = CallSheetStore;
    fn deref(&self) -> &CallSheetStore {
        &self.call
    }
}

impl DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut CallSheetStore {
        &mut self.call
    }
}

fn stamp_of(path: &Path) -> Option<FileStamp> {
    std::fs::symlink_metadata(path).ok().map(|meta| FileStamp::from_meta(&meta))
}

/// In-memory manager backed by `<state_root>/voice-calls/<start>.json`.
pub(crate) struct CallSheetStore {
    /// The file of the open call as this process last read or wrote it.
    seen: Cell<Option<FileStamp>>,
    /// Invalidate pending notices even if he reconnects to the same agent.
    pub(super) line_epoch: u64,
    dir: PathBuf,
    current: Option<CallRecord>,
    cut_turns: HashSet<String>,
    /// Sources on the shared sheet that hung up before the last one. None is the page.
    closed_sources: HashSet<Option<String>>,
    /// Room row IDs posted and watched by THIS process (never double-watched by `resume_open_questions`).
    asked_here: HashSet<String>,
    /// The rows of his that came by a phone call and wait for their place on the sheet ([`CallRecord::by_call`]).
    coming: std::collections::HashMap<String, String>,
    /// The browser calls his rows came with and wait for their place on the sheet ([`CallRecord::names`]).
    coming_names: std::collections::HashMap<String, String>,
    /// The browser calls on this sheet that have not hung up, each with when it was first known.
    pub(super) open: std::collections::HashMap<CallKey, u64>,
    /// How many calls this process has closed before the open one.
    calls_before: usize,
    /// The commands she ran for each of his newest turns, by its row, with the start of what each printed. Not on the sheet:
    /// after a restart she looks again.
    ran: VecDeque<(String, Vec<(String, String)>)>,
    /// When he last said something to her that she answers with silence ("hold on"): the page hears nothing of it.
    said_ms: Option<u64>,
    /// The card read aloud that a plain yes of his may still rule.
    card_read: Option<CardRead>,
    card_read_staged: Option<StagedCardRead>,
    /// The exact read spoken as a row, waiting for the phone's heard receipt of that row before it may arm a yes.
    card_read_awaiting: Option<AwaitingCardRead>,
    rules: Rules,
}

/// The text the model is told ([`crate::voice::rules`]), read when a call begins and the same to its end.
#[derive(Default)]
struct Rules {
    file: Option<PathBuf>,
    text: Option<Arc<str>>,
    why: Option<String>,
}

impl CallSheetStore {
    pub(crate) fn open(state_root: &Path) -> Self {
        let dir = state_root.join("voice-calls");
        let now_ms = now_epoch_ms();
        let mut store = Self {
            seen: Cell::new(None),
            dir,
            current: None,
            cut_turns: HashSet::new(),
            closed_sources: HashSet::new(),
            line_epoch: 0,
            asked_here: HashSet::new(),
            coming: Default::default(),
            coming_names: Default::default(),
            open: Default::default(),
            calls_before: 0,
            ran: VecDeque::new(),
            said_ms: None,
            card_read: None,
            card_read_staged: None,
            card_read_awaiting: None,
            rules: Rules::default(),
        };
        store.restore_recent(now_ms);
        store
    }

    pub(crate) fn rules_from(&mut self, file: PathBuf) {
        self.rules.file = Some(file);
        self.read_rules();
    }

    pub(crate) fn rules(&self) -> Arc<str> {
        self.rules.text.clone().unwrap_or_else(|| crate::voice::rules::SHIPPED.into())
    }

    /// A call begins. Why the file does not count is logged once, not at each call.
    fn read_rules(&mut self) {
        let Some(file) = &self.rules.file else { return };
        let (text, why) = crate::voice::rules::read(file);
        if let Some(why) = why.as_ref().filter(|why| self.rules.why.as_ref() != Some(*why)) {
            eprintln!("fleetd-console: {why}");
        }
        (self.rules.text, self.rules.why) = (Some(text), why);
    }

    pub(crate) fn asked_here_snapshot(&self) -> HashSet<String> {
        self.asked_here.clone()
    }

    /// Read the open call again from disk, as the server before this one left it, keeping what only this process knows.
    pub(crate) fn reload(&mut self) {
        self.current = None;
        self.card_read = None;
        self.card_read_staged = None;
        self.card_read_awaiting = None;
        self.restore_recent(now_epoch_ms());
    }

    /// Read the open call again when its file is not the one this process left.
    fn catch_up(&mut self) {
        let Some(rec) = &self.current else { return };
        let path = self.dir.join(format!("{}.json", rec.id));
        let Some(stamp) = stamp_of(&path).filter(|stamp| self.seen.get() != Some(*stamp)) else { return };
        if let Some(theirs) = read_call_file(&path) {
            self.line_epoch += u64::from(theirs.line != rec.line);
            self.current = Some(theirs);
            self.seen.set(Some(stamp));
        }
    }

    fn restore_recent(&mut self, now_ms: u64) {
        let files = list_call_files(&self.dir);
        if let Some(newest) = files.first() {
            self.seen.set(stamp_of(newest));
            if let Some(mut rec) = read_call_file(newest) {
                // The server stopped before these were posted: nothing is on its way.
                rec.recent_orders.retain(|o| o.row_id.is_some());
                if now_ms.saturating_sub(rec.updated_ms) <= RESUME_IDLE_MS {
                    self.current = Some(rec);
                }
            }
        }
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
            self.open.clear();
            self.cut_turns.clear();
            self.card_read = None;
        self.card_read_staged = None;
        self.card_read_awaiting = None;
            self.save();
            prune_old_call_files(&self.dir, MAX_CALL_FILES);
            self.read_rules();
        }
        self.current.as_mut().expect("active call record")
    }

    /// A call that ended less than [`SAME_CALL_MS`] ago, and was not yet told to the lead, is still this conversation.
    fn just_ended(&self) -> bool {
        self.current.as_ref().is_some_and(|rec| {
            rec.ended && now_epoch_ms().saturating_sub(rec.updated_ms) < SAME_CALL_MS && !told_marker(&self.dir, &rec.id).exists()
        })
    }

    /// Whether his next word goes on with the talk that stands here; of a new one she is told the page as it stands now.
    pub(crate) fn before_he_speaks(&mut self) -> bool {
        let goes_on = self.is_open() || self.just_ended();
        if !goes_on {
            self.read_rules();
        }
        goes_on
    }

    /// He speaks again in such a call: it goes on. What was still to be heard when he hung up counts as unheard.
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
        // He dialled again: for him a new call.
        self.read_rules();
    }

    /// The call whose answers may still be his to hear: also one he hung up longer ago than it takes to begin a new one.
    fn to_hear(&self) -> Option<&CallRecord> {
        self.current.as_ref().filter(|rec| now_epoch_ms().saturating_sub(rec.updated_ms) <= RESUME_IDLE_MS)
    }

    /// What he hung up on, as long as he has said nothing since (a "hold on" aside): what is read to him when he asks.
    pub(crate) fn unheard_answer(&self) -> String {
        let Some(rec) = self.to_hear() else { return String::new() };
        let since = rec.turns.iter().rev().take_while(|t| t.role != "user" || t.not_to_her() || is_hold_phrase(&t.text));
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
            self.line_epoch += 1;
            rec.line = None;
            self.card_read = None;
        self.card_read_staged = None;
        self.card_read_awaiting = None;
            rec.updated_ms = now_epoch_ms();
            self.save();
        }
    }

    /// The agent the words of his row `row_id`, which came by `via`, go straight to.
    pub(crate) fn line(&self, row_id: &str, via: TurnSource) -> Option<&Line> {
        let line = self.current.as_ref().filter(|_| self.is_open())?.line.as_ref()?;
        (line.via == via && line.window.as_ref() == self.window_of(row_id)).then_some(line)
    }

    /// The agent he rang from its own chat in `window`, as long as nothing he said in that call stands here or went out.
    pub(crate) fn rang(&self, window: Option<&str>) -> Option<Line> {
        let rec = self.current.as_ref()?;
        let line = rec.line.clone().filter(|line| line.since_ms > 0 && line.window.as_deref() == window)?;
        let said = rec.turns.iter().any(|t| t.role == "user" && !t.not_to_her() && t.at_ms >= line.since_ms) || rec.items.iter().any(|i| i.when_ms >= line.since_ms);
        (!said).then_some(line)
    }

    /// None: he is back with the voice. A call that is over holds no line.
    pub(crate) fn set_line(&mut self, line: Option<Line>) {
        if let Some(rec) = self.current.as_mut().filter(|rec| !rec.ended && rec.line != line) {
            self.line_epoch += 1;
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
        let call = self.coming_names.remove(row_id);
        self.closed_sources.remove(&window);
        let rec = self.ensure_active(false);
        rec.by_call.extend(window.map(|window| (row_id.to_owned(), window)));
        rec.names.extend(call.map(|call| (row_id.to_owned(), call)));
        // Words found not to be for her were, after all.
        rec.quiet_turns.retain(|id| row_id.is_empty() || id != row_id);
        // His words stand once.
        rec.turns.retain(|t| t.role != "user" || row_id.is_empty() || t.row_id != row_id);
        rec.turns.push(CallTurn {
            role: "user".to_owned(),
            row_id: row_id.to_owned(),
            turn_id: row_id.to_owned(),
            text: text.to_owned(),
            at_ms: now_ms,
            heard: HeardState::Heard,
            cut: None,
            hung_up: false,
            via,
            answers: String::new(),
            looked: false,
        });
        rec.updated_ms = now_ms;
        self.save();
        // His next whole sentence ends the wait for a yes on the card last read aloud.
        self.clear_card_read();
    }

    /// The card `id` at `rev` was read aloud to him on `call` just now and its own kinds leave a plain yes to rule it.
    pub(crate) fn mark_card_read(&mut self, id: &str, rev: i64, call: &CallKey) {
        self.card_read = Some(CardRead { id: id.to_owned(), rev, at_ms: now_epoch_ms(), call: call.clone() });
    }

    /// The card read aloud that a plain yes of his on `call` may still rule: fresh, and read on this call.
    pub(crate) fn card_read(&self, call: &CallKey) -> Option<&CardRead> {
        let read = self.card_read.as_ref()?;
        (now_epoch_ms().saturating_sub(read.at_ms) <= CARD_YES_WINDOW_MS && read.call.covers(call)).then_some(read)
    }

    /// No card waits for a yes any more: it was ruled, or his next whole sentence was not one.
    pub(crate) fn clear_card_read(&mut self) {
        self.card_read = None;
        self.card_read_staged = None;
        self.card_read_awaiting = None;
    }

    pub(crate) fn stage_card_read(&mut self, id: &str, rev: i64, call: &CallKey, prompt: &str) {
        self.card_read_staged = Some(StagedCardRead { id: id.to_owned(), rev, call: call.clone(), prompt: prompt.to_owned() });
    }

    /// The exact words the program will speak for the card staged on `call`, when one waits: what arms his yes.
    pub(crate) fn staged_card_prompt(&self, call: &CallKey) -> Option<String> {
        let staged = self.card_read_staged.as_ref()?;
        (staged.call == *call).then(|| staged.prompt.clone())
    }

    /// The staged card, once the program's own exact `prompt` for it has been said whole on this same call; her talk of
    /// the card, another card's words, a read cut short, or another call's row is none — and stays staged for the read.
    pub(crate) fn take_card_read_staged(&mut self, call: &CallKey, spoken: &str) -> Option<CardRead> {
        let staged = self.card_read_staged.as_ref()?;
        if staged.call != *call || staged.prompt != spoken.trim() {
            return None;
        }
        let staged = self.card_read_staged.take().expect("the staged read checked above");
        Some(CardRead { id: staged.id, rev: staged.rev, at_ms: now_epoch_ms(), call: staged.call })
    }

    pub(crate) fn await_card_read_heard(&mut self, id: &str, rev: i64, call: &CallKey, row_id: &str) {
        self.card_read_awaiting = Some(AwaitingCardRead { id: id.to_owned(), rev, call: call.clone(), row_id: row_id.to_owned() });
    }

    fn heard_card_row(&mut self, row_id: &str, call: &CallKey) {
        let Some(awaiting) = self.card_read_awaiting.take() else {
            return;
        };
        if awaiting.row_id == row_id && awaiting.call == *call {
            self.mark_card_read(&awaiting.id, awaiting.rev, &awaiting.call);
        } else {
            self.card_read_awaiting = Some(awaiting);
        }
    }

    /// A card read last turn that she never said aloud is no yes's to rule: his next turn begins with none staged.
    pub(crate) fn drop_card_read_staged(&mut self) {
        self.card_read_staged = None;
        self.card_read_awaiting = None;
    }

    /// The row `row_id` of his came with the Call window `window`.
    pub(crate) fn came_by_call(&mut self, row_id: &str, window: &str) {
        self.coming.insert(row_id.to_owned(), window.to_owned());
    }

    /// The Call window his row `row_id` came with.
    pub(crate) fn window_of(&self, row_id: &str) -> Option<&String> {
        self.coming.get(row_id).or_else(|| self.current.as_ref()?.by_call.get(row_id))
    }

    /// The browser call his row `row_id` came with, by the page's own name.
    pub(crate) fn call_name_of(&self, row_id: &str) -> Option<&String> {
        self.coming_names.get(row_id).or_else(|| self.current.as_ref()?.names.get(row_id))
    }

    /// The row `row_id` of his came with the browser call `name` (the page's own name for it).
    pub(crate) fn came_by_name(&mut self, row_id: &str, name: &str) {
        if !name.is_empty() {
            self.coming_names.insert(row_id.to_owned(), name.to_owned());
        }
    }

    pub(crate) fn note_call_name(&mut self, window: Option<&str>, name: &str) {
        if name.is_empty() {
            return;
        }
        self.go_on();
        let rec = self.ensure_active(false);
        rec.latest_calls.insert(window.unwrap_or_default().to_owned(), name.to_owned());
        self.open.entry(CallKey::new(window, name)).or_insert_with(now_epoch_ms);
        self.save();
    }

    /// He is on the line in exactly one call: which, since when, and when he last said something. With two nobody can say which of
    /// them should hear a thing.
    pub(crate) fn only_call(&self) -> Option<(CallKey, u64, u64)> {
        let (call, since) = self.open.iter().next().filter(|_| self.open.len() == 1 && self.is_open())?;
        let said = self.current.as_ref()?.turns.iter().rfind(|t| t.role == "user").map_or(0, |t| t.at_ms);
        Some((call.clone(), *since, said))
    }

    /// Whether the message of the row `row_id` was told on this sheet.
    pub(crate) fn has_told(&self, row_id: &str) -> bool {
        self.current.iter().flat_map(|rec| &rec.turns).any(|t| t.answers.split(' ').any(|of| of == row_id))
    }
    /// Whether a question of this sheet went out as the row `row_id`: its answers are read to him by who waits for them.
    pub(crate) fn asked_as(&self, row_id: &str) -> bool {
        self.current.iter().flat_map(|rec| &rec.items).any(|item| item.row_id.as_deref() == Some(row_id))
    }

    /// Whether `name` is the latest browser call known in `window` on the open sheet.
    pub(crate) fn is_latest_call(&self, window: Option<&str>, name: &str) -> bool {
        self.is_open()
            && self
                .current
                .as_ref()
                .and_then(|rec| rec.latest_calls.get(window.unwrap_or_default()))
                .is_some_and(|latest| latest == name)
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
            cut: None,
            hung_up: false,
            via: TurnSource::Page,
            answers: String::new(),
            looked: false,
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

    pub(crate) fn mark_row_heard(&mut self, row_id: &str, call: &CallKey) {
        let (found, changed) = {
            let Some(rec) = self.current.as_mut() else {
                return;
            };
            let mut changed = false;
            let mut found = false;
            for turn in rec.turns.iter_mut().rev() {
                if turn.row_id == row_id {
                    found = true;
                    if turn.heard != HeardState::Heard {
                        turn.heard = HeardState::Heard;
                        changed = true;
                    }
                    break;
                }
            }
            if changed {
                rec.updated_ms = now_epoch_ms();
            }
            (found, changed)
        };
        if changed {
            self.save();
        }
        if found {
            self.heard_card_row(row_id, call);
        }
    }

    pub(crate) fn mark_cut_in(&mut self, turn_id: &str, cut_row_id: Option<&str>, mut receipt: Option<CutReceipt>) {
        let cut_rid = cut_row_id.filter(|s| !s.is_empty());
        if self.card_read_awaiting.as_ref().is_some_and(|a| Some(a.row_id.as_str()) == cut_rid) {
            self.card_read_awaiting = None;
        }
        let Some(rec) = self.current.as_mut() else {
            if !turn_id.is_empty() {
                self.cut_turns.insert(turn_id.to_owned());
            }
            return;
        };
        // If turn_id was omitted (e.g. row without data-reply), derive it from the cut row itself.
        let row = cut_rid.and_then(|id| rec.turns.iter().rposition(|t| t.role == "assistant" && t.row_id == id));
        let mut effective_turn = turn_id;
        if let Some(i) = row {
            let target = &rec.turns[i];
            if !turn_id.is_empty() && turn_id != target.turn_id {
                return;
            }
            effective_turn = &target.turn_id;
        }
        let effective_turn = effective_turn.to_owned();
        if !effective_turn.is_empty() {
            self.cut_turns.insert(effective_turn.clone());
        }
        let mut changed = false;
        let mut past_cut = cut_rid.is_none();
        for (index, turn) in rec.turns.iter_mut().enumerate() {
            if turn.role != "assistant" {
                continue;
            }
            let exact_row = row == Some(index);
            if exact_row {
                past_cut = true;
            }
            let same_turn = !effective_turn.is_empty() && turn.turn_id == effective_turn;
            if (exact_row || (same_turn && past_cut)) && turn.heard != HeardState::Heard {
                // Never infer words from the clock or lend this prefix to a later row.
                if exact_row {
                    if let Some(cut) = receipt.take().filter(|cut| single_line(&turn.text).starts_with(&cut.heard)
                        && turn.cut.as_ref().is_none_or(|old| cut.heard.len() > old.heard.len())) {
                        turn.cut = Some(cut);
                    }
                }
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
        turn_id: &str,
        row_id: Option<String>,
    ) -> usize {
        let now_ms = now_epoch_ms();
        let num = {
            // About a line of the call he has just closed, it stands on that sheet.
            let of_it = self.just_ended() && self.current.as_ref().is_some_and(|rec| rec.turns.iter().any(|t| t.row_id == turn_id));
            let rec = if of_it { self.own_sheet() } else { self.ensure_active(false) };
            let num = rec.next_item;
            rec.next_item += 1;
            rec.items.push(CallItem {
                num,
                about: clip_text(about, 140),
                what: clip_text(what, 120),
                when_ms: now_ms,
                state: ItemState::Out,
                result: None,
                source: String::new(),
                turn_id: turn_id.to_owned(),
                row_id: row_id.clone(),
            });
            rec.updated_ms = now_ms;
            num
        };
        // Before the sheet is saved, so that a concurrent `resume_open_questions` that reads it knows this one as asked here.
        self.asked_here.extend(row_id.filter(|id| !id.is_empty()));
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
    /// for their answers.
    pub(crate) fn open_questions(&self) -> Vec<OpenQuestion> {
        let now_ms = now_epoch_ms();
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
                    let line_seat = item.what.strip_prefix("on the line with ").map(str::to_owned);
                    let call = rec.names.get(&item.turn_id).cloned().unwrap_or_default();
                    open.push(OpenQuestion { item: base + item.num, line_seat, row_id, about: item.about, window, call });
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

    /// "Never mind": the newest question that is out is dropped, so that its late answer is not told.
    pub(crate) fn close_out_for_change(&mut self, utterance: &str) -> Option<usize> {
        let rec = self.current.as_mut().filter(|_| takes_it_back(utterance))?;
        let item = rec.items.iter_mut().rev().find(|i| i.state == ItemState::Out)?;
        (item.state, item.result) = (ItemState::Changed, Some("changed by him".to_owned()));
        let num = item.num;
        self.touch();
        Some(num + self.calls_before * CALL_STEP)
    }

    /// The words that changed this item were not said to her: it is still out.
    pub(crate) fn reopen_item(&mut self, item: usize) {
        if let Some(item) = self.item_mut(item).filter(|i| i.state == ItemState::Changed) {
            (item.state, item.result) = (ItemState::Out, None);
            self.touch();
        }
    }

    /// The same of the question that went out as this row: he could not be rid of it, so its answer is still read to him.
    pub(crate) fn reopen_row(&mut self, row_id: &str) {
        let num = self.current.as_ref().and_then(|rec| rec.items.iter().find(|i| i.row_id.as_deref() == Some(row_id))).map(|i| i.num);
        num.into_iter().for_each(|num| self.reopen_item(num + self.calls_before * CALL_STEP));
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

    /// Whether the last order to the same agent was the same one, within `window_ms`, and nobody has answered it yet. Only the last
    /// counts: in "start, stop, start" the third is no repeat. `key`: the agent, "|" and his words.
    fn has_recent_order(&self, key: &str, window_ms: u64) -> bool {
        let of = |key: &str| key.split('|').next().map(str::to_owned);
        let last = self.current.as_ref().and_then(|rec| rec.recent_orders.iter().rfind(|o| of(&o.norm) == of(key)));
        last.is_some_and(|o| o.norm == key && now_epoch_ms().saturating_sub(o.when_ms) <= window_ms)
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

    /// Whom a question of his is out with; None: he waits for no answer.
    pub(crate) fn waits_on(&mut self, item: usize) -> Option<String> {
        self.item_mut(item)?.what.strip_prefix("asked ").map(str::to_owned)
    }

    /// She ran a command for his turn `row_id`: it was no remark that nobody took up.
    pub(crate) fn mark_looked(&mut self, row_id: &str) {
        if let Some(turn) = self.current.iter_mut().flat_map(|rec| &mut rec.turns).find(|t| t.role == "user" && t.row_id == row_id) {
            turn.looked = true;
            self.save();
        }
    }

    fn touch(&mut self) {
        if let Some(rec) = self.current.as_mut() {
            rec.updated_ms = now_epoch_ms();
        }
        self.save();
    }

    /// What she ran for his turn `row_id`.
    pub(crate) fn note_runs(&mut self, row_id: &str, runs: Vec<(String, String)>) {
        self.ran.push_back((row_id.to_owned(), runs));
        if self.ran.len() > PROMPT_VERBATIM_TURNS {
            self.ran.pop_front();
        }
    }

    pub(crate) fn runs(&self) -> impl Iterator<Item = &Vec<(String, String)>> {
        self.ran.iter().map(|(_, runs)| runs)
    }

    pub(crate) fn runs_of(&self, row_id: &str) -> &[(String, String)] {
        self.ran.iter().rfind(|(row, _)| row == row_id).map_or(&[], |(_, runs)| runs)
    }

    /// Last `PROMPT_VERBATIM_TURNS` (20) turns of the active call, word for word (Contract §0a & §0e), each with its text as the
    /// model is told it, without `exclude_row_id` (the current turn, that goes in the final user message).
    pub(crate) fn recent_turns(&self, exclude_row_id: Option<&str>) -> Vec<(&CallTurn, String)> {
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
                let text = if let (HeardState::Unheard, Some(cut)) = (&t.heard, &t.cut) {
                    format!("{} [cut off; he heard only: {:?}]", t.text, cut.heard)
                } else if t.hung_up && t.heard == HeardState::Unheard {
                    format!("{} [he hung up before he heard this]", t.text)
                } else if t.role == "assistant" && t.heard == HeardState::Unheard {
                    format!("{} [cut off before you heard the rest]", t.text)
                } else {
                    t.text.clone()
                };
                (*t, text)
            })
            .collect()
    }

    /// What he said before the turn `turn_id`, newest first, word for word.
    pub(crate) fn he_said_before(&self, turn_id: &str, via: TurnSource) -> Vec<String> {
        let turns = self.current.as_ref().map(|c| c.turns.as_slice()).unwrap_or_default();
        turns.iter().rev().filter(|t| t.role == "user" && !t.not_to_her() && t.via == via && t.row_id != turn_id).take(6).map(|t| t.text.clone()).collect()
    }

    /// What he said last before the turn `turn_id`, and what went out for it. Words that only lean on others (`leans`) and sent nothing are passed over.
    pub(crate) fn last_wish(&self, turn_id: &str, leans: impl Fn(&str) -> bool) -> Option<(String, Vec<CallItem>)> {
        let rec = self.current.as_ref()?;
        let went = |turn: &CallTurn| rec.items.iter().filter(|item| item.turn_id == turn.row_id).cloned().collect::<Vec<_>>();
        let his = || rec.turns.iter().rev().filter(|t| t.role == "user" && !t.not_to_her() && t.row_id != turn_id);
        let wish = his().find(|t| !leans(&t.text) || !went(t).is_empty()).or_else(|| his().next())?;
        Some((wish.text.clone(), went(wish)))
    }

    /// The last answer that was spoken to him, all its rows: what "that" means when he says it next. What he cut off is not in it.
    pub(crate) fn last_spoken(&self) -> Option<String> {
        let mut said = self
            .current
            .as_ref()?
            .turns
            .iter()
            .rev()
            .filter_map(|t| {
                let text = t.spoken()?;
                let norm = normalize_sentence(text);
                (!norm.is_empty() && !is_repeatable_phrase(&norm)).then_some((&t.turn_id, text))
            });
        let (turn, last) = said.next()?;
        let mut rows = vec![last];
        // An answer that came back (look-up, lead) is one row and names no turn.
        if !turn.is_empty() {
            rows.extend(said.take_while(|(id, _)| *id == turn).map(|(_, text)| text));
        }
        rows.reverse();
        Some(rows.join(" "))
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
        } else if self.current.as_ref().is_some_and(|open| open.id == rec.id) {
            self.seen.set(stamp_of(&path));
        }
    }
}

fn told_marker(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.told"))
}

fn is_over(rec: &CallRecord, now_ms: u64, quiet_ms: u64) -> bool {
    now_ms.saturating_sub(rec.updated_ms) >= if rec.ended { SAME_CALL_MS } else { quiet_ms }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn two_consoles_on_one_sheet_keep_what_each_wrote() {
        let root = temp_root("handover");
        let old = Sheet::new(CallSheetStore::open(&root));
        old.lock().unwrap().note_call_name(None, "c1");
        let new = Sheet::new(CallSheetStore::open(&root));
        old.lock().unwrap().add_item("the tea", "on the line with worker-one", "u1", Some("row1".into()));
        new.lock().unwrap().note_call_name(None, "c2");
        let out: Vec<String> = CallSheetStore::open(&root).open_questions().into_iter().map(|q| q.row_id).collect();
        assert_eq!(out, ["row1"]);
        assert!(!old.lock().unwrap().is_latest_call(None, "c1"));
        let _ = std::fs::remove_dir_all(root);
    }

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
    fn call_sheet_persists_mode_0600_survives_restart_and_prunes_the_oldest() {
        let root = temp_root("persist");
        let n1 = {
            let mut store = CallSheetStore::open(&root);
            store.record_owner_turn("u1", "How many things landed in the last hour?", TurnSource::Page);
            let n1 = store.add_item("landings last hour", "looked landed all", "u1", None);
            store.record_front_row("a1", "u1", "Let me check the landings.");
            store.mark_row_heard("a1", &CallKey::default());
            store.finish_item(n1, ItemState::Back, Some("51 landed (fleet 38)"), "lands");
            store.record_front_row("a2", "u1", "Fifty-one things landed in the last hour.");
            store.finish_item(n1, ItemState::Told, Some("51 landed (fleet 38)"), "lands");

            let files = list_call_files(&root.join("voice-calls"));
            assert_eq!(files.len(), 1);
            let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "call sheet must be mode 0600");
            n1
        };

        // Simulate console restart: reopening restores turns and items intact.
        let mut reopened = CallSheetStore::open(&root);
        assert_eq!(reopened.item_mut(n1).unwrap().result.as_deref(), Some("51 landed (fleet 38)"));
        let hist = reopened.recent_turns(None);
        assert_eq!(hist.len(), 3, "{hist:?}");
        // Of more calls than are kept the newest stay, and one that is kept for the tests; one in which nothing was said leaves none.
        let first = list_call_files(&root.join("voice-calls")).remove(0);
        std::fs::create_dir(first.with_extension("review")).unwrap();
        for _ in 0..MAX_CALL_FILES + 2 {
            reopened.ensure_active(true);
            reopened.record_owner_turn("u", "Hello.", TurnSource::Page);
        }
        assert_eq!((list_call_files(&root.join("voice-calls")).len(), first.exists()), (MAX_CALL_FILES + 1, true));
        std::fs::remove_dir(first.with_extension("review")).unwrap();
        reopened.end_call();
        reopened.ensure_active(false);
        reopened.end_call();
        assert_eq!(list_call_files(&root.join("voice-calls")).len(), MAX_CALL_FILES - 1, "the two that are read stay");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_answer_of_the_last_call_changes_no_item_of_this_one() {
        let root = temp_root("two-calls");
        let mut store = CallSheetStore::open(&root);
        let old = store.add_item("release date", "asked the lead", "u1", Some("row1".into()));
        store.end_call();
        let new = store.add_item("lander", "asked the seats expert", "u2", Some("row2".into()));
        assert_eq!(store.close_out_for_change("Never mind."), Some(new), "only the newest");
        assert!(store.is_item_changed(new) && !store.is_item_changed(old), "the old answer is still told");
        store.finish_item(old, ItemState::Back, Some("Friday"), "lead");
        assert_eq!(store.item_mut(new).unwrap().result.as_deref(), Some("changed by him"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_card_read_waits_for_a_yes_on_the_same_call_alone() {
        let root = temp_root("card-yes");
        let mut store = CallSheetStore::open(&root);
        let call = CallKey::new(Some("win-1"), "call-1");
        let other = CallKey::new(Some("win-1"), "call-2");
        let typed = CallKey::default();
        assert!(store.card_read(&call).is_none(), "nothing read, nothing waits");
        store.mark_card_read("decide:aaaa1111", 3, &call);
        let read = store.card_read(&call).expect("fresh, on the call it was read on");
        assert_eq!((read.id.as_str(), read.rev), ("decide:aaaa1111", 3));
        // Another call of the same window, and the page's typed words, never rule it.
        assert!(store.card_read(&other).is_none());
        assert!(store.card_read(&typed).is_none());
        // His next whole sentence ends the wait, yes or not.
        store.record_owner_turn("u1", "Tell the lead the release waits.", TurnSource::Phone);
        assert!(store.card_read(&call).is_none());
        // An ended call, and a console that starts anew, forget it too.
        store.mark_card_read("decide:aaaa1111", 3, &call);
        store.end_call();
        assert!(store.card_read(&call).is_none());
        store.mark_card_read("decide:aaaa1111", 3, &call);
        store.reload();
        assert!(store.card_read(&call).is_none());
        // Past its window it rules nothing.
        store.mark_card_read("decide:aaaa1111", 3, &call);
        if let Some(read) = store.card_read.take() {
            store.card_read = Some(CardRead { at_ms: now_epoch_ms().saturating_sub(CARD_YES_WINDOW_MS + 1), ..read });
        }
        assert!(store.card_read(&call).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_staged_card_arms_only_on_the_programs_own_exact_words() {
        let root = temp_root("card-yes-staged");
        let mut store = CallSheetStore::open(&root);
        let call = CallKey::new(Some("win-1"), "call-1");
        let other = CallKey::new(Some("win-1"), "call-2");
        let prompt = "Card decide:bbbb2222, revision 3: \"Move the north gate?\". A plain yes sets set chat.room_move to true. Say yes to rule it, or anything else to leave it.";
        store.stage_card_read("decide:bbbb2222", 3, &call, prompt);
        assert_eq!(store.staged_card_prompt(&call).as_deref(), Some(prompt));
        assert!(store.staged_card_prompt(&other).is_none(), "another call has no read staged");
        assert!(store.card_read(&call).is_none(), "staged is not yet a read he heard");
        // Her talk of the card, a generic row, another card's words, and a read cut short: none arms it.
        for spoken in [
            "The north gate card asks about moving the route.",
            "Card decide:aaaa1111, revision 3: \"Move the shed route?\". A plain yes sets set chat.room_move to true. Say yes to rule it, or anything else to leave it.",
            &prompt[..prompt.len() - 10],
        ] {
            assert!(store.take_card_read_staged(&call, spoken).is_none(), "{spoken}");
            assert!(store.card_read(&call).is_none(), "{spoken}");
        }
        assert!(store.take_card_read_staged(&other, prompt).is_none(), "another call's row arms nothing");
        // The program's own exact words, whole, on this call: spoken as a row, it waits for the phone's heard receipt.
        let read = store.take_card_read_staged(&call, prompt).expect("the exact prompt arms the read");
        assert_eq!((read.id.as_str(), read.rev), ("decide:bbbb2222", 3));
        assert!(store.take_card_read_staged(&call, prompt).is_none(), "the read is spent once spoken");
        store.record_front_row("row-prompt", "t1", prompt);
        store.record_front_row("row-other", "t1", "Something else she said.");
        store.await_card_read_heard(&read.id, read.rev, &read.call, "row-prompt");
        assert!(store.card_read(&call).is_none(), "written is not heard");
        // Another row's heard receipt arms nothing: only the read's own row does.
        store.mark_row_heard("row-other", &call);
        assert!(store.card_read(&call).is_none(), "only the read's own row arms it");
        // A receipt of another call, or of this call's name in another window, is stale: it arms nothing.
        store.mark_row_heard("row-prompt", &other);
        store.mark_row_heard("row-prompt", &CallKey::new(Some("win-2"), "call-1"));
        assert!(store.card_read(&call).is_none(), "a receipt of another call or window arms nothing");
        // A cut of the read's own row discards it: what was not heard to the end arms no yes.
        store.mark_cut_in("t1", Some("row-prompt"), None);
        store.mark_row_heard("row-prompt", &call);
        assert!(store.card_read(&call).is_none(), "a cut read arms nothing");
        // Heard whole on its own row, on this call: it arms, once.
        store.await_card_read_heard(&read.id, read.rev, &read.call, "row-prompt");
        store.mark_row_heard("row-prompt", &call);
        assert!(store.card_read(&call).is_some(), "the heard receipt of the exact row arms it");
        store.clear_card_read();
        assert!(store.card_read(&call).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: the console starts anew while the lead still thinks, and nobody waits for his answer any more
    #[test]
    fn the_questions_still_out_are_known_after_a_start() {
        let root = temp_root("open");
        let mut store = CallSheetStore::open(&root);
        store.add_item("release date", "asked the lead", "u1", Some("row1".into()));
        let told = store.add_item("lander", "asked the lead", "u2", Some("row3".into()));
        store.finish_item(told, ItemState::Told, Some("done"), "lead");
        let mut store = CallSheetStore::open(&root);
        let open = store.open_questions();
        assert_eq!(open.iter().map(|q| (q.row_id.as_str(), q.about.as_str())).collect::<Vec<_>>(), [("row1", "release date")]);
        store.finish_item(open[0].item, ItemState::Back, Some("Friday"), "lead");
        store.end_call();
        assert_eq!(CallSheetStore::open(&root).open_questions().len(), 0, "an answered one is not asked for again");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: the server stops between keeping an order and posting it; he says it again and hears "on its way"
    #[test]
    fn an_order_that_was_never_posted_is_not_on_its_way_after_a_start() {
        let root = temp_root("order-start");
        let mut store = CallSheetStore::open(&root);
        let (hold, stop) = ("lead|tell the lead to hold the release", "lead|tell the lead to stop the release");
        assert!(store.reserve_order(hold, 60_000));
        assert!(!store.reserve_order(hold, 60_000), "the same words twice at once");
        let mut store = CallSheetStore::open(&root);
        assert!(store.reserve_order(hold, 60_000), "nothing was posted, so nothing is on its way");
        assert!(store.reserve_order(stop, 60_000));
        assert!(!store.has_recent_order(hold, 60_000));
        // An order to somebody else between them makes none of the two another.
        assert!(store.reserve_order("gate|open it", 60_000) && !store.reserve_order(stop, 60_000));
        assert!(store.reserve_order(hold, 60_000));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: the call hangs up on the owner while the answer he asked for is on its way
    #[test]
    fn an_answer_on_its_way_holds_the_call_for_half_an_hour_and_no_longer() {
        let root = temp_root("quiet");
        let mut store = CallSheetStore::open(&root);
        let asked = store.add_item("release date", "asked the lead", "u1", Some("row1".into()));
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
        store.mark_row_heard("heard", &CallKey::default());
        store.record_front_row("cut", "u2", "The one he talked over.");
        store.mark_cut_in("u2", Some("cut"), None);
        store.record_front_row("dropped", "u3", "The one the line took.");
        store.end_call();
        store.record_front_row("late", "u3", "The one that came after.");
        assert_eq!(store.untold_rows(), ["dropped", "late"]);
        store.go_on();
        assert_eq!(store.untold_rows(), ["dropped", "late"]);
        store.mark_cut_in("u3", Some("dropped"), None);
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
    fn the_talk_marks_what_he_cut_off_and_keeps_its_start_for_many_rows() {
        let root = temp_root("cutin");
        let mut store = CallSheetStore::open(&root);
        store.record_owner_turn("u1", "Check lands", TurnSource::Page);
        store.record_front_row("r1", "u1", "First sentence.");
        store.mark_row_heard("r1", &CallKey::default());
        store.record_front_row("r2", "u1", "Second sentence cut short.");
        store.mark_cut_in("u1", Some("r2"), None);
        assert!(store.is_cut_in("u1"));
        let msgs = store.recent_turns(None);
        assert!(
            msgs.iter().any(|(_, t)| t.contains("Second sentence cut short.") && t.contains("[cut off")),
            "{msgs:?}"
        );
        // A long call: the text begins with the same row for twelve rows on end, and never holds more than forty.
        let mut starts: Vec<String> = Vec::new();
        for n in 0..90 {
            store.record_front_row(&format!("long{n}"), "u9", &format!("Row {n} of a long call."));
            let msgs = store.recent_turns(None);
            assert!(msgs.len() <= PROMPT_VERBATIM_TURNS * 2, "{}", msgs.len());
            starts.push(msgs[0].1.clone());
        }
        starts.dedup();
        assert!(starts.len() <= 6, "the start moved {} times in 90 rows", starts.len());
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: filler like "One moment." replaces the substantive last answer as what "that" means
    #[test]
    fn last_spoken_skips_repeatable_filler_phrases() {
        let root = temp_root("last-spoken-filler");
        let mut store = CallSheetStore::open(&root);
        store.record_front_row("r0", "u0", "One moment.");
        store.mark_row_heard("r0", &CallKey::default());
        assert_eq!(store.last_spoken(), None, "filler-only call must not become \"that\"");

        store.record_front_row("r1", "u1", "The fleet lead says the release ships Friday.");
        store.mark_row_heard("r1", &CallKey::default());
        store.record_front_row("r3", "u3", "One moment.");
        store.mark_row_heard("r3", &CallKey::default());
        assert_eq!(
            store.last_spoken().as_deref(),
            Some("The fleet lead says the release ships Friday.")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
