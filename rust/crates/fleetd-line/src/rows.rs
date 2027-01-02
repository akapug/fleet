//! Our own chat, as the line uses it: a question from outside becomes one row to one agent, and what that agent answers to
//! that row is the answer.
//!
//! The words of a room are a guest's words. Who is asked comes from the work item alone. The words stand between fences,
//! where Fleet reads no address and no mark; names are cut down to letters; the row's `foreign` field says to every reader
//! that no agent here wrote it, and to the record of the owner's words that it is never his.

use crate::state::{Answered, Holds, Item, Stood};
use fleetd_chat::store::{ChatStore, VerifyContext, STATE_VERIFIED};
use fleetd_chat::members::{self, owner_may, GUEST_MAY, MEMBER_MAY};
use fleetd_chat::{address, names, pending, post, read, redact, render::Row};
use fleetd_infra::outside;
use fleetd_room::{ActorSort, WorkItem};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

/// Who may ask, what a question may not cause by itself, and that an answer is owed. {who} is the asker.
const ASK: &str = "{who} works with you in this project and may ask you things. Answer from your own files and work. \
    {may} Always answer, also with a no: one sentence with the reason.{call}";

/// The end of both, the one way out of an answer.
const OUT: &str = " Your answer goes out by this command alone:\nfleet chat post --room {place} --reply-to {id} <<'EOF'\nyour answer\nEOF";

/// Beside what a guest may, for a member of the project whom the owner has not let in: what he is told instead of a bare no.
const NOT_LET_IN: &str = " {who} is a member of that project, whose members may not ask for work here yet. Leave no work undone in silence: \
    say in your answer, in these words, \"I may not do this for you yet. The owner of my Fleet can allow it on the Guards page, \
    under Members of a project may ask its agents for work, with Yes.\"";

/// The same for what came of the agent's own question.
const BACK: &str = "This is what came of what you asked there. If somebody waits for it, your answer goes to them: tell them the result \
    itself, not that you have it. If nobody does, write nothing and end it with `fleet chat ack {id} done`. {may}{call}";

/// Beside the first line and in [`ASK`], when the agent was asked before and the message has other words now. The old ones it
/// has in its own session; they stand nowhere here.
const CHANGED: &str = " {who} changed the message you answered. It now reads:";
const HOLDS: &str = " Only when your answer of before still holds, write nothing and end this with `fleet chat ack {id} done`.";

/// Beside the first line, when the message got other words before an answer to the old ones went out.
const BEFORE: &str = " {who} changed this question before an answer to it went out, and none to the old words will: answer this row. It now reads:";

/// Beside the first line of a message in a thread that names nobody: the home took those words to this agent because he
/// spoke last in that thread, so they mean nobody in particular. It is not a question for him.
const UNNAMED: &str = " These words name nobody. Only when they are not meant for you, write nothing and end this with \
    `fleet chat ack {id} done`.";

/// To an agent of another project that the line's word names: the sentences around the question say "this project".
const VISITS: &str = " You are asked there as an agent of {project}: what this row says of the project holds for {project}, not for theirs.";

/// In the row of a room not everybody reads.
const PRIVATE: &str = " This talk is private. Unless {who} asks you in this talk to pass something on, do not say, quote or hint at its \
    words in any other room, whoever asks you there: say that you cannot tell it there. Where you note them, note that they are private.";

/// How an agent here asks one of another Fleet. The names stand without the @: this row calls nobody but its agent.
const CALL: &str = " Your answer may also ask an agent of another Fleet there ({others}): write its name with an @ before it, and the \
    question. Each such @ calls it, so write none for thanks.";
/// So many of them are named.
const OTHERS: usize = 12;

const OVERLAP_S: i64 = 30;

pub enum Handed {
    /// The row's id, its time, whether it is a member's by the setting ([`members::let_in`]), and whether it claims to be the owner's
    /// own ([`outside::TYPED_THERE`]).
    Row(String, i64, bool, bool),
    /// It will never work, in words for the room: nothing in them says where or how this Fleet runs.
    Never(&'static str),
    Personal,
    Later(String),
}

/// What the room and its project are called over there.
pub struct Names {
    pub call_ends_after_hours: Option<u32>,
    /// The project here that joined, and its home ([`crate::Join::host`]).
    pub line: (String, String),
    /// The project of the agent, where it is another one than the line's ([`crate::Join::agents`]).
    pub works_for: Option<String>,
    pub room: String,
    pub project: String,
    /// The agents of other Fleets that an answer may call.
    pub others: Vec<String>,
    /// Who said what the owner answers with his own words, and what it was.
    pub answers: Option<(String, String)>,
    /// This home is the project's own ([`crate::OwnHome`]).
    pub of_ours: bool,
    /// The owner lets this home's members of the project ask, by this word of `chat.members_may_ask`, and it said this message a
    /// second time.
    pub may_ask: Option<String>,
    /// He is the owner of this Fleet and typed it there himself, that home says, and this word of [`outside::OWNER_WRITES_THERE`] lets
    /// it count as typed here once his turn has begun.
    pub typed_there: Option<String>,
    /// He could be let in so, and the owner has not ([`NOT_LET_IN`]).
    pub not_let_in: bool,
    pub private_room: Option<String>,
}

/// A name from outside, where it stands without a fence: letters, digits and little else, so it addresses nobody, opens no
/// mark and splits no line.
pub fn plain(name: &str) -> String {
    let kept: String = name.chars().filter(|c| c.is_alphanumeric() || " -.'".contains(*c)).take(60).collect();
    let kept = kept.trim().trim_start_matches('-');
    if kept.is_empty() { "someone".into() } else { kept.into() }
}

/// A name or an id that can stand after an @ as it is.
fn one_word(name: &str) -> bool {
    !name.is_empty() && !name.starts_with(['-', ':', '.']) && name.chars().all(|c| c.is_alphanumeric() || "-_.:".contains(c))
}

/// So many letters of a question stand in the row; an agent reads the rest there, if it needs it.
const LONG: usize = 16_000;

/// A fence longer than any run of backticks inside, so the words cannot close it.
pub(crate) fn fenced(words: &str) -> String {
    let short: String = words.chars().take(LONG).collect();
    if short.len() < words.len() {
        return format!("{}\n(Cut here: the message has {} letters.)", fenced(&short), words.chars().count());
    }
    let inside = words.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((inside + 1).max(3));
    format!("{fence}\n{words}\n{fence}")
}

fn stands(row: fleetd_chat::types::ChatRow) -> Handed {
    let at = fleetd_infra::time::parse_ts_epoch(&row.ts).unwrap_or_else(fleetd_infra::time::now_epoch) as i64;
    let says = |word: &str| row.foreign.as_ref().is_some_and(|said| said.get(word).is_some());
    let (let_in, typed_there) = (says(outside::LET_IN), says(outside::TYPED_THERE));
    Handed::Row(row.id.unwrap_or_default(), at, let_in, typed_there)
}

/// What the owner typed himself in a room that this Fleet keeps, when the record on this disk proves it and he names the agent
/// in it ([`post::his_words`]). `own`: it came over the line to ourselves. What the home says of who wrote it is not asked.
pub fn his(store: &ChatStore, own: bool, seat: &str, item: &Item) -> Option<(String, String)> {
    let named = own && post::extract_mentions(&item.asked).iter().any(|name| names::recipient_matches(name, seat));
    named.then(|| post::his_words(store, &item.room, &item.event, &item.asked))?
}

fn row_key(line: &str, item: &Item) -> String {
    let wording = if item.wording == 0 { String::new() } else { format!("/{}", item.wording) };
    match item.keyed.as_str() {
        "" => format!("room-line/{line}/{}/{}{wording}", item.project, item.work),
        keyed => format!("room-line/{line}/{keyed}{wording}"),
    }
}

/// The row of ours for `item` and its time, when it stands: a kill may have kept it from being noted.
pub fn standing(store: &ChatStore, line: &str, place: &str, item: &Item) -> Option<(String, i64, bool, bool)> {
    let row = post::keyed_row(store, place, post::RELAY, &row_key(line, item)).ok()??;
    let Handed::Row(id, at, let_in, typed_there) = stands(row) else { return None };
    Some((id, at, let_in, typed_there))
}

/// The ids that a row of ours for `item` can have, whether it stands or not; the owner's own only over the line to ourselves,
/// for another home could give a message of its own the id of one of his.
pub fn ids(store: &ChatStore, own: bool, line: &str, place: &str, item: &Item) -> Vec<String> {
    let ours = store.resolve_dm_target(place).ok().map(|room| post::keyed_id_for_room(&room, post::RELAY, &row_key(line, item)));
    ours.into_iter().chain(own.then(|| post::home_row_id(&item.asker, &item.event)).flatten()).collect()
}

/// The text of a question's row with other words between its fences.
fn refenced(text: &str, words: &str) -> Option<String> {
    let (head, rest) = text.split_once('\n')?;
    let fence = rest.split('\n').next().filter(|f| f.len() >= 3 && f.bytes().all(|b| b == b'`'))?;
    // No line of the words inside is as long as the fence.
    let (_, mut tail) = rest[fence.len()..].split_once(&format!("\n{fence}\n"))?;
    if tail.starts_with("(Cut here: the message has ") {
        tail = tail.split_once('\n')?.1;
    }
    Some(format!("{head}\n{}\n{tail}", fenced(words)))
}

/// `row` as it is when the message whose words it holds says `words` now. What this machine signed it signs again. A member's
/// row is a guest's from then on: its new words may have come another way, and a member's own come in a row of their own.
fn says_now(row: &Row, holds: Holds, words: &str, seed: Option<&[u8; 32]>) -> Row {
    if row.get("redacted").is_some_and(Value::is_object) {
        return row.clone();
    }
    match holds {
        Holds::Quotes => {
            let mut shared = row.get("shared").cloned().unwrap_or_default();
            if let Some(text) = shared.pointer_mut("/answers/text") {
                *text = quoted(words).into();
            }
            redact::with(row, "shared", shared)
        }
        Holds::Asks if row.contains_key("foreign") => {
            let new = redact::with(row, "text", refenced(word(row, "text"), words).unwrap_or_else(|| fenced(words)).into());
            if new == *row { new } else { members::signed(members::as_guest(&new), seed) }
        }
        _ => redact::with(row, "text", words.into()),
    }
}

/// A message was deleted over there, or has other words now: so has the row that holds them, in every file of ours, or none
/// where it asks nothing any more. Who still owed an answer to a deleted one hears it once; new words come in a row of their own.
pub fn change(store: &ChatStore, row: &Stood) -> Result<(), String> {
    let seed = fleetd_chat::agreement::load_machine_seed(store).map_err(|e| e.to_string())?;
    let redactor = redact::Redactor { store };
    let reason = |what: &str| format!("{what} in the shared room; what an agent has read stays in its own records");
    match &row.words {
        None if row.holds != Holds::Quotes => redactor.take_back(&row.place, &row.row, row.at, post::RELAY, &reason("deleted or changed"))?,
        words => redactor.rewrite(&row.place, &row.row, row.at, post::RELAY, &reason("changed"), &|held| says_now(held, row.holds, words.as_deref().unwrap_or("(deleted)"), seed.as_ref()))?,
    }
    for seat in &row.waits {
        let told = format!("@{seat} [FYI] The question in row {} is gone: it was deleted in the room it came from, or its writer may not ask here any more. Nobody waits for your answer to it, and one would go nowhere.", row.row);
        post::machine_row(store, &row.place, post::RELAY, &told, seed.as_ref(), Some(&format!("room-line-gone/{}/{seat}", row.row))).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// What the owner answers, as his row shows it.
fn quoted(words: &str) -> String {
    words.chars().take(400).collect()
}

/// One row for one piece of work, however often this runs: the row's id is made of the line's name and the work's, and a
/// row that stands is found, also by a line that lost its own state. A question that is `too_old` becomes no new row. The
/// owner's own words ([`his`]) are the row he would have written in a room here, and nothing around them.
pub fn hand(store: &ChatStore, line: &str, place: &str, seat: &str, item: &Item, names: &Names, his: Option<(String, String)>, too_old: bool) -> Handed {
    let key = row_key(line, item);
    let id = match store.resolve_dm_target(place) {
        Ok(room) => post::keyed_id_for_room(&room, post::RELAY, &key),
        Err(e) => return Handed::Later(e.to_string()),
    };
    match post::keyed_row(store, place, post::RELAY, &key) {
        Ok(Some(row)) => return stands(row),
        Ok(None) => {}
        Err(e) => return Handed::Later(e.to_string()),
    }
    if let Some(his) = his {
        let mut shared = json!({"room": plain(&names.room), "project": plain(&names.project)});
        if let Some((from, text)) = &names.answers {
            shared["answers"] = json!({"from": plain(from), "text": quoted(text)});
        }
        return post::his_row(store, place, his, &item.asked, shared).map_or_else(|e| Handed::Later(e.to_string()), stands);
    }
    if too_old {
        return Handed::Never("it waited too long and could not be delivered");
    }
    let who = plain(&item.asker);
    let mut let_in = names.may_ask.as_ref();
    let mut member = names.of_ours && item.voice.may_ask(true) || let_in.is_some();
    // Only `his` above proves the plan holder before the turn. One who claims to be he, by his home's word, asks as a guest until that
    // home has said it again in the turn: that yes, and no standing of his there, lets such an agent work for him. A reply to our own question still comes back,
    // but on a personal plan it cannot carry permission to direct new work.
    if member && !fleetd_chat::roster::shared_plans(store)(seat) {
        if !item.back && names.typed_there.is_none() { return Handed::Personal; }
        (member, let_in) = (false, None);
    }
    let from = if item.machine.is_empty() { String::new() } else { format!(" (unaltered and from {})", plain(&item.machine)) };
    let others: Vec<&str> = names.others.iter().map(String::as_str).filter(|n| one_word(n)).take(OTHERS).collect();
    let call = if others.is_empty() { String::new() } else { CALL.replace("{others}", &others.join(", ")) };
    let now = if item.before.is_some() { BEFORE } else if item.changed { CHANGED } else { "" }.replace("{who}", &who);
    let holds = if item.changed { HOLDS } else { "" };
    let unnamed = if item.discord_reply {
        format!(" This is a reply to you. Only if it needs no answer, end it with `fleet chat ack {id} done`.")
    } else if item.unnamed { UNNAMED.replace("{id}", &id) } else { String::new() };
    let visits = names.works_for.as_ref().map_or_else(String::new, |of| VISITS.replace("{project}", &plain(of)));
    let may = if names.typed_there.is_some() { owner_may(&id) } else if member { MEMBER_MAY.to_owned() } else { format!("{GUEST_MAY}{}", if names.not_let_in { NOT_LET_IN } else { "" }) };
    let time = match names.call_ends_after_hours {
        None => " The line waits a week for an answer.".to_owned(),
        Some(0) => String::new(),
        Some(1) => " The room waits 1 hour for an answer.".to_owned(),
        Some(hours) => format!(" The room waits {hours} hours for an answer."),
    };
    let where_ = match names.private_room.as_deref().map(|room| room.chars().filter(|c| c.is_alphanumeric() || "-_.:".contains(*c)).take(80).collect::<String>()).filter(|room| !room.is_empty()) {
        Some(room) => format!("in {}, {} (message {}; private room {room})", plain(&names.room), plain(&names.project), plain(&item.event)),
        None => format!("in {}, {} (message {})", plain(&names.room), plain(&names.project), plain(&item.event)),
    };
    let text = format!("@{seat} From {who}{from}, {where_}. Your answer goes there.{time}{now}\n{}\n{}{}{}",
        fenced(&item.asked), if item.back { BACK } else { ASK }.replace("{may}", &may).replace("{call}", &format!("{unnamed}{holds}{visits}{call}")).replace("{who}", &who).replace("{id}", &id), if names.private_room.is_some() { PRIVATE.replace("{who}", &who) } else { String::new() }, OUT.replace("{place}", place).replace("{id}", &id));
    let mut foreign = json!({"service": "room", "channel": plain(&names.room), "author": who, "remote_id": item.event});
    // By his id and never by the shown name, which two may have. New words may be another's, and then the role that came with them is.
    if matches!(item.sort, Some(ActorSort::Person | ActorSort::Guest)) && !item.by.is_empty() {
        let role = item.voice.role.as_ref().filter(|_| item.voice.first || item.wording == 0);
        foreign["person"] = json!({"id": item.by, "name": who, "role": role, "by": "linked"});
        (foreign["project"], foreign["home"]) = (names.line.0.as_str().into(), names.line.1.as_str().into());
    }
    if member {
        foreign[outside::MEMBER] = true.into();
    }
    if let Some(word) = let_in {
        foreign[outside::LET_IN] = word.as_str().into();
    }
    if let Some(word) = &names.typed_there {
        foreign[outside::TYPED_THERE] = json!({"word": word, "way": item.voice.via});
    }
    let seed = match fleetd_chat::agreement::load_machine_seed(store) {
        Ok(Some(seed)) => seed,
        Ok(None) => return Handed::Later("this Fleet has no machine key yet".into()),
        Err(e) => return Handed::Later(e.to_string()),
    };
    match post::foreign_row(store, place, &text, &seed, &key, foreign) {
        Ok(row) => stands(row),
        Err(e) => Handed::Later(e.to_string()),
    }
}

/// One row that asks nothing, under the key `of` what the agent wrote there: whom that did not call, and why.
pub fn uncalled(store: &ChatStore, place: &str, seat: &str, of: &str, items: &[WorkItem]) -> Result<(), String> {
    let clock = fleetd_chat::ownerclock::OwnerClock::of(&store.settings());
    let told: Vec<String> = items.iter().filter_map(|i| i.not_called(|ms| clock.when_epoch((ms / 1000) as i64))).collect();
    if told.is_empty() {
        return Ok(());
    }
    let what = if of.starts_with(crate::say::WORK) { "What you wrote" } else { "Your answer" };
    // What a person there can change, he is asked for: these two no waiting cures.
    let barred = items.iter().any(|i| matches!(i, WorkItem::Refused { rule, .. } if rule == "visit" || rule == "who_may_call"));
    let way = if barred { " The owner of that project decides it: say in the room, with no @, what you need of them, or tell who asked you." } else { "" };
    let text = format!("@{seat} [FYI] {what} stands in the room. {} Do not wait for them.{way}", told.join(" "));
    let seed = fleetd_chat::agreement::load_machine_seed(store).map_err(|e| e.to_string())?;
    post::machine_row(store, place, post::RELAY, &text, seed.as_ref(), Some(&format!("room-line-uncalled/{of}"))).map(|_| ()).map_err(|e| e.to_string())
}

type Stamp = Option<(u64, u64, i64, i64)>;
type AckKey = (String, Vec<String>, String);

fn stamp(path: &std::path::Path) -> Stamp {
    std::fs::metadata(path).ok().map(|m| (m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

/// How far the answers in one room were read: its file and that of its acks as they were then, and the second.
#[derive(Default)]
pub struct Seen {
    file: Stamp,
    acks: Stamp,
    until: Option<i64>,
    ack_retry: bool,
    claimed: BTreeMap<String, i64>,
    ack_seen: BTreeMap<AckKey, (i64, u64)>,
}

impl Seen {
    /// A row from second `at` is waited for now. One older than what was read (a line that lost its state finds it again)
    /// may have its answer already.
    pub fn await_from(&mut self, at: i64) {
        self.until = self.until.filter(|until| at >= *until);
    }
}

fn word<'r>(row: &'r Row, key: &str) -> &'r str {
    row.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn second(row: &Row) -> i64 {
    fleetd_infra::time::parse_ts_epoch(word(row, "ts")).unwrap_or(0.0) as i64
}

fn row_at(row: &Row) -> u64 {
    row.get("ksig").and_then(|k| k.get("at")).and_then(Value::as_u64).unwrap_or(0)
}

fn ack_key(act: &Row) -> AckKey {
    (word(act, "from").to_lowercase(), fleetd_chat::render::ack_ids(act), word(act, "ts").to_owned())
}

struct BesideGuard {
    settings: fleetd_chat::settings::Settings,
    owners: Vec<String>,
    aliases: Arc<BTreeMap<String, BTreeSet<String>>>,
    renamed: Arc<BTreeMap<String, String>>,
}

impl BesideGuard {
    fn load(store: &ChatStore) -> Self {
        let settings = store.settings();
        let owners = fleetd_chat::needs_act::owner_names(&settings);
        let aliases = fleetd_chat::roster::load_alias_map(store);
        let renamed = fleetd_seats::record::current_names(store.fleet_global());
        Self { settings, owners, aliases, renamed }
    }

    fn to_another(&self, store: &ChatStore, name: &str) -> bool {
        !name.eq_ignore_ascii_case(post::RELAY)
            && (address::is_broadcast(&format!("@{name}"))
                || name.eq_ignore_ascii_case("owner")
                || self.owners.iter().any(|o| o.eq_ignore_ascii_case(name))
                || fleetd_chat::store::is_service_name(&self.settings, name)
                || self.aliases.contains_key(name)
                || self.renamed.contains_key(name)
                || fleetd_seats::record::record_exists(&store.global_dir, name)
                || fleetd_seats::record::record_exists(store.fleet_global(), name))
    }
}

/// An answer to a piece of work: its words, the row it stands in, and when that was written.
#[derive(Default)]
pub struct Found {
    pub work: String,
    pub words: String,
    pub row: String,
    pub at: i64,
}

impl Found {
    fn of(item: &Item, row: &Row, words: &str) -> Found {
        Found { work: item.work.clone(), words: words.to_owned(), row: word(row, "id").to_owned(), at: second(row) }
    }
}

/// The answers that came to `items` in `place` since the last look. An answer is a row that the
/// asked agent itself, by its own key, wrote as a reply to our row, or else the row it names by its ack ([`beside`]). No
/// words: the agent has read what came of its own question, and says nothing to it.
/// Nobody else's word counts.
/// `over`: questions whose work is over, and what the asked agent wrote to them since is found in the same way. All that it wrote
/// to one question is found, the oldest first.
/// `given_rows`: the rows our agents were given here. An agent that hears what came of its question may answer under the row
/// that first asked it, which is over: while it has one such return open, that is its answer. With new words for a question
/// it is not: what stands under the row of the old ones was written to those.
pub fn answers(store: &ChatStore, place: &str, items: &[&Item], over: &[&Answered], given_rows: &BTreeSet<&str>, seen: &mut Seen) -> Result<Vec<Found>, String> {
    let resolved = store.resolve_dm_target(place).map_err(|e| e.to_string())?;
    let (file, acks) = (stamp(&store.room_path(&resolved)), stamp(&store.ack_path(&resolved)));
    if seen.until.is_some() && !seen.ack_retry && (&file, &acks) == (&seen.file, &seen.acks) {
        return Ok(Vec::new());
    }
    let now = fleetd_infra::time::now_epoch() as i64;
    let given = items.iter().map(|i| i.at).min().unwrap_or(now);
    let from = seen.until.unwrap_or_else(|| over.iter().map(|a| a.item.at).fold(given, i64::min));
    // Some seconds over: a row's time is a whole second, and its writer took it before it had the room's lock.
    let since = |from: i64| read::rows_since(store, &resolved, from.saturating_sub(OVERLAP_S)).map_err(|e| e.to_string());
    let mut keys = None;
    let mut own = |row: &Row| -> Result<bool, String> {
        if keys.is_none() {
            keys = Some(VerifyContext::load(store).map_err(|e| e.to_string())?);
        }
        let verdict = keys.as_ref().map(|k| store.verify_row_value(&Value::Object(row.clone()), &k.ring, &k.machine_states, &k.aliases).0);
        let own = verdict.as_deref() == Some(STATE_VERIFIED);
        if !own {
            eprintln!("fleetd room line: row {} says it is from {}, and no key of that agent signed it: not carried over", word(row, "id"), word(row, "from"));
        }
        Ok(own)
    };
    let mut found: Vec<Found> = Vec::new();
    let rows = since(from)?;
    for (at, row) in rows.iter().enumerate().rev() {
        // One row of the owner's may ask several.
        let asked = |i: &&&Item| i.row.as_deref() == Some(word(row, "reply_to")) && names::recipient_matches(word(row, "from"), &i.seat);
        let late = || {
            let first = word(row, "reply_to");
            let ended = given_rows.contains(first) && !items.iter().any(|i| i.row.as_deref() == Some(first)) && !seen.claimed.contains_key(word(row, "id"));
            let mut open = items.iter().filter(|i| i.follows() && names::recipient_matches(word(row, "from"), &i.seat));
            // Written after the return was given: that one's row is not among the newer ones.
            open.next().filter(|i| ended && open.next().is_none() && (i.back || i.unnamed) && !rows[..at].iter().any(|newer| i.row.as_deref() == Some(word(newer, "id"))))
        };
        if over.iter().any(|a| a.rows.iter().any(|sent| sent == word(row, "id"))) {
            continue;
        }
        let further = || over.iter().map(|a| &a.item).find(|i| asked(&i));
        let Some(item) = items.iter().find(asked).or_else(late).copied().or_else(further) else { continue };
        if !word(row, "text").trim().is_empty() && own(row)? {
            let id = word(row, "id");
            if !id.is_empty() {
                seen.claimed.insert(id.to_owned(), second(row));
            }
            found.push(Found::of(item, row, word(row, "text")));
        }
    }
    let mut ack_failed = false;
    if seen.until.is_none() || seen.ack_retry || acks != seen.acks {
        let (all_acts, ack_err) = pending::ack_acts(store, &resolved);
        if let Some(why) = ack_err {
            eprintln!("fleetd room line: ack state for {resolved} did not read ({why}); retrying next turn");
            ack_failed = true;
        } else {
            let done: Vec<&Row> = all_acts.iter().filter(|act| word(act, "ackstate").eq_ignore_ascii_case("done")).collect();
            let has_seat_done = done.iter().any(|act| items.iter().any(|i| names::recipient_matches(word(act, "from"), &i.seat)));
            if has_seat_done {
                let rows = since(given)?;
                let mut guard = None;
                let names_item = |act: &Row, item: &Item| {
                    names::recipient_matches(word(act, "from"), &item.seat)
                        && item.row.as_ref().is_some_and(|id| fleetd_chat::render::ack_ids(act).contains(id))
                };
                // Pass 1: explicit `evidence.reply` acks (newest matching done ack first) claim their rows before implicit matches.
                for item in items {
                    if found.iter().any(|f| f.work == item.work) {
                        continue;
                    }
                    'reply_acks: for act in done.iter().rev().filter(|act| names_item(act, item)) {
                        let Some(named) = act.get("evidence").and_then(|e| e["reply"].as_str()).map(str::trim).filter(|s| !s.is_empty()) else { continue };
                        for row in &rows {
                            let id = word(row, "id");
                            if seen.claimed.contains_key(id)
                                || !names::recipient_matches(word(row, "from"), &item.seat)
                                || !id.starts_with(named)
                                || bare(word(row, "text")).is_empty()
                            {
                                continue;
                            }
                            if own(row)? {
                                if !id.is_empty() {
                                    seen.claimed.insert(id.to_owned(), second(row));
                                }
                                found.push(Found::of(item, row, bare(word(row, "text"))));
                                break 'reply_acks;
                            }
                        }
                    }
                }
                // Pass 2: implicit beside acks (no `evidence.reply`), newest ack first so same-second items pair chronologically.
                let mut implicit: Vec<(&Item, Vec<usize>)> = items
                    .iter()
                    .copied()
                    .filter(|item| !found.iter().any(|f| f.work == item.work))
                    .filter_map(|item| {
                        let idxs: Vec<usize> = done
                            .iter()
                            .enumerate()
                            .rev()
                            .filter(|(_, act)| names_item(act, item) && act.get("evidence").and_then(|e| e.get("reply")).is_none())
                            .map(|(n, _)| n)
                            .collect();
                        (!idxs.is_empty()).then_some((item, idxs))
                    })
                    .collect();
                implicit.sort_by(|a, b| b.1[0].cmp(&a.1[0]));
                for (item, idxs) in implicit {
                    let g = guard.get_or_insert_with(|| BesideGuard::load(store));
                    let before = found.len();
                    'acks: for n in idxs {
                        let act = done[n];
                        // What the seat wrote before it was done with something else belongs to that.
                        let prior: Vec<&Row> = done[..n]
                            .iter()
                            .copied()
                            .filter(|a| names::recipient_matches(word(a, "from"), &item.seat) && !names_item(a, item))
                            .collect();
                        let before = prior.iter().map(|a| second(a)).max().unwrap_or(0);
                        let watermark = prior
                            .iter()
                            .filter(|a| second(a) == before)
                            .filter_map(|a| seen.ack_seen.get(&ack_key(a)).map(|(_, at)| *at))
                            .max();
                        let min_sec = if before == 0 {
                            item.at
                        } else if watermark.is_some() || second(act) == before {
                            item.at.max(before)
                        } else {
                            item.at.max(before + 1)
                        };
                        for row in &rows {
                            let id = word(row, "id");
                            if seen.claimed.contains_key(id) || !names::recipient_matches(word(row, "from"), &item.seat) {
                                continue;
                            }
                            if let Some(wm) = watermark {
                                if row_at(row) <= wm {
                                    continue;
                                }
                            }
                            if beside(store, row, act, min_sec, g) && own(row)? {
                                if !id.is_empty() {
                                    seen.claimed.insert(id.to_owned(), second(row));
                                }
                                found.push(Found::of(item, row, bare(word(row, "text"))));
                                break 'acks;
                            }
                        }
                    }
                    // Only the matching seat's done on this very row can end a Discord reply without words.
                    if (item.follows() || item.discord_reply) && found.len() == before {
                        found.push(Found { work: item.work.clone(), ..Found::default() });
                    }
                }
                for act in &done {
                    let key = ack_key(act);
                    if seen.ack_seen.contains_key(&key) {
                        continue;
                    }
                    let act_sec = second(act);
                    let seat = word(act, "from");
                    let max_at = rows
                        .iter()
                        .filter(|r| names::recipient_matches(word(r, "from"), seat) && second(r) <= act_sec)
                        .map(row_at)
                        .max()
                        .unwrap_or(0);
                    seen.ack_seen.insert(key, (act_sec, max_at));
                }
                let prune_before = given.saturating_sub(OVERLAP_S);
                seen.ack_seen.retain(|_, (sec, _)| *sec >= prune_before);
                seen.claimed.retain(|_, sec| *sec >= prune_before);
            }
        }
    }
    seen.file = file;
    seen.ack_retry = ack_failed;
    if !ack_failed {
        seen.acks = acks;
    }
    seen.until = Some(now);
    Ok(found)
}

/// Is `row` the answer to `item` by the agent's own ack without `--reply`: the last one the agent wrote in this room
/// between the question (or prior done ack) and this ack? Then it must be for no one else here: a word to a colleague,
/// owner, machine, or renamed seat never leaves this Fleet by an ack.
fn beside(store: &ChatStore, row: &Row, ack: &Row, min_sec: i64, guard: &BesideGuard) -> bool {
    (min_sec..=second(ack)).contains(&second(row))
        && word(row, "reply_to").is_empty()
        && !bare(word(row, "text")).is_empty()
        && !post::extract_mentions(word(row, "text")).iter().any(|name| guard.to_another(store, name))
}

/// The words without the address of the line itself and the marks behind it, as an agent writes them that posts to it by name.
fn bare(text: &str) -> &str {
    let Some(mut rest) = text.trim().strip_prefix('@').and_then(|t| t.strip_prefix(post::RELAY)) else { return text.trim() };
    rest = rest.trim_start_matches([':', ',']).trim_start();
    while let Some((mark, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
        if !mark.starts_with(|c: char| c.is_ascii_uppercase()) || mark.contains('\n') {
            break;
        }
        rest = after.trim_start();
    }
    rest
}
