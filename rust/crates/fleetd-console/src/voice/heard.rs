//! What a microphone heard: words that may be meant for others, and half a sentence that waits for its rest.

use super::briefing::LiveDigest;
use super::front::FrontRuntime;
use super::his_words::{hand_on, is_cut_sentence, is_hold_phrase, is_pure_small_talk, is_question_change_or_drop, looks_like_action_request, points_back, takes_it_back, HandOn};
use super::line::{line_of, line_word};
use super::names::match_seat_by_sound;
use super::prompt::{call_chat_completion, no_think_chat_body, NEAR_RULE, WHICH_RULE, WHOLE_RULE, WORK_RULE};
use super::say::{append_front_reply_or_dm, append_triage_ledger, say_without_model};
use super::settings::FrontConfig;
use super::stream::{llm_request_target, LlmGate, LlmPriority};
use fleetd_chat::store::ChatStore;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long her first sentence, when it stands, waits for the word whether he spoke to her at all, and the ask for it for a place.
const NEAR_WAITS: Duration = Duration::from_millis(300);
pub(super) const NOTHING_SENT: &str = "Nothing was sent of what you began before.";
/// Silence wait when a sentence cuts off mid-thought (Contract §0e: up to 8 s in silence).
pub(super) const CUT_SENTENCE_WAIT: Duration = Duration::from_secs(8);
/// Silence after the nudge: then a question is answered as it stands. Until then a finishing fragment still joins it.
pub(super) const CUT_AFTER_NUDGE_WINDOW: Duration = Duration::from_secs(5);
/// Words by microphone that send something wait this long: the end of speech cut a sentence of his in two, and half
/// of it went out as an order. No model tells the half from the whole: it took 7 of 12 such halves for whole.
const SEND_WAITS: Duration = Duration::from_secs(2);
/// He speaks again meanwhile: until he ends, and then until those words are written down. A cough or a car brings none.
const SEND_WAITS_WHILE_HE_SPEAKS: Duration = Duration::from_secs(15);
const SEND_WAITS_FOR_HIS_WORDS: Duration = Duration::from_secs(3);

/// A browser names its calls; only the server names the window. Neither name alone is a lifetime.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct CallKey {
    pub(super) window: Option<String>,
    pub(super) name: String,
}

impl CallKey {
    pub(crate) fn new(window: Option<&str>, name: &str) -> Self {
        Self { window: window.map(str::to_owned), name: name.to_owned() }
    }

    pub(super) fn covers(&self, other: &Self) -> bool {
        self.window == other.window && (self.name.is_empty() || self.name == other.name)
    }
}

/// Why a row of the voice's lane reads as redacted: the line was open, and he spoke with somebody else.
const NOT_SAID_TO_HER: &str = "heard on an open line, not said to the voice";

/// What she says to words she did not take as said to her, or to half a sentence: no answer, so the page's clock runs on.
pub(crate) const NO_ANSWERS: [&str; 6] = [WAS_THAT_FOR_ME, SHALL_I_PASS_IT_ON, NOT_MEANT_FOR_ME, TELL_WHOM, GO_ON, I_HEAR_YOU];
pub(super) const TELL_WHOM: &str = "Tell whom?";
pub(super) const WAS_THAT_FOR_ME: &str = "Was that for me?";
/// The same question where she has just answered him: then it was for her, and open is only whether an agent hears of it.
pub(super) const SHALL_I_PASS_IT_ON: &str = "Shall I pass that on?";
pub(super) const NOT_MEANT_FOR_ME: &str = "I took that as not meant for me; nothing was sent.";
/// To words of his that ask for nothing, when the model has none for them.
pub(super) const I_HEAR_YOU: &str = "I hear you.";
const GO_ON: &str = "Go on, I'm listening.";

/// The words of one turn that a microphone heard. An open line hears also what he says to others, so they come into the
/// record of his words only when the voice has found that they were said to her, or can not say; else nothing of them stays.
pub(crate) struct Heard {
    row: String,
    keep: Box<dyn Fn() + Send + Sync>,
    /// Deletes the sound kept of them.
    hush: Box<dyn Fn() + Send + Sync>,
    settled: AtomicBool,
    /// The halves of a sentence that these words end: what is found of the whole holds for each.
    halves: Mutex<Vec<Arc<Heard>>>,
    /// A later turn ends this half, and decides on it.
    taken: AtomicBool,
}

impl std::fmt::Debug for Heard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Heard").field("row", &self.row).finish_non_exhaustive()
    }
}

impl Heard {
    pub(crate) fn new(row: String, keep: impl Fn() + Send + Sync + 'static, hush: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { row, keep: Box::new(keep), hush: Box::new(hush), settled: AtomicBool::new(false), halves: Mutex::default(), taken: AtomicBool::new(false) })
    }

    fn halves(&self) -> Vec<Arc<Heard>> {
        self.halves.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn ends(&self, half: &Arc<Heard>) {
        half.taken.store(true, Ordering::SeqCst);
        self.halves.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::clone(half));
    }

    pub(super) fn keep(&self) {
        self.halves().iter().for_each(|half| half.keep());
        if !self.settled.swap(true, Ordering::SeqCst) {
            (self.keep)();
        }
    }

    /// The chat rows that hold them.
    pub(super) fn rows(&self) -> Vec<String> {
        self.halves().iter().flat_map(|half| half.rows()).chain([self.row.clone()]).collect()
    }

    /// -> the chat rows that hold them.
    fn forget(&self) -> Vec<String> {
        self.halves().iter().for_each(|half| drop(half.forget()));
        self.settled.store(true, Ordering::SeqCst);
        (self.hush)();
        self.rows()
    }
}

/// One turn at work. However it ends, also in a fault or a panic, words that were not found to be said to others are kept.
pub(super) struct TurnAtWork(Option<Arc<Heard>>, Arc<AtomicUsize>);

impl TurnAtWork {
    pub(super) fn new(heard: Option<Arc<Heard>>, turns: &Arc<AtomicUsize>) -> Self {
        turns.fetch_add(1, Ordering::SeqCst);
        Self(heard, Arc::clone(turns))
    }
}

impl Drop for TurnAtWork {
    fn drop(&mut self) {
        if let Some(heard) = self.0.as_ref().filter(|heard| !heard.taken.load(Ordering::SeqCst)) {
            heard.keep();
        }
        self.1.fetch_sub(1, Ordering::SeqCst);
    }
}

/// They were said to somebody else: nothing of them stays in the lane, in the sounds or in the record, and the sheet has none
/// since it was found. The row keeps its id, its time, who wrote it, and that and why it was redacted.
fn forget_words(store: &ChatStore, seat: &str, heard: &Heard) {
    let rows = heard.forget();
    for row in &rows {
        let ask = serde_json::Map::from_iter([("id".to_owned(), json!(row)), ("because".to_owned(), json!(NOT_SAID_TO_HER))]);
        let (_, notes, code, _) = fleetd_chat::redact::Redactor { store }.answer(&ask, seat);
        if code != 0 {
            eprintln!("fleetd-console: words not said to the voice stay in its lane: {}", notes.join("; "));
        }
    }
}

/// How long words found not to be for her wait for "I was talking to you".
const OVERHEARD_WAITS: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(120) };

/// Words of his that the model found not to be for her. It may be wrong, so they are forgotten only when they are dropped here:
/// at his next words, the end of the call or of the server, or after [`OVERHEARD_WAITS`].
pub(super) struct Overheard {
    store: ChatStore,
    seat: String,
    pub(super) row: String,
    pub(super) words: String,
    pub(super) heard: Option<Arc<Heard>>,
}

impl Drop for Overheard {
    fn drop(&mut self) {
        if let Some(heard) = self.heard.take() {
            forget_words(&self.store, &self.seat, &heard);
        }
    }
}

/// Open events need not carry an id. Remember recent named ends instead: partingWords and
/// retries can arrive after End, even while another call is open. Never keep a call history.
#[derive(Default)]
pub(super) struct QuietCalls {
    pub(super) waiting: HashMap<CallKey, Overheard>,
    /// True for a revoked approval: even a delayed open must not undo that end.
    pub(super) ended: VecDeque<(CallKey, bool)>,
    pub(super) stopped: bool,
}

pub(super) type Overheards = Arc<Mutex<QuietCalls>>;

impl QuietCalls {
    pub(super) fn ended(&self, call: &CallKey) -> bool {
        self.ended.iter().any(|(end, _)| end.covers(call))
    }
}

/// Taken out first and dropped by the caller, so that nothing is deleted under the lock.
pub(super) fn take_overheard(waits: &Overheards, which: impl Fn(&CallKey, &Overheard) -> bool) -> Vec<Overheard> {
    waits.lock().unwrap_or_else(|e| e.into_inner()).waiting.extract_if(|call, last| which(call, last)).map(|(_, last)| last).collect()
}

pub(super) fn let_wait(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, digest: &LiveDigest, heard: &Arc<Heard>, words: String) {
    // The turn that ends now does not keep them.
    heard.taken.store(true, Ordering::SeqCst);
    let (call, row, waits) = (digest.call.clone(), digest.ask_id.clone(), Arc::clone(&rt.overheard));
    let last = Overheard { store: store.clone().with_gate(None), seat: cfg.seat.clone(), row: row.clone(), words, heard: Some(Arc::clone(heard)) };
    // Closing and admitting a wait are one decision. On either early return the guard drops before last.
    let mut calls = rt.overheard.lock().unwrap_or_else(|e| e.into_inner());
    if calls.stopped || calls.ended(&call) {
        return;
    }
    let timer = std::thread::Builder::new().name("voice-overheard".into()).spawn(move || {
        std::thread::sleep(OVERHEARD_WAITS);
        fleetd_infra::dutyio::fold("voice-front", || drop(take_overheard(&waits, |_, last| last.row == row)));
    });
    if timer.is_err() {
        return;
    }
    let gone = calls.waiting.insert(call, last);
    drop(calls);
    drop(gone);
}

/// Pending half-sentence held while waiting up to 8 s for continuation words (Contract §0e, Turn 15),
/// and retained briefly after the 8 s nudge so a delayed continuation still joins cleanly.
pub(super) struct PendingCut {
    id: u64,
    /// His chat row with it.
    pub(super) row: String,
    pub(super) text: String,
    pub(super) joined: bool,
    pub(super) nudged_at: Option<Instant>,
    heard: Option<Arc<Heard>>,
    /// Nothing more belongs to it: the quick judge took the words for a whole sentence, or he began another.
    whole: bool,
    /// A sentence that looks whole and sends something waits, for this may be the end of speech and not his.
    sends: bool,
    /// He spoke again: it waits so long.
    until: Option<Instant>,
}

impl PendingCut {
    /// Whether nothing is taken from him when it goes as it stands; half an order is not sent.
    pub(super) fn goes_out(&mut self) -> bool {
        self.whole |= self.sends;
        self.sends
    }

    /// He begins to speak, or ends.
    pub(super) fn he_speaks(&mut self, begins: bool) {
        if begins {
            self.until = Some(Instant::now() + SEND_WAITS_WHILE_HE_SPEAKS);
        } else if self.until.is_some() {
            self.until = Some(Instant::now() + SEND_WAITS_FOR_HIS_WORDS);
        }
    }
}

/// One place for each way his words come in ([`TurnSource`]): half a sentence of the page is never ended by phone.
/// And one for each call ([`LiveDigest::call`]): what is found of the whole sentence never reaches words of another call.
pub(super) type PendingCuts = Arc<[(Mutex<HashMap<CallKey, PendingCut>>, Condvar); 2]>;

/// Whether `next` begins a sentence of its own, so that it cannot be the rest of `first_half`: "hold the" goes on with
/// "release until tomorrow", never with "I think it is raining". Unsure is yes: a half order that is not sent is told, an
/// order put together from two sentences is acted on.
fn starts_afresh(first_half: &str, next: &str, agents: &[String]) -> bool {
    let (before, norm) = (crate::voice::text::normalize_sentence(first_half), crate::voice::text::normalize_sentence(next));
    let last = before.split(' ').next_back().unwrap_or("");
    let words: Vec<&str> = norm.split(' ').collect();
    const NEVER_THE_REST: &[&str] = &[
        "no", "nope", "nah", "yes", "yeah", "yep", "okay", "ok", "hey", "hi", "hello", "well", "oh", "wait", "sorry", "dont", "nothing", "thanks",
        "thank", "please", "whats", "hows", "whos", "wheres", "lets", "anyway",
    ];
    // After "that" or "because" a whole sentence is the rest.
    const TAKES_A_SENTENCE: &[&str] = &["that", "because", "if", "whether", "when", "while", "and", "but", "or", "so", "although", "unless", "which", "who"];
    const SENTENCE_START: &[&str] = &[
        "i", "im", "ive", "ill", "id", "we", "weve", "he", "hes", "she", "shes", "they", "theyre", "its", "theres", "there", "youre", "is", "are", "do",
        "does", "did", "can", "could", "would", "will", "should",
    ];
    // After "the" or "my" comes a thing: no pronoun, no question word, no "stop the ...".
    const TAKES_A_THING: &[&str] = &["the", "a", "an", "my", "your", "our", "their", "his", "her"];
    const NO_THING: &[&str] = &["it", "you", "this", "that", "what", "how", "why", "when", "where", "who", "good", "stop", "leave", "never", "cancel", "forget"];
    let named = next.split_once(',').is_some_and(|(head, _)| head.split_whitespace().count() <= 3 && match_seat_by_sound(head, agents).is_some());
    let thing = TAKES_A_THING.contains(&last);
    named
        || NEVER_THE_REST.contains(&words[0])
        || (!TAKES_A_SENTENCE.contains(&last) && SENTENCE_START.contains(&words[0]))
        || (thing && (NO_THING.contains(&words[0]) || words.get(1).is_some_and(|w| matches!(*w, "the" | "a" | "my" | "me" | "it" | "us" | "at"))))
}

/// True when `next` arriving after the 8 s `"Go on, I'm listening."` nudge should still join the
/// waiting first half (rather than starting a brand-new unrelated sentence, question, retraction, or greeting).
fn should_join_after_nudge(first_half: &str, next: &str, agents: &[String]) -> bool {
    if is_pure_small_talk(next)
        || is_hold_phrase(next)
        || takes_it_back(next)
        || is_question_change_or_drop(next)
        || hand_on(next, agents) != HandOn::No
        || starts_afresh(first_half, next, agents)
    {
        return false;
    }
    let asks = ["what", "how", "who", "where", "why", "when"];
    !(next.trim().ends_with('?') && asks.contains(&crate::voice::text::normalize_sentence(next).split(' ').next().unwrap_or("")))
}

/// [`VoiceFront::whole`], also for words that no call holds yet.
pub(super) fn ask_whole(gate: &LlmGate, words: &str, cfg: &FrontConfig) -> Option<bool> {
    let _permit = gate.try_acquire()?;
    Some(one_word(WHOLE_RULE, words, cfg)?.starts_with("whole"))
}

fn one_word(rule: &str, words: &str, cfg: &FrontConfig) -> Option<String> {
    let (endpoint, headers) = llm_request_target(cfg, LlmPriority::Warm);
    let body = no_think_chat_body(&cfg.model, 2, vec![json!({"role": "system", "content": rule}), json!({"role": "user", "content": words})]);
    Some(call_chat_completion(&endpoint, &headers, &body, Duration::from_secs(1))?.trim().to_ascii_lowercase())
}

/// What his words ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wants {
    Work,
    ToKnow,
    Nothing,
    /// No word came in time.
    Unheard,
}

impl Wants {
    /// Whether nothing of his words is to go to an agent on a guess. With no word in time it goes: nothing of his is lost.
    pub(super) fn no_work(self) -> bool {
        matches!(self, Self::ToKnow | Self::Nothing)
    }
}

/// From so many words on he tells more than one thing, and one of them may be the work.
pub(super) const LONG_TALK: usize = 50;

pub(super) fn what_he_wants(gate: &LlmGate, words: &str, cfg: &FrontConfig) -> Wants {
    let whole = asks_for(gate, words, cfg);
    let holds_work = || {
        let said = crate::voice::text::split_sentences_for_dedup(words);
        let numbered: Vec<String> = said.iter().enumerate().map(|(n, s)| format!("{}. {s}", n + 1)).collect();
        let answer = gate.acquire_sparing(NEAR_WAITS).and_then(|_permit| one_word(WHICH_RULE, &numbered.join("\n"), cfg)).unwrap_or_default();
        let n: usize = answer.trim_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(0);
        n > 0 && said.get(n - 1).is_some_and(|s| asks_for(gate, s, cfg) == Wants::Work)
    };
    if whole.no_work() && words.split_whitespace().count() >= LONG_TALK && holds_work() { Wants::Work } else { whole }
}

fn asks_for(gate: &LlmGate, words: &str, cfg: &FrontConfig) -> Wants {
    let said = gate.acquire_sparing(NEAR_WAITS).and_then(|_permit| one_word(WORK_RULE, words, cfg)).unwrap_or_default();
    match () {
        () if said.starts_with("ask") => Wants::ToKnow,
        () if said.starts_with("talk") => Wants::Nothing,
        () if said.starts_with("work") => Wants::Work,
        () => Wants::Unheard,
    }
}

/// Whether his words were said to somebody near him: one word of the quick model, asked while the other one writes the answer.
pub(crate) struct SaidNear(mpsc::Receiver<bool>);

impl SaidNear {
    /// Not asked while the last free place at the model would go for it: his own next words may need that one.
    pub(super) fn ask(gate: &Arc<LlmGate>, cfg: &FrontConfig, words: &str) -> Self {
        let (tell, word) = mpsc::channel();
        // Not what she said last: with it the judge found 74 of 100 such sentences, without it nine in ten.
        let (gate, cfg, asked) = (Arc::clone(gate), cfg.clone(), format!("He says: {words}"));
        let asks = move || {
            let said = gate.acquire_sparing(NEAR_WAITS).and_then(|_permit| one_word(NEAR_RULE, &asked, &cfg));
            let _ = tell.send(said.is_some_and(|said| said.starts_with("other")));
        };
        if let Err(e) = std::thread::Builder::new().name("voice-said-near".into()).spawn(asks) {
            eprintln!("fleetd-console: not asked whether he speaks to somebody near him: {e}");
        }
        Self(word)
    }

    /// Without a word in time they were said to her.
    pub(super) fn holds(self) -> bool {
        self.0.recv_timeout(NEAR_WAITS).unwrap_or(false)
    }
}

/// Back after hanging up on an answer, he names nothing new: he greets, or points back at what he asked.
pub(super) fn asks_for_the_unheard(words: &str, receivers: &[String]) -> bool {
    const NO_NEWS: &[&str] = &["hello", "hey", "sorry", "something", "anything", "answer", "hear", "heard", "missed", "back"];
    let norm = crate::voice::text::normalize_sentence(words);
    let bare = norm.split(' ').filter(|w| !NO_NEWS.contains(w)).collect::<Vec<_>>().join(" ");
    hand_on(words, receivers) == HandOn::No && !takes_it_back(words) && (is_pure_small_talk(words) || points_back(&bare, receivers))
}

/// Join a mid-thought cut sentence across turns (Contract §0e, Turn 15):
/// waits up to 8 s in silence for the owner's continuation; if none arrives, says once
/// `"Go on, I'm listening."` and keeps the first half for a short grace window so a finishing
/// fragment right after the nudge still joins and sends cleanly. Nothing more: a question is
/// answered as it stands, half an order is not sent. A whole sentence by the quick judge waits for neither.
/// Words by microphone that send something wait too, though they look whole ([`SEND_WAITS`]), and then go as they stand.
pub(super) fn maybe_join_cut_sentence(
    store: &ChatStore,
    utterance: &str,
    digest: &LiveDigest,
    cfg: &FrontConfig,
    rt: &FrontRuntime,
    started: Instant,
) -> Option<String> {
    let via = digest.via as usize;
    let (lock, cv) = &rt.pending_cut[via];
    let agents = digest.routing_seat_names();
    let mut before = None;
    // On a straight line all he says goes out, so half of it is like half an order: not sent, and he hears that.
    let on_line = line_of(rt, digest).is_some();
    let mut joined_text = utterance.trim().to_owned();
    let ends_half = |half: Option<&Arc<Heard>>| {
        if let (Some(heard), Some(half)) = (&digest.heard, half) {
            heard.ends(half);
        }
    };
    {
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.get_mut(&digest.call) {
            if let Some(at) = prev.nudged_at {
                let prev_text = prev.text.trim().to_owned();
                let half = prev.heard.take();
                slot.remove(&digest.call);
                if at.elapsed() <= CUT_AFTER_NUDGE_WINDOW && should_join_after_nudge(&prev_text, &joined_text, &agents) {
                    ends_half(half.as_ref());
                    joined_text = format!("{prev_text} {joined_text}");
                } else if on_line || hand_on(&prev_text, &agents) == HandOn::Order && hand_on(&joined_text, &agents) == HandOn::No && !takes_it_back(&joined_text) {
                    // He began an order and never ended it: he must not think that it went out.
                    let _ = append_front_reply_or_dm(store, &cfg.seat, &digest.ask_id, NOTHING_SENT);
                }
            } else if prev.sends && takes_it_back(&joined_text) {
                prev.joined = true;
                cv.notify_all();
                drop(slot);
                rt.turn_seq.fetch_add(1, Ordering::SeqCst);
                say_without_model(store, cfg, rt, digest, started, &joined_text, NOTHING_SENT, "taken back before it went");
                return None;
            } else if prev.sends && !prev.joined && !should_join_after_nudge(&prev.text, &joined_text, &agents) {
                prev.whole = true;
                before = Some(rt.turn_seq.load(Ordering::SeqCst));
                cv.notify_all();
            } else if !prev.joined {
                joined_text = format!("{} {}", prev.text.trim(), joined_text);
                ends_half(prev.heard.as_ref());
                prev.joined = true;
                cv.notify_all();
            }
        }
    }
    // The turn before this one goes first: of two turns the later is the one that is answered.
    let since = Instant::now();
    while before.is_some_and(|seq| rt.turn_seq.load(Ordering::SeqCst) == seq) && since.elapsed() < SEND_WAITS {
        std::thread::sleep(Duration::from_millis(20));
    }
    let cut = is_cut_sentence(&joined_text);
    let hands_on = hand_on(&joined_text, &agents);
    let sends = !cut && digest.heard.is_some() && line_word(&joined_text, &[]).is_none()
        && (on_line || matches!(hands_on, HandOn::Order | HandOn::Question) || looks_like_action_request(&joined_text, &agents));
    if !cut && !sends {
        return Some(joined_text);
    }
    let my_id = rt.cut_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
    // Close marks the end before taking this lock. A turn queued before it must not reinstall the half.
    if rt.overheard.lock().unwrap_or_else(|e| e.into_inner()).ended(&digest.call) {
        return sends.then_some(joined_text);
    }
    // He began again before these words were written down.
    let speaks = rt.speaking.lock().unwrap_or_else(|e| e.into_inner()).contains(&digest.call);
    slot.insert(digest.call.clone(), PendingCut {
        id: my_id,
        row: digest.ask_id.clone(),
        text: joined_text.clone(),
        joined: false,
        nudged_at: None,
        heard: digest.heard.clone(),
        whole: false,
        sends,
        until: speaks.then(|| Instant::now() + SEND_WAITS_WHILE_HE_SPEAKS),
    });
    let order = hands_on == HandOn::Order;
    if !order && !sends {
        let (pending, gate, asked, words, call) = (Arc::clone(&rt.pending_cut), Arc::clone(&rt.gate), cfg.clone(), joined_text.clone(), digest.call.clone());
        let _ = std::thread::Builder::new().name("voice-whole".into()).spawn(move || {
            fleetd_infra::dutyio::fold("voice-front", || {
                if ask_whole(&gate, &words, &asked) == Some(true) {
                    if let Some(cut) = pending[via].0.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&call).filter(|cut| cut.id == my_id) {
                        cut.whole = true;
                        pending[via].1.notify_all();
                    }
                }
            });
        });
    }
    let mut deadline = Instant::now() + if sends { SEND_WAITS } else { CUT_SENTENCE_WAIT };
    let mut nudged = false;
    loop {
        if rt.closing.load(Ordering::SeqCst) {
            return None;
        }
        match slot.get(&digest.call) {
            Some(p) if p.id == my_id && p.joined => {
                slot.remove(&digest.call);
                return None;
            }
            Some(p) if p.id != my_id => return None,
            Some(p) if p.whole => {
                slot.remove(&digest.call);
                return Some(joined_text);
            }
            Some(p) if p.sends => deadline = p.until.unwrap_or(deadline),
            None => return None,
            _ => {}
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if !rem.is_zero() {
            let (guard, _) = cv.wait_timeout(slot, rem).unwrap_or_else(|e| e.into_inner());
            slot = guard;
            continue;
        }
        if nudged {
            slot.remove(&digest.call);
            break;
        }
        if sends {
            slot.remove(&digest.call);
            return Some(joined_text);
        }
        // Still nothing after 8 s of silence: nudge softly once, wake nobody, keep first half for continuation.
        nudged = true;
        if let Some(p) = slot.get_mut(&digest.call) {
            p.nudged_at = Some(Instant::now());
        }
        drop(slot);
        nudge_for_the_rest(store, digest, cfg, rt, &joined_text, started);
        deadline = Instant::now() + CUT_AFTER_NUDGE_WINDOW;
        slot = lock.lock().unwrap_or_else(|e| e.into_inner());
    }
    drop(slot);
    if !order && !on_line {
        return Some(joined_text);
    }
    say_without_model(store, cfg, rt, digest, started, &joined_text, NOTHING_SENT, "half an order");
    None
}

fn nudge_for_the_rest(store: &ChatStore, digest: &LiveDigest, cfg: &FrontConfig, rt: &FrontRuntime, joined_text: &str, started: Instant) {
    let nudge = GO_ON;
    if let Ok(row_id) = append_front_reply_or_dm(store, &cfg.seat, &digest.ask_id, nudge) {
        let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        call.record_owner_turn(&digest.ask_id, joined_text, digest.via);
        call.record_front_row(&row_id, &digest.ask_id, nudge);
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    append_triage_ledger(
        store,
        &digest.ask_id,
        None,
        // Whether they were said to her is not known yet: the row has them.
        if digest.heard.is_some() { "" } else { joined_text },
        &cfg.seat,
        &[],
        Some(1.0),
        false,
        "cut sentence nudge",
        elapsed_ms,
        elapsed_ms,
        &[],
        nudge,
        "",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: reached-people: two sentences that have nothing to do with each other go out joined, as an order he never gave
    #[test]
    fn only_the_rest_of_a_half_sentence_is_joined_to_it_after_the_nudge() {
        let agents = ["lead-seat".to_owned(), "harbor-neon".to_owned()];
        for (first, next, joins) in [
            ("Tell the lead to hold the", "Release until tomorrow.", true),
            ("Tell the lead to run the", "tests on the new branch.", true),
            ("Tell the lead to finish the", "one with the red tests.", true),
            ("Tell the lead to", "cancel the release.", true),
            ("Tell the lead to wait for", "you to confirm it.", true),
            ("Tell the lead that", "I want it on Friday.", true),
            ("Tell the lead to hold the", "I think it is raining again.", false),
            ("Tell the lead to hold the", "It's cold out here.", false),
            ("Tell the lead to stop the", "No, leave it.", false),
            ("Tell the lead to stop the", "Don't.", false),
            ("Tell the lead to", "Never mind.", false),
            ("Tell the lead to ship the", "Good boy, come here.", false),
            ("Tell the lead to merge the", "Stop the tests.", false),
            ("Tell the lead to hold the", "Harbor Neon, how are you doing", false),
            ("Can you tell the lead to restart the", "Is the build green?", false),
            ("Tell the lead about the", "We should go left here.", false),
        ] {
            assert_eq!(should_join_after_nudge(first, next, &agents), joins, "{first} | {next}");
        }
    }
}
