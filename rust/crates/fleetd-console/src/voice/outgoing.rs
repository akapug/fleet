//! What goes out for him: whether, to whom, in which words, once, and the question it becomes.
//!
//! His words go out as he said them; hers at most behind them, marked as hers. What he orders, known by the form of his words, stands in his name, word for word; all else is
//! her row and quotes him.

use super::after_call::pacific_clock;
use super::answers::watch;
use super::call_record::{order_key, OpenQuestion, TurnSource};
use super::heard::{BROKE_OFF, is_hold_phrase, is_pure_small_talk, since_it_went, takes_it_back, what_he_wants, Since, Wants};
use super::his_words::{
    all_named_in, asks_her_to, classify_pass_policy, first_named, hand_on, handed_to, hands_to_him, has_consent_word, is_question, looks_like_action_request, named_in, nobody_beside,
    told_to_tell, wants_somebody_asked, HandOn, PassPolicy,
};
use super::names::{agent_by_name, receivers, spoken_seat_label, Named};
use super::say::PLAIN_FAILURE_LINE;
use super::settings::{FrontConfig, DEFAULT_FRONT_ROOM};
use super::text::{clip_chars, normalize_sentence, single_line, split_sentences_for_dedup};
use super::turn::Turn;
use fleetd_chat::post::{post, PostOptions};
use fleetd_chat::store::{slug, ChatStore};
use std::cell::OnceCell;
use std::collections::HashSet;
use std::sync::atomic::Ordering;

/// The same order of his to the same agent within this time is one.
const DUPLICATE_ORDER_WINDOW_MS: u64 = 60_000;
/// What an item of the call sheet is that is no wish of his: his take-back, and his words to the agent on the line.
const TOOK_BACK: &str = "took it back from";
const ON_THE_LINE: &str = "on the line with";
/// How she asks whether an agent shall leave what he may no longer want, and how his yes is known.
const THAT_WENT: &str = "That went to ";
const LEAVE_IT: &str = " leave it?";
const ON_ITS_WAY: &str = "That is already on its way.";

pub(super) struct Addressee {
    pub room: String,
    pub seat: String,
    /// The project he named, when this is its lead.
    pub project: Option<String>,
    /// The name he hears.
    pub label: String,
    /// It can not answer now.
    pub rests: bool,
}

pub(super) struct NoAgent {
    /// Nobody has the name, nor one that sounds like it.
    pub unknown: bool,
    /// It is known and can not be reached, so the fleet lead may stand in for it.
    pub away: bool,
    /// What he hears of it.
    pub why: String,
}

/// The agent of that name.
pub(super) fn addressee(store: &ChatStore, cfg: &FrontConfig, name: &str) -> Result<Addressee, NoAgent> {
    let no = |why: String| NoAgent { unknown: false, away: false, why };
    let room = require_forward_room(store, &cfg.room).map_err(|why| no(format!("I can not reach anybody just now: {why}.")))?;
    let named = FrontConfig { lead: resolve_lead(store, cfg, &room).unwrap_or_default(), ..cfg.clone() };
    let (seat, project) = match agent_by_name(store, &named, name) {
        Named::Agent { seat, project } => (seat, project),
        Named::Several(some) => return Err(no(format!("Did you mean {}?", some.join(" or ").replace('-', " ")))),
        Named::NoLead(project) => return Err(NoAgent { away: true, ..no(format!("{project} has no lead I can reach.")) }),
        Named::Nobody => return Err(NoAgent { unknown: true, ..no(format!("I know nobody named {name}.")) }),
    };
    let label = spoken_seat_label(store, &named.lead, &seat);
    Ok(Addressee { room, rests: seat_rests(store, &seat), seat, project, label })
}

/// The agent of that name, or the fleet lead in its place while it can not answer: then with what he hears of that.
fn whoever_can(turn: &Turn, name: &str) -> Result<(Addressee, String), String> {
    let lead = |why: &str| {
        let to = addressee(turn.store, turn.cfg, "lead").map_err(|no| format!("{NO_WAY}{}", no.why))?;
        Ok((to, format!("{}, so it went to the lead. ", why.trim_end_matches('.'))))
    };
    match addressee(turn.store, turn.cfg, name) {
        Ok(to) if to.rests && !is_lead(name) && to.label != "The fleet lead" => lead(&format!("{} can not answer now", to.label)),
        Ok(to) => Ok((to, String::new())),
        Err(no) if no.away => lead(&no.why),
        Err(no) if no.unknown && is_lead(name) => Err(format!("{NO_WAY}there is no lead.")),
        Err(no) if no.unknown => Err(format!("not sent: no agent is called {name}. Take a name from the list above, or lead for the fleet lead.")),
        Err(no) if no.why.ends_with('?') => Err(format!("not sent: {} Ask him that.", no.why)),
        Err(no) => Err(format!("{NO_WAY}{}", no.why)),
    }
}

/// Its seat, or the name itself where it is nobody's alone.
fn seat_of(turn: &Turn, name: &str) -> String {
    addressee(turn.store, turn.cfg, if is_lead(name) { "lead" } else { name }).map_or_else(|_| name.to_owned(), |to| to.seat)
}

fn is_lead(name: &str) -> bool {
    matches!(name.trim().to_ascii_lowercase().as_str(), "" | "lead" | "the lead" | "fleet lead" | "the fleet lead")
}

/// What an agent is given of him, word for word.
#[derive(Clone)]
pub(super) struct HisWords {
    pub now: String,
    /// Which way they came in.
    via: TurnSource,
    /// Her question that they may answer: "Yes." is another order each time.
    answers: String,
    /// What she adds ([`she_adds`], [`of_card`]), and what was said before.
    card: String,
}

impl HisWords {
    /// These words and nothing beside them.
    pub(super) fn alone(turn: &Turn) -> Self {
        Self { now: turn.words.to_owned(), via: turn.his.via, answers: String::new(), card: String::new() }
    }

    /// With what was said before them: what "that" is stands there, whether they lean on it or not.
    fn of(turn: &Turn, she_said: &str) -> Self {
        let said = turn.rt.call.lock().unwrap_or_else(|e| e.into_inner()).he_said_before(&turn.his.ask_id, turn.his.via);
        let mut he: Vec<String> = said.into_iter().filter(|t| !is_pure_small_talk(t) && !is_hold_phrase(t)).take(2).collect();
        he.reverse();
        let answers = if she_said.ends_with('?') { she_said.to_owned() } else { String::new() };
        Self { answers, card: said_just_before(&he, she_said), ..Self::alone(turn) }
    }
}

/// Which card his words decide, as she named it ("card: TITLE"): "take the first one" says it to nobody.
pub(super) fn of_card(hers: &str) -> String {
    let title = hers.trim().split_once(':').filter(|(head, _)| head.trim().eq_ignore_ascii_case("card")).map(|(_, title)| single_line(&title.replace('@', "")));
    title.filter(|title| !title.is_empty()).map(|title| format!(" (voice-front: this is about the card \"{}\")", clip_chars(&title, 160))).unwrap_or_default()
}

/// What "that" in his words is, in hers: a line of its own behind them, so that nobody takes it for his.
fn she_adds(said: &str) -> String {
    let said = clip_chars(&single_line(&said.replace('@', "").replace("'\"'\"'", "'")), 800);
    if said.is_empty() { said } else { format!("\nvoice-front adds: {said}") }
}

/// What "that" in his words may be: his turns before this one, oldest first, and what she had told him since, marked as said before.
fn said_just_before(he: &[String], she: &str) -> String {
    let clean = |said: &str, most| clip_chars(&single_line(&said.replace('@', "")), most);
    let he: String = he.iter().map(|he| format!(" He: \"{}\"", clean(he, 300))).collect();
    let she = if she.is_empty() { String::new() } else { format!(" She had just told him: \"{}\"", clean(she, 600)) };
    if he.is_empty() && she.is_empty() { String::new() } else { format!("\nvoice-front, what was said just before, not part of what he says now:{he}{she}") }
}

/// Whom "him" means: whoever his last words named, else her last answer, else his words before. One word of a name ("land") counts
/// only where he hands something on. The inner None: nobody. None: he says no "him".
fn whom_he_means(turn: &Turn, receivers: &[String]) -> Option<Option<String>> {
    if !hands_to_him(turn.words, receivers) {
        return None;
    }
    let others: Vec<String> = receivers.iter().filter(|r| !r.eq_ignore_ascii_case(&turn.cfg.seat)).cloned().collect();
    let call = turn.rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let mut said = call.he_said_before(&turn.his.ask_id, turn.his.via);
    said.insert(said.len().min(1), call.last_spoken().unwrap_or_default());
    let whole = |name: &str| name == "lead" || name.contains(' ') || others.iter().any(|r| r.eq_ignore_ascii_case(name));
    // "Tell them to fix that" with nobody named, or several in one breath: whoever does the work, so the lead.
    let them = normalize_sentence(turn.words).split(' ').collect::<Vec<_>>().windows(2).any(|two| matches!(two, ["tell" | "ask" | "let", "them"]));
    let mut one = said.iter().map(|t| (t, all_named_in(t, &others))).filter(|(t, names)| names.first().is_some_and(|name| whole(name) || hand_on(t, &others) != HandOn::No));
    Some(one.next().and_then(|(_, mut names)| (!them || names.len() == 1).then(|| names.swap_remove(0))).or_else(|| them.then(|| "lead".to_owned())))
}

/// In whose name a row stands, and what he hears of it later.
#[derive(Clone, Copy)]
pub(super) enum As<'a> {
    /// His order, word for word, in his name.
    Order,
    /// The same, to the agent he is on a straight line with.
    Line,
    /// Hers: it quotes him, and says why it comes.
    Quoted(&'a str),
    /// The same, to whom his order went that he takes back.
    Back(&'a str),
}

/// Give `to` his words. -> the question that is out now, for the caller to [`watch`], or what he hears of why nothing was sent.
pub(super) fn send(turn: &Turn, words: &HisWords, to: &Addressee, how: As) -> Result<OpenQuestion, String> {
    let (cfg, his) = (turn.cfg, turn.his);
    let call = || turn.rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let quoted = matches!(how, As::Quoted(_));
    let whole = if quoted { format!("{} {}", words.answers, words.now) } else { words.now.clone() };
    let (key, once) = (order_key(&to.seat, &whole, words.via), !matches!(how, As::Back(_)));
    if once && !call().reserve_order(&key, DUPLICATE_ORDER_WINDOW_MS) {
        return Err(ON_ITS_WAY.to_owned());
    }
    // Before anything of them goes out they stand in the record of his words.
    his.said_to_her();
    let (seat, now) = (&to.seat, &words.now);
    let (from, origin, text) = match how {
        As::Quoted(why) | As::Back(why) => {
            let text = format!("@{seat} [ACT] voice-front, on the line with the owner. {}: \"{}\" ({why}).{}", words.via.he_said(), now.replace('@', ""), words.card);
            (cfg.seat.as_str(), words.via.seat_origin(), text)
        }
        _ => (turn.owner_name, words.via.origin(), format!("@{seat} [ACT] [voice] {now}{}", words.card)),
    };
    let opts = PostOptions { origin: Some(origin.into()), ..Default::default() };
    let row = match post(turn.store, &to.room, from, &text, &opts) {
        Ok(row) => row.id.unwrap_or_default(),
        Err(e) => {
            if once {
                call().release_order(&key);
            }
            return Err(format!("I could not post that to #{}: {e}.", to.room));
        }
    };
    let about = single_line(now);
    let mut call = call();
    if once {
        call.confirm_order(&key, &row);
    }
    let what = match how {
        As::Quoted(_) => "asked",
        As::Back(_) => TOOK_BACK,
        As::Line => ON_THE_LINE,
        As::Order => "passed to",
    };
    let item = call.add_item(&about, &format!("{what} {seat}"), &his.ask_id, Some(row.clone()));
    Ok(OpenQuestion { item, line_seat: matches!(how, As::Line).then(|| seat.clone()), row_id: row, about, window: call.window_of(&his.ask_id).cloned(), call: his.call.name.clone() })
}

/// He spoke on before she had answered: to whom the words above went. His order the code sends behind her, one letter behind the other.
pub(super) fn went_meanwhile(turn: &Turn) -> Option<String> {
    let (names, since, mut seen) = (receivers(turn.store, &turn.rt.names.get(turn.store, &turn.cfg.lead)), std::time::Instant::now(), 0);
    loop {
        let sheet = turn.rt.call.lock().unwrap_or_else(|e| e.into_inner());
        let (wish, items) = sheet.last_wish(&turn.his.ask_id, |_| false).filter(|_| sheet.recent_turns(Some(&turn.his.ask_id)).last().is_some_and(|(said, _)| said.role == "user"))?;
        drop(sheet);
        let to: Vec<String> = items.iter().filter_map(|item| Some(spoken_seat_label(turn.store, &turn.cfg.lead, item.what.rsplit(' ').next()?))).collect();
        let goes = classify_pass_policy(&wish, &names) == PassPolicy::OwnerPass || hand_on(&wish, &names) == HandOn::Question || told_to_tell(&wish, &names).is_some();
        if to.len() == seen && (seen > 0 || !goes) || since.elapsed() >= std::time::Duration::from_millis(500) { return (!to.is_empty()).then(|| format!("; what he said above has gone to {}, so send it no more", and(&to.iter().map(String::as_str).collect::<Vec<_>>()))); }
        seen = to.len();
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// What went out in a turn of his, and to whom.
pub(super) struct Given {
    pub to: Addressee,
    pub question: OpenQuestion,
}

/// What a turn of his wants done with his words, as far as the code can tell from their form. The small model says the rest, once and
/// only when it is asked for.
pub(super) struct Giving<'a> {
    turn: &'a Turn<'a>,
    pub his: HisWords,
    policy: PassPolicy,
    hand: HandOn,
    /// Whom "him" is ([`whom_he_means`]).
    him: Option<Option<String>>,
    /// Whom his words name.
    to: Option<String>,
    /// Why nothing goes out in this turn.
    no: Option<&'static str>,
    /// He asks for something to be done, and names nobody.
    work: bool,
    after_her_question: bool,
    /// He says yes, or ends a sentence he began: what was said before is what he means.
    goes_on: bool,
    /// That an agent should hear of it is a guess: he orders nothing, has nobody asked and says no yes to a question of hers.
    guessed: bool,
    judged: OnceCell<Wants>,
    /// He has her tell somebody by a name nobody here has: that is the lead.
    by_no_name: bool,
    /// The seats he names in these words: those he hands something to, or else all he speaks of.
    named: Vec<String>,
    /// He hands it to them: nobody else gets it, and nobody he only speaks of.
    hands: bool,
    /// Those of them that these very words hand it to: none may stay without it and he not know.
    each: Vec<String>,
    /// "Worker one or the lead": one of them is enough.
    either: bool,
    /// The names of all who can get something.
    receivers: Vec<String>,
    /// He comes back to a wish of his that went to nobody ("I just told you to"), or answers her question about it. "Not now." and
    /// "Leave it." have the same form, so the code sends nothing for it: she does, or nobody, and hers is not held.
    again: bool,
    /// A question that she can look up.
    asks_her: bool,
    /// The seats that her last question named: his yes means them.
    offered: Vec<String>,
    /// His wish of a moment ago, when it went out and these words only come back to it.
    went: Option<Went>,
}

pub(super) struct Went {
    wish: String,
    to: Vec<Had>,
    at: String,
    now: Now,
}

/// Who got it: the name he hears, the row, and how to reach it now.
struct Had {
    label: String,
    row: String,
    to: Result<Addressee, String>,
}

/// What the code gave on by itself ([`Giving::give_on`]).
#[derive(Default)]
pub(super) struct GivenOn {
    went: Vec<String>,
    not: Vec<(String, String)>,
    /// The agent had it already.
    has: Option<String>,
}

impl GivenOn {
    pub(super) fn did_something(&self) -> bool {
        !self.went.is_empty() || !self.not.is_empty()
    }

    /// To whom it did not go, and why.
    pub(super) fn lost(&self) -> Option<String> {
        let to: Vec<&str> = self.not.iter().map(|(to, _)| to.as_str()).collect();
        self.not.first().map(|(_, why)| format!("to {}: {why}", and(&to)))
    }

    /// What he hears of it.
    pub(super) fn line(&self) -> Option<String> {
        let went = and(&self.went.iter().map(String::as_str).collect::<Vec<_>>());
        match (went.is_empty(), self.lost()) {
            (false, None) => Some(format!("I passed that on to {went}.")),
            (false, Some(lost)) => Some(format!("I passed that on to {went}, but not {lost}")),
            (true, Some(lost)) => Some(format!("I could not pass that on {lost}")),
            (true, None) => self.has.clone(),
        }
    }
}

/// What his last words want of a wish that went out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Now {
    TakenBack,
    SaidAgain,
    /// No judge answered, and his words may mean either: he is asked.
    Asked,
}

fn and(labels: &[&str]) -> String {
    labels.iter().map(|label| label.replacen("The ", "the ", 1)).collect::<Vec<_>>().join(" and ")
}

impl Went {
    fn whom(&self) -> String {
        and(&self.to.iter().map(|had| had.label.as_str()).collect::<Vec<_>>())
    }

    fn asks(&self) -> String {
        format!("{THAT_WENT}{} at {}. Shall {}{LEAVE_IT}", self.whom(), self.at, self.whom())
    }
}

/// Before the reason of a letter that can go to nobody now: the code can not send it either.
pub(super) const NO_WAY: &str = "not sent, and nothing gets out just now: ";

/// The reason alone, as he hears it.
pub(super) fn why_not(read: &str) -> &str {
    read.strip_prefix(NO_WAY).or_else(|| read.strip_prefix("not sent: ")).unwrap_or(read)
}

/// A letter that is held once begins so. The code and the small model know his words of one turn alone: hers, who has the talk, is the last word.
pub(super) const HELD: &str = "not sent yet: ";
const NOT_ASKED: &str = "by these words alone he asks for nothing. What he wishes for himself, his day, his house or his family is nobody's work: answer him in a sentence, and say nothing of a letter. Only if he asked for it in an earlier turn and it did not go out, or wants you to be different, send it again now, the same, and ask him nothing. If it is work that he did not ask for, offer it.";
const ONLY_TALK: &str = "not sent: he only talks, and nobody is to do anything. Answer him in a sentence, and say nothing of a letter.";
const HER_QUESTION: &str = "this question is yours to answer. Look it up; if nothing shows it, tell him so and offer to ask an agent. Only if it is a wish to have something done, or scolds that something he asked for is not done, send that again now, the same.";

impl<'a> Giving<'a> {
    pub(super) fn of(turn: &'a Turn<'a>) -> Self {
        let &Turn { store, cfg, rt, his, words, .. } = turn;
        let names = receivers(store, &rt.names.get(store, &cfg.lead));
        let him = whom_he_means(turn, &names);
        let call = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
        let wish = |said: &str| told_to_tell(said, &names).is_some() || classify_pass_policy(said, &names) == PassPolicy::OwnerPass;
        let she_said = call().last_spoken().unwrap_or_default();
        let comes_back = !is_question(words) && !takes_it_back(words) && !normalize_sentence(words).starts_with("no ");
        let (last_wish, sent) = call().last_wish(&his.ask_id, |said| is_pure_small_talk(said) || takes_it_back(said) || she_said.starts_with(THAT_WENT) && !wish(said)).unwrap_or_default();
        let again = comes_back && sent.is_empty() && wish(&last_wish);
        let told = HisWords::of(turn, &she_said);
        // "Yes, please do. And ...", and words that begin small are the rest of a sentence.
        let begins = split_sentences_for_dedup(words).into_iter().next().unwrap_or_default();
        let goes_on = !told.card.is_empty() && (his.heard.is_some() && words.starts_with(char::is_lowercase) || is_pure_small_talk(&begins) && has_consent_word(&begins));
        let mut giving = Self {
            turn,
            his: told,
            policy: classify_pass_policy(words, &names),
            hand: hand_on(words, &names),
            to: him.clone().flatten().or_else(|| handed_to(words, &names).into_iter().next()).or_else(|| named_in(words, &names)),
            him,
            no: None,
            work: looks_like_action_request(words, &names),
            after_her_question: she_said.ends_with('?'),
            goes_on,
            guessed: false,
            judged: OnceCell::new(),
            by_no_name: told_to_tell(words, &names).is_some(),
            named: Vec::new(),
            hands: false,
            each: Vec::new(),
            either: false,
            receivers: Vec::new(),
            again,
            asks_her: false,
            offered: Vec::new(),
            went: None,
        };
        let (asks_somebody, consents) = (wants_somebody_asked(words, &names), has_consent_word(words));
        giving.guessed = giving.only_says() && !giving.by_no_name && !again && !(giving.after_her_question && consents) && !asks_somebody;
        // The judge is asked about what sounds like work, never about a plain question.
        giving.work = giving.work && !giving.asks_for_nothing();
        giving.asks_her = giving.only_says() && !giving.work && is_question(words) && !asks_her_to(words) && !consents && !asks_somebody;
        let mut to: Vec<String> = handed_to(words, &names);
        giving.hands = !to.is_empty() || giving.him.is_some();
        if !giving.hands {
            to = all_named_in(words, &names);
        }
        let mine = handed_to(words, &names);
        giving.either = mine.iter().any(|name| normalize_sentence(words).contains(&format!(" or {name}")));
        for name in to.iter().chain(&giving.to) {
            let seat = seat_of(turn, name);
            if (mine.contains(name) || giving.him.is_some() && giving.to.as_ref() == Some(name)) && !giving.each.contains(&seat) {
                giving.each.push(seat.clone());
            }
            if !giving.named.contains(&seat) {
                giving.named.push(seat);
            }
        }
        // "No, ask the lead" is no yes to the one she named.
        if giving.after_her_question && (!giving.hands || consents) {
            giving.offered = all_named_in(&she_said, &names).iter().map(|name| seat_of(turn, name)).collect();
        }
        // "Tell worker one to look at the", and then the rest: it is his letter.
        if again {
            giving.offered.extend(all_named_in(&last_wish, &names).iter().map(|name| seat_of(turn, name)));
        }
        // "Tell the lead too" is a new order, and thanks are neither.
        let to: Vec<(&str, &str)> = sent.iter().filter(|item| ![TOOK_BACK, ON_THE_LINE].iter().any(|what| item.what.starts_with(what))).filter_map(|item| Some((item.what.rsplit(' ').next()?, item.row_id.as_deref()?))).collect();
        let of_it = takes_it_back(words) || !is_question(words) && !is_pure_small_talk(words);
        // His plain yes to her own question ([`Went::asks`]) needs no judge.
        let yes = she_said.starts_with(THAT_WENT) && she_said.ends_with(LEAVE_IT) && consents && is_pure_small_talk(words);
        if (of_it || yes) && !to.is_empty() && giving.named.iter().all(|seat| to.iter().any(|had| had.0 == seat)) {
            let now = match if yes { Since::TakenBack } else { since_it_went(&rt.gate, &last_wish, &she_said, words, cfg) } {
                Since::TakenBack => Some(Now::TakenBack),
                Since::SaidAgain => Some(Now::SaidAgain),
                Since::Unheard if takes_it_back(words) => Some(Now::TakenBack),
                Since::Unheard if giving.policy != PassPolicy::OwnerPass => Some(Now::Asked),
                _ => None,
            };
            giving.went = now.map(|now| {
                let to = to.iter().map(|(seat, row)| {
                    let to = addressee(store, cfg, seat).map_err(|no| no.why);
                    Had { label: to.as_ref().map_or_else(|_| spoken_seat_label(store, &cfg.lead, seat), |to| to.label.clone()), row: (*row).to_owned(), to }
                });
                Went { to: to.collect(), wish: last_wish, at: pacific_clock(sent[0].when_ms), now }
            });
        }
        giving.no = match () {
            () if giving.hand == HandOn::Forbidden => Some("he said that it is not to be passed on."),
            () if words.ends_with(BROKE_OFF) => Some("his sentence breaks off in the middle. Ask him for the rest of it."),
            () if !goes_on && is_pure_small_talk(words) => Some("there is nothing to pass on in his words of this turn. Ask him what."),
            () => None,
        };
        giving.receivers = names;
        giving
    }

    /// He tells or asks her something, and orders and asks nobody else.
    fn only_says(&self) -> bool {
        self.policy == PassPolicy::FrontQuestion && self.hand == HandOn::No
    }

    /// The small model finds nothing in his words that an agent should do.
    fn asks_for_nothing(&self) -> bool {
        let judge = || what_he_wants(&self.turn.rt.gate, &self.his.now, self.turn.cfg);
        self.guessed && self.judged.get_or_init(judge).no_work()
    }

    /// His own order: the row stands in his name.
    fn order(&self) -> bool {
        self.policy == PassPolicy::OwnerPass && self.hand != HandOn::Question
    }

    /// He orders it or wants somebody asked: it goes out though she sends nothing.
    pub(super) fn must(&self) -> bool {
        self.no.is_none() && self.went.is_none() && (self.policy == PassPolicy::OwnerPass || self.hand == HandOn::Question || self.by_no_name)
    }

    /// He takes back what went out for him a moment ago, or is asked whether he does: no model is needed for it.
    pub(super) fn of_what_went(&self) -> bool {
        self.went.as_ref().is_some_and(|went| went.now != Now::SaidAgain)
    }

    /// His wish of a moment ago went out, and he only says it again. -> to whom and when: it is not sent again.
    pub(super) fn went_already(&self) -> Option<String> {
        self.went.as_ref().map(|went| format!("It already went to {} at {}, and is not sent again.", went.whom(), went.at))
    }

    /// As many letters go out as he names receivers, and one when he names none. What she wrote to more of them becomes one, to the lead.
    /// What she wrote to somebody else than he names goes to the one of them who has none yet.
    pub(super) fn one_for_each(&self, letters: &mut [&mut (String, String)], given: &[Given]) {
        if self.hands {
            let seats: Vec<String> = letters.iter().map(|one| seat_of(self.turn, &one.0)).collect();
            let mut without = self.named.iter().filter(|seat| !seats.contains(seat) && !given.iter().any(|one| one.to.seat == **seat));
            for (one, _) in letters.iter_mut().zip(&seats).filter(|(_, seat)| !self.named.contains(seat) && !self.offered.contains(seat)) {
                one.0 = without.next().or(self.named.first()).map_or("lead", String::as_str).to_owned();
            }
            return;
        }
        let to: HashSet<&str> = letters.iter().map(|one| one.0.as_str()).collect();
        if to.len() <= self.named.len().max(1) {
            return;
        }
        let all = letters.iter().map(|one| split_sentences_for_dedup(&one.1).iter().take(2).map(|said| said.trim_end_matches('.')).collect::<Vec<_>>().join(", ")).collect::<Vec<_>>().join("; ");
        for one in letters.iter_mut().filter(|one| !self.named.contains(&seat_of(self.turn, &one.0))) {
            **one = (self.named.first().map_or("lead", String::as_str).to_owned(), all.clone());
        }
    }

    /// What she reads when she wrote to `to` and it went to another: she told him of three leads who have it.
    pub(super) fn not_to(&self, to: &str, given: &[Given]) -> Option<String> {
        let seat = seat_of(self.turn, to);
        // "worker-1" for "worker one" is her writing: she told him that nobody has that name.
        if self.hands && !self.receivers.iter().any(|one| one.eq_ignore_ascii_case(&seat)) {
            return None;
        }
        let have = given.iter().map(|one| one.to.label.replacen("The ", "the ", 1)).collect::<Vec<_>>().join(" and ");
        (!given.is_empty() && !given.iter().any(|one| one.to.seat == seat)).then(|| format!(" Nothing went to {to}: tell him that it is with {have} and nobody else."))
    }

    /// Known without the small model: what goes to an agent or names one, a greeting, and, "With milk.", his answer to her question.
    pub(super) fn said_to_her(&self) -> bool {
        self.after_her_question || self.goes_out() || self.to.is_some() || is_pure_small_talk(self.turn.words)
    }

    fn goes_out(&self) -> bool {
        self.policy != PassPolicy::Drop && (self.work || !self.only_says())
    }

    /// What he means stands in what was said before.
    pub(super) fn goes_on(&self) -> bool {
        self.goes_on
    }

    /// He says "tell him", and nobody was named.
    pub(super) fn tells_nobody(&self) -> bool {
        self.him == Some(None)
    }

    /// `fleet dm` of hers: his words of this turn go to `to`, once, and with them the card she names. What she wrote herself goes along only when he names nobody, who would know ([`she_adds`]).
    /// `insists`: a letter of hers was held in this turn. -> what she reads of it.
    pub(super) fn give(&self, to: &str, hers: &str, insists: bool, given: &mut Vec<Given>) -> Result<String, String> {
        if let Some(no) = self.no {
            return Err(format!("not sent, and he need not hear that: {no}"));
        }
        if let Some(went) = self.went_already() {
            return Ok(went);
        }
        let (mut his, mut card) = (self.his.clone(), of_card(hers));
        let talks = card.is_empty() && self.only_says() && !self.work && !self.goes_on && self.asks_for_nothing();
        if !insists && !self.again && (self.asks_her || talks) {
            return Err(format!("{HELD}{}", if self.asks_her { HER_QUESTION } else { NOT_ASKED }));
        }
        // "I want a red wheelbarrow some day": she sent it once more, 2 of 112 times. What he says of her or answers her may mean more.
        let of_her = self.after_her_question || normalize_sentence(self.turn.words).split(' ').any(|w| w.starts_with("you"));
        if talks && !of_her && !self.again && self.judged.get() == Some(&Wants::Nothing) {
            return Err(ONLY_TALK.to_owned());
        }
        if card.is_empty() && self.named.is_empty() {
            card = she_adds(&split_sentences_for_dedup(hers).into_iter().take(2).collect::<Vec<_>>().join(" "));
        }
        his.card = card + &his.card;
        // When he names nobody it is the lead's, whatever name she writes, but for one that he said yes to or speaks of.
        let nobody = match addressee(self.turn.store, self.turn.cfg, to) {
            Ok(to) => !self.hands && !self.named.contains(&to.seat) && !self.offered.contains(&to.seat),
            Err(no) => no.unknown && (self.by_no_name || self.again),
        };
        let (to, instead) = whoever_can(self.turn, if nobody { "lead" } else { to })?;
        if given.iter().any(|one| one.to.seat == to.seat) {
            return Ok(format!("{} has it already, all of it.", to.label));
        }
        if let Some(one) = given.last().filter(|_| given.len() >= self.named.len().max(1)) {
            return Err(format!("not sent: {} has it, and he named nobody else.", one.to.label));
        }
        let asks = self.hand == HandOn::Question || !self.asks_her && !asks_her_to(self.turn.words) && self.turn.words.trim_end().ends_with('?');
        let why = if asks { "question only, not an order of his" } else { "passed on by the voice; what he wants stands in his words" };
        let how = if self.order() { As::Order } else { As::Quoted(why) };
        let question = match send(self.turn, &his, &to, how) {
            Err(why) if why == ON_ITS_WAY => return Ok(format!("{} has it already, since a moment ago.", to.label)),
            sent => sent.map_err(|why| format!("{NO_WAY}{why}"))?,
        };
        // She sometimes reads it out as it stands, so it is said to him.
        let read = format!("{} {instead}You hear the answer when it comes.", has_it(&to));
        given.push(Given { to, question });
        Ok(read)
    }

    /// What is said in place of `claim`, a sentence of hers that it was given on, when it names one as receiver who got nothing: "sent to
    /// the lead, who will have worker one do it". `has`: who got it in this turn.
    pub(super) fn who_has_it(&self, claim: &str, has: &[(String, String)]) -> Option<String> {
        let same = |name: &str, one: &str| normalize_sentence(name).trim_start_matches("the ") == normalize_sentence(&one.replace('-', " ")).trim_start_matches("the ");
        let got = |name: &String| {
            has.iter().any(|(seat, label)| same(name, seat) || same(name, label)) || {
                let seat = seat_of(self.turn, name);
                has.iter().any(|one| one.0 == seat) || self.to_each() && self.each.contains(&seat)
            }
        };
        let wrong = !has.is_empty() && first_named(claim, &self.receivers).iter().any(|name| !got(name));
        wrong.then(|| format!("I passed that on to {}.", and(&has.iter().map(|one| one.1.as_str()).collect::<Vec<_>>())))
    }

    /// He hears of a name beside a known one that nobody here has.
    pub(super) fn nobody_called(&self) -> Option<(String, String)> {
        nobody_beside(self.turn.words, &self.receivers).map(|name| (name.clone(), format!("Nobody here is called {name}.")))
    }

    /// Of several he hands it to, those who got no letter in this turn.
    pub(super) fn without_it(&self, given: &[Given]) -> Vec<&str> {
        if self.each.len() < 2 || self.each.len() <= given.len() {
            return Vec::new();
        }
        // Who can not answer now has the lead in its place.
        let has = |seat: &str| given.iter().any(|one| one.to.seat == seat);
        self.each.iter().map(String::as_str).filter(|seat| !has(seat) && !whoever_can(self.turn, seat).is_ok_and(|(to, _)| has(&to.seat))).collect()
    }

    /// The same, as he hears them.
    pub(super) fn nothing_to(&self, given: &[Given]) -> Option<String> {
        let labels: Vec<String> = self.without_it(given).into_iter().map(|seat| spoken_seat_label(self.turn.store, &self.turn.cfg.lead, seat)).collect();
        (!labels.is_empty()).then(|| format!("Nothing went to {}.", and(&labels.iter().map(String::as_str).collect::<Vec<_>>())))
    }

    /// Whether the code may give it to each of them: not when one is enough.
    pub(super) fn to_each(&self) -> bool {
        self.must() && !self.either
    }

    /// His order goes out though he spoke on, or she would not send it: to whom he named and who has none yet, else to the lead.
    pub(super) fn give_on(&self, given: &mut Vec<Given>) -> GivenOn {
        let (had, mut on) = (given.len(), GivenOn::default());
        let to: Vec<&str> = if self.to_each() && self.each.len() > 1 { self.without_it(given) } else { vec![self.to.as_deref().unwrap_or("lead")] };
        for to in to {
            match self.give(to, "", false, given) {
                Ok(read) => on.has = Some(read),
                Err(why) => on.not.push((spoken_seat_label(self.turn.store, &self.turn.cfg.lead, &seat_of(self.turn, to)), why_not(&why).to_owned())),
            }
        }
        on.went = given[had..].iter().map(|one| one.to.label.clone()).collect();
        on
    }

    /// What needs no model: one order to "him" goes to that one. -> false: there is none of it.
    pub(super) fn by_code(&self) -> bool {
        let words = self.turn.words;
        if let Some(went) = &self.went {
            match went.now {
                Now::TakenBack => self.take_back(went),
                Now::Asked => self.turn.say(&went.asks(), "no judge: asked whether he takes it back"),
                Now::SaidAgain => {}
            }
            return self.of_what_went();
        }
        // His one order to "him", with nothing else in it.
        let one = !words.contains('?') && split_sentences_for_dedup(words).len() == 1 && !normalize_sentence(words).split(' ').skip(1).any(|w| matches!(w, "and" | "also" | "but"));
        let to_him = self.him.clone().flatten().filter(|_| one && self.policy == PassPolicy::OwnerPass);
        if let Some(name) = to_him {
            // "lead" is his own word for it; any other name is said as it is spoken.
            self.hand_over(&name, As::Order, |label| format!("I told {}.", if name == "lead" { "the lead".to_owned() } else { label.replacen("The ", "the ", 1) }));
        } else {
            return false;
        }
        true
    }

    /// Whoever has his wish hears that he no longer wants it, and he hears that it had gone out, and who does not know.
    fn take_back(&self, went: &Went) {
        let turn = self.turn;
        let his = HisWords::alone(turn);
        let why = format!("he takes it back: his wish of {}, \"{}\"", went.at, went.wish.replace('@', ""));
        let (mut know, mut not, mut failed) = (Vec::new(), Vec::new(), String::new());
        for had in &went.to {
            match had.to.as_ref().map_err(Clone::clone).and_then(|to| Ok((to, send(turn, &his, to, As::Back(&why))?))) {
                Ok((to, question)) => {
                    stands_as_sent(turn, to);
                    // The same order after this is a new one.
                    turn.rt.call.lock().unwrap_or_else(|e| e.into_inner()).settle_order(&had.row);
                    watch(turn.store, turn.cfg, turn.rt, turn.owner_name, &to.room, question, None);
                    know.push(had.label.as_str());
                }
                Err(why) => {
                    // It works on, so he hears its answer.
                    turn.rt.call.lock().unwrap_or_else(|e| e.into_inner()).reopen_row(&had.row);
                    not.push(had.label.as_str());
                    failed = why;
                }
            }
        }
        let then = match (know.is_empty(), not.is_empty()) {
            (_, true) => "I passed on that you take it back.".to_owned(),
            (true, _) => format!("I could not take it back: {failed}"),
            _ => format!("I passed on to {} that you take it back, but not to {}: {failed}", and(&know), and(&not)),
        };
        turn.say(&format!("That had already gone to {}. {then}", went.whom()), "taken back by the code");
    }

    fn hand_over(&self, to: &str, how: As, said: impl Fn(&str) -> String) {
        let turn = self.turn;
        let sent = whoever_can(turn, to).and_then(|(to, instead)| Ok((send(turn, &self.his, &to, how)?, to, instead)));
        match sent {
            Ok((question, to, instead)) => {
                let said = if instead.is_empty() { said(&to.label) } else { instead.trim_end().to_owned() };
                stands_as_sent(turn, &to);
                turn.say(&said, "given on by the code");
                watch(turn.store, turn.cfg, turn.rt, turn.owner_name, &to.room, question, None);
            }
            Err(why) => turn.say(why_not(&why), "not given on by the code"),
        }
    }

    /// The model gave no answer to his words: they go to whom he named, or to the lead, as they are, so that nothing he wants is lost.
    pub(super) fn without_the_model(&self, reason: &str) {
        let turn = self.turn;
        turn.his.said_to_her();
        if turn.rt.closing.load(Ordering::SeqCst) {
            return;
        }
        if let Some(went) = self.went_already() {
            return turn.say(&went, &format!("no model: {reason}"));
        }
        if self.policy == PassPolicy::Drop || self.again {
            return turn.say(PLAIN_FAILURE_LINE, &format!("no model: {reason}"));
        }
        if self.to_each() && self.each.len() > 1 {
            let mut given = Vec::new();
            let on = self.give_on(&mut given);
            given.iter().for_each(|one| stands_as_sent(turn, &one.to));
            turn.say(&on.line().unwrap_or_else(|| PLAIN_FAILURE_LINE.to_owned()), "given on by the code");
            for Given { to, question } in given {
                watch(turn.store, turn.cfg, turn.rt, turn.owner_name, &to.room, question, None);
            }
            return;
        }
        let to = self.to.as_deref().filter(|_| self.must()).unwrap_or("lead");
        if self.order() {
            self.hand_over(to, As::Order, |label| format!("I passed that on to {}.", label.replacen("The ", "the ", 1)));
        } else {
            let why = As::Quoted("my quick model did not answer in time; not an order of his");
            self.hand_over(to, why, |label| format!("I could not answer that in time, so I passed it on to {}.", label.replacen("The ", "the ", 1)));
        }
    }
}

fn has_it(to: &Addressee) -> String {
    format!("sent: {} has it, in your own words.", to.label)
}

/// What the code gave on by itself stands in the talk as her own command does. Without it she sent the same once
/// more when he said "go on".
fn stands_as_sent(turn: &Turn, to: &Addressee) {
    let line = format!("fleet dm {} '{}'", to.seat, clip_chars(turn.words, 60));
    turn.rt.call.lock().unwrap_or_else(|e| e.into_inner()).note_runs(&turn.his.ask_id, vec![(line, has_it(to))]);
}

pub(super) fn seat_rests(store: &ChatStore, seat: &str) -> bool {
    fleetd_seats::wake::policy::rests(&fleetd_seats::wake::read::rest_record(store.fleet_global(), seat), fleetd_infra::time::now_epoch())
}

pub(super) fn resolve_lead(store: &ChatStore, cfg: &FrontConfig, room: &str) -> Option<String> {
    if !cfg.lead.is_empty() {
        return Some(cfg.lead.clone());
    }
    fleetd_seats::lead::room_lead(store.fleet_global(), Some(&store.chat_dir), room, fleetd_infra::time::now_epoch())
}

/// Fail closed when the configured forward room is empty, a DM lane, or does not exist: his words go into no other room. The one that
/// nobody configured begins with its first row, which in a new Fleet nobody has written yet.
pub(super) fn require_forward_room(store: &ChatStore, configured: &str) -> Result<String, String> {
    let room = slug(configured);
    if room.is_empty() || room.starts_with("dm-") {
        return Err(format!("console.voice_front_room '{configured}' is not a regular room"));
    }
    if room != DEFAULT_FRONT_ROOM && !store.room_path(&room).exists() {
        return Err(format!("room '#{room}' does not exist"));
    }
    Ok(room)
}
