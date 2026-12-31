
pub mod asks;
pub(crate) mod dispatch;
pub(crate) mod dispatchread;
mod findings;
mod readback;
pub use readback::CardReader;
mod reviewrows;
mod verdict;
pub mod cards;
pub(crate) mod posture;

use crate::argv::{self, FlagSpec};
use crate::settings::Settings;
use crate::verbs::Say;
use crate::Caller;
use crate::Tasks;
use fleetd_infra::duty::Refusal;
use fleetd_chat::owner_cards::Cards;
use serde_json::{json, Value};
use std::time::Duration;

pub use fleetd_chat::owner_cards::{Book, Chat, NoChat, CITATIONS_NOT_BUILT, GRANTS_NOT_BUILT, NO_CHAT};
pub(crate) use fleetd_chat::owner_cards::{new_id, now_ts, py, pyrepr, s, sk, truthy};
pub const NO_PUSH: &str = "phone messages are not set up (FLEET_NTFY_TOPIC unset), so this card waits in the web queue. To get it on your phone, set FLEET_NTFY_TOPIC to an ntfy topic where fleetd starts, or allow notifications from the web console on the phone";

pub trait OwnerNotifier: Send + Sync {
    fn unreachable_note(&self) -> Option<String>;

    fn push_card(&self, body: &str, title: &str, card_id: &str) -> bool;
}

pub(crate) const INBOX_POINTER: &str = "these are the owner's to answer; your own open ones, his rulings on them and everything else waiting for you are in one list: fleet chat read --dm";
pub(crate) const OWNER: &str = "owner";

pub(crate) const ASKS_USAGE: &str = "usage: fleet asks add <text> --needs \"<what only the owner can supply>\" [--do \"<the one thing to do>\" --where \"<place>\" --takes \"<how long>\" --if-not \"<what happens if he does nothing>\" --tried \"<what was tried without him, by which means, and what the search in our own history found>\"] [--kind owner-input|usage-reset] [--source S] [--due WHEN] [--asked-before \"<why his earlier words do not answer it>\"] | done <id> <evidence> | report <id> <chat-post-id> | list [--open] [--json]\n  --needs is REQUIRED: an ask with no named human-only input is a task, not an owner gate.\n  --due WHEN is the day it is owed (NNs/NNm/NNh/NNd from now, or an ISO-8601 UTC time): the owner's page shows and sorts by it.\n  `add` prints what the owner's record holds near the ask and files the ask all the same; --asked-before records one line on why that does not answer it.\n  --tried is asked once, where the card reaches past his page into his hands or a yes on how we work: what the team tried by itself, by which means, and what the search in our own history found (the command and what it found).";
pub(crate) const DECIDE_USAGE: &str = "usage: fleet decide file <title...> [--where \"<place>\" --takes \"<how long>\" --if-not \"<what happens if he does nothing>\" --tried \"<what was tried without him, by which means, and what the search in our own history found>\"] [--asker SEAT] [--ref R]... [--source S] [--asked-before \"<what is different this time>\"] [--for PROJECT [--right everyday|kept]]\n  --for names the project whose people a card is for; without it the card is the owner's alone. --right names what its answer needs: everyday, or kept for the owner; unnamed, a card about money, a sign-in, the public or a deletion is kept, and one that grants a setting always is.\n  A card enters the owner's page only with what to do, where, how long, and what happens if he does nothing; one missing is refused with the four shown filled in.\n  --tried is asked once, where the card reaches past his page into his hands or a yes on how we work: what the team tried by itself, by which means, and what the search in our own history found (the command and what it found).\n       fleet decide list [--open] [--json]\n       fleet decide show <id> [--json]\n       fleet decide verdict <id> <choice> [--comment TEXT...]\n       fleet decide deliver <id>\n       fleet decide comment <id> <text...>\n       fleet decide revise <id> [--rev N] [--where W] [--takes T] [--if-not N] [--tried T] [<new title...>]\n       fleet decide withdraw <id>... --because TEXT\n       fleet decide answer <id> <choice> [--comment TEXT...]\n       fleet decide board-sync\n  `withdraw` is the ASKER taking its own OPEN card back: it leaves the owner's page and the count, and its history stays in the ledger\n  with who, when and why (`show` prints it). No push and no DM. An answered card is refused, and so is a card carrying a goal's criteria.\n  Everything after --because is the reason. Each id is reported; exit 1 if any was refused.\n  `revise` is the ASKER's answer to a comment: the new body on stdin, in `file`'s grammar, replaces the card's body IN PLACE as the next\n  rev; only an open card, only its asker; `--rev` names the rev you read and refuses if the card has moved. What you do not name stays.\n  `answer` is the SEAT a card the OWNER filed names (`to`): its choice and comment are recorded on the card, its answer DMs him, and a\n  card a seat filed is never answered here (that one is his to rule on). Only that seat answers, and an answer stands.\n  `file` reads the CARD BODY on stdin (quoted heredoc): a phone-readable context paragraph, then option lines\n  `* <label> :: <one-line consequence>` (`*!` marks the recommended one; no option lines = an approve/reject card).\n  An option's TRAILING ` :: authorize settings set <key> <json>`, ` :: authorize settings add <key> <word>`,\n  ` :: authorize settings remove <key> <word>`, or ` :: authorize settings revert <key>` is a TYPED GRANT\n  (fleet/139): his press on that option writes the setting itself, as him, and then records the ruling, so no agent\n  writes after it (`revert` puts back the value that stood before; `add`/`remove` change one word of the live list and\n  leave the others, and the ruling names only words he ruled on); a refused write says why and leaves the card open:\n    *! Admit devinkimi :: lists it on the paid gate :: authorize settings set seat.paid_families_allowed [\"demomb\",\"devinkimi\"]\n    *! Allow push :: allows pushes to OWNER/REPO and later updates go out by themselves :: authorize settings add judge.outward_allowed OWNER/REPO\n    * Allow push once :: allows pushes to OWNER/REPO only until 2026-12-30T13:00:00Z :: authorize settings add judge.outward_allowed push:OWNER/REPO@2026-12-30T13:00:00Z\n  The owner answers on the WEB queue, files, edits, withdraws and dismisses there too, and gets one phone push per batch of cards\n  waiting on him; the CLI is never the owner's door, so `verdict` here always refuses.";

const ASKS_FLAGS: FlagSpec = FlagSpec {
    switches: &["--open", "--json"],
    valued: &["--needs", "--kind", "--source", "--do", "--where", "--takes", "--if-not", "--tried", "--due", "--asked-before"],
    rest: &[],
};
const DECIDE_FLAGS: FlagSpec = FlagSpec {
    switches: &["--open", "--json", "--owner-said"],
    valued: &["--asker", "--ref", "--source", "--comment", "--rev", "--because", "--asked-before", "--where", "--takes", "--if-not", "--tried", "--for", "--right"],
    rest: &["--because", "--comment"],
};

fn asks_text_at(sub: &str) -> Option<usize> {
    match sub {
        "add" => Some(0),
        "done" => Some(1),
        _ => None,
    }
}

fn decide_text_at(sub: &str) -> Option<usize> {
    match sub {
        "file" => Some(0),
        "comment" | "revise" => Some(1),
        "verdict" => Some(2),
        _ => None,
    }
}

const AWAY_FLAGS: FlagSpec = FlagSpec { switches: &["--off"], valued: &[], rest: &[] };
const BACK_FLAGS: FlagSpec = FlagSpec { switches: &[], valued: &[], rest: &[] };
const WHOAMI_FLAGS: FlagSpec = FlagSpec { switches: &[], valued: &["--topic", "--supersedes"], rest: &[] };

const GOAL_FLAG_SPEC: FlagSpec = FlagSpec {
    switches: &[
        "--all", "--apply", "--close", "--criteria", "--done", "--force", "--force-new", "--json",
        "--no-due", "--no-host", "--no-recheck",
    ],
    valued: &[
        "--act", "--add-label", "--bar", "--because", "--by", "--check", "--criterion", "--cursor",
        "--days", "--due", "--evidence", "--fail", "--from", "--host", "--how", "--input", "--next",
        "--owner", "--owner-ref", "--pass", "--priority", "--project", "--reason", "--recheck",
        "--ref", "--remove-label", "--repo", "--since", "--title", "--why", "--words-ref",
        "--do", "--where", "--takes", "--if-not", "--tried",
    ],
    rest: &[],
};
const STEP_FLAG_SPEC: FlagSpec = FlagSpec {
    switches: &[
        "--apply", "--clear", "--dry-run", "--ensure-timer", "--force", "--json", "--list",
        "--open-children-stay", "--quiet", "--sweep",
    ],
    valued: &[
        "--abandon", "--act", "--done", "--due", "--import", "--owner", "--priority", "--reason",
        "--recheck",
        "--waits-for",
    ],
    rest: &[],
};

fn goal_text_at(sub: &str) -> Option<usize> {
    match sub {
        "add" => Some(0),
        "slowed" | "done" | "abandon" => Some(1),
        _ => None,
    }
}

fn no_text(_: &str) -> Option<usize> {
    None
}

fn whoami_text_at(sub: &str) -> Option<usize> {
    (sub == "note").then_some(0)
}

const PROJECTIONS_USAGE: &str = "usage: fab projections [--json]";
const PROJECTIONS_FLAGS: FlagSpec = FlagSpec { switches: &["--json"], valued: &[], rest: &[] };

/// A built verb's gates: its usage, its flags, and where each subverb's text begins.
type Gate = (&'static str, &'static FlagSpec, fn(&str) -> Option<usize>);

pub(crate) enum Halt {
    No(String),
    Same(String),
}

impl From<String> for Halt {
    fn from(why: String) -> Halt {
        Halt::No(why)
    }
}

pub(crate) fn same(subject: &str, state: &str) -> Halt {
    Halt::Same(crate::verbs::said(subject, state))
}

/// Both ledgers and what the verbs read, opened on the first call. The cards are the one copy every door runs
/// (fleetd-chat owner_cards); the asks are this domain's own.
pub struct Queues {
    pub(crate) settings: Settings,
    pub(crate) asks: Book,
    pub(crate) cards: Cards,
}

impl Queues {
    fn open(t: &Tasks, settings: Settings) -> Queues {
        let mut q = Queues {
            asks: Book::new(t.root().join(&settings.asks_file), settings.ledger, false),
            cards: Cards::new(t.root().join(&settings.decisions_file), settings.ledger),
            settings: settings.clone(),
        };
        q.reread(settings);
        q
    }

    /// The resident's own queues, opened at the first call and read under the settings of this one.
    fn held<'q>(t: &Tasks, held: &'q mut Option<Queues>, settings: Settings) -> &'q mut Queues {
        if let Some(q) = held.as_mut() { q.reread(settings.clone()); }
        held.get_or_insert_with(|| Queues::open(t, settings))
    }

    fn reread(&mut self, mut settings: Settings) {
        settings.asks_file = std::mem::take(&mut self.settings.asks_file);
        settings.decisions_file = std::mem::take(&mut self.settings.decisions_file);
        self.cards.set_owner_names(owner_names(&settings));
        self.cards.max_options = settings.max_options;
        self.cards.citations = settings.citations;
        self.cards.citation_due_h = settings.citation_due_h;
        self.cards.refuse_commands = settings.refuse_pasted_command;
        self.asks.set_bounds(settings.ledger);
        self.cards.book.set_bounds(settings.ledger);
        self.settings = settings;
    }

    pub(crate) fn waiting_on_him(&mut self) -> usize {
        let _ = self.asks.read();
        self.cards.waiting_on_him() + self.asks.rows.values().filter(|r| s(r, "status") != "reported" && fleetd_chat::owner_cards::back_at(r).is_none()).count()
    }
}

pub(crate) fn owner_names(settings: &Settings) -> Vec<String> {
    let mut names: Vec<String> = settings
        .owner_names
        .iter()
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() {
        names.push(login().unwrap_or_else(|| OWNER.to_owned()));
    }
    names
}

fn login() -> Option<String> {
    let uid = fleetd_infra::peer::effective_uid().to_string();
    if let Some(passwd) = fleetd_infra::fs::read_regular(std::path::Path::new("/etc/passwd"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
    {
        if let Some(name) = passwd.lines().find_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            (f.nth(1)? == uid).then(|| name.to_owned())
        }) {
            return Some(name);
        }
    }
    std::env::var("USER").ok().filter(|s| !s.is_empty())
}

pub(crate) fn string_args(v: Option<&Value>, allow_null: bool, msg: &str) -> Result<Vec<String>, Refusal> {
    match v {
        None => Ok(Vec::new()),
        Some(Value::Null) if allow_null => Ok(Vec::new()),
        Some(Value::Array(words)) => words
            .iter()
            .map(|w| w.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()
            .ok_or_else(|| Refusal::with("invalid_request", msg)),
        Some(_) => Err(Refusal::with("invalid_request", msg)),
    }
}

pub(crate) fn say_line(line: &str) -> Say {
    let mut say = Say::default();
    say.out(line);
    say
}

pub(crate) fn sorted_rows<'a>(
    rows: impl Iterator<Item = &'a crate::ledger::Row>,
    keep: impl Fn(&crate::ledger::Row) -> bool,
) -> Vec<&'a crate::ledger::Row> {
    let mut out: Vec<&crate::ledger::Row> = rows.filter(|r| keep(r)).collect();
    out.sort_by_key(|r| (sk(r, "ts"), sk(r, "id")));
    out
}

/// Whether an `owner.run` call writes: every one but the lists and single rows named here, so a new verb counts as a write
/// until somebody names it.
pub(crate) fn writes(request: &serde_json::Map<String, Value>) -> bool {
    let word = request.get("args").and_then(|args| args.get(0)).and_then(Value::as_str);
    !matches!((request.get("verb").and_then(Value::as_str).unwrap_or(""), word),
        ("fleet decide" | "fab goal" | "fab dispatch", Some("list" | "show")) | ("fab dispatch", Some("triage" | "weekly" | "melds"))
            | ("fleet asks", Some("list")) | ("fab goal", Some("history")) | ("fleet away", Some("status"))
            | ("fleet whoami", None) | ("fab projections", _))
}

pub fn run(
    t: &Tasks,
    caller: &Caller,
    call: &fleetd_infra::duty::Call<'_>,
) -> Result<Value, Refusal> {
    let (roster, fields) = (call.roster, call.request);
    let verb = fields.get("verb").and_then(Value::as_str).unwrap_or("");
    let args = string_args(fields.get("args"), true, "args must be a list of words")?;
    let body = match fields.get("body") {
        None | Some(Value::Null) => None,
        Some(Value::String(b)) => Some(b.as_str()),
        Some(_) => return Err(Refusal::with("invalid_request", "body is text")),
    };
    if verb == "fleet plan" {
        return t.plan_answer(&args).map(|a| a.to_value()).ok_or_else(|| {
            Refusal::with("unsupported_operation", "fleet plan is duty 10's verb and this front bound no planner duty; nothing ran")
        });
    }
    let answer = match (verb, args.first().map(String::as_str)) {
        ("fab review" | "fab dispatch", _)
            if ["id", "row", "room", "sig"].iter().any(|key| fields.contains_key(*key)) => {
            return Err(Refusal::with("invalid_request", "review verbs take no caller-supplied record"));
        }
        ("fab dispatch", _) if argv::asks_help(&args) => Some(say_line(dispatch::USAGE)),
        ("fab review", _) | ("fab dispatch", Some("verdict" | "verify" | "cancel")) => Some(dispatch::record(t, call, verb, &args)?),
        ("fab dispatch", Some("send" | "add")) => Some(dispatch::send::run(t, call, &args, body)?),
        ("fab dispatch", _) => Some(dispatch::read(t, call, &args)?),
        _ => None,
    };
    if let Some(say) = answer {
        return Ok(json!({"lines": say.lines(), "notes": say.notes(), "rc": say.code}));
    }
    let (usage, spec, text_at): Gate = match verb {
        "fleet asks" => (ASKS_USAGE, &ASKS_FLAGS, asks_text_at),
        "fleet decide" => (DECIDE_USAGE, &DECIDE_FLAGS, decide_text_at),
        "fleet away" => (posture::AWAY_USAGE, &AWAY_FLAGS, no_text),
        "fleet back" => (posture::BACK_USAGE, &BACK_FLAGS, no_text),
        "fleet whoami" => (posture::WHOAMI_USAGE, &WHOAMI_FLAGS, whoami_text_at),
        "fab goal" => (crate::goals::GOAL_USAGE, &GOAL_FLAG_SPEC, goal_text_at),
        "fab projections" => (PROJECTIONS_USAGE, &PROJECTIONS_FLAGS, no_text),
        "fleet step" => (crate::goals::STEP_USAGE, &STEP_FLAG_SPEC, no_text),
        _ => {
            return Err(Refusal::with(
                "invalid_request",
                format!(
                    "owner.run carries one of fleet's owner verbs, not {}",
                    repr(verb)
                ),
            ))
        }
    };
    let mut say = Say::default();
    if argv::asks_help(&args) {
        say.out(
            if verb == "fleet away" && args.first().is_some_and(|a| a == "census") {
                posture::CENSUS_MOVED
            } else {
                usage
            },
        );
        if verb == "fab goal" {
            say.out(crate::goalcriteria::USAGE);
        }
    } else if let Some(refused) = argv::guard(verb, &args, spec, text_at) {
        say = say.fail(2, &refused);
    } else if matches!(verb, "fleet away" | "fleet back" | "fleet whoami") {
        say = posture::command(t, verb, &args, caller.name);
    } else if verb == "fab goal" {
        say = crate::goals::goal(t, &args, caller.name, roster, body);
    } else if verb == "fab projections" {
        say = projections_command(t, &args);
    } else if verb == "fleet step" {
        say = crate::goals::step(t, &args, caller.name, roster);
    } else {
        let settings = Settings::load(t.root()).map_err(|why| {
            Refusal::with("owner_unavailable", format!("the owner queue's settings could not be read safely ({why})"))
        })?;
        let asker = fleetd_chat::askedbefore::Asker {
            global: t.root().to_path_buf(),
            seats: t.custody_domain().map_or_else(|| t.root().to_path_buf(), |d| d.state_root.clone()),
            seat: caller.name.map(str::to_owned),
            limit: None,
        };
        let mut held = t.owner.lock().unwrap_or_else(|e| e.into_inner());
        let q = Queues::held(t, &mut held, settings);
        let mut later: Option<readback::Later> = None;
        say = match verb {
            "fleet asks" => asks::command(q, t.chat.as_ref(), &args, caller.name, body, &asker, t.owner_notifier.as_deref(), &mut later),
            _ => cards::command(q, t.chat.as_ref(), t.owner_notifier.as_deref(), &args, caller.name, body, &asker, &mut later),
        };
        let (readers, wait) = (q.settings.card_readers.clone(), Duration::from_secs(q.settings.card_read_back_s));
        let row = (verb == "fleet decide" && say.code == 0 && args.first().is_some_and(|a| a == "answer"))
            .then(|| args.iter().find_map(|id| q.cards.book.rows.get(id))).flatten()
            .and_then(|card| fleetd_infra::owner_wait::answers_row(s(card, "title"))).map(str::to_owned);
        drop(held);
        if let Some((card, file)) = later {
            let read = readback::read(t.card_reader.as_ref(), &readers, wait, card);
            let settings = Settings::load(t.root()).map_err(|why| {
                Refusal::with("owner_unavailable", format!("the owner queue's settings could not be read safely ({why})"))
            })?;
            let mut held = t.owner.lock().unwrap_or_else(|e| e.into_inner());
            say = file(Queues::held(t, &mut held, settings), read);
        }
        if let Some(line) = row.and_then(|id| still_asks(t, &id)) { say.out(&line); }
    }
    Ok(json!({"lines": say.lines(), "notes": say.notes(), "rc": say.code}))
}

/// Whether the owner has answered `row` and nobody has asked him anything on it since: the rule On You draws by.
pub fn answered(t: &Tasks, row: &crate::ledger::Row) -> Result<bool, String> {
    use fleetd_infra::owner_wait;
    let mut row = row.clone();
    t.with_record(|r| {
        r.refresh()?;
        r.time_card(&mut row);
        Ok(())
    })?;
    let row = Value::Object(row);
    let settings = Settings::load(t.root())?;
    let mut held = t.owner.lock().unwrap_or_else(|e| e.into_inner());
    let q = Queues::held(t, &mut held, settings);
    q.cards.book.read()?;
    let his = q.cards.book.rows.values().filter(|card| fleetd_chat::owner_cards::filed_by_owner(card));
    Ok(owner_wait::answered(row["id"].as_str().unwrap_or(""), owner_wait::last_asked(&row), his).is_some())
}

/// The resident's look at its record of a refused GitHub sign-in (`since`, None when none stands): files or takes back
/// the owner's one card, and `say(text, key)` posts the project room's row.
pub fn signin_notice(t: &Tasks, since: Option<u64>, say: &dyn Fn(&str, &str) -> Result<(), String>) -> Result<(), String> {
    let settings = Settings::load(t.root())?;
    let mut held = t.owner.lock().unwrap_or_else(|e| e.into_inner());
    asks::signin_notice(Queues::held(t, &mut held, settings), since, say)
}

/// What the agent that closed his answer about `id` reads when the row's old words still hand it to him.
fn still_asks(t: &Tasks, id: &str) -> Option<String> {
    let knobs = crate::resident::ownerwait::Knobs::of(&crate::resident::values(t.root()));
    let row = t.row(id).ok().flatten().filter(|row| !crate::record::closed(row))?;
    if !fleetd_infra::owner_wait::waits_on_owner(&Value::Object(row.clone()), &knobs.owner, &knobs.phrases) || !answered(t, &row).ok()? { return None; }
    Some(format!("{id} still says it waits on him; it stays off his page until you ask something new: fab task update {id} --add-label <its owner label> --do \"...\" --where \"...\" --takes \"...\" --if-not \"...\" --asked-before \"<what is different this time>\""))
}

fn projections_command(t: &Tasks, args: &[String]) -> Say {
    let mut say = Say::default();
    if args.iter().any(|a| a != "--json") {
        return say.fail(2, &format!("fab projections: {PROJECTIONS_USAGE}"));
    }
    let Some(reader) = t.projections_reader() else {
        return say.fail(2, "fab projections: no native projection kernel is mounted");
    };
    let doc = match reader() {
        Ok(doc) => doc,
        Err(why) => return say.fail(2, &format!("fab projections: {why}")),
    };
    if args.iter().any(|a| a == "--json") {
        let encoded = fleetd_infra::json::encode(&doc).unwrap_or_default();
        say.out(&String::from_utf8_lossy(&encoded));
    } else {
        for row in doc.get("rows").and_then(Value::as_array).into_iter().flatten() {
            let files = row.get("files").and_then(Value::as_array).map_or(0, Vec::len);
            let col = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
            say.out(&format!("{} {} {files} file(s) <- {} | rebuild: {}", col("name"), col("kind"), col("source"), col("rebuild")));
        }
        let unclassified: usize = doc
            .get("squatters")
            .and_then(Value::as_object)
            .map_or(0, |m| m.values().filter_map(Value::as_array).map(Vec::len).sum());
        say.out(&format!("unclassified: {unclassified}"));
    }
    if doc.get("unavailable").and_then(Value::as_bool) == Some(true)
        || doc.get("state").and_then(Value::as_str) == Some("unknown")
    {
        say.code = 1;
    }
    say
}

pub(crate) use crate::text::repr;

pub(crate) fn pop_valued(rest: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = rest.iter().position(|w| w == flag)?;
    let value = rest.get(i + 1).cloned();
    rest.drain(i..(i + if value.is_some() { 2 } else { 1 }));
    value
}

pub(crate) fn tail(rest: &[String]) -> String {
    let words = if rest.first().is_some_and(|w| w == "--") {
        &rest[1..]
    } else {
        rest
    };
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::DECIDE_USAGE;

    #[test]
    fn decide_usage_names_standing_outward_grant_before_dated_one() {
        let standing = DECIDE_USAGE
            .find("authorize settings add judge.outward_allowed OWNER/REPO")
            .expect("DECIDE_USAGE must show standing OWNER/REPO first");
        let dated = DECIDE_USAGE
            .find("authorize settings add judge.outward_allowed push:OWNER/REPO@")
            .expect("DECIDE_USAGE must show dated push:OWNER/REPO@... second");
        assert!(standing < dated, "standing form must come before dated form in DECIDE_USAGE");
    }
}
