//! What the console holds of the voice: its state, its workers, and the doors the chat page calls.

use super::after_call::{pass_on_unanswered, tell_lead_after_call, AFTER_CALL_EVERY};
use super::answers::HeldOwnerState;
use super::briefing::LiveDigest;
use super::call_record::{CutReceipt, TurnSource};
use super::call_sheet::CallSheetStore;
use super::find::{read_early, Early};
use super::heard::{asks_for_the_unheard, ask_whole, CallKey, CUT_AFTER_NUDGE_WINDOW, CUT_SENTENCE_WAIT, Overheards, PendingCuts, SaidNear, TurnAtWork};
use super::her_words::{claims_agent_asked, only_says_she_looks};
use super::his_words::{is_cut_sentence, may_be_said_near};
use super::line::{agent_named, line_word, LineWord};
use super::lookups::VoiceLookups;
use super::parser::LookCmd;
use super::look_rounds::{searched_question, Finding};
use super::one_loop;
use super::outgoing::resolve_talk_pass;
use super::projects::HeldNames;
use super::prompt::{no_think_chat_body, question_of, talk_messages, talk_turn_body, LONG_PROMPT_LANE};
use super::restart::{look_after_restart, resume_open_questions, ResumePaths, RESTART_LOOK_EVERY, RESTART_LOOK_FOR};
use super::room_watch::WATCH_STEP;
use super::say::append_front_say_id;
use super::settings::FrontConfig;
use super::stream::{llm_request_target, LlmGate, LlmPriority, Tries, TOTAL_STREAM_TIMEOUT_S};
use super::told_by_code::told_by_code;
use super::tone::Tone;
use super::turn::run_talk_turn;
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_chat::store::{ChatStore, PostGate};
use serde_json::json;
use std::collections::HashSet;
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

/// Shared runtime state passed into each background voice-front turn worker.
#[derive(Clone)]
pub(super) struct FrontRuntime {
    pub(super) call: Arc<Mutex<CallSheetStore>>,
    pub(super) gate: Arc<LlmGate>,
    pub(super) turn_seq: Arc<AtomicU64>,
    pub(super) tries: Arc<Tries>,
    pub(super) pending_cut: PendingCuts,
    /// The calls he is speaking in, by the page's word.
    pub(super) speaking: Arc<Mutex<HashSet<CallKey>>>,
    pub(super) overheard: Overheards,
    pub(super) cut_seq: Arc<AtomicU64>,
    pub(super) held_for_owner: HeldOwnerState,
    pub(super) lookups: VoiceLookups,
    pub(super) finding: Finding,
    pub(super) early: Arc<Early>,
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
    call: Arc<Mutex<CallSheetStore>>,
    gate: Arc<LlmGate>,
    turn_seq: Arc<AtomicU64>,
    tries: Arc<Tries>,
    pending_cut: PendingCuts,
    speaking: Arc<Mutex<HashSet<CallKey>>>,
    overheard: Overheards,
    cut_seq: Arc<AtomicU64>,
    held_for_owner: HeldOwnerState,
    resumed_open: Arc<AtomicBool>,
    resumed_ids: Arc<Mutex<HashSet<String>>>,
    /// He has spoken to this server: what he said before has had its turn.
    spoken_to: Arc<AtomicBool>,
    lookups: OnceLock<VoiceLookups>,
    finding: Finding,
    early: Arc<Early>,
    names: Arc<HeldNames>,
    calls: Arc<OnceLock<CallGates>>,
    wait_s_override: Arc<Mutex<Option<f64>>>,
    #[cfg(test)]
    last_turn: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for VoiceFront {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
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
            call: Arc::new(Mutex::new(call)),
            gate: Arc::new(LlmGate::new()),
            turn_seq: Arc::new(AtomicU64::new(0)),
            tries: Arc::default(),
            pending_cut: Arc::default(),
            speaking: Arc::default(),
            overheard: Arc::default(),
            cut_seq: Arc::new(AtomicU64::new(0)),
            held_for_owner: Arc::new((Mutex::new((false, Vec::new())), Condvar::new())),
            resumed_open: Arc::new(AtomicBool::new(false)),
            resumed_ids: Arc::new(Mutex::new(HashSet::new())),
            spoken_to: Arc::new(AtomicBool::new(false)),
            lookups: OnceLock::new(),
            finding: Arc::default(),
            early: Arc::default(),
            names: Arc::default(),
            calls: Arc::default(),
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
            active: Arc::clone(&self.active),
            chat_dir: self.chat_dir.clone(),
            state_root: self.state_root.clone(),
            settings_root: self.settings_root.clone(),
        }
    }

    /// Send the prompt, without his words, on a thread of its own when he begins to speak: the model's server then has it
    /// read before his question comes, and his turn finds the projects' names read. One at a time; a failure costs him nothing but
    /// the time it would have saved.
    pub(crate) fn warm(&self, cfg: FrontConfig, digest: impl FnOnce(&FrontConfig) -> LiveDigest + Send + 'static) {
        self.resume_open_questions_once("", &cfg);
        if self.warming.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let guard = WorkerGuard(Arc::clone(&self.warming));
        let (call, gate, names, tries) = (Arc::clone(&self.call), Arc::clone(&self.gate), Arc::clone(&self.names), Arc::clone(&self.tries));
        let newest = tries.newest();
        let lookups = self.lookups.get().cloned().unwrap_or_default();
        let (chat_dir, state_root, settings_root) = (self.chat_dir.clone(), self.state_root.clone(), self.settings_root.clone());
        let spawned = std::thread::Builder::new().name("voice-front-warm".into()).spawn(move || {
            let _guard = guard;
            fleetd_infra::dutyio::fold("voice-front", || {
                let names = names.read(&ChatStore::new(&chat_dir, &state_root).with_settings_root(&settings_root), &cfg.lead);
                let active_projects = &names.spoken;
                let digest = digest(&cfg);
                // His own asks go first: a warm-up waits for the first sentence of an answer, then takes a free place or none.
                let Some(_permit) = gate.acquire_behind(WARM_TIMEOUT) else { return };
                if cfg.one_loop {
                    let told = one_loop::names(&names, &lookups);
                    let body = {
                        let mut call = call.lock().unwrap_or_else(|e| e.into_inner());
                        call.go_on();
                        call.ensure_active(false);
                        one_loop::body(&cfg, &one_loop::messages(&settings_root, &told, &call, None), true)
                    };
                    let (endpoint, headers) = llm_request_target(&cfg, LlmPriority::Warm);
                    if let Err(e) = fleetd_infra::http::post_reply(&endpoint, &body.to_string(), &headers, WARM_TIMEOUT) {
                        eprintln!("fleetd-console: voice-front not warmed: {e}");
                    }
                    return;
                }
                let (messages, changes) = {
                    let mut call = call.lock().unwrap_or_else(|e| e.into_inner());
                    // A try has asked meanwhile: the model has read all this, and a status told now would part his turn from its try.
                    if tries.waits_after(newest) {
                        return;
                    }
                    call.go_on();
                    call.ensure_active(false);
                    let anew = call.tell(&digest);
                    let mut messages = talk_messages(&digest, &call, active_projects, None, cfg.tone, "");
                    // The model's server keeps its place only near the end of what it was sent. With the lines that change at every
                    // turn behind the status told anew, it read all of that again at the next two or three asks, 1,400 to 1,700
                    // tokens. So a status told anew goes alone, and those lines, up to 740 tokens, in a second warm-up behind it.
                    let changes = if anew { messages.pop() } else { None };
                    (messages, changes)
                };
                let (endpoint, headers) = llm_request_target(&cfg, LlmPriority::Warm);
                let whole = changes.map(|changes| [messages.as_slice(), &[changes]].concat());
                for messages in [Some(messages), whole].into_iter().flatten() {
                    let mut body = no_think_chat_body(&cfg.model, 1, messages);
                    body["id_slot"] = json!(LONG_PROMPT_LANE);
                    if let Err(e) = fleetd_infra::http::post(&endpoint, &body.to_string(), &headers, WARM_TIMEOUT) {
                        eprintln!("fleetd-console: voice-front warm-up failed: {e}");
                        return;
                    }
                    if tries.waits_after(newest) {
                        return;
                    }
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
            speaking.retain(|key| !of.covers(key));
            if begins {
                speaking.insert(of.clone());
            }
        }
        let (cuts, cv) = &self.pending_cut[window.map_or(TurnSource::Page, |_| TurnSource::Phone) as usize];
        cuts.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().filter(|(key, _)| of.covers(key)).for_each(|(_, cut)| cut.he_speaks(begins));
        cv.notify_all();
    }

    /// He is silent, and it may be the end of his turn: ask the model now what the turn would ask, with try number `no`, and
    /// give back the first sentence it would say. Nothing is written, handed on or said here: `run_talk_turn` takes the text
    /// over when his turn comes with the same words. No words: he goes on speaking, and the try before is given up.
    pub(crate) fn try_ahead(&self, no: u64, words: &str, cfg: &FrontConfig, digest: &LiveDigest) -> Option<String> {
        let words = words.trim();
        if cfg.one_loop {
            self.tries.begin(no, None);
            return None;
        }
        let joins = self.pending_cut.iter().any(|(cut, _)| !cut.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        // His turn asks no model for these: the tone he sets or a topic he ends has its own words.
        let kept = Tone::asked_for(words).is_some()
            || cfg.tone.ends_topic(words).is_some()
            || line_word(words, &[]).is_some()
            || self.call.lock().unwrap_or_else(|e| e.into_inner()).has_line()
            || !self.call.lock().unwrap_or_else(|e| e.into_inner()).unheard_answer().is_empty() && asks_for_the_unheard(words, &digest.routing_seat_names());
        if words.is_empty() || joins || kept || is_cut_sentence(words) {
            self.tries.begin(no, None);
            return None;
        }
        let names = self.names.get(&self.store(), &cfg.lead);
        let receivers = [digest.routing_seat_names(), names.receivers.clone()].concat();
        // An answer the code says needs no model: its first sentence is known now, and its sound can be made.
        if self.call.lock().unwrap_or_else(|e| e.into_inner()).is_open() {
            if let Some(told) = self.lookups.get().and_then(|lookups| told_by_code(&self.store(), lookups, &self.call, cfg, digest, words, &receivers)) {
                self.tries.begin(no, None);
                return told.read.first().and_then(|part| crate::voice::text::split_sentences_for_dedup(part).into_iter().next());
            }
        }
        let (body, one) = {
            let mut call = self.call.lock().unwrap_or_else(|e| e.into_inner());
            if !call.is_open() {
                self.tries.begin(no, None);
                return None;
            }
            // No warm-up told it: the turn that follows then asks with the same words as this.
            if call.told_status().is_none() {
                call.tell(digest);
            }
            let body = talk_turn_body(cfg, talk_messages(digest, &call, &names.spoken, None, cfg.tone, words));
            let one = self.tries.begin(no, Some(question_of(&body, words)))?;
            (body, one)
        };
        let first = fleetd_infra::time::safe_duration_secs(cfg.timeout_s);
        let total = fleetd_infra::time::safe_duration_secs(TOTAL_STREAM_TIMEOUT_S);
        let (asking, gate, target) = (Arc::clone(&one), Arc::clone(&self.gate), llm_request_target(cfg, LlmPriority::Warm));
        let (early, store, lead, asked) = (Arc::clone(&self.early), self.store(), cfg.lead.clone(), words.to_owned());
        let lookups = self.lookups.get().cloned().unwrap_or_default();
        let looks = move |looks: &[LookCmd]| read_early(&early, &store, &lookups, &lead, &searched_question(&asked, looks));
        let asks = move || asking.run(&gate, target, &body, first, total, looks);
        if std::thread::Builder::new().name("voice-front-try".into()).spawn(asks).is_err() {
            one.overtake();
            return None;
        }
        if may_be_said_near(words, &receivers) {
            *one.near.lock().unwrap_or_else(|e| e.into_inner()) = Some(SaidNear::ask(&self.gate, cfg, words));
        }
        let said = one.first_sentence(first)?;
        // A turn holds such a sentence back until the row it speaks of exists, or an answer is late.
        (!claims_agent_asked(&said) && !only_says_she_looks(&said) && !cfg.tone.withholds(&said)).then_some(said)
    }

    /// Whether his words up to a pause can be answered as they stand, by one word of the quick model; None: it did not say.
    pub(crate) fn whole(&self, words: &str, cfg: &FrontConfig) -> Option<bool> {
        // "Get me X" and "go to X" with an agent's name are whole by themselves; the quick model often says they are not.
        let name = match line_word(words, &[]) {
            Some((LineWord::Get { name, .. }, before, after)) if before.is_empty() && after.is_empty() => Some(name),
            _ => crate::voice::text::normalize_sentence(words).strip_prefix("go to ").map(str::to_owned),
        };
        let agent = |name: String| resolve_talk_pass(&self.store(), cfg, &LiveDigest::default(), "", &name).ok().is_some_and(|route| route.stand_in.is_none() && agent_named(&name, &route).is_some());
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
        if crate::bound_once(&self.lookups, lookups, "the voice look-ups") {
            self.look_for_unanswered();
            self.look_for_calls_over();
        }
    }

    /// As long as this server lives: what he asked and nobody answers goes to the lead while the call runs, and the rest
    /// of a call that is over, also of one that ended while none ran, behind it.
    fn look_for_calls_over(&self) {
        let (at, rt) = (self.resume_paths(), self.runtime());
        let spawned = std::thread::Builder::new().name("voice-front-after".into()).spawn(move || {
            while !rt.closing.load(Ordering::SeqCst) {
                std::thread::sleep(AFTER_CALL_EVERY);
                fleetd_infra::dutyio::fold("voice-front", || {
                    let store = ChatStore::new(&at.chat_dir, &at.state_root).with_settings_root(&at.settings_root);
                    let cfg = FrontConfig::read(&ChatSettings::new(&at.settings_root));
                    pass_on_unanswered(&store, &cfg, &rt, &at);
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
        let answer_takes = CUT_SENTENCE_WAIT + CUT_AFTER_NUDGE_WINDOW + fleetd_infra::time::safe_duration_secs(2.0 * cfg.timeout_s + 2.0);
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
            tries: Arc::clone(&self.tries),
            pending_cut: Arc::clone(&self.pending_cut),
            speaking: Arc::clone(&self.speaking),
            overheard: Arc::clone(&self.overheard),
            cut_seq: Arc::clone(&self.cut_seq),
            held_for_owner: Arc::clone(&self.held_for_owner),
            lookups: self.lookups.get().cloned().unwrap_or_default(),
            finding: Arc::clone(&self.finding),
            early: Arc::clone(&self.early),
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
        // Half a sentence of this call is no beginning of the next one's. Its turn wakes and keeps the words, and the lead is told
        // of them with the rest of the call.
        self.speaking.lock().unwrap_or_else(|e| e.into_inner()).retain(|of| !end.covers(of));
        let mut halves = Vec::new();
        for (via, (cuts, cv)) in [TurnSource::Page, TurnSource::Phone].into_iter().zip(self.pending_cut.iter()) {
            let mut cuts = cuts.lock().unwrap_or_else(|e| e.into_inner());
            // A whole order that only waited for more goes out now: he has hung up on it.
            halves.extend(cuts.extract_if(|of, cut| end.covers(of) && !cut.goes_out()).map(|(_, cut)| cut).filter(|cut| !cut.joined && cut.nudged_at.is_none()).map(|cut| (via, cut)));
            cv.notify_all();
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

    /// A call begins: he speaks with the voice, also when the one before it broke off without a close.
    pub(crate) fn on_call_open(&self, window: Option<&str>) {
        self.overheard.lock().unwrap_or_else(|e| e.into_inner()).ended.retain(|(end, expired)| {
            *expired || !end.name.is_empty() || end.window.as_deref() != window
        });
        self.call.lock().unwrap_or_else(|e| e.into_inner()).open_source(window);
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

    /// Page finished speaking `row_id` to the end.
    pub(crate) fn on_row_heard(&self, row_id: &str) {
        let mut c = self.call.lock().unwrap_or_else(|e| e.into_inner());
        c.mark_row_heard(row_id);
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
        via: TurnSource,
        digest: LiveDigest,
        cfg: FrontConfig,
        window: Option<&String>,
    ) -> bool {
        let digest = LiveDigest { via, ..digest };
        let at_work = TurnAtWork::new(digest.heard.clone(), &self.turns);
        let gate = self.call_gate(window);
        if let Some(window) = window {
            self.call.lock().unwrap_or_else(|e| e.into_inner()).came_by_call(&digest.ask_id, window);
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
                run_talk_turn(&store, &owner_name, &utterance, &digest, &cfg, &rt);
                rt.call.lock().unwrap_or_else(|e| e.into_inner()).turn_over(&digest.ask_id);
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
    use crate::voice::call_record::{ItemState, Line};
    use crate::voice::heard::{let_wait, maybe_join_cut_sentence, Heard};
    use crate::voice::his_words::says_it_was_for_her;
    use crate::voice::outgoing::{execute_talk_pass, talk_fallback_to_lead, HisWords};
    use crate::voice::parser::PassCmd;
    use crate::voice::restart::RESTARTED_SENT_NOTICE;
    use crate::voice::say::append_front_reply_or_dm;
    use fleetd_chat::post::{dm as chat_dm, post as chat_post, PostOptions};
    use fleetd_chat::rows::read_checked;
    use fleetd_chat::store::dm_room;
    use serde_json::Value;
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
        assert_eq!(call.told_him(), "Café opens Another answer.");
        assert_eq!(call.cut_words(Some("c")).as_deref(), Some("Café opens"));
        assert!(call.recent_verbatim_messages(None)[0].1.ends_with("[cut off; he heard only: \"Café opens\"]"));
        cut(json!({"event":"cut", "row_id":"c", "heard":"", "played_ms":999, "piece_ms":-1}));
        let rows = &sheet_on_disk(&root)["turns"];
        assert_eq!(rows[2]["cut"], json!({"heard":"", "played_ms":999}));
        let call = CallSheetStore::open(&root);
        assert_eq!(call.cut_words(None), None);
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
        let desktop = LiveDigest { call: CallKey::new(None, "mobile"), ..Default::default() };
        std::thread::scope(|s| {
            let half = s.spawn(|| maybe_join_cut_sentence(&store, "Tell the lead to", &desktop, &cfg, &rt, Instant::now()));
            crate::testwait::until("desktop half", || pending(TurnSource::Page));
            let quiet = |window: Option<&str>, name: &str| {
                let heard = Heard::new(name.into(), || panic!("kept"), || {});
                let digest = LiveDigest { ask_id: format!("{window:?}-{name}"), call: CallKey::new(window, name), ..Default::default() };
                let_wait(&store, &cfg, &rt, &digest, &heard, "The cups are blue.".into());
            };
            let line = Line { seat: "lead".into(), label: "lead".into(), via: TurnSource::Page, window: None };
            rt.call.lock().unwrap().record_owner_turn("desktop", "Please hold.", TurnSource::Page);
            rt.call.lock().unwrap().set_line(Some(line.clone()));
            quiet(None, "desk");
            quiet(Some("window-a"), "desk");
            quiet(Some("window-b"), "desk");
            page.call_over("window-a");
            page.voice_front.on_call_open(Some("window-b"));
            quiet(Some("window-a"), "late-phone");
            quiet(None, "late-desk");
            let waiting = rt.overheard.lock().unwrap().waiting.keys().cloned().collect::<HashSet<_>>();
            assert_eq!(waiting, HashSet::from([CallKey::new(None, "desk"), CallKey::new(None, "late-desk"), CallKey::new(Some("window-b"), "desk")]));
            assert_eq!(rt.call.lock().unwrap().line("desktop", TurnSource::Page), Some(&line));
            let whole = maybe_join_cut_sentence(&store, "merge the branch.", &desktop, &cfg, &rt, Instant::now());
            assert_eq!(half.join().unwrap(), None);
            assert_eq!((pending(TurnSource::Phone), whole.as_deref()), (false, Some("Tell the lead to merge the branch.")));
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
            let digest = LiveDigest { ask_id: call.to_owned(), call: CallKey::new(None, call), heard: Some(Arc::clone(&heard)), ..Default::default() };
            let_wait(&store, &cfg, &rt, &digest, &heard, "The blue cups stand in the kitchen.".into());
            drop(TurnAtWork::new(Some(heard), &Arc::default()));
        };
        page.voice_front.on_call_open(None);
        overheard("two");
        crate::testwait::until("their time is over", || gone.load(Ordering::SeqCst) == 1);
        overheard("three");
        page.voice_front.on_call_close(None, Some("three"));
        assert_eq!(gone.load(Ordering::SeqCst), 2);
        overheard("four");
        page.voice_stops();
        assert_eq!(gone.load(Ordering::SeqCst), 3);
        page.voice_front.on_call_open(None);
        overheard("five");
        assert_eq!(gone.load(Ordering::SeqCst), 4);
        for (said, hers) in [("No, I was talking to you.", true), ("Hey voice, I meant you!", true), ("Yes, you.", true), ("That was for you, voice.", true), ("You.", false), ("I was talking to you about the lander.", false), ("That was for him.", false)] {
            assert_eq!(says_it_was_for_her(said, "voice-front"), hers, "{said}");
        }
    }

    // danger: login: an order he speaks on the phone goes out as if he had typed it on the page
    #[test]
    fn an_order_by_phone_goes_out_by_phone_from_every_place_after_a_cut_sentence_and_after_a_restart() {
        use TurnSource::{Page, Phone};
        const HIM: &str = "owner-fixture";
        let (root, store, mut cfg, _) = handover_fixture("by-phone");
        (cfg.wait_s, cfg.timeout_s) = (0.2, 0.2);
        let digest = |ask: &str, via| LiveDigest { ask_id: ask.to_owned(), via, ..Default::default() };
        let settings = store.settings();
        let last = |room: &str| read_checked(&store, room).rows.last().cloned().expect("a row went out");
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
            talk_fallback_to_lead(&store, HIM, words, &digest(ask, via), &cfg, rt, Instant::now(), None, "voice line busy", false);
        };
        fallback(&rt, "a2", Phone, "Tell the lead to hold the release.");
        went_out("Tell the lead to hold the release.", "phone");
        let pass = |ask: &str, via, words: &str| {
            let (to, d) = (PassCmd { target: "lead".into(), reason: String::new() }, digest(ask, via));
            let his = HisWords::of(&rt.call, &d, words, &[]);
            execute_talk_pass(&store, HIM, &his, &d, &cfg, &rt, 1, Instant::now(), &mut None, &[], "", "", &to, &[], false, &mut Vec::new(), &[]);
        };
        // The same words of the page are another order: they go out too, as the page's.
        pass("a3", Page, "Tell the lead to hold the release.");
        went_out("Tell the lead to hold the release.", "web");
        pass("a4", Phone, "Tell the lead to check the disk.");
        went_out("Tell the lead to check the disk.", "phone");
        // What the voice says of a question of his is its own row.
        fallback(&rt, "a5", Phone, "Why is the garden dry?");
        let row = last("alpha");
        assert!(row["text"].as_str().unwrap().contains("He said by phone: \"Why is the garden dry?\""), "{row:?}");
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
        rt.held_for_owner.0.lock().unwrap().1.push(("The pump is fixed.".into(), Some(gate), String::new()));
        release_held_answers(&store, &cfg, &rt);
        assert_ne!(last(&lane)["text"], json!("The pump is fixed."));

        // Half a sentence of the page and half a one by phone: each is ended by its own second half.
        let waits = |via: TurnSource| crate::testwait::until("half a sentence that waits", || !rt.pending_cut[via as usize].0.lock().unwrap().is_empty());
        std::thread::scope(|s| {
            let half = s.spawn(|| maybe_join_cut_sentence(&store, "Tell the lead to", &digest("b1", Page), &cfg, &rt, Instant::now()));
            waits(Page);
            s.spawn(|| run_talk_turn(&store, HIM, "Tell the lead to", &digest("b2", Phone), &cfg, &rt));
            waits(Phone);
            run_talk_turn(&store, HIM, "stop the deploy.", &digest("b3", Phone), &cfg, &rt);
            went_out("Tell the lead to stop the deploy.", "phone");
            let whole = maybe_join_cut_sentence(&store, "merge the branch.", &digest("b4", Page), &cfg, &rt, Instant::now());
            assert_eq!(whole.as_deref(), Some("Tell the lead to merge the branch."));
            assert_eq!(half.join().unwrap(), None);
        });

        // After a restart: the sheet still knows which words came by phone, so the page's "pass that on" takes none of them.
        let next = crate::ChatPage::new(&root.join("chat"), &root);
        let rt = next.voice_front.runtime();
        rt.call.lock().unwrap().came_by_call("c1", "w1");
        rt.call.lock().unwrap().record_owner_turn("c1", "The garden pump is broken again.", Phone);
        rt.call.lock().unwrap().reload();
        let before = |via| HisWords::of(&rt.call, &digest("c2", via), "Pass that on to the lead.", &[]).before;
        assert_eq!((before(Page), before(Phone)), (Vec::<String>::new(), vec!["The garden pump is broken again.".to_owned()]));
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

    // danger: lost-data: a look-up hangs, or he hangs up before it is back, and nobody hears of his question
    #[test]
    fn a_question_without_an_answer_goes_to_the_lead_once_when_it_is_late_or_he_hangs_up() {
        let asked = "What is the state of the harbor?";
        for (label, how) in [("late", 45_000), ("hung-up", 0), ("waits", 44_000), ("told", 60_000), ("small", 60_000), ("sent", 60_000), ("dropped", 60_000), ("loop", 60_000), ("loop-hung-up", 0)] {
            let (root, store, mut cfg, _) = handover_fixture(label);
            cfg.one_loop = label.starts_with("loop");
            let page = crate::ChatPage::new(&root.join("chat"), &root);
            let (rt, at) = (page.voice_front.runtime(), page.voice_front.resume_paths());
            {
                let mut call = rt.call.lock().unwrap();
                call.record_owner_turn("q1", if label == "small" { "Go on, please" } else { asked }, TurnSource::Page);
                call.record_front_row("r1", "q1", "One moment.");
                if label != "small" {
                    let item = call.add_item("harbor", "looked tasks harbor", "tasks:harbor", "q1", (label == "sent").then(|| "row-1".to_owned()));
                    if label == "told" {
                        call.finish_item(item, ItemState::Back, Some("Two are open."), "tasks");
                        call.record_answer_back("r2", "q1", "Two are open.");
                        call.mark_item_told(item);
                    }
                }
                match label {
                    "hung-up" | "loop-hung-up" => call.end_call(),
                    "dropped" => assert!(call.close_latest_out_as_changed().is_some()),
                    _ => {}
                }
            }
            for path in std::fs::read_dir(root.join("voice-calls")).unwrap().flatten().map(|e| e.path()) {
                let mut sheet: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                sheet["turns"][0]["at_ms"] = json!(sheet["turns"][0]["at_ms"].as_u64().unwrap() - how);
                std::fs::write(&path, sheet.to_string()).unwrap();
            }
            // Another server on the same state looks at the same time.
            let other = crate::ChatPage::new(&root.join("chat"), &root);
            for _ in 0..2 {
                pass_on_unanswered(&store, &cfg, &rt, &at);
                pass_on_unanswered(&store, &cfg, &other.voice_front.runtime(), &other.voice_front.resume_paths());
            }
            let got: Vec<String> = read_checked(&store, &dm_room("lead-seat")).rows.iter().map(|r| r["text"].as_str().unwrap().to_owned()).collect();
            let why = match label { "late" => "no answer came within 45 seconds", "hung-up" | "loop-hung-up" => "he hung up before an answer came", _ => "" };
            assert_eq!(got.len(), usize::from(!why.is_empty()), "{label}: {got:?}");
            assert!(got.iter().all(|t| t.contains("[ACT] ") && t.contains(asked) && t.contains("One moment.") && t.contains(why)), "{label}: {got:?}");
            let said = read_checked(&store, &dm_room("voice-front")).rows.iter().filter(|r| r["text"] == "I passed that on to the lead.").count();
            assert_eq!(said, usize::from(label == "late"), "{label}");
            rt.closing.store(true, Ordering::SeqCst);
            other.voice_front.runtime().closing.store(true, Ordering::SeqCst);
        }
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
            old.add_item("the lead", "hold the release", "", &turn, order.id.clone());
            if answered {
                let front_rid = append_front_reply_or_dm(&store, &cfg.seat, &turn, "Got it, I will ask the lead.").unwrap();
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
            call.add_item("release status", "asked the lead", "", &turn, Some(row_id.clone()));
            call.add_item("landings", "looked landed all", "landed:all", &turn, None);
        }

        // Calling resume_open_questions (as warm() and the next turn() do) must NOT spawn a second watcher
        // for the row_id asked in THIS process, and must NOT fail an in-flight lookup from THIS process.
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
        let disk = sheet_on_disk(&root);
        let lookup_out = disk["items"].as_array().unwrap().iter().any(|i| {
            i["lookup_key"] == json!("landed:all") && i["state"] == json!("out")
        });
        assert!(lookup_out, "in-flight lookup in this process must not be marked cut off on disk: {disk}");

        // Meanwhile, a question left open by a PRIOR server (another CallSheetStore instance on disk)
        // MUST still be picked up once by resume_open_questions.
        let prior_order = chat_post(&store, "alpha", "owner-fixture", "@lead-seat [ACT] prior question", &PostOptions::default()).unwrap();
        let prior_id = prior_order.id.clone().expect("prior row has id");
        let mut prior = CallSheetStore::open(&root);
        prior.add_item("prior topic", "asked the lead", "", "prior-turn", Some(prior_id.clone()));
        resume_open_questions(&at, &rt, "", &cfg);
        assert!(at.resumed.load(Ordering::SeqCst), "prior-server open question must still resume");
        assert!(
            at.resumed_ids.lock().unwrap_or_else(|e| e.into_inner()).contains(&prior_id),
            "prior-server row_id must be claimed once in resumed_ids"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: stuck: a cut turn waits 16-30 s for its restart notice even when no previous front is draining
    #[test]
    fn cut_turn_notice_fires_at_once_when_no_previous_front_is_draining() {
        let (root, store, cfg, turn) = handover_fixture("cut-fast");
        let mut old = CallSheetStore::open(&root);
        old.record_owner_turn(&turn, "Tell the lead to hold the release.", TurnSource::Page);
        let page = crate::ChatPage::new(&root.join("chat"), &root);
        let started = Instant::now();
        page.bind_voice_lookups(crate::voice::lookups::VoiceLookups {
            replaced_alive: Some(Arc::new(|| false)),
            ..crate::voice::lookups::VoiceLookups::default()
        });
        let deadline = started + Duration::from_secs(10);
        let mut spoke = false;
        while Instant::now() < deadline {
            let checked = read_checked(&store, &dm_room(&cfg.seat));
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
