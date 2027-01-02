//! What the console holds of the voice: its state, its workers, and the doors the chat page calls.

use super::after_call::{tell_lead_after_call, AFTER_CALL_EVERY};
use super::answers::{tell_direct_messages, HeldOwnerState};
use super::call_record::{CutReceipt, TurnSource};
use super::call_sheet::{CallSheetStore, Sheet};
use super::heard::{ask_whole, is_cut_sentence, is_halt, is_hold_phrase, CallKey, Heard, HisTurn, CUT_SENTENCE_WAIT, Overheards, PendingCuts, TurnAtWork};
use super::his_words::code_answers;
use super::line::{begin_with, line_of, line_word, rang_and_hung_up, LineWord};
use super::names::{agent_by_name, receivers, HeldNames, Named};
use super::one_loop;
use super::restart::{look_after_restart, resume_open_questions, ResumePaths, RESTART_LOOK_EVERY, RESTART_LOOK_FOR};
use super::room_watch::WATCH_STEP;
use super::say::{append_front_say_id, call_mark};
use super::settings::{no_longer_heeded, FrontConfig};
use super::stream::{llm_request_target, LlmGate};
use super::text::normalize_sentence;
use super::tone::Tone;
use super::turn::{run_talk_turn, Turn};
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_chat::store::{ChatStore, PostGate};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Hard cap on concurrent voice-front worker threads so a burst cannot exhaust threads.
/// Each question that is out holds one until its lead has had voice_front_wait_s to say more.
pub(super) const MAX_ACTIVE_WORKERS: usize = 48;

/// How long a warm-up may take. Nobody waits for it, so the ask's own limit (`console.voice_front_timeout_s`) is not its.
const WARM_TIMEOUT: Duration = Duration::from_secs(15);

/// Whether the Call window of this id still stands: the gate every row of its turns asks. Bound by the console that keeps the
/// windows ([`VoiceFront::bind_calls`]); without it none stands.
pub(crate) type CallGates = Arc<dyn Fn(&str) -> PostGate + Send + Sync>;

/// It asks at each use, so what is taken up before the windows are bound stands as soon as they are.
pub(super) fn gate_of(calls: &Arc<OnceLock<CallGates>>, window: Option<&String>) -> Option<PostGate> {
    window.map(|id| {
        let (calls, id) = (Arc::clone(calls), id.clone());
        PostGate::new(move || calls.get().is_some_and(|gate| gate(&id).open()))
    })
}

/// Runs a command's words within that time; None: no answer.
pub type CommandReader = Arc<dyn Fn(&[&str], Duration) -> Option<String> + Send + Sync>;
/// The agents as the Agents page's held read draws them, and that read's age in seconds; None inside when it holds none.
type AgentsReader = Arc<dyn Fn() -> Option<(Vec<crate::pages_people_trace::Seen>, u64)> + Send + Sync>;

/// The card the voice reads aloud, as the program reads it from the stored card: the revision he heard, the words she
/// says — the title, the context, the choices — the exact line the program itself speaks for the read, and the option a
/// plain yes picks, when the card's own kinds leave it to one (`None`: his press alone, and a spoken yes rules nothing).
#[derive(Clone, Debug)]
pub struct VoiceCard {
    pub rev: i64,
    pub text: String,
    pub prompt: String,
    pub yes: Option<String>,
}

pub trait VoiceCards: Send + Sync {
    /// The card `id` whole, at the revision it reads now; Err: why it is no card a plain yes may rule.
    fn read(&self, id: &str) -> Result<VoiceCard, String>;
    /// His plain yes on the card read at `rev`, ruled `by voice, call <call>`; what he hears.
    fn rule(&self, id: &str, rev: i64, call: &str) -> Result<String, String>;
}

/// What the voice has from the console and the server that made it.
#[derive(Clone, Default)]
pub struct VoiceLookups {
    pub(crate) agents: Option<AgentsReader>,
    /// Runs the commands of the model; None runs them on this machine.
    pub commands: Option<CommandReader>,
    /// The decision cards a plain yes on a call may rule; None: no card is read for one or ruled by one.
    pub cards: Option<Arc<dyn VoiceCards>>,
    /// Whether the server this one replaces still answers him.
    pub replaced_alive: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// Shared runtime state passed into each background voice-front turn worker.
#[derive(Clone)]
pub(super) struct FrontRuntime {
    pub(super) call: Arc<Sheet>,
    pub(super) gate: Arc<LlmGate>,
    pub(super) turn_seq: Arc<AtomicU64>,
    pub(super) pending_cut: PendingCuts,
    /// By the page's word: the calls he speaks in, or when he ended.
    pub(super) speaking: Arc<Mutex<HashMap<CallKey, Option<Instant>>>>,
    pub(super) overheard: Overheards,
    pub(super) cut_seq: Arc<AtomicU64>,
    pub(super) early: Arc<one_loop::Early>,
    pub(super) held_for_owner: HeldOwnerState,
    pub(super) lookups: VoiceLookups,
    /// Who has not answered him, told in one sentence.
    pub(super) silent: Arc<Mutex<Vec<String>>>,
    pub(super) active: Arc<AtomicUsize>,
    /// [`VoiceFront::turns_at_work`].
    pub(super) turns: Arc<AtomicUsize>,
    pub(super) names: Arc<HeldNames>,
    pub(super) closing: Arc<AtomicBool>,
    pub(super) calls: Arc<OnceLock<CallGates>>,
}

/// Owned paths and worker tracking for the console's fast voice front agent.
pub(crate) struct VoiceFront {
    chat_dir: PathBuf,
    state_root: PathBuf,
    settings_root: PathBuf,
    active: Arc<AtomicUsize>,
    /// The turns of his at work now, without the threads that wait for an answer of others.
    turns: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
    warming: Arc<AtomicUsize>,
    call: Arc<Sheet>,
    gate: Arc<LlmGate>,
    turn_seq: Arc<AtomicU64>,
    pending_cut: PendingCuts,
    speaking: Arc<Mutex<HashMap<CallKey, Option<Instant>>>>,
    overheard: Overheards,
    cut_seq: Arc<AtomicU64>,
    early: Arc<one_loop::Early>,
    held_for_owner: HeldOwnerState,
    resumed_open: Arc<AtomicBool>,
    resumed_ids: Arc<Mutex<HashSet<String>>>,
    /// He has spoken to this server: what he said before has had its turn.
    spoken_to: Arc<AtomicBool>,
    lookups: OnceLock<VoiceLookups>,
    silent: Arc<Mutex<Vec<String>>>,
    names: Arc<HeldNames>,
    calls: Arc<OnceLock<CallGates>>,
    /// The Call window whose call was begun in an agent's own chat, and that agent; taken when the call opens.
    begins_with: Mutex<Option<(String, String)>>,
    wait_s_override: Arc<Mutex<Option<f64>>>,
    #[cfg(test)]
    last_turn: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for VoiceFront {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        self.early.give_up(|_, _| true);
        self.pending_cut.iter().for_each(|(_, cv)| cv.notify_all());
        self.held_for_owner.1.notify_all();
        self.stop_overheard();
    }
}

pub(super) struct WorkerGuard(pub(super) Arc<AtomicUsize>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl VoiceFront {
    pub(crate) fn new(
        chat_dir: PathBuf,
        state_root: PathBuf,
        settings_root: PathBuf,
        wait_s_override: Arc<Mutex<Option<f64>>>,
    ) -> Self {
        let mut call = CallSheetStore::open(&state_root);
        call.rules_from(settings_root.join(crate::voice::rules::FILE));
        Self {
            chat_dir,
            state_root,
            settings_root,
            active: Arc::new(AtomicUsize::new(0)),
            turns: Arc::default(),
            closing: Arc::new(AtomicBool::new(false)),
            warming: Arc::new(AtomicUsize::new(0)),
            call: Arc::new(Sheet::new(call)),
            gate: Arc::new(LlmGate::new()),
            turn_seq: Arc::new(AtomicU64::new(0)),
            pending_cut: Arc::default(),
            speaking: Arc::default(),
            overheard: Arc::default(),
            cut_seq: Arc::new(AtomicU64::new(0)),
            early: Arc::default(),
            held_for_owner: Arc::new((Mutex::new((false, Vec::new())), Condvar::new())),
            resumed_open: Arc::new(AtomicBool::new(false)),
            resumed_ids: Arc::new(Mutex::new(HashSet::new())),
            spoken_to: Arc::new(AtomicBool::new(false)),
            lookups: OnceLock::new(),
            silent: Arc::default(),
            names: Arc::default(),
            calls: Arc::default(),
            begins_with: Mutex::new(None),
            wait_s_override,
            #[cfg(test)]
            last_turn: Mutex::new(None),
        }
    }

    /// Item (7) on the first call-open or turn (see `resume_open_questions`).
    fn resume_open_questions_once(&self, owner_name: &str, cfg: &FrontConfig) {
        resume_open_questions(&self.resume_paths(), &self.runtime(), owner_name, cfg);
    }

    /// What the one look after a start needs to wake the open questions, owned so that a thread can hold it.
    fn resume_paths(&self) -> ResumePaths {
        ResumePaths {
            resumed: Arc::clone(&self.resumed_open),
            resumed_ids: Arc::clone(&self.resumed_ids),
            chat_dir: self.chat_dir.clone(),
            state_root: self.state_root.clone(),
            settings_root: self.settings_root.clone(),
        }
    }

    /// Send the page and the talk, without his words, on a thread of its own when he begins to speak: the model's server then has it
    /// read before his question comes, and his turn finds the projects' names read. One at a time; a failure costs him nothing but
    /// the time it would have saved.
    pub(crate) fn warm(&self, cfg: FrontConfig) {
        self.resume_open_questions_once("", &cfg);
        if self.warming.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let guard = WorkerGuard(Arc::clone(&self.warming));
        let (rt, store) = (self.runtime(), self.store());
        let spawned = std::thread::Builder::new().name("voice-front-warm".into()).spawn(move || {
            let _guard = guard;
            fleetd_infra::dutyio::fold("voice-front", || {
                let projects = one_loop::names(&rt.names.get(&store, &cfg.lead), &rt.lookups);
                // His own asks go first: a warm-up waits for the first sentence of an answer, then takes a free place or none.
                let Some(_permit) = rt.gate.acquire_behind(WARM_TIMEOUT) else { return };
                let body = {
                    // Nothing of it opens the sheet: the call goes on, or a new one begins, with his first word.
                    let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
                    let talk = one_loop::messages(&cfg, &projects, &call, None);
                    one_loop::body(&cfg, if call.before_he_speaks() { &talk } else { &talk[..1] }, true)
                };
                let (endpoint, headers) = llm_request_target(&cfg);
                if let Err(e) = fleetd_infra::http::post_reply(&endpoint, &body.to_string(), &headers, WARM_TIMEOUT) {
                    eprintln!("fleetd-console: voice-front not warmed: {e}");
                }
            });
        });
        if let Err(e) = spawned {
            eprintln!("fleetd-console: voice-front warm-up did not start: {e}");
        }
    }

    /// He begins to speak, or ends: what waits to be sent waits for his words. The page names no call as he ends.
    pub(crate) fn he_speaks(&self, window: Option<&str>, call: &str, begins: bool) {
        let of = CallKey::new(window, call);
        {
            let mut speaking = self.speaking.lock().unwrap_or_else(|e| e.into_inner());
            if begins {
                speaking.insert(of, None);
            } else {
                speaking.iter_mut().filter(|(key, ended)| of.covers(key) && ended.is_none()).for_each(|(_, ended)| *ended = Some(Instant::now()));
            }
        }
        self.pending_cut[window.map_or(TurnSource::Page, |_| TurnSource::Phone) as usize].1.notify_all();
    }

    /// He is silent with these words, and may go on: the model is asked what his turn would ask, and the turn takes the ask if it
    /// comes with the same words. Nothing is written, run or said of it. No words: he goes on.
    pub(crate) fn try_ahead(&self, window: Option<&str>, call: &str, no: u64, words: &str, cfg: &FrontConfig) {
        let of = CallKey::new(window, call);
        let store = self.store().with_gate(self.call_gate(window.map(str::to_owned).as_ref()));
        let rt = self.runtime();
        let via = window.map_or(TurnSource::Page, |_| TurnSource::Phone);
        let heard = Some(Heard::new(String::new(), || {}, || {}));
        let his = HisTurn { ask_id: String::new(), via, heard, call: of.clone() };
        // What the code answers alone, or passes straight on, asks no model.
        let asks = !words.is_empty() && !is_cut_sentence(words) && !is_hold_phrase(words) && !is_halt(words) && Tone::asked_for(words).is_none()
            && line_of(&rt, &his).is_none() && !code_answers(words, &receivers(&store, &rt.names.get(&store, &cfg.lead)));
        rt.early.hold(&of, no, words, || asks.then(|| one_loop::FirstAsk::begin(&Turn { store: &store, owner_name: "", cfg, rt: &rt, his: &his, words, started: Instant::now() })));
    }

    /// Of the asks begun at a try: begun, taken, given up.
    pub(crate) fn tries(&self) -> [usize; 3] {
        [0, 1, 2].map(|n| self.early.tries[n].load(Ordering::SeqCst))
    }

    /// Whether his words up to a pause can be answered as they stand, by one word of the quick model; None: it did not say.
    pub(crate) fn whole(&self, words: &str, cfg: &FrontConfig) -> Option<bool> {
        // "Get me X" and "go to X" with an agent's name are whole by themselves; the quick model often says they are not.
        let name = match line_word(words, &[]) {
            Some((LineWord::Get { name, .. }, before, after)) if before.is_empty() && after.is_empty() => Some(name),
            _ => normalize_sentence(words).strip_prefix("go to ").map(str::to_owned),
        };
        let agent = |name: String| matches!(agent_by_name(&self.store(), cfg, &name), Named::Agent { .. });
        if name.is_some_and(agent) {
            return Some(true);
        }
        if words.is_empty() || !self.call.lock().unwrap_or_else(|e| e.into_inner()).is_open() {
            return None;
        }
        ask_whole(&self.gate, words, cfg)
    }

    /// Returns once the last turn is over.
    #[cfg(test)]
    pub(crate) fn settled(&self) {
        if let Some(turn) = self.last_turn.lock().unwrap().take() { turn.join().unwrap(); }
    }

    pub(crate) fn bind_calls(&self, calls: CallGates) {
        let _ = self.calls.set(calls);
    }

    /// The gate of the call that holds the window `window`.
    pub(crate) fn call_gate(&self, window: Option<&String>) -> Option<PostGate> {
        gate_of(&self.calls, window)
    }

    /// Bound by the server that answers him, never by a page made only to read or to check.
    pub(crate) fn bind_lookups(&self, lookups: VoiceLookups) {
        if crate::bound_once(&self.lookups, lookups, "what the voice reads") {
            for key in no_longer_heeded(&ChatSettings::new(&self.settings_root)) {
                eprintln!("fleetd-console: {key} is set, and nothing heeds it: the voice is one loop now");
            }
            self.look_for_unanswered();
            self.look_for_calls_over();
        }
    }

    /// As long as this server lives: what agents write to her is told in the call that is open, and what of a call that is over went to nobody goes to the lead, also of one that ended while no
    /// server ran.
    fn look_for_calls_over(&self) {
        let (at, rt) = (self.resume_paths(), self.runtime());
        let spawned = std::thread::Builder::new().name("voice-front-after".into()).spawn(move || {
            let mut telling = None;
            while !rt.closing.load(Ordering::SeqCst) {
                std::thread::sleep(AFTER_CALL_EVERY);
                fleetd_infra::dutyio::fold("voice-front", || {
                    let store = ChatStore::new(&at.chat_dir, &at.state_root).with_settings_root(&at.settings_root);
                    let cfg = FrontConfig::read(&ChatSettings::new(&at.settings_root));
                    tell_direct_messages(&store, &cfg, &rt, &mut telling);
                    tell_lead_after_call(&store, &cfg, &rt.call, &rt.calls);
                });
            }
        });
        if let Err(e) = spawned {
            eprintln!("fleetd-console: voice-front does not tell the lead of calls that are over: {e}");
        }
    }

    /// After a start: take up any open questions on disk immediately, and if a sentence of his stands unanswered speak
    /// the restart notice right after the replaced front exits (when handover identifies it, bounded by `answer_takes`),
    /// or after `answer_takes` when no prior process is named so a concurrent server can finish draining.
    fn look_for_unanswered(&self) {
        let cfg = self.config();
        if !cfg.enabled() {
            return;
        }
        let answer_takes = CUT_SENTENCE_WAIT + fleetd_infra::time::safe_duration_secs(2.0 * cfg.timeout_s + 2.0);
        let store = self.store();
        let (rt, spoken_to, at) = (self.runtime(), Arc::clone(&self.spoken_to), self.resume_paths());
        let replaced_alive = self.lookups.get().and_then(|l| l.replaced_alive.clone());
        let spawned = std::thread::Builder::new().name("voice-front-start".into()).spawn(move || {
            fleetd_infra::dutyio::fold("voice-front", || resume_open_questions(&at, &rt, "", &cfg));
            let started = Instant::now();
            if let Some(alive) = replaced_alive {
                while alive() && started.elapsed() < answer_takes {
                    std::thread::sleep(WATCH_STEP * 2);
                    if rt.closing.load(Ordering::SeqCst) || spoken_to.load(Ordering::SeqCst) {
                        return;
                    }
                }
                if !alive() {
                    if !rt.closing.load(Ordering::SeqCst) && !spoken_to.load(Ordering::SeqCst) {
                        let _ = fleetd_infra::dutyio::fold("voice-front", || {
                            look_after_restart(&store, &cfg, &rt, &at, 0.0)
                        });
                    }
                    return;
                }
            }
            let mut look_at = answer_takes;
            while look_at <= RESTART_LOOK_FOR {
                while started.elapsed() < look_at {
                    std::thread::sleep(WATCH_STEP * 4);
                    if rt.closing.load(Ordering::SeqCst) || spoken_to.load(Ordering::SeqCst) {
                        return;
                    }
                }
                if fleetd_infra::dutyio::fold("voice-front", || look_after_restart(&store, &cfg, &rt, &at, answer_takes.as_secs_f64())) {
                    return;
                }
                look_at += RESTART_LOOK_EVERY;
            }
        });
        if let Err(e) = spawned {
            eprintln!("fleetd-console: voice-front does not look for an unanswered sentence: {e}");
        }
    }

    fn runtime(&self) -> FrontRuntime {
        FrontRuntime {
            call: Arc::clone(&self.call),
            gate: Arc::clone(&self.gate),
            turn_seq: Arc::clone(&self.turn_seq),
            pending_cut: Arc::clone(&self.pending_cut),
            speaking: Arc::clone(&self.speaking),
            overheard: Arc::clone(&self.overheard),
            early: Arc::clone(&self.early),
            cut_seq: Arc::clone(&self.cut_seq),
            held_for_owner: Arc::clone(&self.held_for_owner),
            lookups: self.lookups.get().cloned().unwrap_or_default(),
            silent: Arc::clone(&self.silent),
            active: Arc::clone(&self.active),
            turns: Arc::clone(&self.turns),
            names: Arc::clone(&self.names),
            closing: Arc::clone(&self.closing),
            calls: Arc::clone(&self.calls),
        }
    }

    /// Current config read from `settings.json`.
    pub(crate) fn config(&self) -> FrontConfig {
        let settings = ChatSettings::new(&self.settings_root);
        let mut cfg = FrontConfig::read(&settings);
        cfg.tone = Tone::kept(&self.state_root).unwrap_or(cfg.tone);
        if let Some(wait_s) = *self.wait_s_override.lock().unwrap_or_else(|e| e.into_inner()) {
            cfg.wait_s = wait_s.clamp(5.0, 3600.0);
        }
        cfg
    }

    /// None ends the approval itself; Some ends a call within it (legacy clients omit the name).
    pub(crate) fn on_call_close(&self, window: Option<&str>, call: Option<&str>) {
        let end = CallKey::new(window, call.unwrap_or_default());
        let mut calls = self.overheard.lock().unwrap_or_else(|e| e.into_inner());
        const RECENT_ENDS: usize = 256;
        let expired = call.is_none() || calls.ended.iter().any(|(key, expired)| *expired && key == &end);
        calls.ended.retain(|(key, _)| key != &end);
        calls.ended.push_front((end.clone(), expired));
        calls.ended.truncate(RECENT_ENDS);
        let gone = calls.waiting.extract_if(|of, _| end.covers(of)).collect::<Vec<_>>();
        drop(calls);
        drop(gone);
        self.early.give_up(|of, _| end.covers(of));
        // Half a sentence of this call is no beginning of the next one's. Its turn wakes and keeps the words, and the lead is told
        // of them with the rest of the call.
        self.speaking.lock().unwrap_or_else(|e| e.into_inner()).retain(|of, _| !end.covers(of));
        self.call.lock().unwrap_or_else(|e| e.into_inner()).open.retain(|of, _| !end.covers(of));
        let (mut halves, mut goes_out) = (Vec::new(), false);
        for (via, (cuts, cv)) in [TurnSource::Page, TurnSource::Phone].into_iter().zip(self.pending_cut.iter()) {
            let mut cuts = cuts.lock().unwrap_or_else(|e| e.into_inner());
            // A whole order that only waited for more goes out now: he has hung up on it.
            halves.extend(cuts.extract_if(|of, cut| end.covers(of) && { let goes = cut.goes_out(); goes_out |= goes; !goes }).map(|(_, cut)| cut).filter(|cut| !cut.joined).map(|cut| (via, cut)));
            cv.notify_all();
        }
        let rang = self.call.lock().unwrap_or_else(|e| e.into_inner()).rang(window).filter(|_| !goes_out);
        if let Some(line) = rang {
            let store = self.store().with_gate(self.call_gate(line.window.as_ref()));
            if rang_and_hung_up(&store, &self.config(), &line, &halves.iter().map(|(_, cut)| cut.text.clone()).collect::<Vec<_>>()) {
                halves.clear();
            }
        }
        let mut c = self.call.lock().unwrap_or_else(|e| e.into_inner());
        for (via, cut) in halves {
            c.record_owner_turn(&cut.row, &cut.text, via);
        }
        c.close_source(window);
    }

    /// Stop only the correction window: a model still judging late words must finish.
    pub(crate) fn stop_overheard(&self) {
        let mut calls = self.overheard.lock().unwrap_or_else(|e| e.into_inner());
        calls.stopped = true;
        let gone = std::mem::take(&mut calls.waiting);
        drop(calls);
        drop(gone);
    }

    /// A call begins: he speaks with the voice, also when the one before it broke off without a close. `call` is the
    /// browser call's own name for it; empty when the page did not say, and then nothing about the latest call changes.
    pub(crate) fn on_call_open(&self, window: Option<&str>, call: &str) {
        self.overheard.lock().unwrap_or_else(|e| e.into_inner()).ended.retain(|(end, expired)| {
            *expired || !end.name.is_empty() || end.window.as_deref() != window
        });
        {
            let mut call_sheet = self.call.lock().unwrap_or_else(|e| e.into_inner());
            call_sheet.open_source(window);
            call_sheet.note_call_name(window, call);
        }
        let begins = self.begins_with.lock().unwrap_or_else(|e| e.into_inner()).take_if(|(of, _)| Some(of.as_str()) == window);
        if let Some((window, seat)) = begins {
            let store = self.store().with_gate(self.call_gate(Some(&window)));
            begin_with(&store, &self.config(), &self.runtime(), CallKey::new(Some(&window), call), window, &seat);
        }
    }

    /// The call that begins now with the Call window `window` is with `seat`; None: with the voice.
    pub(crate) fn call_is_for(&self, window: &str, seat: Option<String>) {
        *self.begins_with.lock().unwrap_or_else(|e| e.into_inner()) = seat.map(|seat| (window.to_owned(), seat));
    }

    /// Why the file that would stand in for the shipped text does not count, as it lies there now.
    pub(crate) fn rules_why(&self) -> Option<String> {
        crate::voice::rules::read(&self.settings_root.join(crate::voice::rules::FILE)).1
    }

    /// The call has been quiet for a while: how many answers it still waits for.
    pub(crate) fn still_out(&self) -> usize {
        let c = self.call.lock().unwrap_or_else(|e| e.into_inner());
        c.out_at(crate::voice::call_record::now_epoch_ms())
    }

    /// How long ago he said something to her that has no answer ("hold on"), in ms.
    pub(crate) fn said_ago_ms(&self) -> Option<u64> {
        self.call.lock().unwrap_or_else(|e| e.into_inner()).said_ago_ms()
    }

    /// Turns of his that are not decided yet: whether the words were for her is still to come.
    pub(crate) fn turns_at_work(&self) -> usize {
        self.turns.load(Ordering::SeqCst)
    }

    pub(crate) fn untold_rows(&self) -> Vec<String> {
        self.call.lock().unwrap_or_else(|e| e.into_inner()).untold_rows()
    }

    pub(crate) fn on_row_heard(&self, row_id: &str, call: &str, window: Option<&str>) {
        let mut c = self.call.lock().unwrap_or_else(|e| e.into_inner());
        c.mark_row_heard(row_id, &CallKey::new(window, call));
    }

    /// Owner cut in during `turn_id` / `row_id`: stop emitting remaining rows of THAT answer
    /// and mark unheard rows in the call sheet (Contract §0a & §4).
    pub(crate) fn on_cut_in(&self, turn_id: &str, row_id: Option<&str>, receipt: Option<CutReceipt>) {
        let mut c = self.call.lock().unwrap_or_else(|e| e.into_inner());
        c.mark_cut_in(turn_id, row_id, receipt);
    }

    /// Spawn one non-blocking voice-front turn after the owner's DM row has been recorded.
    pub(crate) fn dispatch_turn(
        &self,
        owner_name: String,
        utterance: String,
        his: HisTurn,
        cfg: FrontConfig,
        window: Option<&String>,
    ) -> bool {
        let at_work = TurnAtWork::new(his.heard.clone(), &self.turns);
        let gate = self.call_gate(window);
        {
            let mut call_sheet = self.call.lock().unwrap_or_else(|e| e.into_inner());
            match window {
                Some(window) => call_sheet.came_by_call(&his.ask_id, window),
                None => call_sheet.came_by_name(&his.ask_id, &his.call.name),
            }
            call_sheet.note_call_name(window.map(String::as_str), &his.call.name);
        }
        self.spoken_to.store(true, Ordering::SeqCst);
        self.resume_open_questions_once(&owner_name, &cfg);
        let prev = self.active.fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_ACTIVE_WORKERS {
            self.active.fetch_sub(1, Ordering::SeqCst);
            let store = self.store().with_gate(gate);
            if let Err(e) = append_front_say_id(
                &store,
                &cfg.seat,
                "Too many voice requests are already in flight; please try again in a moment.",
                &call_mark(&self.runtime(), &his.call),
            ) {
                eprintln!("fleetd-console: voice-front overload notice failed: {e}");
            }
            return false;
        }
        let guard = WorkerGuard(Arc::clone(&self.active));
        let chat_dir = self.chat_dir.clone();
        let state_root = self.state_root.clone();
        let settings_root = self.settings_root.clone();
        let rt = self.runtime();
        let spawned = std::thread::Builder::new().name("voice-front".into()).spawn(move || {
            let _guard = guard;
            let _at_work = at_work;
            let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&settings_root).with_gate(gate);
            fleetd_infra::dutyio::fold("voice-front", || {
                run_talk_turn(&store, &owner_name, &utterance, &his, &cfg, &rt);
            });
        });
        let started = spawned.is_ok();
        #[cfg(test)]
        { *self.last_turn.lock().unwrap() = spawned.ok(); }
        started
    }

    fn store(&self) -> ChatStore {
        ChatStore::new(&self.chat_dir, &self.state_root).with_settings_root(&self.settings_root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::answers::release_held_answers;
    use crate::voice::call_record::Line;
    use crate::voice::heard::{let_wait, maybe_join_cut_sentence, says_it_was_for_her, Heard};
    use crate::voice::outgoing::Giving;
    use crate::voice::restart::RESTARTED_SENT_NOTICE;
    use crate::voice::say::append_front_reply_or_dm;
    use crate::voice::turn::Turn;
    use fleetd_chat::post::{dm as chat_dm, post as chat_post, PostOptions};
    use fleetd_chat::rows::read_checked_render;
    use fleetd_chat::store::dm_room;
    use serde_json::{json, Value};
    use std::path::Path;

    /// A call sheet, the way the server before this one left it on disk, and the folder it stands in.
    fn handover_fixture(label: &str) -> (PathBuf, ChatStore, FrontConfig, String) {
        let root = std::env::temp_dir().join(format!("voice-handover-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat = root.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        let seat = json!({"session": null, "sessions": [], "aliases": []});
        std::fs::write(chat.join(".roster.json"), json!({"lead-seat": seat}).to_string()).unwrap();
        std::fs::write(chat.join("alpha.jsonl"), "").unwrap();
        let settings = json!({
            "chat.owner_names": ["owner-fixture"],
            "console.voice_front_url": "http://127.0.0.1:9",
            "console.voice_front_model": "qwenlocal",
            "console.voice_front_room": "alpha",
            "console.voice_front_lead": "lead-seat",
        });
        std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
        let store = ChatStore::new(&chat, &root).with_settings_root(&root);
        let mut cfg = FrontConfig::read(&ChatSettings::new(&root));
        cfg.wait_s = 15.0;
        let (_, row) = chat_dm(&store, "voice-front", "owner-fixture", "Tell the lead to hold the release.", &PostOptions::default()).unwrap();
        (root, store, cfg, row.id.unwrap())
    }

    /// The newest sheet on disk, as the next server would read it.
    fn sheet_on_disk(root: &Path) -> Value {
        let mut files: Vec<PathBuf> = std::fs::read_dir(root.join("voice-calls")).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        serde_json::from_slice(&std::fs::read(files.last().expect("a sheet stands on disk")).unwrap()).unwrap()
    }

    /// The sheet on disk still holds the old server's turn and open item, and the restart line stands beside them.
    fn assert_old_servers_sheet_kept(root: &Path, turn: &str, order: Option<&str>) {
        let sheet = sheet_on_disk(root);
        let items = sheet["items"].as_array().unwrap();
        assert!(items.iter().any(|i| i["turn_id"] == json!(turn) && i["row_id"] == json!(order) && i["state"] == json!("out")), "the open item was erased: {sheet}");
        let turns = sheet["turns"].as_array().unwrap();
        assert!(turns.iter().any(|t| t["role"] == "user" && t["row_id"] == json!(turn)), "his turn was erased: {sheet}");
        assert!(turns.iter().any(|t| t["role"] == "assistant" && t["text"] == RESTARTED_SENT_NOTICE), "the notice has no row on the sheet: {sheet}");
    }

    // danger: lost-data: cutting a row erased the words already played, including across a restart.
    #[test]
    fn cut_receipt_keeps_only_the_played_prefix() {
        let (root, _, _, _) = handover_fixture("cut-prefix");
        let page = Arc::new(crate::ChatPage::new(&root.join("chat"), &root));
        let cut = |event: Value| assert_eq!(page.voice_call(event.as_object().unwrap(), None).0, 200);
        {
            let mut call = page.voice_front.call.lock().unwrap();
            call.record_front_row("a", "one", "Café   opens\nat noon.");
            call.record_front_row("b", "one", "Not on Sundays.");
            call.record_front_row("c", "two", "Another answer.");
        }
        cut(json!({"event":"cut", "turn_id":"one", "row_id":"a", "heard":"Café opens", "played_ms":123, "piece_ms":456}));
        cut(json!({"event":"cut", "turn_id":"one", "row_id":"c", "heard":"Another"}));
        cut(json!({"event":"cut", "row_id":"a", "heard":""}));
        let rows = &sheet_on_disk(&root)["turns"];
        assert_eq!(rows[0]["cut"], json!({"heard":"Café opens", "played_ms":123, "piece_ms":456}));
        assert_eq!(rows[0]["text"], "Café   opens\nat noon.");
        assert_eq!(rows[0]["heard"], "unheard");
        assert_eq!(rows[1]["heard"], "unheard");
        assert!(rows[1].get("cut").is_none());
        assert_eq!(rows[2]["heard"], "pending");
        let call = CallSheetStore::open(&root);
        assert!(call.recent_turns(None)[0].1.ends_with("[cut off; he heard only: \"Café opens\"]"));
        cut(json!({"event":"cut", "row_id":"c", "heard":"", "played_ms":999, "piece_ms":-1}));
        let rows = &sheet_on_disk(&root)["turns"];
        assert_eq!(rows[2]["cut"], json!({"heard":"", "played_ms":999}));
        let call = CallSheetStore::open(&root);
        assert_eq!(call.last_spoken().as_deref(), Some("Café opens"));
        for event in [
            json!({"event":"cut", "row_id":"d", "heard":"noon", "played_ms":234}),
            json!({"event":"cut", "row_id":"d", "heard":123}),
            json!({"event":"cut", "row_id":"d"}),
        ] {
            page.voice_front.call.lock().unwrap().record_front_row("d", "three", "123 at noon");
            cut(event);
            let sheet = sheet_on_disk(&root);
            let last = sheet["turns"].as_array().unwrap().last().unwrap();
            assert!(last.get("cut").is_none());
            assert_eq!(last["heard"], "unheard");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: losing the phone window erases a desktop correction and the beginning of an order.
    #[test]
    fn phone_window_end_preserves_desktop_words() {
        let (root, _, _, _) = handover_fixture("phone-overlap");
        let page = Arc::new(crate::ChatPage::new(&root.join("chat"), &root));
        page.bind_calls(Arc::new(|_: &str| fleetd_chat::store::PostGate::new(|| true)));
        let (store, cfg, rt) = (page.voice_front.store(), page.voice_front.config(), page.voice_front.runtime());
        let phone = json!({"seat":"voice-front", "text":"Tell the lead to", "heard":true, "call":"mobile"});
        assert_eq!(page.call_dm(phone.as_object().unwrap(), &"window-a".to_owned()).0, 200);
        let pending = |via: TurnSource| !rt.pending_cut[via as usize].0.lock().unwrap().is_empty();
        crate::testwait::until("phone half", || pending(TurnSource::Phone));
        let desktop = HisTurn { call: CallKey::new(None, "mobile"), ..Default::default() };
        std::thread::scope(|s| {
            let half = s.spawn(|| maybe_join_cut_sentence(&store, "Tell the lead to", &desktop, &cfg, &rt, Instant::now(), &mut None));
            crate::testwait::until("desktop half", || pending(TurnSource::Page));
            let quiet = |window: Option<&str>, name: &str| {
                let heard = Heard::new(name.into(), || panic!("kept"), || {});
                let digest = HisTurn { ask_id: format!("{window:?}-{name}"), call: CallKey::new(window, name), ..Default::default() };
                let_wait(&store, &cfg, &rt, &digest, &heard, "The cups are blue.".into());
            };
            let line = Line { seat: "lead".into(), label: "lead".into(), via: TurnSource::Page, window: None, since_ms: 0 };
            rt.call.lock().unwrap().record_owner_turn("desktop", "Please hold.", TurnSource::Page);
            rt.call.lock().unwrap().set_line(Some(line.clone()));
            quiet(None, "desk");
            quiet(Some("window-a"), "desk");
            quiet(Some("window-b"), "desk");
            page.call_over("window-a");
            page.voice_front.on_call_open(Some("window-b"), "");
            quiet(Some("window-a"), "late-phone");
            quiet(None, "late-desk");
            let waiting = rt.overheard.lock().unwrap().waiting.keys().cloned().collect::<HashSet<_>>();
            assert_eq!(waiting, HashSet::from([CallKey::new(None, "desk"), CallKey::new(None, "late-desk"), CallKey::new(Some("window-b"), "desk")]));
            assert_eq!(rt.call.lock().unwrap().line("desktop", TurnSource::Page), Some(&line));
            let whole = maybe_join_cut_sentence(&store, "merge the branch.", &desktop, &cfg, &rt, Instant::now(), &mut None);
            assert_eq!(half.join().unwrap(), None);
            assert_eq!((pending(TurnSource::Phone), whole), (false, Some("Tell the lead to merge the branch.".to_owned())));
        });
        page.voice_settled();
        page.voice_front.on_call_close(None, Some("mobile"));
        assert!(!rt.call.lock().unwrap().is_open(), "the last source still ends the shared sheet");
    }

    // danger: lost-data: closing a call in an approved phone window leaves the half for the next call to erase
    #[test]
    fn phone_half_is_released_by_the_call_close_inside_a_still_open_window() {
        let (root, _, _, _) = handover_fixture("phone-half-end");
        let page = std::sync::Arc::new(crate::ChatPage::new(&root.join("chat"), &root));
        page.bind_calls(std::sync::Arc::new(|_: &str| fleetd_chat::store::PostGate::new(|| true)));
        let first = "The green plates belong on the";
        let spoken = json!({"seat":"voice-front", "text":first, "heard":true, "call":"one"});
        assert_eq!(page.call_dm(spoken.as_object().unwrap(), &"phone-window".to_owned()).0, 200);
        let pending = || !page.voice_front.pending_cut[TurnSource::Phone as usize].0.lock().unwrap().is_empty();
        crate::testwait::until("the first phone sentence waits", pending);
        let end = json!({"seat":"voice-front", "event":"close", "call":"one"});
        assert_eq!(page.voice_call(end.as_object().unwrap(), Some("phone-window")).0, 200);
        let left = pending();
        if left { page.call_over("phone-window"); }
        page.voice_settled();
        assert!(!left, "End call left the first half waiting for the next call in the same phone window");
        assert!(std::fs::read_to_string(root.join(".state/owner-words.jsonl")).unwrap().contains(first));

        // Words found not to be for her go by themselves after their time, and at once when the call or the server ends.
        let (store, cfg, rt) = (page.voice_front.store(), page.voice_front.config(), page.voice_front.runtime());
        let gone = Arc::new(AtomicUsize::new(0));
        let overheard = |call: &str| {
            let told = Arc::clone(&gone);
            let heard = Heard::new("none".into(), || panic!("kept"), move || { told.fetch_add(1, Ordering::SeqCst); });
            let digest = HisTurn { ask_id: call.to_owned(), call: CallKey::new(None, call), heard: Some(Arc::clone(&heard)), ..Default::default() };
            let_wait(&store, &cfg, &rt, &digest, &heard, "The blue cups stand in the kitchen.".into());
            drop(TurnAtWork::new(Some(heard), &Arc::default()));
        };
        page.voice_front.on_call_open(None, "");
        overheard("two");
        crate::testwait::until("their time is over", || gone.load(Ordering::SeqCst) == 1);
        overheard("three");
        page.voice_front.on_call_close(None, Some("three"));
        assert_eq!(gone.load(Ordering::SeqCst), 2);
        overheard("four");
        page.voice_stops();
        assert_eq!(gone.load(Ordering::SeqCst), 3);
        page.voice_front.on_call_open(None, "");
        overheard("five");
        assert_eq!(gone.load(Ordering::SeqCst), 4);
        for (said, hers) in [("No, I was talking to you.", true), ("Hey voice, I meant you!", true), ("Yes, you.", true), ("That was for you, voice.", true), ("You.", false), ("I was talking to you about the lander.", false), ("That was for him.", false)] {
            assert_eq!(says_it_was_for_her(said, "voice-front"), hers, "{said}");
        }
    }

    // danger: revert: the cards it rules carry settings reverts, so a yes heard wrong would set a key back
    #[test]
    fn a_plain_yes_on_the_call_rules_the_card_read_aloud_and_nothing_else() {
        use TurnSource::Phone;
        let (root, store, _, _) = handover_fixture("card-yes");
        // The switch on, as the owner's own page sets it.
        let mut settings: Value = serde_json::from_slice(&std::fs::read(root.join("settings.json")).unwrap()).unwrap();
        settings["console.voice_card_yes"] = json!(true);
        std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
        let mut cfg = FrontConfig::read(&ChatSettings::new(&root));
        (cfg.wait_s, cfg.timeout_s) = (0.2, 0.2);
        assert!(cfg.card_yes, "console.voice_card_yes reads on");
        let page = std::sync::Arc::new(crate::ChatPage::new(&root.join("chat"), &root));
        page.bind_calls(std::sync::Arc::new(|_: &str| fleetd_chat::store::PostGate::new(|| true)));
        // The cards the console keeps, bound as the server binds them.
        let ledger = root.join(fleetd_chat::owner_cards::DECISIONS_LEDGER);
        let file = |key: &str, title: &str| {
            let options = vec![
                json!({"key": "1", "label": "Yes, do it", "consequence": "it is done", "authorize": {"kind": "settings", "action": "revert", "key": key}}),
                json!({"key": "2", "label": "Leave it", "consequence": "nothing happens"}),
            ];
            fleetd_chat::owner_cards::Cards::new(ledger.clone(), fleetd_infra::ledger::Bounds::default())
                .file_decision(title, "Why now.", options, "lead-seat", Vec::new(), None, &serde_json::Map::new())
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let good = file("chat.room_move", "Move the shed route?");
        let kept = file("console.voice_card_yes", "Should a yes on the phone set the yes switch itself?");
        let other = file("chat.room_move", "Move the north gate?");
        let stale = file("chat.room_move", "Move the west gate?");
        let off = file("chat.room_move", "Move the east gate?");
        let armed = file("chat.room_move", "Move the quarry road?");
        let cards: Arc<dyn VoiceCards> = Arc::new(crate::decisions::DecisionStore::new(root.clone(), root.join("chat"), root.clone()));
        let mut lookups = VoiceLookups::default();
        lookups.cards = Some(Arc::clone(&cards));
        page.bind_voice_lookups(lookups);
        let rt = page.voice_front.runtime();
        let on_call = CallKey::new(Some("win-1"), "call-1");
        let other_call = CallKey::new(Some("win-1"), "call-2");
        let digest = |ask: &str, call: &CallKey| HisTurn { ask_id: ask.to_owned(), via: Phone, call: call.clone(), ..Default::default() };
        let lane = |part: &str| {
            read_checked_render(&store, &dm_room("voice-front"))
                .rows
                .iter()
                .filter_map(|r| r.get("text").and_then(Value::as_str))
                .any(|t| t.contains(part))
        };
        // The ledger is append-only: the last row of a card's id is the state it stands in.
        let verdict_of = |id: &str| -> Value {
            std::fs::read_to_string(&ledger)
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter(|r| r["id"] == json!(id))
                .next_back()
                .unwrap_or_default()
        };
        let yes = |ask: &str, call: &CallKey, cfg: &FrontConfig| run_talk_turn(&store, "owner-fixture", "yes", &digest(ask, call), cfg, &rt);
        rt.call.lock().unwrap().ensure_active(false);
        let read = cards.read(&armed).unwrap();
        let other_read = cards.read(&other).unwrap();
        let stage = |prompt: &str| rt.call.lock().unwrap().stage_card_read(&armed, read.rev, &on_call, prompt);
        assert!(rt.call.lock().unwrap().card_read(&on_call).is_none(), "not marked before she says it");
        let his = digest("s0", &on_call);
        stage(&read.prompt);
        for spoken in [
            "Let me look at that card for you.",
            "The quarry road card asks about moving the route.",
            &other_read.prompt,
            &read.prompt[..read.prompt.len() - 10],
        ] {
            assert!(crate::voice::say::say_front(&store, &cfg, &his, &rt, spoken));
            assert!(rt.call.lock().unwrap().card_read(&on_call).is_none(), "{spoken}");
        }
        yes("s1", &on_call, &cfg);
        assert!(verdict_of(&armed).get("verdict").is_none_or(Value::is_null), "a yes after talk and a cut read rules nothing");
        // The program's own exact read, written as a row on this call — but written is not heard: until the phone's
        // receipt for that row lands, his yes is only words.
        stage(&read.prompt);
        assert!(crate::voice::say::say_front(&store, &cfg, &his, &rt, &read.prompt));
        assert!(rt.call.lock().unwrap().card_read(&on_call).is_none(), "written is not heard");
        yes("s2", &on_call, &cfg);
        assert!(verdict_of(&armed).get("verdict").is_none_or(Value::is_null), "a yes before the read is heard rules nothing");
        // Heard to the end on its own row — the phone's receipt for it — arms it, and his next yes rules the card.
        stage(&read.prompt);
        assert!(crate::voice::say::say_front(&store, &cfg, &his, &rt, &read.prompt));
        let rid = rt.call.lock().unwrap().untold_rows().last().cloned().expect("the read's row waits to be heard");
        rt.call.lock().unwrap().mark_row_heard(&rid, &on_call);
        assert!(rt.call.lock().unwrap().card_read(&on_call).is_some(), "the heard receipt of the exact row arms it");
        yes("s3", &on_call, &cfg);
        let armed_ruled = verdict_of(&armed);
        assert_eq!(armed_ruled["verdict"]["door"], json!("by voice, call call-1"), "{armed_ruled}");
        assert!(lane("Set. The card keeps it; Settings can take it back."), "he hears what is true of the ruling");
        rt.call.lock().unwrap().clear_card_read();
        // The card read aloud on this call, his very next whole sentence a yes: it is set, by voice, with the call named.
        rt.call.lock().unwrap().mark_card_read(&good, 1, &on_call);
        yes("y1", &on_call, &cfg);
        let ruled = verdict_of(&good);
        assert_eq!(ruled["verdict"]["door"], json!("by voice, call call-1"), "{ruled}");
        assert_eq!(ruled["verdict"]["authorize"]["key"], json!("chat.room_move"), "{ruled}");
        assert!(lane("Set. The card keeps it; Settings can take it back."), "he hears what is true of the ruling");
        // A kept kind: this switch itself. The same yes is refused and the card stands open.
        rt.call.lock().unwrap().mark_card_read(&kept, 1, &on_call);
        yes("y2", &on_call, &cfg);
        assert!(lane("That card is yours to press, not to say yes to."), "the kept kind is his press alone");
        assert!(verdict_of(&kept).get("verdict").is_none_or(Value::is_null), "the kept card stands untouched");
        // A revision he did not hear: the card moved since the read, and nothing is set.
        rt.call.lock().unwrap().mark_card_read(&stale, 99, &on_call);
        yes("y3", &on_call, &cfg);
        assert!(lane("That card changed since I read it to you."), "a stale read rules nothing");
        assert!(verdict_of(&stale).get("verdict").is_none_or(Value::is_null));
        // Another call of the same window: its yes is not this card's.
        rt.call.lock().unwrap().mark_card_read(&other, 1, &on_call);
        yes("y4", &other_call, &cfg);
        assert!(verdict_of(&other).get("verdict").is_none_or(Value::is_null), "another call's yes rules nothing");
        // The switch off: the same yes is only words, and the card stands open.
        cfg.card_yes = false;
        rt.call.lock().unwrap().mark_card_read(&off, 1, &on_call);
        yes("y5", &on_call, &cfg);
        assert!(verdict_of(&off).get("verdict").is_none_or(Value::is_null), "with the switch off a yes is only words");
    }

    // danger: login: an order he speaks on the phone goes out as if he had typed it on the page
    #[test]
    fn an_order_by_phone_goes_out_by_phone_from_every_place_after_a_cut_sentence_and_after_a_restart() {
        use TurnSource::{Page, Phone};
        const HIM: &str = "owner-fixture";
        let (root, store, mut cfg, _) = handover_fixture("by-phone");
        (cfg.wait_s, cfg.timeout_s) = (0.2, 0.2);
        let digest = |ask: &str, via| HisTurn { ask_id: ask.to_owned(), via, ..Default::default() };
        let settings = store.settings();
        let last = |room: &str| read_checked_render(&store, room).rows.last().cloned().expect("a row went out");
        let went_out = |words: &str, origin: &str| {
            let row = last("alpha");
            let is = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            assert!(is("text").contains(words) && is("origin") == origin && is("from") == HIM, "{words} / {origin}: {row:?}");
            assert_eq!(fleetd_chat::needs_act::owner_rail(&row, &settings), origin == "web", "{row:?}");
        };
        // The two places that pass an order on.
        let page = crate::ChatPage::new(&root.join("chat"), &root);
        let rt = page.voice_front.runtime();
        let fallback = |rt: &FrontRuntime, ask: &str, via, words: &str| {
            Giving::of(&Turn { store: &store, owner_name: HIM, cfg: &cfg, rt, his: &digest(ask, via), words, started: Instant::now() }).without_the_model("voice line busy");
        };
        fallback(&rt, "a2", Phone, "Tell the lead to hold the release.");
        went_out("Tell the lead to hold the release.", "phone");
        let pass = |ask: &str, via, words: &str| {
            Giving::of(&Turn { store: &store, owner_name: HIM, cfg: &cfg, rt: &rt, his: &digest(ask, via), words, started: Instant::now() }).give("lead", "", false, &mut Vec::new())
        };
        // The same words of the page are another order: they go out too, as the page's. Said again within the minute they are not.
        assert!(pass("a3", Page, "Tell the lead to hold the release.").unwrap().starts_with("sent: "));
        went_out("Tell the lead to hold the release.", "web");
        assert!(pass("a3b", Page, "Tell the lead to hold the release.").unwrap().ends_with("has it already, since a moment ago."));
        assert!(pass("a4", Phone, "Tell the lead to check the disk.").is_ok());
        went_out("Tell the lead to check the disk.", "phone");
        // What the voice says of a question of his is its own row, and wakes nobody else he names in it.
        fallback(&rt, "a5", Phone, "Why did @orchard-claude leave the garden dry?");
        let row = last("alpha");
        assert!(row["text"].as_str().unwrap().contains("He said by phone: \"Why did orchard-claude leave the garden dry?\""), "{row:?}");
        assert_eq!((&row["origin"], &row["from"]), (&json!("voice-front"), &json!("voice-front")), "{row:?}");
        // The page's tone is not set by phone.
        run_talk_turn(&store, HIM, "Grinch on.", &digest("a6", Phone), &cfg, &rt);
        assert!(Tone::asked_for("Grinch on.").is_some() && Tone::kept(&root).is_none());
        for (heard, tone) in [("Grinchon.", Tone::Challenging), ("Grinch on the", Tone::Challenging), ("Grinch modon", Tone::Challenging), ("Grinch mode on, please.", Tone::Challenging), ("Grinchov", Tone::Plain), ("Turn the Grinch off.", Tone::Plain)] {
            assert_eq!(Tone::asked_for(heard), Some(tone), "{heard}");
        }
        for heard in ["The grinch on the roof is crooked.", "Is grinch on?", "Grinch one."] {
            assert_eq!(Tone::asked_for(heard).filter(|_| !heard.ends_with('?')), None, "{heard}");
        }
        // An answer held for him asks its call again when it is written.
        let (looks, lane) = (AtomicUsize::new(0), dm_room("voice-front"));
        let gate = PostGate::new(move || looks.fetch_add(1, Ordering::SeqCst) == 0);
        rt.held_for_owner.0.lock().unwrap().1.push(("The pump is fixed.".into(), Some(gate), String::new(), CallKey::default()));
        release_held_answers(&store, &cfg, &rt);
        assert_ne!(last(&lane)["text"], json!("The pump is fixed."));

        // Half a sentence of the page and half a one by phone: each is ended by its own second half.
        let waits = |via: TurnSource| crate::testwait::until("half a sentence that waits", || !rt.pending_cut[via as usize].0.lock().unwrap().is_empty());
        std::thread::scope(|s| {
            let half = s.spawn(|| maybe_join_cut_sentence(&store, "Tell the lead to", &digest("b1", Page), &cfg, &rt, Instant::now(), &mut None));
            waits(Page);
            s.spawn(|| run_talk_turn(&store, HIM, "Tell the lead to", &digest("b2", Phone), &cfg, &rt));
            waits(Phone);
            run_talk_turn(&store, HIM, "stop the deploy.", &digest("b3", Phone), &cfg, &rt);
            went_out("Tell the lead to stop the deploy.", "phone");
            let whole = maybe_join_cut_sentence(&store, "merge the branch.", &digest("b4", Page), &cfg, &rt, Instant::now(), &mut None);
            assert_eq!(whole, Some("Tell the lead to merge the branch.".to_owned()));
            assert_eq!(half.join().unwrap(), None);
        });

        // After a restart: the sheet still knows which words came by phone, so the page's "pass that on" takes none of them.
        let next = crate::ChatPage::new(&root.join("chat"), &root);
        let rt = next.voice_front.runtime();
        rt.call.lock().unwrap().came_by_call("c1", "w1");
        rt.call.lock().unwrap().record_owner_turn("c1", "The garden pump is broken again.", Phone);
        rt.call.lock().unwrap().reload();
        let before = |via| rt.call.lock().unwrap().he_said_before("c2", via).first().cloned();
        assert_eq!((before(Page), before(Phone)), (None, Some("The garden pump is broken again.".to_owned())));
        fallback(&rt, "c3", Phone, "Tell the lead to water the garden.");
        went_out("Tell the lead to water the garden.", "phone");

        // The summary after the call is the voice's own row. Words that were found not said to her are not in it, though he hung up before.
        rt.call.lock().unwrap().came_by_call("c4", "w1");
        rt.call.lock().unwrap().record_owner_turn("c4", "The blue cups stand in the kitchen.", Phone);
        rt.call.lock().unwrap().end_call();
        rt.call.lock().unwrap().forget_turns(&["c4".to_owned()]);
        assert!(!sheet_on_disk(&root)["quiet_turns"].as_array().unwrap().is_empty() && !sheet_on_disk(&root).to_string().contains("blue cups"));
        for path in std::fs::read_dir(root.join("voice-calls")).unwrap().flatten().map(|e| e.path()) {
            let mut sheet: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            sheet["updated_ms"] = json!(sheet["updated_ms"].as_u64().unwrap() - 120_000);
            std::fs::write(&path, sheet.to_string()).unwrap();
        }
        // Before the start has bound the windows nobody can tell whose call it was: it is taken later.
        tell_lead_after_call(&store, &cfg, &rt.call, &Arc::default());
        assert!(!std::fs::read_dir(root.join("voice-calls")).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "told")));
        // It says nothing of a call that is over by his word: its window no longer stands.
        for stands in [false, true] {
            let gates: Arc<OnceLock<CallGates>> = Arc::default();
            let _ = gates.set(Arc::new(move |_: &str| PostGate::new(move || stands)));
            tell_lead_after_call(&store, &cfg, &rt.call, &gates);
            assert_eq!(store.room_path(&dm_room("lead-seat")).exists(), stands);
            for told in std::fs::read_dir(root.join("voice-calls")).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "told")) {
                std::fs::remove_file(told).unwrap();
            }
        }
        let row = last(&dm_room("lead-seat"));
        assert_eq!((&row["origin"], &row["from"]), (&json!("voice-front"), &json!("voice-front")), "{row:?}");
        assert!(row["text"].as_str().unwrap().contains("He said by phone: \"The garden pump is broken again.\"") && !row["text"].as_str().unwrap().contains("blue cups"), "{row:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // Each row: (tag, his turn already answered, a restart notice spoken, the open item watched again).
    // danger: lost-data: a release writes its stale sheet over the turn and the open item the old server left.
    #[test]
    fn the_restart_notice_after_a_handover_also_wakes_the_open_item_of_the_old_servers_turn() {
        for (tag, answered, notice) in [("wakes", false, true), ("answered-open", true, false)] {
            let (root, store, cfg, turn) = handover_fixture(tag);
            let mut old = CallSheetStore::open(&root);
            old.record_owner_turn(&turn, "Tell the lead to hold the release.", TurnSource::Page);
            let order = chat_post(&store, "alpha", "owner-fixture", "@lead-seat [ACT] hold the release", &PostOptions::default()).unwrap();
            old.add_item("the lead", "hold the release", &turn, order.id.clone());
            if answered {
                let front_rid = append_front_reply_or_dm(&store, &cfg.seat, &turn, "Got it, I will ask the lead.", "").unwrap();
                old.record_front_row(&front_rid, &turn, "Got it, I will ask the lead.");
            }
            // The page is made while the old server still answers: its sheet is the one before the order went out.
            let page = crate::ChatPage::new(&root.join("chat"), &root);
            let front = &page.voice_front;
            let at = front.resume_paths();
            assert!(!at.resumed.load(Ordering::SeqCst));
            assert_eq!(look_after_restart(&store, &cfg, &front.runtime(), &at, 0.0), notice, "{tag}");
            if notice {
                assert_old_servers_sheet_kept(&root, &turn, order.id.as_deref());
            }
            assert!(at.resumed.load(Ordering::SeqCst), "{tag}: nobody watches the open item until he speaks again");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    // danger: reached-people: warm() or the next turn spawns a second watcher on a question THIS process already watches, speaking the reply twice
    #[test]
    fn question_asked_by_this_process_is_not_double_watched_by_resume() {
        let (root, store, cfg, turn) = handover_fixture("no-double-watch");
        let page = crate::ChatPage::new(&root.join("chat"), &root);
        let front = &page.voice_front;
        let rt = front.runtime();
        let order = chat_post(&store, "alpha", "owner-fixture", "@lead-seat [ACT] check release status", &PostOptions::default()).unwrap();
        let row_id = order.id.clone().expect("posted row has id");
        {
            let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
            call.record_owner_turn(&turn, "Ask the lead about release status.", TurnSource::Page);
            call.add_item("release status", "asked the lead", &turn, Some(row_id.clone()));
        }

        // Calling resume_open_questions (as warm() and the next turn() do) must NOT spawn a second watcher
        // for the row_id asked in THIS process.
        let at = front.resume_paths();
        resume_open_questions(&at, &rt, "", &cfg);
        assert!(
            !at.resumed.load(Ordering::SeqCst),
            "question asked by this process must not trigger resume_open_questions to spawn a second watcher"
        );
        assert!(
            !at.resumed_ids.lock().unwrap_or_else(|e| e.into_inner()).contains(&row_id),
            "resumed_ids must not record a duplicate resume for this process's own row_id"
        );

        // Meanwhile, a question left open by a PRIOR server (another CallSheetStore instance on disk)
        // MUST still be picked up once by resume_open_questions.
        let prior_order = chat_post(&store, "alpha", "owner-fixture", "@lead-seat [ACT] prior question", &PostOptions::default()).unwrap();
        let prior_id = prior_order.id.clone().expect("prior row has id");
        let mut prior = CallSheetStore::open(&root);
        prior.add_item("prior topic", "asked the lead", "prior-turn", Some(prior_id.clone()));
        resume_open_questions(&at, &rt, "", &cfg);
        assert!(at.resumed.load(Ordering::SeqCst), "prior-server open question must still resume");
        assert!(
            at.resumed_ids.lock().unwrap_or_else(|e| e.into_inner()).contains(&prior_id),
            "prior-server row_id must be claimed once in resumed_ids"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: a cut turn waits 16-30 s for its restart notice even when no previous front is draining
    #[test]
    fn cut_turn_notice_fires_at_once_when_no_previous_front_is_draining() {
        let (root, store, cfg, turn) = handover_fixture("cut-fast");
        let mut old = CallSheetStore::open(&root);
        old.record_owner_turn(&turn, "Tell the lead to hold the release.", TurnSource::Page);
        let page = crate::ChatPage::new(&root.join("chat"), &root);
        let started = Instant::now();
        page.bind_voice_lookups(VoiceLookups {
            replaced_alive: Some(Arc::new(|| false)),
            ..VoiceLookups::default()
        });
        let deadline = started + Duration::from_secs(10);
        let mut spoke = false;
        while Instant::now() < deadline {
            let checked = read_checked_render(&store, &dm_room(&cfg.seat));
            if checked.refs().into_iter().any(|r| {
                r.get("from").and_then(Value::as_str).is_some_and(|f| f.eq_ignore_ascii_case(&cfg.seat))
                    && r.get("reply_to").and_then(Value::as_str) == Some(turn.as_str())
            }) {
                spoke = true;
                break;
            }
            std::thread::park_timeout(Duration::from_millis(20));
        }
        assert!(spoke, "cut turn notice must fire at once when no previous front is draining");
        let _ = std::fs::remove_dir_all(&root);
    }
}
