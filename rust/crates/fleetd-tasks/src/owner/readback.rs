
use fleetd_infra::owner_wait::TRIED_KEY;
use serde_json::{Map, Value};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// `(route, system, user)` -> the model's words, or why none came. The front binds it to the door the other readers use.
pub type CardReader = Arc<dyn Fn(&str, &str, &str) -> Result<String, String> + Send + Sync>;

/// The headline is asked alone, in a read of its own: a reader shown the whole card answers for a headline from the rest.
const NAMES_WHAT: &str = "You see one headline and nothing else. Copy out of it the words that say what it is about: a thing, a \
person, a place or a matter, whether or not you know it. Words that only tell the reader to act (press, say, answer, reply, \
approve, decide, look, sign in, yes, no, it, this, me, the question, the button) do not count.\nAnswer with one JSON object \
only: {\"about\":\"the copied words\"}, or {\"about\":\"NONE\"} when nothing is left to copy.";

const SAY_BACK: &str = "You are the owner of a small company. You are busy, you have not followed the work, and you are not a \
programmer. An agent wants to put the card you are given on your screen. You see its words and nothing else; its first \
line is its headline.\n\nSay back in plain words. Where the card does not tell you, answer exactly I DO NOT KNOW.\n\
1. headline: repeat the headline, then nothing else.\n\
2. asked: taking the headline alone, what thing would you be doing or saying yes to? If the headline names no thing (for \
example \"Press yes\", \"Say yes or no\", \"answer the question\"), answer I DO NOT KNOW. A headline that is a whole question \
or order about a named thing does name it.\n\
3. why_you: from the whole card, why does this need you and not the agents themselves?\n\
4. if_nothing: what happens if you do nothing?\n\
Answer with one JSON object only: {\"headline\":\"...\",\"asked\":\"...\",\"why_you\":\"...\",\"if_nothing\":\"...\"}";

const HELD_AGAINST: &str = "A card was shown to a busy owner. NEEDS is what its author says only the owner can supply, in a \
few words. ASKED and WHY are what a reader who saw only the card said.\n\nWould an owner who did what the reader said be \
supplying what NEEDS names? Paying a bill in a bank app supplies money. Signing in supplies a login. Plugging something in \
supplies his hands. Answer no only when the reader is clearly after something else: money, a login, an act of his hands or a \
choice where NEEDS names a different one of these, or a different thing altogether. In doubt, yes.\nAnswer with one JSON \
object only: {\"supplies\":true} or {\"supplies\":false}";

/// Added when an answer does not read, and the question asked once more: a model that cannot follow a card may say so in
/// prose. Only then: the same words on the first ask turned plain cards into "I do not know".
const JSON_ONLY: &str = "Answer with one JSON object only, no other words.";

/// A card about to be filed: the words he would see, and what its author says only he can supply ("" on a decision card).
pub(crate) struct Card {
    pub view: String,
    pub needs: String,
}

/// What is left of a filing once its card has been read: the queues it files into, and what the reader said.
pub(crate) type Later<'a> = (Card, Box<dyn FnOnce(&mut super::Queues, Read) -> crate::verbs::Say + 'a>);

pub(crate) enum Read {
    /// No card to read, or the check is off.
    Off,
    /// A newcomer said it back, in these words.
    Said(String),
    /// Sent back to its author with these words, and not filed.
    Remark(String),
    /// Filed unread, for this reason.
    Unread(String),
}

/// The card's words as his page draws them: headline, the quiet lines, the story, the buttons.
pub(crate) fn view(headline: &str, answers: &Map<String, Value>, story: &str, options: &[Value]) -> String {
    let mut out = headline.trim().to_owned();
    for (key, head) in [("where", "Where"), ("takes", "How long"), ("if_not", "If you do nothing"), (TRIED_KEY, "Tried without you")] {
        if let Some(words) = answers.get(key).and_then(Value::as_str).filter(|w| !w.trim().is_empty()) {
            out.push_str(&format!("\n{head}: {}", words.trim()));
        }
    }
    if !story.trim().is_empty() {
        out.push_str(&format!("\n\n{}", story.trim()));
    }
    if !options.is_empty() {
        out.push_str("\n\nButtons:");
        for o in options {
            let word = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!("\n- {}: {}", word("label"), word("consequence")));
        }
    }
    out
}

/// Ask the readers in `routes`, the first that answers, and wait at most `wait` for all of it. A reader still busy then is
/// left to end on its own thread.
pub(crate) fn read(reader: Option<&CardReader>, routes: &[String], wait: Duration, card: Card) -> Read {
    let Some(reader) = reader.filter(|_| !wait.is_zero() && !routes.is_empty()).cloned() else { return Read::Off };
    let routes = routes.to_vec();
    let (send, got) = mpsc::channel();
    let started = std::thread::Builder::new().name("card-read-back".into()).spawn(move || {
        let ask = |system: &str, user: &str| {
            let mut why = String::new();
            for route in &routes {
                match reader(route, system, user) {
                    Ok(words) => return Ok(words),
                    Err(e) => why = e,
                }
            }
            Err(why)
        };
        let _ = send.send(said_back(&ask, &card).unwrap_or_else(Read::Unread));
    });
    if let Err(why) = started {
        return Read::Unread(format!("no thread for the reader: {why}"));
    }
    got.recv_timeout(wait).unwrap_or_else(|_| Read::Unread(format!("the reader gave no answer in {} s", wait.as_secs())))
}

fn object(words: &str) -> Result<Value, String> {
    words
        .find('{')
        .zip(words.rfind('}'))
        .and_then(|(from, to)| words.get(from..=to))
        .and_then(|doc| serde_json::from_str(doc).ok())
        .ok_or_else(unreadable)
}

fn unreadable() -> String {
    "the reader's answer does not read".to_owned()
}

fn unknown(words: &str) -> bool {
    let words = words.to_lowercase();
    words.starts_with("i do not know") || words.starts_with("i don't know")
}

fn said_back(ask: &dyn Fn(&str, &str) -> Result<String, String>, card: &Card) -> Result<Read, String> {
    let read = |system: &str, user: String| {
        object(&ask(system, &user)?).or_else(|_| object(&ask(system, &format!("{user}\n{JSON_ONLY}"))?))
    };
    let word = |doc: &Value, key: &str| {
        doc.get(key).and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned).ok_or_else(unreadable)
    };
    let headline = card.view.lines().next().unwrap_or("");
    let about = word(&read(NAMES_WHAT, format!("THE HEADLINE:\n<<<\n{headline}\n>>>"))?, "about")?;
    if about.eq_ignore_ascii_case("none") || unknown(&about) {
        let said = format!("  its headline: {headline}\n  the thing it names: I DO NOT KNOW");
        return Ok(remark("a reader who sees only the headline could not say what thing it is about", &said));
    }
    let doc = read(SAY_BACK, format!("THE CARD:\n<<<\n{}\n>>>", card.view))?;
    let field = |key: &str| word(&doc, key);
    let (asked, why_him, if_nothing) = (field("asked")?, field("why_you")?, field("if_nothing")?);
    let said = format!("  what is asked: {asked}\n  why him: {why_him}\n  if he does nothing: {if_nothing}");
    if [&asked, &why_him, &if_nothing].into_iter().any(|words| unknown(words)) {
        return Ok(remark("a reader who sees only what he would see could not say it back", &said));
    }
    let needs = card.needs.trim();
    if !needs.is_empty() {
        let held = format!("NEEDS: {needs}\nASKED: {asked}\nWHY: {why_him}");
        match read(HELD_AGAINST, held)?.get("supplies").and_then(Value::as_bool) {
            Some(true) => {}
            Some(false) => return Ok(remark(&format!("a reader who sees only what he would see took it for something other than your --needs ({needs})"), &said)),
            None => return Err(unreadable()),
        }
    }
    Ok(Read::Said(said))
}

fn remark(what: &str, said: &str) -> Read {
    Read::Remark(format!(
        "a newcomer did not understand: {what}. Our own model read the card and said:\n{said}\n\
To fix it: a first line that names the thing and what he is to do, then why only he can do it and what happens if he does \
nothing, in words a newcomer knows."
    ))
}
