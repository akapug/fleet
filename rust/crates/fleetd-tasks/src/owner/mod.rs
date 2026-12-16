//! The owner's two queues, served on `owner.run` (gen3 fleetd/ownerqueue.py over fleetd/ownerops.py): asks (`fleet
//! asks`, a human-only input owed, `asks`) and decision cards (`fleet decide`, a ruling among options, `cards`, whose arms
//! are fleetd-chat owner_cards: the one copy the owner's web door runs too). Each is a ledger in gen3's shape beneath the
//! state root, folded last row per id; a row is carried whole through every write,
//! so a field this crate does not model rides along (DECISIONS.md: unknown fields round-trip).
//!
//! The owner is a capability, never a string (gen3's rule): every call here is a seat's, named by the key the front
//! proved, and the owner's own doors (his verdict, his request cards, his dismissal) are the web door's (duty 12), so
//! a verdict asked for here always refuses. Phone push reachability and delivery bind to duty 14's owner notifier
//! (`OwnerNotifier`, gen3 ownernotify); when unbound or unconfigured, a filed or revised card prints gen3's
//! `unreachable_note`. Still pending elsewhere: the DMs (duty 9: wired by the front; a DM's failure is gen3's own
//! answer), the scan of project docs citing a card (recorded as not scanned), the typed grant's settings catalog
//! (duty 11: a card carrying a grant is refused), and the clarity die on an ask (duty 14; gen3's own rule is that a
//! check that cannot run never blocks the write).

pub mod asks;
pub mod preread;
pub(crate) mod dispatch;
pub(crate) mod dispatchread;
mod findings;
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

/// The owner's cards, their DM port and the readings of a row his queues share: one copy, in fleetd-chat (gen3
/// fleetd/ownerqueue.py), re-exported so this domain's verbs name them where they always have.
pub use fleetd_chat::owner_cards::{Book, Chat, NoChat, CITATIONS_NOT_BUILT, GRANTS_NOT_BUILT, NO_CHAT};
pub(crate) use fleetd_chat::owner_cards::{new_id, now_ts, py, pyrepr, s, sk, truthy};
/// What a filer is told when no push channel is configured (gen3 ownernotify.unreachable_note).
pub const NO_PUSH: &str = "no push channel configured (FLEET_NTFY_TOPIC unset) — the owner will not learn about this card until he opens the web queue";

/// Duty 14's owner phone notifier seam (gen3 `ownernotify.Notifier`), bound by the front's composition so
/// `fleetd-tasks` does not depend on `fleetd-actuators`.
pub trait OwnerNotifier: Send + Sync {
    /// Why no push can leave right now (gen3 `ownernotify.Notifier.unreachable_note`), or `None` when
    /// `alive.notifications` is on and a push transport is configured.
    fn unreachable_note(&self) -> Option<String>;

    /// Deliver one decision-card push (gen3 `ownernotify.Notifier.push`, kind `"decision"`, source
    /// `"decision-cards"`). Returns `true` when a transport (or the digest) accepted it.
    fn push_card(&self, body: &str, title: &str, card_id: &str) -> bool;
}

/// gen3 INBOX_POINTER: what a list of the owner's queues says under it.
pub(crate) const INBOX_POINTER: &str = "these are the owner's to answer; your own open ones, his rulings on them and everything else waiting for you are in one list: fleet chat read --dm";
/// The word that is always one of the owner's names (gen3 OWNER).
pub(crate) const OWNER: &str = "owner";

/// gen3 ASKS_USAGE and DECIDE_USAGE, word for word.
pub(crate) const ASKS_USAGE: &str = "usage: fleet asks add <text> --needs \"<what only the owner can supply>\" [--kind owner-input|usage-reset] [--source S] | done <id> <evidence> | report <id> <chat-post-id> | list [--open] [--json]\n  --needs is REQUIRED: an ask with no named human-only input is a task, not an owner gate.";
pub(crate) const DECIDE_USAGE: &str = "usage: fleet decide file <title...> [--asker SEAT] [--ref R]... [--source S]\n       fleet decide list [--open] [--json]\n       fleet decide show <id> [--json]\n       fleet decide verdict <id> <choice> [--comment TEXT...]\n       fleet decide deliver <id>\n       fleet decide comment <id> <text...>\n       fleet decide revise <id> [--rev N] [<new title...>]\n       fleet decide withdraw <id>... --because TEXT\n       fleet decide answer <id> <choice> [--comment TEXT...]\n       fleet decide board-sync\n  `withdraw` is the ASKER taking its own OPEN card back: it leaves the owner's page and the count, and its history stays in the ledger\n  with who, when and why (`show` prints it). No push and no DM. An answered card is refused, and so is a card carrying a goal's criteria.\n  Everything after --because is the reason. Each id is reported; exit 1 if any was refused.\n  `revise` is the ASKER's answer to a comment: the new body on stdin, in `file`'s grammar, replaces the card's body IN PLACE as the next\n  rev; only an open card, only its asker; `--rev` names the rev you read and refuses if the card has moved.\n  `answer` is the SEAT a card the OWNER filed names (`to`): its choice and comment are recorded on the card, its answer DMs him, and a\n  card a seat filed is never answered here (that one is his to rule on). Only that seat answers, and an answer stands.\n  `file` reads the CARD BODY on stdin (quoted heredoc): a phone-readable context paragraph, then option lines\n  `* <label> :: <one-line consequence>` (`*!` marks the recommended one; no option lines = an approve/reject card).\n  An option's TRAILING ` :: authorize settings set <key> <json>` or ` :: authorize settings revert <key>` is a TYPED GRANT\n  (fleet/139): his verdict selecting that option mints the fact onto the ruling, and an owner-only settings write cites the\n  card with `--owner-said decide:<id>` — only the grant, the exact value, and his newest ruling on the key count:\n    *! Admit devinkimi :: lists it on the paid gate :: authorize settings set seat.paid_families_allowed [\"devindsflash\",\"devinkimi\"]\n  The owner answers on the WEB queue, files, edits, withdraws and dismisses there too, and gets one phone push per batch of cards\n  waiting on him; the CLI is never the owner's door, so `verdict` here always refuses.";

/// The flags each built verb's usage names (gen3 ownerops `unknown_flag` over `_USAGE_FLAG`), the ones that take every
/// word after them (gen3 REST_FLAGS), and where each subverb's text begins (gen3 TEXT_AT).
const ASKS_FLAGS: FlagSpec = FlagSpec {
    switches: &["--open", "--json"],
    valued: &["--needs", "--kind", "--source"],
    rest: &[],
};
const DECIDE_FLAGS: FlagSpec = FlagSpec {
    switches: &["--open", "--json", "--owner-said"],
    valued: &["--asker", "--ref", "--source", "--comment", "--rev", "--because"],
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

/// gen3 ownerops UNSAID_FLAGS and TEXT_AT for the posture verbs: `fleet away` reads `--off` though its usage does not say
/// it, `fleet whoami note` takes its text from the first word, and `fleet back` reads no flag.
const AWAY_FLAGS: FlagSpec = FlagSpec { switches: &["--off"], valued: &[], rest: &[] };
const BACK_FLAGS: FlagSpec = FlagSpec { switches: &[], valued: &[], rest: &[] };
const WHOAMI_FLAGS: FlagSpec = FlagSpec { switches: &[], valued: &["--topic", "--supersedes"], rest: &[] };

/// gen3 ownerops unknown_flag over GOAL_USAGE with goalcriteria's USAGE, and over STEP_USAGE with UNSAID_FLAGS.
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

/// A verb stopped before it wrote: refused with its reason, or the target already holds the ask (gen3 `Unchanged`:
/// exit 0 and one line, whatever the verb said before it).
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

    /// Run on under the settings that read now (gen3's Queue reads each setting at its use): the owner's names, the
    /// books' bounds and every verb's choices. The two books stay the files they were opened on.
    fn reread(&mut self, mut settings: Settings) {
        settings.asks_file = std::mem::take(&mut self.settings.asks_file);
        settings.decisions_file = std::mem::take(&mut self.settings.decisions_file);
        self.cards.set_owner_names(owner_names(&settings));
        self.cards.max_options = settings.max_options;
        self.cards.citations = settings.citations;
        self.cards.citation_due_h = settings.citation_due_h;
        self.asks.set_bounds(settings.ledger);
        self.cards.book.set_bounds(settings.ledger);
        self.settings = settings;
    }

    /// gen3 `board_queue_size`: the open cards seats filed, and the asks not yet reported.
    pub(crate) fn waiting_on_him(&mut self) -> usize {
        let _ = self.asks.read();
        self.cards.waiting_on_him() + self.asks.rows.values().filter(|r| s(r, "status") != "reported").count()
    }
}

/// gen3 `machine.owner_names`: configured `chat.owner_names` (lowercased), else the OS login, else `"owner"`.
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

/// The login of this process's uid (gen3's getpass.getuser), from /proc/self/status and /etc/passwd.
fn login() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let uid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .to_owned();
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|l| {
        let mut f = l.split(':');
        let name = f.next()?;
        (f.nth(1)? == uid).then(|| name.to_owned())
    })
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

/// `owner.run`: one owner verb, its words and its body, answered as gen3's `chatops._answer` (lines, notes, rc).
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
    // `fleet plan` is duty 10's verb (fleetd-planner plan.rs); gen3 served it on owner.run too (ownerops.py:467), so this
    // route answers from the reading the front bound here.
    if verb == "fleet plan" {
        return t.plan_answer(&args).map(|a| a.to_value()).ok_or_else(|| {
            Refusal::with("unsupported_operation", "fleet plan is duty 10's verb and this front bound no planner duty; nothing ran")
        });
    }
    let answer = match (verb, args.first().map(String::as_str)) {
        ("fab owed" | "fab preread" | "fab review" | "fab dispatch", _)
            if ["id", "row", "room", "sig"].iter().any(|key| fields.contains_key(*key)) => {
            return Err(Refusal::with("invalid_request", "review verbs take no caller-supplied record"));
        }
        ("fab preread", _) => Some(preread::run(t, call, &args)?),
        ("fab owed", _) => {
            if body.is_some() || fields.contains_key("cwd") {
                return Err(Refusal::with("invalid_request", "fab owed takes neither body nor cwd"));
            }
            let denied = || Refusal::with("AUTH_DENIED", "fab owed needs a current enrolled seat");
            let identity = call.caller.filter(|_| call.seat().is_some()).ok_or_else(denied)?;
            if !roster.current_seat(identity) { return Err(denied()); }
            let answer = dispatchread::owed_with(&args, || preread::owed_snapshot(t, call));
            if !roster.current_seat(identity) { return Err(denied()); }
            Some(answer)
        }
        ("fab dispatch", _) if argv::asks_help(&args) => Some(say_line(dispatch::USAGE)),
        ("fab review", _) | ("fab dispatch", Some("verdict" | "cancel")) => Some(dispatch::record(t, call, verb, &args)?),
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
        "fab goal" => (crate::goals::GOAL_HELP, &GOAL_FLAG_SPEC, goal_text_at),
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
        // gen3 ownerops handlers: help on the retired census spelling names its successor.
        say.out(
            if verb == "fleet away" && args.first().is_some_and(|a| a == "census") {
                posture::CENSUS_MOVED
            } else {
                usage
            },
        );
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
        let mut held = t.owner.lock().unwrap_or_else(|e| e.into_inner());
        match held.as_mut() {
            Some(q) => q.reread(settings),
            None => *held = Some(Queues::open(t, settings)),
        }
        let q = held.as_mut().expect("opened above");
        say = match verb {
            "fleet asks" => asks::command(q, &args, caller.name, body),
            _ => cards::command(q, t.chat.as_ref(), t.owner_notifier.as_deref(), &args, caller.name, body),
        };
    }
    Ok(json!({"lines": say.lines(), "notes": say.notes(), "rc": say.code}))
}

/// `fab projections [--json]` (gen3 `fleetd/planningverbs.py:23-41`): read-only inventory of
/// the mounted kernel's projections, registered sources, and unclassified files under globals.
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

/// gen3 `pop_valued`: the word after `flag` (whatever it is), both taken out of `rest`.
pub(crate) fn pop_valued(rest: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = rest.iter().position(|w| w == flag)?;
    let value = rest.get(i + 1).cloned();
    rest.drain(i..(i + if value.is_some() { 2 } else { 1 }));
    value
}

/// gen3 `tail`: every word left is the text, with a leading `--` dropped.
pub(crate) fn tail(rest: &[String]) -> String {
    let words = if rest.first().is_some_and(|w| w == "--") {
        &rest[1..]
    } else {
        rest
    };
    words.join(" ")
}
