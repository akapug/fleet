//! Whose move a task row waits on: the owner's, or an agent's. One copy for the On You page (fleetd-console) and the
//! pager that tells the project lead a row waiting on the owner went late (fleetd-bones `ownerwait`).
//!
//! The task record already carries the words: a row parked on the owner's decision says so in its `next`, its `note`
//! or the `because` of its last `clock_move`. A row waits on the owner when any of those says one of the phrases
//! (`console.owner_wait_phrases`, `{owner}` standing for the owner's name), compared casefolded. No new field is added.
//!
//! Once he has answered the row such words ask nothing again: only its card ([`CARD_ANSWERS`]), reading differently than it
//! did when he answered, does ([`answered`]).

use crate::guardmodes::{only_a_note, GuardModes, BYPASS_PREFIX, OWNER_CHOICE};
use crate::regex::{python, Regex};
use serde_json::{Map, Value};

/// The one-word label marking a row whose next step waits on the owner (`fab task update ID --add-label waits:owner`).
const WAIT_LABEL: &str = "waits:owner";

/// The label that marks a task row as one of the owner's asks (shared by console, planner, and tasks).
pub const OWNER_ASK_LABEL: &str = "owner-ask";

/// Doc pathspecs scanned for owner-ask lines (shared by chat owner-cards and hooks ownerask settle).
pub const OWNER_ASK_DOC_GLOBS: &[&str] = &["*.md", "*.markdown", "*.rst", "*.txt"];

/// Most primary clones under one project's registry path an owner-ask doc scan opens.
pub const OWNER_ASK_MAX_REPOS: usize = 40;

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

pub const NOT_READ_BACK_KEY: &str = "not_read_back";

/// The plain name [`judge_card`] asks `tried` under, in the refusal it already prints.
const TRIED_PLAIN: &str = "what was tried without him, by which means, and what the search in our own history found";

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

/// The filled-in `tried`, shown beside the four when [`judge_card`] asks for it. It carries the three the ask now
/// names: what was tried, by which means, and what the search in our own history found (the command and what it found).
/// The command is written without backticks: the refusal prints the example inside a double-quoted `--tried`, and a
/// backtick there would let a shell that pastes it run `git grep` before the card is filed.
const TRIED_EXAMPLE: &str = "signed in to the machine and ran the test ourselves on a device of ours; the search in our own history (git grep -n the act) found the lead did it before without him";

/// The means a card may say it reached by, each a word or short phrase the card's own words carry when it names one
/// (sign in to the machine, computer use, a test device of ours, a decision of the lead). A card that says none of
/// these is not asked for `tried`: it never reached past his page into his hands or a yes on how we work.
const MEANS: &[&str] = &[
    "sign in", "signed in", "sign-on", "sign on", "login", "log in", "logged in", "credential",
    "computer use", "computer-use", "remote", "ssh", "terminal", "shell", "cli",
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
/// His own call: money, logins, public pushes, deletions. A card that says one of these (as a whole word) is his alone
/// and never owes the fifth answer. One list, one reading ([`says_whole`]), for the judge and for the replay that reads
/// the judge's answer back: a card that says it will `push` the change is his call, a card whose words merely carry
/// `push` inside another word is not.
const OWN_CALL_WORDS: [&str; 21] = ["money", "pay", "paid", "payment", "refund", "dollar", "login", "log in",
    "log-in", "sign in", "signed in", "credential", "password", "public push", "push", "release", "publish", "delete",
    "deletion", "wipe", "evict"];

/// The card's own words: `do` (else `title`, where the seat left the what-to-do to the title), `where`, and the two
/// with `if_not` joined and lowercased. [`is_own_call`] and [`needs_tried`] read these, so the reading stays one.
fn own_words(row: &Value) -> (String, String, String) {
    let do_ = row.get("do").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
        .or_else(|| row.get("title").and_then(Value::as_str)).unwrap_or("").to_owned();
    let where_ = row.get("where").and_then(Value::as_str).unwrap_or("").to_owned();
    let low = format!("{do_} {where_} {}", row.get("if_not").and_then(Value::as_str).unwrap_or("")).to_lowercase();
    (do_, where_, low)
}

/// Whether the card is his own call: one of [`OWN_CALL_WORDS`] as a whole word in its own words ([`own_words`]).
pub fn is_own_call(row: &Value) -> bool {
    let (_, _, low) = own_words(row);
    OWN_CALL_WORDS.iter().any(|w| says_whole(&low, w))
}

/// More words of the same four kinds. [`is_own_call`] weighs whether a card owes an answer more and may miss one of these;
/// [`kept_for_him`] may not.
const KEPT_WORDS: [&str; 92] = ["$", "€", "£", "usd", "eur", "dollars", "euro", "euros", "pays", "paying", "payments", "refunds", "buy", "buys",
    "buying", "bought", "purchase", "order", "spend", "spending", "price", "costs", "invoice", "billing", "bank", "credit card", "subscribe",
    "subscription", "account", "accounts", "logins", "logging in", "log into", "sign into", "sign-in", "sign-ins", "signing in", "sign up",
    "credentials", "passwords", "passphrase", "passkey", "secret", "secrets", "token", "tokens", "key", "keys", "oauth", "public", "publicly",
    "publishes", "published", "publishing", "pushes", "pushed", "pushing", "releases", "released", "releasing", "announce", "announcement",
    "tweet", "newsletter", "blog", "launch", "website", "go live", "goes live", "deletes", "deleted", "deleting", "deletions", "remove",
    "removes", "removed", "removing", "erase", "erased", "erases", "purge", "destroy", "destroys", "drop table", "drop the", "overwrite", "overwrites",
    "wiped", "wipes", "discard", "trash", "throw away"];

/// Whether `text` names money, a sign-in or a key, something the public sees, or a deletion, in any word known here. For who
/// lets a card be answered away from his own page: a word too many costs him a walk there, one that is missing his say.
pub fn kept_for_him(text: &str) -> bool {
    OWN_CALL_WORDS.iter().chain(&KEPT_WORDS).any(|w| says_whole(text, w))
}

fn needs_tried(row: &Value) -> bool {
    let (do_, where_, low) = own_words(row);
    // His own call: money, logins, public pushes, deletions. A card that says one of these is his alone and goes in as
    // today, never asked for the fifth answer ([`is_own_call`], one list and one reading with the replay's).
    if is_own_call(row) {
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

/// The sentence of `text` that hands the owner a question, or None. `patterns` are read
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

/// Uppercase word-boundary marker check (no ASCII letter or digit on either side, matching `stop_clean.ts:carries`).
fn carries_word(text: &str, marker: &str) -> bool {
    if marker.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(rel) = text[start..].find(marker) {
        let pos = start + rel;
        let end = pos + marker.len();
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

/// Strip fenced code blocks, `>` blockquotes, and paired inline `` `...` `` / `"..."` spans so quoted examples
/// and code blocks never trigger the pre-send owner hand-back check.
fn unquoted_prose(text: &str) -> String {
    let mut fenced = false;
    let mut out = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced || trimmed.starts_with('>') {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if (b == b'`' || b == b'"') && line[i + 1..].contains(b as char) {
                let close = i + 1 + line[i + 1..].find(b as char).unwrap_or(0);
                out.push(' ');
                i = close + 1;
                continue;
            }
            if let Some(end) = single_quoted_end(bytes, i) {
                out.push(' ');
                i = end + 1;
                continue;
            }
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Where the `'...'` span closes that opens at `open`, if one does. An apostrophe inside a word (`the owner's call`) neither opens nor
/// closes one, as in `QUOTE_SINGLE` of `rules/quote_check.ts`.
fn single_quoted_end(line: &[u8], open: usize) -> Option<usize> {
    if line[open] != b'\'' || open > 0 && line[open - 1].is_ascii_alphanumeric() {
        return None;
    }
    (open + 1..line.len()).find(|&i| line[i] == b'\'' && line.get(i + 1).is_none_or(|next| !next.is_ascii_alphanumeric()))
}

fn word_bounded_match(haystack: &str, needle: &str, negatable: bool) -> bool {
    let bytes = haystack.as_bytes();
    let nbytes = needle.as_bytes();
    if nbytes.is_empty() {
        return false;
    }
    let check_left = nbytes[0].is_ascii_alphanumeric();
    let check_right = nbytes[nbytes.len() - 1].is_ascii_alphanumeric();
    let step = needle.chars().next().map_or(1, char::len_utf8);
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let pos = start + rel;
        let end = pos + needle.len();
        let left_ok = !check_left || pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = !check_right || end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok && (!negatable || !negated_before(&haystack[..pos])) {
            return true;
        }
        start = pos + step;
    }
    false
}

fn negated_before(before: &str) -> bool {
    let clause = before.rsplit(['.', '!', '?', ';', ':', '\n']).next().unwrap_or("");
    let tail = match clause.char_indices().rev().nth(31) {
        Some((idx, _)) => &clause[idx..],
        None => clause,
    };
    [
        "not",
        "don't",
        "dont",
        "doesn't",
        "doesnt",
        "isn't",
        "isnt",
        "never",
        "no need",
        "no longer",
        "instead of",
    ]
    .iter()
    .any(|neg| word_bounded_match(tail, neg, false))
}

fn blocked_without(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nbytes = needle.as_bytes();
    if nbytes.is_empty() {
        return false;
    }
    let step = needle.chars().next().map_or(1, char::len_utf8);
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let pos = start + rel;
        let end = pos + needle.len();
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            let clause = haystack[..pos].rsplit(['.', '!', '?', ';', ':', '\n']).next().unwrap_or("");
            let tail = match clause.char_indices().rev().nth(31) {
                Some((idx, _)) => &clause[idx..],
                None => clause,
            };
            if [
                "blocked", "block", "cannot", "can't", "cant", "won't", "wont", "wait", "waiting", "waits", "held",
                "hold", "stopped", "stop", "refuse", "refuses", "refused",
            ]
            .iter()
            .any(|lead| word_bounded_match(tail, lead, false))
            {
                return true;
            }
        }
        start = pos + step;
    }
    false
}

/// Detect third-person / owner-directed hand-backs in outgoing chat rows or task comments.
/// Deliberately NEVER matches first/second-person peer phrasing (`your call`, `shall I`, `want me to`),
/// which had 93.3% FP in peer-to-peer chat where "you" is another seat.
/// Skips `>` blockquotes, fenced code blocks, paired `"..."` / `'...'` / `` `...` `` spans, and passes whenever
/// the unquoted body carries the uppercase `ASKED` escape marker (`ASKED: <where you looked>`).
pub fn hands_back_to_owner(text: &str, owners: &[String]) -> Option<HandBack> {
    let plain = unquoted_prose(text);
    if plain.trim().is_empty() || carries_word(&plain, "ASKED") {
        return None;
    }
    let flat = crate::ownerwords::fold(&plain);
    let (label, needle) = matched_handback(&flat.to_lowercase(), owners)?;
    // Only for the telling, the verdict stands: the first sentence that meets the same words alone, else the whole text.
    let sentence = flat
        .split_inclusive(['.', '!', '?'])
        .find(|s| matched_handback(&s.to_lowercase(), owners).is_some_and(|(_, n)| n == needle))
        .unwrap_or(&flat)
        .trim();
    let low = sentence.to_lowercase();
    let at = low.find(&needle).map_or(0, |i| low[..i].chars().count());
    let words = sentence.chars().skip(at).take(needle.chars().count()).collect();
    Some(HandBack { label, words, sentence: crate::ownerwords::excerpt(sentence, at, 100) })
}

/// What the hand-back check met: its `label` for the ledger, then the `words` that matched and the `sentence` they stand in
/// (cut short), both as the writer has them.
#[derive(Debug, PartialEq)]
pub struct HandBack {
    pub label: &'static str,
    pub words: String,
    pub sentence: String,
}

fn asks_nothing(after: &str) -> bool {
    [" hold", " row"].iter().any(|thing| after.starts_with(thing))
        || [" is over", " ended", " has ended"].iter().filter_map(|said| after.strip_prefix(said))
            .any(|rest| rest.trim_start_matches(' ').chars().next().is_none_or(|c| ",.;:!?()\n".contains(c)))
}

/// The matching rules over folded, lowercased prose: the first that fires, as its label and the words it looked for.
fn matched_handback(low: &str, owners: &[String]) -> Option<(&'static str, String)> {
    if word_bounded_match(low, "[owner decision]", false) {
        return Some(("[owner decision]", "[owner decision]".to_owned()));
    }
    const NEGATABLE_HANDBACKS: &[(&str, &str)] = &[
        ("ask him in your pane", "ask him in your pane"),
        ("ask him there", "ask him there"),
        ("ask him directly", "ask him directly"),
        ("ask the owner", "ask the owner"),
        ("he is in your pane", "he is in your pane"),
        ("he's in your pane", "he's in your pane"),
        ("needs his yes", "needs his yes"),
        ("need his yes", "needs his yes"),
        ("the owner's call", "owner's call"),
        ("needs the owner's yes", "needs owner's yes"),
        ("need the owner's yes", "needs owner's yes"),
        ("needs an owner decision", "owner decision"),
        ("needs owner decision", "owner decision"),
        ("need an owner decision", "owner decision"),
        ("need owner decision", "owner decision"),
        ("for an owner decision", "owner decision"),
        ("for owner decision", "owner decision"),
        ("pending owner decision", "owner decision"),
        ("awaiting owner decision", "owner decision"),
    ];
    for &(needle, label) in NEGATABLE_HANDBACKS {
        if word_bounded_match(low, needle, true) {
            return Some((label, needle.to_owned()));
        }
    }
    if blocked_without(low, "without his word") {
        return Some(("without his word", "without his word".to_owned()));
    }
    if blocked_without(low, "without the owner's word") {
        return Some(("without owner's word", "without the owner's word".to_owned()));
    }
    for raw in owners {
        let name = raw.trim().trim_start_matches('@').to_lowercase();
        if name.is_empty() {
            continue;
        }
        if name != "owner" && word_bounded_match(low, &format!("ask {name}"), true) {
            return Some(("ask owner", format!("ask {name}")));
        }
        // Each call for itself: one that asks nothing excuses no other.
        let call = format!("{name}'s call");
        let mut parts = low.split(&call);
        let mut unnamed = parts.next().unwrap_or("").to_owned();
        for after in parts {
            if !asks_nothing(after) { unnamed.push_str(&call); }
            unnamed.push_str(after);
        }
        if word_bounded_match(&unnamed, &call, true) {
            return Some(("owner's call", call));
        }
        let without = format!("without {name}'s word");
        if blocked_without(low, &without) {
            return Some(("without owner's word", without));
        }
        for yes in [format!("needs {name}'s yes"), format!("need {name}'s yes")] {
            if word_bounded_match(low, &yes, true) {
                return Some(("needs owner's yes", yes));
            }
        }
    }
    None
}

/// The words that make a hand-back a login-gated claim: an act said to need the owner's login, his own hands, or to be impossible for an agent.
const LOGIN_WORDS: &[&str] = &["login", "log in", "log-in", "logged in", "logging in", "signed in", "sign in", "signing in", "signin", "sign-in", "credential", "password", "passkey", "session"];
/// The press the hand-back is about, as it stands in a row with its inflections. A row that speaks of a press, of the
/// owner's login, or that no agent can do it, carries the pointer (the owner's word: "a press or of his login").
const PRESS_WORDS: &[&str] = &["press", "presses", "pressing", "pressed", "click", "clicks", "clicking", "clicked", "tap", "taps", "tapping", "button", "buttons"];
const AGENT_ONLY_WORDS: &[&str] = &["no agent", "not an agent", "agents cannot", "agents can't", "agent cannot", "agent can't"];

pub fn login_gated_claim(text: &str) -> bool {
    let low = text.to_lowercase();
    PRESS_WORDS.iter().any(|w| says_whole(&low, w))
        || LOGIN_WORDS.iter().any(|w| says_whole(&low, w))
        || AGENT_ONLY_WORDS.iter().any(|w| says_whole(&low, w))
}

/// Refusal wording when `hands_back_to_owner` triggers on a chat row or task comment without `ASKED:`.
pub fn handback_refusal(door: &str, hit: &HandBack) -> String {
    let HandBack { words, sentence, .. } = hit;
    let pointer = if login_gated_claim(&format!("{words} {sentence}")) {
        " If the act only looks gated on the owner's login: an agent tests it by starting a toy fleet and being its owner there, and presses the buttons itself (docs/two-agents.md#press-the-buttons-as-a-toys-owner).\n  "
    } else {
        ""
    };
    format!(
        "{door}: REFUSED — this hands a question back to the owner: \"{words}\" in \"{sentence}\". Nothing was sent.\n  \
         Check owner-words / standing rules first (YOYE: yes once, yes everywhere — premise:never-manufacture-an-owner-gate-for-your-own-job); \
         if it is already covered, decide and act without handing it back.{pointer}\n  \
         Rewrite and resend: still unresolved or owner-only (money, logins, public release, irreversible delete; not the next release, \
         nor restarting what is already signed in), add `ASKED: <where you looked>`; nothing asked, put \"{words}\" in double quotes (quoted words are not read)."
    )
}

/// The hand-back check's id in `judge.guard_modes` and on the friction ledger. In the owner's words: "Stops an agent whose
/// message seems to hand you a question you already answered. In its first 14 hours ten of eleven stops were wrong."
pub const HAND_BACK_GUARD: &str = "hand-back";

/// [`hands_back_to_owner`] at a door, under the owner's setting. `Err` is the refusal, counted; `Ok` is the note of a
/// guard he turned down. `counted` is false when the door asks the same text again later, so it is counted once.
#[cfg(unix)]
pub fn hand_back_at(
    text: &str, owners: &[String], door: &str, modes: impl FnOnce() -> GuardModes, global_dir: &std::path::Path, seat: &str, counted: bool,
) -> Result<Option<String>, String> {
    let Some(found) = hands_back_to_owner(text, owners) else { return Ok(None) };
    let hit = found.label;
    let mut turned = Vec::new();
    if let Some(refusal) = modes().stands(HAND_BACK_GUARD, handback_refusal(door, &found), &mut turned) {
        let why = format!("hands a question back to the owner ({hit}); cure: resend with ASKED: <where you looked> (on {door})");
        // Evidence never holds the refusal it counts.
        let _ = crate::friction::append(global_dir, serde_json::json!({"guard": HAND_BACK_GUARD, "seat": seat, "session": seat, "reason": HAND_BACK_GUARD, "why": why}));
        return Err(refusal);
    }
    let Some(down) = turned.pop() else { return Ok(None) };
    if counted {
        down.count(global_dir, BYPASS_PREFIX, Some(seat));
    }
    // The refusal's own first sentence says REFUSED, of a text that goes through.
    Ok(down.said.map(|_| only_a_note(HAND_BACK_GUARD, OWNER_CHOICE, &format!("This hands a question back to the owner ({hit})."))))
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
    if is_owner_name(&[crate::outside::ADMIN_NAME.to_owned()], name) {
        return Some("admin is the name of the administrator's key, no agent can carry it; take another name".to_owned());
    }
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
        // A full card that owes nothing enters.
        let owes_nothing = json!({"do": "Pick the tag for the gate", "where": "the Settings page", "takes": "about a minute", "if_not": "the gate stays untagged"});
        assert!(judge_card(&owes_nothing).enters(), "a full card enters: {:?}", judge_card(&owes_nothing));
        let judged = judge_card(&card(""));
        assert!(!judged.enters(), "the EXAMPLE is a hands card: {:?}", judged.faults);
        assert!(judged.faults.iter().any(|f| f.contains("what was tried without him")), "{judged:?}");
        let refusal = card_refusal("fleet decide", &card(""), &judged);
        assert!(refusal.contains("--tried "), "{refusal}");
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
        assert!(!refusal.contains('`'), "the printed --tried example holds no backtick: {refusal}");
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
        let bare_computer = json!({"do": "Plug the cable into your computer", "where": "the kitchen", "takes": "5 minutes", "if_not": "the copy fails again"});
        let judged = judge_card(&bare_computer);
        assert!(!judged.enters(), "bare 'computer' must not count as a means: {judged:?}");
        assert!(judged.faults.iter().any(|f| f.contains("what was tried without him")), "{judged:?}");
        // "computer use" still counts as a means: the same card with it, and with the line, goes through.
        let said_computer_use = json!({"do": "Plug the cable into your computer", "where": "the kitchen", "takes": "5 minutes", "if_not": "we ran computer use on the bench"});
        let judged = judge_card(&said_computer_use);
        assert!(judged.enters(), "'computer use' counts as a means: {judged:?}");
        // A hands word standing on its own still owes the fifth answer (must not change).
        let hands_word = json!({"do": "plug the cable into the bench laptop", "where": "the lab", "takes": "5 minutes", "if_not": "the copy fails"});
        let judged = judge_card(&hands_word);
        assert!(!judged.enters(), "a hands word on its own still owes: {judged:?}");
    }

    // danger: login: an agent that carries a name of the owner is taken for him at every door that asks for his name alone
    #[test]
    fn a_name_of_the_owner_is_no_agents_however_it_is_written() {
        let set = json!(["Robin", " Sam ", ""]);
        for name in ["Robin", "robin", "ROBIN", "@robin", " robin ", "sam", "owner", "Owner", "@owner"] {
            let why = no_agents_name(Some(&set), name).unwrap_or_else(|| panic!("{name:?} is his"));
            assert_eq!(why, format!("{} is a name of the owner, no agent can carry it; take another name", name.trim()));
        }
        assert!(no_agents_name(Some(&set), "@Admin").is_some());
        for name in ["", "@", "seat-a", "robin-2", "not-robin", "owner-ask", "robin.sam"] { assert_eq!(no_agents_name(Some(&set), name), None, "{name:?}"); }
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

    // danger: refusal: a word anywhere beside his call lets a decision past the door, or a telephone call he had is refused
    #[test]
    fn a_telephone_call_of_the_owner_is_no_decision_handed_back_to_him() {
        let owners = vec!["Robin".to_string()];
        for pass in [
            "Robin's call is over (12:04 to 12:26 AM, 99 turns, voice-calls/...)", "your call to end", "on the call",
            "once Robin's call is over, I post it", "Robin's call has ended", "Robin's call hold on the board", "Robin's call row on the board",
        ] {
            assert_eq!(hands_back_to_owner(pass, &owners), None, "expected pass: {pass:?}");
        }
        let let_out: Vec<&str> = [
            "that is Robin's call", "Robin's call whether we ship", "Robin's call - whether we ship", "It is Robin's call by 7:00 AM",
            "Robin's call whether we start over", "it is Robin's call who turns it on", "Robin's call within ten minutes",
            "what it is called is Robin's call", "Robin's call over which of the two", "Robin's call is over which of the two",
            "Robin's call whether we wait 20 minutes.", "I called the host twice, so shipping is Robin's call.",
            "Which telephone line stays is Robin's call", "Robin's call whether we close from 12:04 to 12:26",
            "That is Robin's call - hold the landing until he answers.", "It is Robin's call, hold the landing",
            "Robin's call is over. Whether we ship is Robin's call.", "Whether we ship is Robin's call. Robin's call is over.",
        ].into_iter().filter(|hit| hands_back_to_owner(hit, &owners).is_none()).collect();
        assert!(let_out.is_empty(), "decisions let out: {let_out:#?}");
    }

    // danger: refusal: a refusal that names a label and keeps its rewrites off the last line is met again by the same seat
    #[cfg(unix)]
    #[test]
    fn the_hand_back_refusal_names_the_matched_words_and_its_last_line_carries_both_rewrites() {
        let owners = vec!["Robin".to_string()];
        let dir = std::env::temp_dir().join(format!("handback-words-{}", std::process::id()));
        let text = "The film is cut.\nWhich phone line is Robin's call: the old one? Nothing else waits.";
        let refusal = hand_back_at(text, &owners, "door", GuardModes::default, &dir, "seat", false).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refusal.contains("\"Robin's call\" in \"Which phone line is Robin's call: the old one?\""), "{refusal}");
        let last = refusal.lines().last().unwrap();
        for said in ["`ASKED: <where you looked>`", "put \"Robin's call\" in double quotes", "not the next release", "signed in"] {
            assert!(last.contains(said), "{said}: {last}");
        }
        // Both rewrites pass, as the line says.
        for resent in [text.replace("Robin's call", "\"Robin's call\""), format!("{text} ASKED: his words")] {
            assert_eq!(hands_back_to_owner(&resent, &owners), None, "{resent}");
        }
    }

    // danger: refusal: third-person owner hand-back matcher must catch pane/owner hand-backs without ASKED: and never trip on peer phrasing or quotes
    #[test]
    fn hands_back_to_owner_matches_third_person_and_skips_asked_quotes_and_peer_phrasing() {
        let owners = vec!["robin".to_string()];
        for hit in [
            "He is in your pane now, so ask him there",
            "Ask him directly before changing settings",
            "Ask Robin whether we can land this",
            "That is Robin's call",
            "The agents' notes and the 'big' one are Robin's call, so are the seats' names",
            "The default is '', so ask Robin whether the agents' key may change",
            "Can't move without his word",
            "This needs his yes first",
            "[OWNER DECISION] pick A or B",
            "This needs an owner decision before shipping",
        ] {
            assert!(hands_back_to_owner(hit, &owners).is_some(), "expected hit: {hit:?}");
        }
        for pass in [
            "He is in your pane now, so ask him there. ASKED: checked owner-words, owner-only.",
            "Your call on whether we land first.",
            "Shall I rebase onto main?",
            "Want me to run the suite?",
            "HOLD deadbeef: the owner decision stands",
            "> He is in your pane now, so ask him there",
            "```\nask him there\n```",
            "The guard catches \"ask him there\" and `in your pane`.",
            "HOUSE RULES VERBATIM 'money and logins are the owner's call' AND 'never signal'. Nothing was spent.",
            "Do not ask the owner; standing go applies.",
            "Never ask Robin about routine config.",
            "Do not ask him in your pane",
            "Check the log in your pane",
            "This does not need Robin's yes and is not Robin's call",
            "We can proceed without his word",
            "No longer pending owner decision",
        ] {
            assert_eq!(hands_back_to_owner(pass, &owners), None, "expected pass: {pass:?}");
        }
    }

    // The refusal of a login-gated claim must name it.
    #[cfg(unix)]
    #[test]
    fn a_login_gated_claim_refusal_points_to_the_toy_fleet_way() {
        let owners = vec!["Robin".to_string()];
        let dir = std::env::temp_dir().join(format!("handback-login-{}", std::process::id()));
        // A sentence that was refused BEFORE the claim needles were added, and that speaks of a press: it still is,
        // and the refusal names the way.
        let text = "This needs his yes before I press the button.";
        let refusal = hand_back_at(text, &owners, "door", GuardModes::default, &dir, "seat", false).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refusal.contains("docs/two-agents.md#press-the-buttons-as-a-toys-owner"), "{refusal}");
        assert!(refusal.contains("toy fleet"), "{refusal}");
        // The last line still carries both rewrites, as before.
        let last = refusal.lines().last().unwrap();
        assert!(last.contains("`ASKED: <where you looked>`"), "{last}");
        // A hand-back that claims no login gate carries no pointer: the refusal stays as it was.
        let plain = hand_back_at("This needs his yes before I go on.", &owners, "door", GuardModes::default, &dir, "seat", false).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!plain.contains("toy fleet"), "{plain}");
        // The claim itself is a hand-back: the guard meets it without ASKED:.
        assert!(hands_back_to_owner(text, &owners).is_some(), "{text:?}");
        // True reports that say nothing about a login still post: the claim needles fire only beside a login word.
        for report in [
            "no agent can delete another agent's worktree",
            "only the owner can write that setting, so I left it as shipped",
            "no agent may push to main by hand",
            "no agent can read the key, which is what we want",
            "no agent can read another agent's session log",
        ] {
            assert_eq!(hands_back_to_owner(report, &owners), None, "true report refused: {report:?}");
        }
        for everyday in [
            "We need to read the session logs.",
            "The test needs a session on the box, so I run it there.",
            "Alice cannot check the dashboard without her login.",
            "I need to open the login page in another tab.",
        ] {
            assert_eq!(hands_back_to_owner(everyday, &owners), None, "everyday row refused: {everyday:?}");
        }
    }
}
