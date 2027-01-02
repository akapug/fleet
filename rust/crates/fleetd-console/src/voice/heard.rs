//! What a microphone heard: words that may be meant for others, half a sentence that waits for its rest, and the few words the
//! code itself knows: hold on, stop, never mind.

use super::call_record::TurnSource;
use super::front::FrontRuntime;
use super::his_words::{classify_pass_policy, code_answers, hand_on, looks_like_action_request, told_to_tell, HandOn, PassPolicy};
use super::names::receivers;
use super::line::{line_of, line_word};
use super::one_loop::FirstAsk;
use super::say::say_without_model;
use super::settings::FrontConfig;
use super::text::{normalize_sentence, split_sentences_for_dedup};
use super::stream::{one_word, LlmGate};
use super::turn::Turn;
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

/// What she says to "tell him" with nobody named: no answer, so the page's clock runs on.
pub(crate) const NO_ANSWERS: [&str; 1] = [TELL_WHOM];
pub(super) const TELL_WHOM: &str = "Tell whom?";

/// One turn of his: the chat row of his words, and the way they came.
#[derive(Clone, Debug, Default)]
pub(crate) struct HisTurn {
    pub ask_id: String,
    pub via: TurnSource,
    /// The words as a microphone heard them; None: he typed them.
    pub heard: Option<Arc<Heard>>,
    /// The call they were heard in, as its page or its Call window names it. Empty: typed.
    pub call: CallKey,
}

impl HisTurn {
    /// The words were said to her: from here on they stand in the record of his words, before anything of them goes out.
    pub(super) fn said_to_her(&self) {
        if let Some(heard) = &self.heard {
            heard.keep();
        }
    }
}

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

pub(super) fn let_wait(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, his: &HisTurn, heard: &Arc<Heard>, words: String) {
    // The turn that ends now does not keep them.
    heard.taken.store(true, Ordering::SeqCst);
    let (call, row, waits) = (his.call.clone(), his.ask_id.clone(), Arc::clone(&rt.overheard));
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

/// Pending half-sentence held while waiting up to 8 s for continuation words (Contract §0e, Turn 15).
pub(super) struct PendingCut {
    id: u64,
    /// His chat row with it.
    pub(super) row: String,
    pub(super) text: String,
    pub(super) joined: bool,
    heard: Option<Arc<Heard>>,
    /// Nothing more belongs to it: the quick judge took the words for a whole sentence, he began another, or he has hung up.
    whole: bool,
    /// A sentence that looks whole and sends something waits, for this may be the end of speech and not his.
    sends: bool,
}

impl PendingCut {
    /// Whether nothing is taken from him when it goes as it stands; half an order is not sent.
    pub(super) fn goes_out(&mut self) -> bool {
        self.whole |= self.sends;
        self.sends
    }
}

/// Until when words of his that came at `since` are held before they go to an agent.
fn sends_at(rt: &FrontRuntime, call: &CallKey, since: Instant) -> Instant {
    let last = since + SEND_WAITS_WHILE_HE_SPEAKS;
    match rt.speaking.lock().unwrap_or_else(|e| e.into_inner()).get(call) {
        Some(None) => last,
        Some(Some(ended)) if *ended > since => last.min(*ended + SEND_WAITS_FOR_HIS_WORDS),
        _ => since + SEND_WAITS,
    }
}

/// The rest of the wait that words began at `since` still owe before a letter. -> false when he spoke on: it is not sent.
pub(super) fn waits_out(rt: &FrontRuntime, call: &CallKey, since: Instant, dropped: impl Fn() -> bool) -> bool {
    while !dropped() && Instant::now() < sends_at(rt, call, since) {
        std::thread::sleep(Duration::from_millis(20));
    }
    !dropped()
}

/// One place for each way his words come in ([`TurnSource`]): half a sentence of the page is never ended by phone.
/// And one for each call ([`HisTurn::call`]): what is found of the whole sentence never reaches words of another call.
pub(super) type PendingCuts = Arc<[(Mutex<HashMap<CallKey, PendingCut>>, Condvar); 2]>;

/// At the end of his words: he said no more for [`CUT_SENTENCE_WAIT`].
pub(super) const BROKE_OFF: &str = "...";

/// Of 28 made pairs, 14 of them the rest of the order, it was wrong on one: it kept a reason apart (1-1).
const REST_RULE: &str = "The owner of a team of software agents gives an order on the phone. Right after it the phone hears him say something more. Does that belong to the order?\nrest: it goes on with the order: until when, where, which one, why, what else is to be done with it, or what is wrong with the thing.\nown: it is about something else: a question to the assistant, a remark about the day, thanks, or words to a person or an animal near him.\nWhen in doubt: own.\nAnswer with one word: rest or own.";

const WHOLE_RULE: &str = "A person speaks to a voice assistant and has just paused. Below is what was heard so far. Is it a whole sentence or question that can be answered as it stands, or does it break off in the middle? An end such as \"and all that\", \"or whatever\", \"for me\", \"right now\" or \"what that is\" is whole; a start such as \"I would like to know who\" or \"I want to talk about\" is broken. If in doubt: broken. Answer with one word: whole or broken.";

/// Of 59 made sentences to her and the 37 of a kept call it took none for words to others, of 42 to others it found
/// 37.
const NEAR_RULE: &str = "A man is on a phone call with a machine that can only talk: it tells him about his work, answers questions and passes his orders on. The call stays open while he lives his day, so the phone also hears what he says to people and animals near him. Say to whom the words are said.\nother: words that only somebody standing near him can be meant by: he names or pets them, hands them something, orders food or pays, sends them to do something with their hands or body, or speaks of their shoes, food, room, car or family.\nmachine: everything else: questions, remarks on what the machine said or how it sounds, talk about his own day, work, greetings. When in doubt: machine.\nAnswer with one word: other or machine.";

/// [`NEAR_RULE`] for words behind a question of the agent on the line. Of 29 made answers it took none for words to
/// others, and of 23 made sentences to others it found all.
const NEAR_ANSWER_RULE: &str = "A man is on a phone call with an agent, a machine that can only talk and work on a computer. The agent has just asked him the question below. The call stays open while he lives his day, so the phone also hears what he says to people and animals near him. Say whether his words are for the agent.\nother: words that do not fit the question at all and that only somebody standing near him can be meant by: he pets or names them, hands them something, orders food or pays, or sends them to do something with their hands or body.\nanswer: everything else: a choice, a yes or a no in any form, what is to be done with the thing it asked about, a doubt, a question back, another order. When in doubt: answer.\nAnswer with one word: other or answer.";

/// [`VoiceFront::whole`], also for words that no call holds yet.
pub(super) fn ask_whole(gate: &LlmGate, words: &str, cfg: &FrontConfig) -> Option<bool> {
    let _permit = gate.try_acquire()?;
    Some(one_word(WHOLE_RULE, words, cfg)?.starts_with("whole"))
}

/// Of 38 made sentences of news it knew all, and of 35 others, sums and small talk, it took 6 for news: those are looked up (1-1).
const NEWS_RULE: &str = "A man talks on the phone with a machine that looks after his projects, agents and computers. It has looked nothing up for this answer. Below are his words and one sentence of its answer. Could only his own records show whether that sentence is true?\nnews: yes, it takes a look at his records: how one of his projects, agents, computers, tasks, lanes or plans is, what it does, did or waits for, how many or how much of something he has, what it costs him, when something of his was or will be.\nother: no: a sum, a fact or advice that anybody can know, what a word means, the day, the name of a lead, an opinion, a greeting, a word about his own day, a question, what the machine itself is or can do.\nWhen in doubt: news. Answer with one word: news or other.";

/// Whether `sentence`, which she writes to his `words` without a look, tells how something of his stands. No word of the model is a yes.
pub(super) fn tells_news(gate: &LlmGate, words: &str, sentence: &str, cfg: &FrontConfig) -> bool {
    let asked = format!("He says: {words}\nIts sentence: {sentence}");
    !gate.acquire_sparing(NEAR_WAITS).and_then(|_permit| one_word(NEWS_RULE, &asked, cfg)).is_some_and(|said| said.starts_with("other"))
}

/// Of 63 made faults, wishes, reminders and orders it found 59, and of 41 remarks about his day, praise and
/// questions it took none for one.
const WORK_RULE: &str = "The owner of a team of software agents speaks with his voice assistant on the phone. What do his words ask for, taken as a whole?\nwork: he tells of something that is broken, annoying or went wrong in a page, in a program or in the assistant (\"you are too loud\", \"the letter came twice\"); or wants something made, changed, stopped, tested or taken care of by somebody; or says how the assistant should or could be, sound or speak; or wants to be reminded, woken, called or told once something happens.\nask: he wants to know or hear something: how it stands, why it is so, what was done.\ntalk: he praises, thanks, tells of his own day, his house or his family, thinks aloud, says that something is good now, or his sentence breaks off before it says what is wanted.\nWords like wrong, broken, want, should or make sure decide nothing by themselves. Answer with one word: work, ask or talk.";

/// Of 30 made long talks with one sentence of work it named a sentence in all, and in 11 of 30 without one too:
/// [`WORK_RULE`] has the last word on the sentence it names.
const WHICH_RULE: &str = "The owner of a team of software agents speaks with his voice assistant on the phone. His sentences are numbered. Which of them asks for work?\nwork: he tells of something that is broken or annoying now, or wants something made, changed, stopped, tested or taken care of by somebody.\nno work: he wants to know how it stands, praises, thanks, tells of the past, thinks aloud, says that something is good now.\nWords like wrong, broken, want, should or make sure decide nothing by themselves. Answer with the number of the first sentence that asks for work, or 0 when none does.";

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
const LONG_TALK: usize = 50;

pub(super) fn what_he_wants(gate: &LlmGate, words: &str, cfg: &FrontConfig) -> Wants {
    let whole = asks_for(gate, words, cfg);
    let holds_work = || {
        let said = split_sentences_for_dedup(words);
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

const SINCE_RULE: &str = "The owner of a team of software agents speaks with his voice assistant on the phone. An order of his has gone out to an agent. What do his words now do with that order?\nback: he no longer wants it, puts it off, wants it stopped, or says not to send it.\nagain: he only says that he asked for it already, scolds that he has to say it twice, or says the same once more.\nnew: everything else: he adds something, asks for something else, answers the assistant, praises, thanks or talks. When the assistant's last words end with an offer or a question and he says no to that, it is new too. When in doubt: new.\nAnswer with one word: back, again or new.";

/// What his words do with an order of his that went out before them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Since {
    TakenBack,
    SaidAgain,
    New,
    /// No word came in time.
    Unheard,
}

/// By their form "Not now." and "I told you to." are the same, so the quick model says it. `she_said`: her last words, which they may answer.
pub(super) fn since_it_went(gate: &LlmGate, order: &str, she_said: &str, words: &str, cfg: &FrontConfig) -> Since {
    let asked = format!("His order: {order}\nThe assistant said last: {she_said}\nHe says now: {}", words.replace('\n', " "));
    match gate.acquire_sparing(NEAR_WAITS).and_then(|_permit| one_word(SINCE_RULE, &asked, cfg)).unwrap_or_default() {
        said if said.starts_with("back") => Since::TakenBack,
        said if said.starts_with("again") => Since::SaidAgain,
        said if said.starts_with("new") => Since::New,
        _ => Since::Unheard,
    }
}

/// Whether his words were said to somebody near him: one word of the quick model, asked while the other one writes the answer.
pub(crate) struct SaidNear(mpsc::Receiver<bool>);

impl SaidNear {
    /// `question`: what the agent on the line has just asked him, which they may answer.
    /// Not asked while the last free place at the model would go for it: his own next words may need that one.
    pub(super) fn ask(gate: &Arc<LlmGate>, cfg: &FrontConfig, words: &str, question: Option<&str>) -> Self {
        let (tell, word) = mpsc::channel();
        let (rule, asked) = match question {
            Some(question) => (NEAR_ANSWER_RULE, format!("The agent has just asked: {question}\nHe says: {words}")),
            // Not what she said last: with it this rule found 74 of 100 such sentences, without it nine in ten.
            None => (NEAR_RULE, format!("He says: {words}")),
        };
        let (gate, cfg) = (Arc::clone(gate), cfg.clone());
        let asks = move || {
            let said = gate.acquire_sparing(NEAR_WAITS).and_then(|_permit| one_word(rule, &asked, &cfg));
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

/// Back after hanging up on an answer, he names nothing new: he greets, or asks for the answer.
pub(super) fn asks_for_the_unheard(words: &str, receivers: &[String]) -> bool {
    const NO_NEWS: &[&str] = &["sorry", "something", "anything", "answer", "heard", "missed", "back", "what", "was", "were", "did", "do", "say", "said", "saying", "tell", "about", "please", "and", "so", "the", "your", "again", "just", "asked", "a", "question"];
    let norm = normalize_sentence(words);
    let bare = norm.split(' ').filter(|w| !NO_NEWS.contains(w)).collect::<Vec<_>>().join(" ");
    hand_on(words, receivers) == HandOn::No && !takes_it_back(words) && is_pure_small_talk(&bare)
}

/// Join a mid-thought cut sentence across turns (Contract §0e, Turn 15):
/// waits up to 8 s in silence for the owner's continuation; if none arrives, she answers it as it stands, and
/// nobody gets a letter of it ([`Giving::of`]). A whole sentence by the quick judge does not wait.
/// Words by microphone that send something wait too, though they look whole ([`SEND_WAITS`]), and then go as they stand.
pub(super) fn maybe_join_cut_sentence(
    store: &ChatStore,
    utterance: &str,
    his: &HisTurn,
    cfg: &FrontConfig,
    rt: &FrontRuntime,
    started: Instant,
    ahead: &mut Option<FirstAsk>,
) -> Option<String> {
    let via = his.via as usize;
    let (lock, cv) = &rt.pending_cut[via];
    let agents: Vec<String> = fleetd_chat::roster::roster_checked(store).0.keys().cloned().collect();
    // On a straight line all he says goes out, so half of it is like half an order: not sent, and he hears that.
    let on_line = line_of(rt, his).is_some();
    let (mut joined_text, mut before) = (utterance.trim().to_owned(), None);
    // While a whole order waits he says something else, or the rest of it: the quick judge says which. No word of it: something else.
    let order = lock.lock().unwrap_or_else(|e| e.into_inner()).get(&his.call).filter(|prev| prev.sends && !prev.joined).map(|prev| prev.text.clone());
    let own = order.is_some_and(|order| {
        let said = format!("His order: {order}\nThen: {}", joined_text.replace('\n', " "));
        !rt.gate.acquire_sparing(NEAR_WAITS).and_then(|_permit| one_word(REST_RULE, &said, cfg)).unwrap_or_default().starts_with("rest")
    });
    {
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.get_mut(&his.call) {
            if prev.sends && (takes_it_back(&joined_text) || is_halt(&joined_text)) {
                prev.joined = true;
                cv.notify_all();
                drop(slot);
                rt.turn_seq.fetch_add(1, Ordering::SeqCst);
                say_without_model(store, cfg, rt, his, started, &joined_text, NOTHING_SENT, "taken back before it went");
                return None;
            } else if prev.sends && !prev.joined && own {
                prev.whole = true;
                before = Some(rt.turn_seq.load(Ordering::SeqCst));
                cv.notify_all();
            } else if !prev.joined {
                joined_text = format!("{} {}", prev.text.trim(), joined_text);
                if let (Some(heard), Some(half)) = (&his.heard, &prev.heard) {
                    heard.ends(half);
                }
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
    let sends = !cut && his.heard.is_some() && line_word(&joined_text, &[]).is_none()
        && (on_line || matches!(hands_on, HandOn::Order | HandOn::Question) || looks_like_action_request(&joined_text, &agents));
    if !cut && !sends {
        return Some(joined_text);
    }
    let my_id = rt.cut_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
    // Close marks the end before taking this lock. A turn queued before it must not reinstall the half.
    if rt.overheard.lock().unwrap_or_else(|e| e.into_inner()).ended(&his.call) {
        return sends.then_some(joined_text);
    }
    slot.insert(his.call.clone(), PendingCut {
        id: my_id,
        row: his.ask_id.clone(),
        text: joined_text.clone(),
        joined: false,
        heard: his.heard.clone(),
        whole: false,
        sends,
    });
    // The model is asked within the wait, and nothing of it is spoken or sent before its end. He goes on: it is given up, and asked
    // again with the whole.
    if sends && !on_line && !code_answers(&joined_text, &agents) {
        *ahead = Some(FirstAsk::of(&Turn { store, owner_name: "", cfg, rt, his, words: &joined_text, started }));
    }
    // "How is the build going" is whole, though it ends like half of one. Of orders it took 7 of 12 halves for whole, so it is not asked.
    if cut && hands_on != HandOn::Order {
        let (pending, gate, asked, words, call) = (Arc::clone(&rt.pending_cut), Arc::clone(&rt.gate), cfg.clone(), joined_text.clone(), his.call.clone());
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
    let names = || receivers(store, &rt.names.get(store, &cfg.lead));
    let may_look = sends && !on_line && {
        let names = names();
        hand_on(&joined_text, &names) == HandOn::No && classify_pass_policy(&joined_text, &names) != PassPolicy::OwnerPass && told_to_tell(&joined_text, &names).is_none()
    };
    let (since, mut deadline) = (Instant::now(), Instant::now() + CUT_SENTENCE_WAIT);
    loop {
        if rt.closing.load(Ordering::SeqCst) {
            return None;
        }
        match slot.get(&his.call) {
            Some(p) if p.id == my_id && p.joined => {
                slot.remove(&his.call);
                return None;
            }
            Some(p) if p.id != my_id => return None,
            Some(p) if p.whole => {
                slot.remove(&his.call);
                return Some(joined_text.trim_end_matches(BROKE_OFF).to_owned());
            }
            Some(p) if p.sends => {
                if let Some(ask) = ahead.as_mut().filter(|ask| may_look && ask.only_reads()) {
                    ask.owes = Some(since);
                    slot.remove(&his.call);
                    return Some(joined_text);
                }
                deadline = sends_at(rt, &his.call, since);
            }
            None => return None,
            _ => {}
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if !rem.is_zero() {
            let nap = if may_look { rem.min(Duration::from_millis(20)) } else { rem };
            let (guard, _) = cv.wait_timeout(slot, nap).unwrap_or_else(|e| e.into_inner());
            slot = guard;
            continue;
        }
        slot.remove(&his.call);
        if sends {
            return Some(joined_text);
        }
        if !on_line {
            return Some(format!("{}{BROKE_OFF}", joined_text.trim_end_matches(['.', ' '])));
        }
        break;
    }
    drop(slot);
    say_without_model(store, cfg, rt, his, started, &joined_text, NOTHING_SENT, "half an order");
    None
}

/// Greetings, thanks and "can you hear me": nothing in them is for an agent.
pub(crate) fn is_pure_small_talk(utterance: &str) -> bool {
    let norm = normalize_sentence(utterance);
    if norm.is_empty() {
        return true;
    }
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.len() > 14 {
        return false;
    }
    const SMALL_WORDS: &[&str] = &[
        "hey", "hi", "hello", "thanks", "thank", "you", "ok", "okay", "great", "awesome", "cool",
        "nice", "good", "all", "done", "bye", "goodbye", "hear", "me", "can", "that", "thats", "s",
        "is", "it", "for", "now", "alright", "sure", "yes", "yeah", "yep", "no", "nope", "got",
        "sounds", "like", "this", "going", "hm", "hmm", "well", "know", "i", "testing", "morning", "evening", "night", "please",
    ];
    matches!(norm.as_str(), "how are you" | "how are you doing" | "see you" | "talk later") || words.iter().all(|w| SMALL_WORDS.contains(w))
}

/// "Tell the lead to stop the tests. No, wait, never mind.": the last thing he says takes back what stood before it.
pub(crate) fn takes_it_back(utterance: &str) -> bool {
    let text = normalize_sentence(
        utterance
            .split(['.', ',', ';', '!', '?', '\u{2014}', '\n'])
            .rfind(|c| c.chars().any(char::is_alphanumeric) && !matches!(c.trim().to_ascii_lowercase().as_str(), "please" | "thanks" | "thank you"))
            .unwrap_or(""),
    );
    let words: Vec<&str> = text.split_whitespace().filter(|w| *w != "wait").collect();
    let last = words[lead_in(&words).0..].join(" ");
    let last = [" please", " for now", " then"].iter().find_map(|tail| last.strip_suffix(tail)).unwrap_or(&last);
    matches!(last, "never mind" | "nevermind" | "never mind that" | "forget it" | "forget that" | "scratch that" | "cancel that" | "dont send it" | "dont send that")
}

/// How many words before the clause's own start only lead in to it, and whether they ask politely ("can you ...").
pub(super) fn lead_in(words: &[&str]) -> (usize, bool) {
    const PHRASES: &[(&[&str], bool)] = &[
        (&["i", "want", "you", "to"], true),
        (&["i", "need", "you", "to"], true),
        (&["i", "would", "like", "you", "to"], true),
        (&["id", "like", "you", "to"], true),
        (&["go", "ahead", "and"], false),
        (&["maybe", "you", "can"], true),
        (&["maybe", "you", "could"], true),
        (&["maybe", "you", "should"], true),
        (&["can", "you"], true),
        (&["could", "you"], true),
        (&["would", "you"], true),
        (&["will", "you"], true),
    ];
    const SINGLE: &[&str] = &[
        "please", "then", "and", "so", "okay", "ok", "now", "also", "just", "yes", "yeah", "yep", "no", "well", "hey", "hi",
        "alright", "right", "actually", "oh", "uh", "um", "first", "next", "lastly", "great", "good", "thanks", "cool", "sure",
        "perfect", "hmm", "maybe", "perhaps",
    ];
    let (mut at, mut polite) = (0, false);
    loop {
        if let Some((phrase, asks)) = PHRASES.iter().find(|(phrase, _)| words[at..].starts_with(phrase)) {
            at += phrase.len();
            polite |= asks;
        } else if words.get(at).is_some_and(|w| SINGLE.contains(w)) {
            at += 1;
        } else {
            return (at, polite);
        }
    }
}

/// True when the owner asked the voice to pause ("hold on", "one second", "hang on") so returning
/// answers wait until he speaks again (Contract §0e).
pub(crate) fn is_hold_phrase(utterance: &str) -> bool {
    let norm = normalize_sentence(utterance);
    const HOLDS: &[&str] = &[
        "hold on",
        "hold on a second",
        "hold on one second",
        "hold on a sec",
        "one second",
        "one sec",
        "just a second",
        "just a sec",
        "hang on",
        "hang on a second",
        "wait a second",
        "wait a sec",
        "give me a second",
        "give me a sec",
        "give me a moment",
        "one moment",
    ];
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = words[lead_in(&words).0..].join(" ");
    // "Hold on, let me cross the street" is one too; "hold on that release" and "hold on, what was that?" are not.
    HOLDS.iter().any(|hold| {
        said.strip_prefix(hold).is_some_and(|rest| {
            rest.is_empty() || [" please", " let me ", " im ", " i have to ", " i need to ", " i gotta "].iter().any(|go| rest.starts_with(go))
        })
    })
}

/// Detect a sentence cut off mid-thought (Contract §0e #4, Turn 15):
/// `"And just making sure any changes I'm requesting are being"`.
pub(crate) fn is_cut_sentence(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Explicit trailing punctuation that clearly indicates mid-thought.
    if trimmed.ends_with(',')
        || trimmed.ends_with(';')
        || trimmed.ends_with(':')
        || trimmed.ends_with('—')
        || trimmed.ends_with('-')
        || trimmed.ends_with("...")
    {
        return true;
    }
    let ends_terminal = trimmed.ends_with('.') || trimmed.ends_with('?') || trimmed.ends_with('!');
    // "... twelve hours or so" is an end, though it ends like half of one.
    let norm = format!(" {}", normalize_sentence(trimmed));
    if [" or so", " and so on", " and so forth", " or not", " or something"].iter().any(|end| norm.ends_with(end)) {
        return false;
    }
    let last_word = trimmed
        .trim_end_matches(|c: char| !c.is_alphanumeric() && c != '\'')
        .split_whitespace()
        .last()
        .unwrap_or("")
        .to_ascii_lowercase();
    if last_word.is_empty() {
        return false;
    }
    // Words that ALWAYS demand a following word even if STT appended a period.
    const STRICT_DANGLING: &[&str] = &[
        "being", "the", "a", "an", "and", "or", "but", "because", "of", "with", "my", "your",
        "our", "their", "into", "from", "which", "whether", "unless", "although", "while",
    ];
    if STRICT_DANGLING.contains(&last_word.as_str()) {
        return true;
    }
    if ends_terminal {
        return false;
    }
    // Unpunctuated utterance ending on a continuation / auxiliary / preposition word.
    const UNPUNCT_DANGLING: &[&str] = &[
        "are", "is", "was", "were", "be", "been", "am", "to", "that", "who", "in", "on", "for",
        "by", "about", "at", "as", "his", "her", "this", "these", "those", "have", "has", "had",
        "will", "would", "should", "could", "can", "may", "might", "must", "if", "when", "so",
        "just", "also", "still", "not", "very", "really", "trying", "getting", "making", "going",
        "asking", "telling", "wanting",
    ];
    UNPUNCT_DANGLING.contains(&last_word.as_str())
}

/// Beside a word for the line these carry nothing for anybody.
pub(super) const POLITE: &[&str] = &[
    "thanks", "thank", "you", "very", "much", "okay", "ok", "great", "cool", "good", "alright", "right", "well", "so", "now", "then", "please", "hey", "hi", "um", "uh", "perfect",
];

/// Whether he only says that what he said before was for her, whose seat is `her`.
pub(crate) fn says_it_was_for_her(utterance: &str, her: &str) -> bool {
    let norm = normalize_sentence(utterance);
    let words: Vec<&str> = norm.split(' ').filter(|w| !her.split('-').any(|name| name.eq_ignore_ascii_case(w))).collect();
    let (leads, said) = words.split_at(lead_in(&words).0);
    match said.join(" ").as_str() {
        "i was talking to you" | "im talking to you" | "i meant you" | "that was for you" | "i was asking you" => true,
        said => said == "you" && leads.iter().any(|w| matches!(*w, "yes" | "yeah" | "yep")),
    }
}

/// Whether he only tells the voice to wait or to be quiet.
pub(crate) fn is_halt(utterance: &str) -> bool {
    let norm = normalize_sentence(utterance);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let said = &words[lead_in(&words).0..];
    said.iter().any(|w| matches!(*w, "wait" | "stop" | "quiet" | "enough" | "shh")) && said.iter().all(|w| matches!(*w, "wait" | "stop" | "quiet" | "enough" | "shh" | "be" | "it" | "that" | "talking" | "please" | "now" | "no" | "okay"))
}
