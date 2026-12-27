//! Whose move a task row waits on: the owner's, or an agent's. One copy for the On You page (fleetd-console) and the
//! pager that tells the project lead a row waiting on the owner went late (fleetd-bones `ownerwait`).
//!
//! The task record already carries the words: a row parked on the owner's decision says so in its `next`, its `note`
//! or the `because` of its last `clock_move`. A row waits on the owner when any of those says one of the phrases
//! (`console.owner_wait_phrases`, `{owner}` standing for the owner's name), compared casefolded. No new field is added.
//!
//! Once he has answered the row such words ask nothing again: only its card ([`CARD_ANSWERS`]), reading differently than it
//! did when he answered, does ([`answered`]).

use crate::regex::{python, Regex};
use serde_json::{Map, Value};

/// The one-word label marking a row whose next step waits on the owner (`fab task update ID --add-label waits:owner`).
const WAIT_LABEL: &str = "waits:owner";

/// The default of `console.owner_wait_phrases`: the words a row's own text uses when the owner must act.
pub const DEFAULT_PHRASES: &[&str] = &[
    "waits on {owner}",
    "waiting on {owner}",
    "until {owner}",
    "{owner} decides",
    "{owner} to decide",
    "owner decision",
];

/// Whether `word` is an explicit owner-wait marker (`waits:owner`, `owner-only`, `needs-person`).
pub fn is_wait_marker(word: &str) -> bool {
    let low = word.trim().to_ascii_lowercase();
    if low == WAIT_LABEL || matches!(low.as_str(), "owner-only" | "needs-person") {
        return true;
    }
    low.split_once(':')
        .is_some_and(|(k, v)| k.trim() == "waits" && v.trim() == "owner")
}

/// Whether `row` explicitly marks that its next step waits on the owner: a `waits:owner` (or `owner-only` /
/// `needs-person`) label or ref, or top-level `"waits": "owner"`.
pub fn marked_waits_on_owner(row: &Value) -> bool { row.as_object().is_some_and(marked) }

fn marked(row: &Map<String, Value>) -> bool {
    let has_word = |field: &str| {
        row.get(field)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(is_wait_marker))
    };
    has_word("labels")
        || has_word("refs")
        || row
            .get("waits")
            .and_then(Value::as_str)
            .is_some_and(|w| w.trim().eq_ignore_ascii_case("owner"))
}

/// The text a row's wait is said in: its next step, its note, and why its clock last moved.
fn words_of(row: &Map<String, Value>) -> [&str; 3] {
    [row.get("next"), row.get("note"), row.get("clock_move").and_then(|c| c.get("because"))].map(|v| v.and_then(Value::as_str).unwrap_or(""))
}

// Match names as words, not prefixes of another person's name. Reject direct negations
// of this occurrence only: a later clause can still name a real wait.
fn affirmative(text: &str, phrase: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(phrase).any(|(i, hit)| {
        let before = &text[..i];
        let after = &text[i + hit.len()..];
        if (hit.starts_with(word) && before.ends_with(word)) || (hit.ends_with(word) && after.starts_with(word)) {
            return false;
        }
        let mut prior = before.split_whitespace().rev();
        match prior.next() {
            Some("no" | "not" | "never" | "without") => false,
            Some("longer") if prior.next() == Some("no") => false,
            _ => true,
        }
    })
}

/// A missing owner name disables name phrases only; an empty phrase list disables phrase matches.
/// An explicit owner-wait marker (`waits:owner` label/ref, `owner-only`, `needs-person`, or `waits: "owner"`) always holds.
pub fn waits_on_owner(row: &Value, owner: &str, phrases: &[String]) -> bool {
    let Some(row) = row.as_object() else { return false };
    if marked(row) {
        return true;
    }
    let owner = owner.trim().to_lowercase();
    let texts = words_of(row).map(str::to_lowercase);
    phrases.iter().any(|p| {
        let p = p.trim().to_lowercase();
        if p.is_empty() || (p.contains("{owner}") && owner.is_empty()) { return false; }
        let p = p.replace("{owner}", &owner);
        texts.iter().any(|t| affirmative(t, &p))
    })
}

/// The four [`CARD_ANSWERS`] of `row`, read as one text; empty for a row with no card.
pub fn card_of(row: &Map<String, Value>) -> String {
    let four = CARD_ANSWERS.map(|(key, _)| row.get(key).and_then(Value::as_str).unwrap_or("").trim());
    if four.iter().all(|v| v.is_empty()) { String::new() } else { four.join("\n") }
}

/// When a row's card last came to read as it does; None for a row with no card, or one whose time is not known.
pub type Written = Option<f64>;

/// The member a task row carries its [`Written`] under when the task record hands it out.
pub const WRITTEN: &str = "card_at";

/// The [`Written`] of `row`, given the row it replaces: a card that reads as it did keeps its time, whatever else the write touched.
pub fn written(row: &Map<String, Value>, before: Option<(&Map<String, Value>, &Written)>) -> Written {
    let card = card_of(row);
    if card.is_empty() { return None; }
    before.filter(|(was, _)| card_of(was) == card).map_or_else(|| row.get("at").and_then(Value::as_f64), |(_, at)| *at)
}

/// When `row` last asked him by its card, or None. Free words on a row ask him once ([`waits_on_owner`]); they are no new ask.
pub fn last_asked(row: &Value) -> Option<f64> { row.get(WRITTEN).and_then(Value::as_f64) }

/// The label edit `update`, when it added `label` or an owner-wait marker.
fn added<'a>(update: &'a Value, label: &str) -> Option<&'a Value> {
    update.get("added").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .any(|l| (!label.is_empty() && l == label) || is_wait_marker(l)).then_some(update)
}

/// What On You titles his answer about a row with, before the row's id (assets/console_decide.js).
const ANSWER_ABOUT: &str = "My answer about ";

/// The row a request card of his answers.
pub fn answers_row(title: &str) -> Option<&str> { title.strip_prefix(ANSWER_ABOUT).map(str::trim) }

/// His newest answer about the row `id` among his request `cards`, whatever became of the card, unless the row's card came to read
/// differently after it (`asked`: [`last_asked`]): without that, the row is not his to move. A time that does not read asks nothing new.
pub fn answered<'c>(id: &str, asked: Option<f64>, cards: impl IntoIterator<Item = &'c Map<String, Value>>) -> Option<&'c Map<String, Value>> {
    let text = |card: &'c Map<String, Value>, key: &str| card.get(key).and_then(Value::as_str);
    let sent = |card: &'c Map<String, Value>| ["rev_ts", "ts"].iter().filter_map(|k| text(card, k)).find_map(crate::time::UtcTimestamp::parse_rfc3339)
        .map_or(f64::NEG_INFINITY, crate::time::UtcTimestamp::as_unix_f64);
    let newest = cards.into_iter().filter(|card| text(card, "title").and_then(answers_row) == Some(id)).max_by(|a, b| sent(a).total_cmp(&sent(b)))?;
    let at = sent(newest);
    (!asked.is_some_and(|asked| at.is_finite() && asked > at)).then_some(newest)
}

/// What a card's first line opens on when it says what he does. A question needs none of them.
const HIS_VERBS: &[&str] = &[
    "accept", "add", "allow", "answer", "approve", "buy", "call", "cancel", "check", "choose", "close", "confirm", "connect", "copy",
    "decide", "delete", "enter", "give", "install", "keep", "log", "look", "merge", "move", "open", "pay", "pick", "plug", "power", "press",
    "publish", "read", "remove", "rename", "restart", "revoke", "run", "say", "send", "set", "sign", "switch", "take", "talk", "tell", "test",
    "try", "turn", "type", "unlock", "unplug", "update", "upload", "use", "watch", "write",
];

/// The four answers a card must carry before it enters the owner's page, in the order his page reads them, each with
/// the plain name he reads it under: what he does, where, how long it takes, and what happens if he does nothing.
/// One set of names for every door that puts a card on his page (`fleet decide file`, `fleet asks add`,
/// `fab task update`, `fab goal revise`), each spelled `--<key>` on the line and stored on the row under `<key>`.
pub const CARD_ANSWERS: [(&str, &str); 4] = [
    ("do", "what to do"),
    ("where", "where"),
    ("takes", "how long"),
    ("if_not", "what happens if he does nothing"),
];

pub const TRIED_KEY: &str = "tried";

/// The plain name [`judge_card`] asks `tried` under, in the refusal it already prints.
const TRIED_PLAIN: &str = "what was tried without him and by which means";

/// How long the what-to-do sentence may be, in words.
const DO_MAX_WORDS: usize = 25;

/// The flag a door spells an answer under: the field name with its underscores as dashes, prefixed `--`.
pub fn card_flag(key: &str) -> String {
    format!("--{}", key.replace('_', "-"))
}

/// A filled-in card, shown to a writer whose card was refused so he can see the shape of a good one.
const EXAMPLE: [(&str, &str); 4] = [
    ("do", "Plug in the new backup disk"),
    ("where", "the computer in the kitchen, any free port"),
    ("takes", "about 5 minutes"),
    ("if_not", "the copy fails again tonight"),
];

/// The filled-in `tried`, shown beside the four when [`judge_card`] asks for it.
const TRIED_EXAMPLE: &str = "signed in to the machine and ran the test ourselves on a device of ours";

/// The means a card may say it reached by, each a word or short phrase the card's own words carry when it names one
/// (sign in to the machine, computer use, a test device of ours, a decision of the lead). A card that says none of
/// these is not asked for `tried`: it never reached past his page into his hands or a yes on how we work.
const MEANS: &[&str] = &[
    "sign in", "signed in", "sign-on", "sign on", "login", "log in", "logged in", "credential",
    "computer use", "computer-use", "computer", "remote", "ssh", "terminal", "shell", "cli",
    "test device", "test box", "test machine", "test seat", "test vm", "test vps", "test server",
    "our own device", "our device", "a device of ours", "our machine", "our box", "our server",
    "our vm", "our vps", "our computer", "our test", "decision of the lead", "lead decided", "lead decided it",
    "lead's decision", "lead decision", "by the lead", "the lead ruled",
];

/// Whether `text` carries `phrase` as a whole word or phrase, read case-blind: `push` is not carried by `pushing`,
/// and `pay` by `payload`. The boundary is a word character on either side of the match.
fn says_whole(text: &str, phrase: &str) -> bool {
    let low = text.to_lowercase();
    let p = phrase.to_lowercase();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    low.match_indices(p.as_str()).any(|(i, hit)| {
        let before = &low[..i];
        let after = &low[i + hit.len()..];
        !((hit.starts_with(word) && before.ends_with(word)) || (hit.ends_with(word) && after.starts_with(word)))
    })
}

/// Whether `text` says it reached the owner by one of the means in [`MEANS`], read case-blind over whole words.
fn says_a_means(text: &str) -> bool {
    MEANS.iter().any(|m| says_whole(text, m))
}

/// Whether a card asks for the owner's hands or his yes on how we work — the two shapes that owe [`TRIED_KEY`]:
/// a place other than his page (the card asks him to do something at a place he must go to — the bench, a site he signs
/// in to), or a yes on how we work (the card asks him to let, allow, keep, stop, change, switch, warn, or decide a way
/// of working). Money, logins, public pushes and deletions are his own call and are never asked for `tried` (the row's
/// keep); a card that asks his hands for one of those is held by his call alone, and a card that asks his yes on how we
/// work for one of those still owes the fifth answer. A card that owes nothing goes through as it always has.
fn needs_tried(row: &Value) -> bool {
    // The card's own words, the title standing where the seat left the what-to-do to the title.
    let do_ = row.get("do").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
        .or_else(|| row.get("title").and_then(Value::as_str)).unwrap_or("");
    let where_ = row.get("where").and_then(Value::as_str).unwrap_or("");
    let whole = format!("{do_} {where_} {}", row.get("if_not").and_then(Value::as_str).unwrap_or(""));
    let low = whole.to_lowercase();
    // His own call: money, logins, public pushes, deletions. A card that says one of these is his alone and goes in as
    // today, never asked for the fifth answer. Each is read as a WHOLE word ([`says_whole`]): a card that says it will
    // `push` the change is his call, and a card whose words merely carry `push` inside another word is not.
    let his_own_call = ["money", "pay", "paid", "payment", "refund", "dollar", "login", "log in", "log-in",
        "sign in", "signed in", "credential", "password", "public push", "push", "release", "publish", "delete",
        "deletion", "wipe", "evict"].iter().any(|w| says_whole(&low, w));
    if his_own_call {
        return false;
    }
    let yes_on_how_we_work = ["let", "allow", "keep", "stop", "change", "switch", "warn", "decide", "rule", "permit",
        "forbid", "ban", "make", "move", "send", "retire", "clean", "delete", "approve", "reject", "ok", "agree",
        "sign off", "sign-off"].iter()
        .any(|v| do_.to_lowercase().split_whitespace().any(|w| w.trim_matches(|c: char| !c.is_alphanumeric()) == *v));
    // A place other than his page: a place he must go to, read as a place the card names beyond his page.
    let here = ["here", "this page", "this card", "on this card", "one press", "one tap", "one button", "a press", "the page"];
    let place_other_than_here = !where_.trim().is_empty()
        && !here.iter().any(|h| where_.trim().to_lowercase() == *h || where_.trim().to_lowercase().starts_with(&format!("{h},")));
    // His hands: the card asks him to go, visit, plug in, sign in, or do it himself somewhere.
    let his_hands = ["visit", "go to", "go ", "plug", "unplug", "sign in", "log in", "type ", "press ", "tap ", "turn ",
        "power", "cable", "drive", "disk", "button", "switch", "laptop", "bench", "the lab"]
        .iter().any(|w| low.contains(w));
    yes_on_how_we_work || (place_other_than_here && his_hands)
}

/// Whether a card that owes [`TRIED_KEY`] says what was tried without the owner and by which means: its own `tried`
/// field when it carries one, else a means named in its words ([`says_a_means`] over `do`, `where` and `if_not`).
fn says_tried(row: &Value) -> bool {
    let tried = row.get(TRIED_KEY).and_then(Value::as_str).unwrap_or("").trim();
    if !tried.is_empty() {
        return true;
    }
    let words = [row.get("do"), row.get("where"), row.get("if_not")]
        .into_iter().filter_map(|v| v.and_then(Value::as_str)).collect::<Vec<_>>().join(" ");
    says_a_means(&words)
}

/// Whether a card owes the fifth answer ([`needs_tried`]) and whether it says what was tried without him
/// ([`says_tried`]): the replay of the last seven days' cards reads the one judge's own answer to both.
pub fn owes_tried(row: &Value) -> (bool, bool) {
    (needs_tried(row), says_tried(row))
}

/// What [`judge_card`] says about a card. `faults` keep it out of his page; `notes` are what the judge was unsure of,
/// and the card enters with them.
#[derive(Default, Debug)]
pub struct CardJudged {
    pub faults: Vec<String>,
    pub notes: Vec<String>,
}

impl CardJudged {
    /// Whether the card enters the owner's page.
    pub fn enters(&self) -> bool { self.faults.is_empty() }
}

/// The words of `text` as the judge reads them: punctuation kept only where it is part of a word.
fn words(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '~' && c != '#' && c != '.' && c != ':'))
        .filter(|w| !w.is_empty()).collect()
}

/// A row or goal number (`task/5674`, `goal/3`, `#12`).
fn row_number(w: &str) -> bool {
    w.strip_prefix("task/").or_else(|| w.strip_prefix("goal/")).or_else(|| w.strip_prefix('#'))
        .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
}

/// A commit id or a chat id: a run of hex of a length neither word nor address has.
fn commit_or_chat_id(w: &str) -> bool {
    (7..=40).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_hexdigit())
        && w.bytes().any(|b| b.is_ascii_digit()) && w.bytes().any(|b| b.is_ascii_alphabetic())
}

/// A settings key (`console.owner_wait_phrases`): a lowercase name over a dot over a name that carries its own underscore.
fn setting_key(w: &str) -> bool {
    let Some((before, after)) = w.split_once('.') else { return false };
    before.chars().all(|c| c.is_ascii_lowercase()) && before.len() >= 3
        && after.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == '.') && after.contains('_')
}

/// A file path. One slash alone is a choice ("yes/no") or a program's own command ("/login"), and a web address is
/// not a path.
fn file_path(w: &str) -> bool {
    !row_number(w) && !w.contains("://") && (w.starts_with("~/") || w.matches('/').count() > 1
        || w.rsplit_once('.').is_some_and(|(_, end)| matches!(end, "rs" | "md" | "json" | "jsonl" | "toml" | "py" | "sh" | "ts" | "yaml" | "db")))
}

/// Whether `line` opens on what he does or decides. "In that window, type ..." says it after where.
fn opens_on_his_act(line: &str) -> bool {
    let words = words(line);
    let asks = line.ends_with('?') || words.first().is_some_and(|w| ["may", "should"].iter().any(|q| w.eq_ignore_ascii_case(q)));
    let led = words.first().is_some_and(|w| ["after", "at", "before", "from", "in", "on", "when", "with"].iter().any(|p| w.eq_ignore_ascii_case(p)));
    asks || words.iter().take(if led { 8 } else { 1 }).any(|w| HIS_VERBS.iter().any(|v| w.eq_ignore_ascii_case(v)))
}

/// The ONE judge every door runs before a card enters the owner's page. It reads the four answers off `row`, each its
/// own field, and a card missing any of the four does not enter.
///
/// Wrong is a row number, a commit id, a chat id, a setting key, or a file path; a what-to-do longer than
/// [`DO_MAX_WORDS`] words; and the single word "decide". A plain web address, or a command he must type, is allowed
/// in `where`. What the judge is unsure of is a [`CardJudged::notes`], and the card enters with it.
pub fn judge_card(row: &Value) -> CardJudged {
    let mut faults: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let fault = |faults: &mut Vec<String>, said: String| { if !faults.contains(&said) { faults.push(said); } };
    let do_ = row.get("do").and_then(Value::as_str).unwrap_or("");
    for (key, plain) in CARD_ANSWERS {
        let value = row.get(key).and_then(Value::as_str).unwrap_or("").trim();
        if value.is_empty() {
            fault(&mut faults, format!("says nothing about {plain}"));
            continue;
        }
        for w in words(value) {
            if row_number(w) {
                fault(&mut faults, "names a row number".into());
            } else if commit_or_chat_id(w) {
                fault(&mut faults, "names a commit id or a chat id".into());
            } else if setting_key(w) {
                fault(&mut faults, "names a setting key".into());
            } else if file_path(w) && key == "where" {
                notes.push("names a file path in where".into());
            } else if file_path(w) {
                fault(&mut faults, "names a file path".into());
            }
        }
    }
    let do_words = words(do_).len();
    if do_words > DO_MAX_WORDS {
        fault(&mut faults, format!("says what to do in {do_words} words, more than {DO_MAX_WORDS}"));
    }
    if do_words == 1 && do_.trim().eq_ignore_ascii_case("decide") {
        fault(&mut faults, "says only \"decide\"".into());
    }
    if !do_.trim().is_empty() && !opens_on_his_act(do_) {
        notes.push("does not open on what he does".into());
    }
    if needs_tried(row) && !says_tried(row) {
        fault(&mut faults, format!("says nothing about {TRIED_PLAIN}"));
    }
    CardJudged { faults, notes }
}

/// Whether `row` already stands on the owner's page: a wait marker or `owner-ask` among its labels or refs.
pub fn on_the_page(row: &serde_json::Map<String, Value>) -> bool {
    ["labels", "refs"].iter().any(|field| row.get(*field).and_then(Value::as_array).is_some_and(|arr| arr.iter()
        .filter_map(Value::as_str).any(|l| is_wait_marker(l) || l.eq_ignore_ascii_case("owner-ask"))))
}

/// Whether this change is asked for the four answers: the card joins his page by it, or one of its answers is given.
/// Taking a card off his page, and any other change of one that stands there already, never is.
pub fn asked_for_answers(before: &serde_json::Map<String, Value>, after: &serde_json::Map<String, Value>, opts: &serde_json::Map<String, Value>) -> bool {
    on_the_page(after)
        && (!on_the_page(before) || CARD_ANSWERS.iter().any(|(key, _)| opts.get(*key).and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty())))
}

/// Put the answers a card carries (`--do --where --takes --if-not` and, where it owes one, `--tried`) on `row`, each
/// its own field. A flag not given leaves the field as it was, so a card already standing on his page is never judged
/// again by a change to another field of it.
pub fn card_answers_on(row: &serde_json::Map<String, Value>, opts: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut new = row.clone();
    for (key, _) in CARD_ANSWERS {
        if let Some(value) = opts.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
            new.insert(key.to_owned(), Value::from(value));
        }
    }
    if let Some(value) = opts.get(TRIED_KEY).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
        new.insert(TRIED_KEY.to_owned(), Value::from(value));
    }
    new
}

/// The card as his page would draw it from these answers: the what-to-do as its title, then where, how long,
/// "If you do nothing: ...", and — when the card carries one — "Tried without you:" as a quiet last line.
pub fn card_look(four: &[(&str, &str)]) -> String {
    let at = |key: &str| four.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or("");
    let tried = at(TRIED_KEY);
    let tried_line = if tried.is_empty() { String::new() } else { format!("\nTried without you: {tried}") };
    format!("{}\nWhere: {}\nHow long: {}\nIf you do nothing: {}{tried_line}", at("do"), at("where"), at("takes"), at("if_not"))
}

/// The refusal a door gives when [`judge_card`] keeps a card out: a short text that names ONLY what is missing or
/// wrong, with one filled-in example and the card as it would look. A door gives it with an exit code that is not 0.
pub fn card_refusal(door: &str, row: &Value, judged: &CardJudged) -> String {
    // His own words stand where he gave them; the example fills in what he left out.
    let filled: Vec<(String, String)> = CARD_ANSWERS.iter().map(|(key, _)| {
        let given = row.get(key).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let model = EXAMPLE.iter().find(|(k, _)| k == key).map(|(_, v)| *v).unwrap_or("");
        (card_flag(key), if given.is_empty() { model.to_owned() } else { given })
    }).collect();
    let mut look = CARD_ANSWERS.iter().map(|(key, _)| (*key, filled.iter().find(|(k, _)| k == &card_flag(key)).map(|(_, v)| v.as_str()).unwrap_or("")))
        .collect::<Vec<_>>();
    let mut flags = filled.iter().map(|(k, v)| format!("{k} \"{}\"", v.replace('"', "'"))).collect::<Vec<_>>().join(" ");
    let tried = if needs_tried(row) {
        let given = row.get(TRIED_KEY).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let tried = if given.is_empty() { TRIED_EXAMPLE.to_owned() } else { given };
        flags.push_str(&format!(" {} \"{}\"", card_flag(TRIED_KEY), tried.replace('"', "'")));
        Some(tried)
    } else {
        None
    };
    if let Some(tried) = tried.as_deref() {
        look.push((TRIED_KEY, tried));
    }
    format!(
        "{door}: REFUSED — the card does not enter his page: {}. File it as: {door} <title...> {flags}\nIt will look like:\n{}",
        judged.faults.join("; "),
        card_look(&look))
}

/// The note a door gives when [`judge_card`] was unsure: the card enters, and its writer is told. None when there is
/// nothing to say or the card was refused. A card the judge is sure of says nothing at all, so the door never prints
/// "note — " with no words behind it.
pub fn card_note(door: &str, judged: &CardJudged) -> Option<String> {
    judged.enters()
        .then(|| judged.notes.join("; "))
        .filter(|note| !note.trim().is_empty())
        .map(|note| format!("{door}: note — {note}"))
}

/// How far before a question a word that turns it ("no question for him") is looked for, in characters.
const TURNED_WITHIN: usize = 60;

/// The sentence of `text` that hands the owner a question, or None. `patterns` (`asked_before.question_patterns`) are read
/// case-blind with `{owner}` standing for any of `owners` or "the owner". What stands in double quotes is somebody's words and hands
/// over nothing, and a sentence that says there is none ("no", "not", "answered" shortly before, in the same clause) neither.
pub fn hands_a_question(text: &str, owners: &[String], patterns: &[String]) -> Option<String> {
    let low = crate::ownerwords::fold(text).to_lowercase();
    if !names_of(owners).iter().any(|n| low.contains(n.as_str())) && !low.contains("owner decision") {
        return None;
    }
    question_in(text, owners, patterns)
}

fn names_of(owners: &[String]) -> Vec<String> {
    owners.iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).chain(["the owner".into()]).collect()
}

/// [`hands_a_question`] of a text that is his to read, so it need not name him.
pub fn question_in(text: &str, owners: &[String], patterns: &[String]) -> Option<String> {
    let flat = crate::ownerwords::fold(text);
    let names = names_of(owners);
    let any = names.iter().map(|n| escaped(n)).collect::<Vec<_>>().join("|");
    let asks: Vec<Regex> = patterns.iter().filter(|p| !p.trim().is_empty())
        .filter_map(|p| python(&format!("(?i){}", p.replace("{owner}", &format!("(?:{any})")))).ok()).collect();
    let turned = python(r"(?i)\b(?:no|not|nothing|never|none|without|instead of|answered|closed|settled|don't)\b").ok()?;
    let mut said = String::new();
    for (n, part) in flat.split('"').enumerate() {
        said.push_str(if n % 2 == 0 { part } else { "\"\"" });
    }
    let stop = python(r"[.!?;]\s").ok()?;
    let ends = stop.find_iter(&said).map(|m| m.end()).chain([said.len()]);
    let mut from = 0;
    for end in ends {
        let sentence = said[from..end].trim();
        from = end;
        let hit = asks.iter().flat_map(|rx| rx.find_iter(sentence)).any(|m| {
            let before = &sentence[..m.start()];
            let clause = before.rsplit(['.', ';', ':', '!', '?']).next().unwrap_or("");
            !turned.find_iter(clause).any(|t| clause[t.end()..].chars().count() <= TURNED_WITHIN)
        });
        if hit {
            return Some(sentence.to_owned());
        }
    }
    None
}

fn escaped(name: &str) -> String {
    name.chars().flat_map(|c| (!c.is_alphanumeric() && c != ' ').then_some('\\').into_iter().chain([c])).collect()
}

/// The owner's name as the settings give it: the first of [`owner_names`].
pub fn owner_name(values: &serde_json::Map<String, Value>) -> String {
    owner_names(values.get("chat.owner_names")).swap_remove(0)
}

fn listed(set: Option<&Value>) -> Vec<String> {
    set.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// Every name the owner goes by, the one he is called by first: those `chat.owner_names` (`set`) lists, else the login, and
/// always the word `owner`.
pub fn owner_names(set: Option<&Value>) -> Vec<String> {
    let mut names = listed(set);
    if names.is_empty() { names.extend(["LOGNAME", "USER"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))); }
    names.push("owner".to_owned());
    names
}

/// Whether `name` is one of the owner's `names` ([`owner_names`]): case, a leading `@` and spaces around it do not matter.
pub fn is_owner_name(names: &[String], name: &str) -> bool {
    let name = name.trim().trim_start_matches('@').to_lowercase();
    names.iter().any(|n| n.to_lowercase() == name)
}

/// Why no agent may carry `name`, or None: it is one of the owner's, and some doors take him by his name alone. The one
/// judgement of every door that gives a name out. With no list set, any login a door may read for his name counts.
pub fn no_agents_name(set: Option<&Value>, name: &str) -> Option<String> {
    let mut names = owner_names(set);
    if listed(set).is_empty() {
        names.extend(["USER", "LNAME", "USERNAME"].iter().filter_map(|k| std::env::var(k).ok()).filter(|v| !v.is_empty()));
        names.extend(crate::account::login(crate::fs::current_uid()).ok().flatten());
    }
    is_owner_name(&names, name).then(|| format!("{} is a name of the owner, no agent can carry it; take another name", name.trim()))
}

/// When the row became one of the owner's asks (or marked `waits:owner`): the instant its `label` or wait marker was
/// added, else when it was created. None when the row records neither.
pub fn asked_at(row: &Value, label: &str) -> Option<f64> {
    let from = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0);
    row.get("label_update").and_then(|l| added(l, label)).and_then(|l| from(l.get("at"))).or_else(|| from(row.get("created")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn phrases() -> Vec<String> { DEFAULT_PHRASES.iter().map(|s| (*s).to_owned()).collect() }

    #[test]
    fn a_row_waits_on_the_owner_when_its_own_words_say_so() {
        let by_because = json!({"next": "film made", "clock_move": {"because": "waits on Quinn watching the film"}});
        let by_note = json!({"note": "parked until quinn decides"});
        let agent = json!({"next": "seat is running the bench", "note": "waits on the build"});
        assert!(waits_on_owner(&by_because, "quinn", &phrases()));
        assert!(waits_on_owner(&by_note, "Quinn", &phrases()));
        assert!(!waits_on_owner(&agent, "quinn", &phrases()));
        assert!(!waits_on_owner(&by_because, "", &phrases()), "no owner name, no name phrase");
        assert!(!waits_on_owner(&by_because, "quinn", &[]), "no phrases say nothing");
    }

    #[test]
    fn owner_wait_needs_a_whole_affirmative_phrase() {
        let waits = |note: &str| waits_on_owner(&json!({"note": note}), "Quinn", &phrases());
        for note in ["until Quinnell responds", "McQuinn decides", "no owner decision needed",
                     "not waiting on Quinn", "no longer waiting on Quinn", "owner decisions logged"] {
            assert!(!waits(note), "false owner page: {note}");
        }
        assert!(waits("Not waiting on Quinnell; waiting on QUINN."));
        assert!(waits("No build left. Owner decision: which date?"));
        assert!(waits("Not waiting on Quinn for A; waiting on Quinn for B."));
    }

    /// A card with all four answers; `skip` names the one taken away.
    fn card(skip: &str) -> Value {
        let all = json!({"do": "Plug in the new backup disk", "where": "the computer in the kitchen, any free port",
                         "takes": "about 5 minutes", "if_not": "the copy fails again tonight"});
        all.as_object().unwrap().iter()
            .filter(|(k, _)| *k != skip)
            .fold(serde_json::Map::new(), |mut m, (k, v)| { m.insert(k.clone(), v.clone()); m }).into()
    }

    /// A full card whose `do` is `over`.
    fn with_do(over: &str) -> Value {
        let mut row = card("").as_object().unwrap().clone();
        row.insert("do".into(), json!(over));
        row.into()
    }

    #[test]
    fn an_old_card_leaves_his_page_without_the_four_answers_and_none_comes_onto_it() {
        let row = |v: serde_json::Value| v.as_object().unwrap().clone();
        let (on, off, none) = (row(json!({"labels": ["waits:owner"]})), row(json!({"labels": []})), row(json!({})));
        assert!(!asked_for_answers(&on, &off, &none), "taking it off");
        assert!(!asked_for_answers(&on, &on, &none), "another change of it");
        assert!(asked_for_answers(&off, &on, &none), "coming onto it");
        assert!(asked_for_answers(&on, &on, &row(json!({"do": "Pick the tag"}))), "an answer given");
    }

    // danger: refusal: without it a card with no what-to-do, where, how long or if-not enters the owner's page and he cannot act on it.
    /// The one table: a card missing any one of the four does not enter, a full one does, and what is wrong is named.
    #[test]
    fn a_card_enters_his_page_only_with_all_four_answers() {
        for (missing, said) in [("do", "what to do"), ("where", "where"), ("takes", "how long"), ("if_not", "what happens if he does nothing")] {
            let judged = judge_card(&card(missing));
            assert!(!judged.enters(), "{missing} missing must not enter: {:?}", judged.faults);
            assert!(judged.faults.iter().any(|f| f.contains(said)), "{missing} missing: {:?}", judged.faults);
        }
        assert!(judge_card(&card("")).enters(), "a full card enters: {:?}", judge_card(&card("")));
        // What is wrong is named, and the refusal shows one filled-in example and the card as it would look.
        for (over, said) in [
            ("task/5674", "a row number"),
            ("Read what f570787b18 changed", "a commit id"),
            ("Decide console.owner_wait_phrases", "a setting key"),
            ("decide", "says only \"decide\""),
            ("Plug in the disk and then also sign in to the router page and then say whether the old one stays or goes and finally write down what you chose", "more than 25"),
        ] {
            let judged = judge_card(&with_do(over));
            assert!(!judged.enters(), "{over}: {:?}", judged.faults);
            assert!(judged.faults.iter().any(|f| f.contains(said)), "{over}: {:?}", judged.faults);
            let refusal = card_refusal("fleet decide", &with_do(over), &judged);
            assert!(refusal.contains("--do \"") && refusal.contains("If you do nothing:"), "{refusal}");
        }
        // A file path is wrong away from where, and a plain web address or a command he must type is allowed there.
        assert!(!judge_card(&json!({"do": "Delete it", "where": "Settings", "takes": "/srv/old/notes", "if_not": "it stays"})).enters());
        for where_ in ["/srv/old/notes", "https://example.org/a/b", "type /login in that window"] {
            let judged = judge_card(&json!({"do": "Look at Settings, Usage and pick a plan", "where": where_, "takes": "5 minutes", "if_not": "it stays"}));
            assert!(judged.enters(), "{where_}: {:?}", judged.faults);
        }
        // Unsure is a note, and the card enters with it.
        let unsure = judge_card(&json!({"do": "The dead seat folder still holds two keys", "where": "Settings", "takes": "5 minutes", "if_not": "it stays"}));
        assert!(unsure.enters(), "{unsure:?}");
        assert!(card_note("fleet decide", &unsure).unwrap().contains("does not open on what he does"), "{unsure:?}");
        // A card the judge is sure of says nothing: no door prints "note — " with no words behind it.
        let sure = judge_card(&json!({"do": "Pick the tag for the gate", "where": "the Settings page", "takes": "about a minute", "if_not": "the gate stays untagged"}));
        assert!(sure.enters(), "{sure:?}");
        assert_eq!(card_note("fleet decide", &sure), None, "a sure card says nothing: {sure:?}");
        assert_eq!(card_note("fleet decide", &judge_card(&json!({"do": "decide"}))), None, "a refused card says nothing");
        let off_page = json!({"do": "Approve the new backup plan", "where": "the Settings page", "takes": "5 minutes", "if_not": "the plan stays unruled"});
        let judged = judge_card(&off_page);
        assert!(!judged.enters(), "{judged:?}");
        assert!(judged.faults.iter().any(|f| f.contains("what was tried without him")), "{judged:?}");
        // The refusal it already prints asks for the line once, beside the four.
        let refusal = card_refusal("fleet decide", &off_page, &judged);
        assert!(refusal.contains("--tried "), "{refusal}");
        assert!(refusal.contains("Tried without you:"), "{refusal}");
        // The same card with the line goes through.
        let with_tried = json!({"do": "Approve the new backup plan", "where": "the Settings page", "takes": "5 minutes", "if_not": "the plan stays unruled", "tried": "signed in to the machine and checked the plan ourselves"});
        let judged = judge_card(&with_tried);
        assert!(judged.enters(), "{judged:?}");
        // A card that says a means in its own words owes nothing further: the line is already in it.
        let said_a_means = json!({"do": "Approve the new backup plan", "where": "the Settings page", "takes": "5 minutes", "if_not": "we signed in to the machine and ran the test ourselves"});
        let judged = judge_card(&said_a_means);
        assert!(judged.enters(), "{judged:?}");
        // A card that asks a yes on how we work owes the fifth answer too.
        let a_yes = json!({"do": "Allow the new gate to run on the shared hub", "where": "here", "takes": "5 minutes", "if_not": "the gate stays off"});
        let judged = judge_card(&a_yes);
        assert!(!judged.enters(), "{judged:?}");
        assert!(judged.faults.iter().any(|f| f.contains("what was tried without him")), "{judged:?}");
        // A card he asked for himself, and a card that owes nothing, go in as today: nothing held back silently.
        let on_page_only = json!({"do": "Plug in the new backup disk", "where": "here", "takes": "5 minutes", "if_not": "the copy fails again tonight"});
        let judged = judge_card(&on_page_only);
        assert!(judged.enters(), "{judged:?}");
        // His own call — money, logins, public pushes, deletions — is never asked for the fifth answer.
        for do_ in ["Pay for the new backup disk", "Sign in to the router page", "Publish the release", "Delete the old folder"] {
            let card = json!({"do": do_, "where": "the Settings page", "takes": "5 minutes", "if_not": "it stays"});
            let judged = judge_card(&card);
            assert!(judged.enters(), "{do_} is his own call, never asked for tried: {judged:?}");
        }
    }

    // danger: login: an agent that carries a name of the owner is taken for him at every door that asks for his name alone
    #[test]
    fn a_name_of_the_owner_is_no_agents_however_it_is_written() {
        let set = json!(["Robin", " Sam ", ""]);
        for name in ["Robin", "robin", "ROBIN", "@robin", " robin ", "sam", "owner", "Owner", "@owner"] {
            let why = no_agents_name(Some(&set), name).unwrap_or_else(|| panic!("{name:?} is his"));
            assert_eq!(why, format!("{} is a name of the owner, no agent can carry it; take another name", name.trim()));
        }
        for name in ["admin", "", "@", "seat-a", "robin-2", "not-robin", "owner-ask", "robin.sam"] { assert_eq!(no_agents_name(Some(&set), name), None, "{name:?}"); }
        assert_eq!(owner_name(json!({"chat.owner_names": set}).as_object().unwrap()), "Robin");
        // With no list, the login is his, and the word owner still.
        let login = crate::account::login(crate::fs::current_uid()).unwrap().unwrap();
        for unset in [None, Some(&json!([]))] {
            assert!(no_agents_name(unset, &login).is_some() && no_agents_name(unset, "owner").is_some() && no_agents_name(unset, "seat-a").is_none());
        }
    }

    #[test]
    fn a_row_is_asked_when_its_label_was_added_else_created() {
        let row = json!({"created": 100.0, "label_update": {"added": ["owner-ask"], "at": 200.0}});
        assert_eq!(asked_at(&row, "owner-ask"), Some(200.0));
        assert_eq!(asked_at(&row, "other"), Some(100.0));
        assert_eq!(asked_at(&json!({}), "owner-ask"), None);
        let wait_row = json!({"created": 100.0, "labels": ["waits:owner"], "label_update": {"added": ["waits:owner"], "at": 250.0}});
        assert_eq!(asked_at(&wait_row, "owner-ask"), Some(250.0));
        assert!(marked_waits_on_owner(&wait_row));
        assert!(waits_on_owner(&wait_row, "", &[]));
        assert!(marked_waits_on_owner(&json!({"waits": "owner"})));
        assert!(marked_waits_on_owner(&json!({"refs": ["waits:owner"]})));
        assert!(!marked_waits_on_owner(&json!({"labels": ["post-0.1"]})));
    }
}
