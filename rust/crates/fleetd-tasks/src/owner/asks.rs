
use fleetd_chat::ackop::AskStateChange;
use fleetd_chat::askedbefore::{self, Asker, Found};
use fleetd_chat::owner_cards::{asker_of, canonical, first_chars, parse_body};
use fleetd_chat::pasted::{Reader, COMMAND_WORDS, PUNCT, RIGHT_WAY};
use fleetd_infra::owner_wait::{card_note, card_refusal, judge_card, NOT_READ_BACK_KEY};
use super::readback::{self, Card, Later, Read};
use super::{
    new_id, now_ts, pop_valued, py, s, say_line, sorted_rows, tail, truthy, Chat, Halt, Queues,
    OwnerNotifier, ASKS_USAGE, INBOX_POINTER, NO_CHAT,
};
use crate::clock::{iso, named_in_zone, now, parse_duration, parse_when_zone};
use crate::ledger::Row;
use crate::text::repr;
use crate::verbs::Say;
use serde_json::{json, Map, Value};

const HOLD_KINDS: [&str; 2] = ["owner-input", "usage-reset"];
const PLAIN: [(&str, &str); 5] = [("--do", "do"), ("--where", "where"), ("--takes", "takes"), ("--if-not", "if_not"), ("--tried", "tried")];
const PROSE_LEAD: [&str; 50] = [
    "a", "an", "the", "this", "that", "these", "those", "your", "our", "its", "his", "her",
    "their", "of", "in", "on", "for", "to", "with", "about", "which", "what", "whose", "some",
    "any", "no", "every", "each", "do", "does", "did", "is", "are", "was", "were", "be", "been",
    "being", "can", "could", "will", "would", "shall", "should", "may", "might", "must", "has",
    "have", "had",
];

pub(crate) fn command<'a>(
    q: &mut Queues,
    chat: &dyn Chat,
    args: &[String],
    seat: Option<&'a str>,
    body: Option<&str>,
    asker: &Asker,
    notifier: Option<&'a dyn OwnerNotifier>,
    later: &mut Option<Later<'a>>,
) -> Say {
    let mut say = Say::default();
    let Some((verb, rest)) = args.split_first() else {
        return say.fail(2, ASKS_USAGE);
    };
    let mut rest = rest.to_vec();
    match verb.as_str() {
        "add" | "try" => {
            let trying = verb == "try";
            let source = pop_valued(&mut rest, "--source");
            let needs = pop_valued(&mut rest, "--needs");
            let why_not = pop_valued(&mut rest, "--asked-before").map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
            // Given with no word after it (or an empty one), it reads as "" and is refused below, never dropped.
            let due_word = rest.iter().any(|w| w == "--due").then(|| pop_valued(&mut rest, "--due").unwrap_or_default());
            // `fab task add`'s own reader (verbs::clock_of): the same word, the same past refusal, the same stored form.
            let due = match due_word.as_deref().map(str::trim) {
                None => None,
                Some(word) => {
                    let at = now();
                    let zone = fleetd_chat::askdue::zone(&fleetd_chat::settings::Settings::new(&asker.global));
                    let read = match parse_when_zone(word, at, &zone) {
                        Some(read) => read,
                        None => {
                            return say.fail(
                                2,
                                &format!("fleet asks: --due wants NNs/NNm/NNh/NNd or an ISO-8601 UTC time, got {}", repr(word)),
                            )
                        }
                    };
                    if read <= at {
                        return say.fail(2, &format!("fleet asks: --due {word} is already past ({} on the owner's clock) — a late item is filed late, not paged on arrival", named_in_zone(read, &zone)));
                    }
                    Some(if parse_duration(word).is_some() { json!(read) } else { json!(read as i64) })
                }
            };
            let plain = PLAIN.map(|(flag, field)| (field, pop_valued(&mut rest, flag).map(|v| v.trim().to_owned()).unwrap_or_default()));
            let four = &plain[..4];
            if four.iter().any(|(_, v)| !v.is_empty()) && four.iter().any(|(_, v)| v.is_empty()) {
                return say.fail(2, "fleet asks: --do, --where, --takes and --if-not go together: what he does, where, how long it takes, and what happens if he does nothing.");
            }
            let mut hold = Some("owner-input".to_owned());
            if rest.iter().any(|w| w == "--kind") {
                hold = pop_valued(&mut rest, "--kind");
            }
            let words = tail(&rest);
            let text = if words.is_empty() { body.unwrap_or("") } else { &words }.trim().to_owned();
            if text.is_empty() {
                return say.fail(2, ASKS_USAGE);
            }
            let needs = needs.unwrap_or_default();
            if needs.trim().is_empty() {
                return say.fail(2, "fleet asks: name the HUMAN-ONLY input — `--needs \"<what only the owner can supply>\"`.\n  A credential, a physical act, an account only they hold, a vision call. If you cannot name one, this is not an owner ask: put it on the task list and do it.\n  (11 of 19 rows in this queue were not owner gates; they buried the 4 that were.)");
            }
            let told = [text.as_str(), &plain[0].1, &plain[1].1];
            if runs_a_command(&needs)
                || (q.settings.refuse_pasted_command && told.iter().any(|t| Reader.pastes(t)))
            {
                return say.fail(2, &format!("fleet asks: REFUSED — {RIGHT_WAY} This ledger keeps decisions, credentials, money and hardware."));
            }
            if let Err(why) = held(hold.as_deref()) {
                return say.fail(2, &format!("fleet asks: REFUSED — {why}"));
            }
            let card = json!({"do": plain[0].1, "where": plain[1].1, "takes": plain[2].1, "if_not": plain[3].1, "tried": plain[4].1});
            if four.iter().any(|(_, v)| !v.is_empty()) {
                let judged = judge_card(&card);
                if !judged.enters() {
                    return say.fail(2, &card_refusal("fleet asks", &card, &judged));
                }
                if let Some(note) = card_note("fleet asks", &judged) {
                    say.err(&note);
                }
            }
            // What he already said is read here, by the fleet, so no seat has to think of it. A match never holds the ask.
            let mut before = None;
            if !trying && askedbefore::enabled(&asker.global) {
                match askedbefore::look(asker, &format!("{text}\n{needs}\n{}", plain[0].1), None) {
                    Found::Said { lines, ids } => {
                        say.err(&format!("fleet asks: what the owner said before that may be on this; if it answers the ask, close the ask:\n{lines}"));
                        before = Some(json!({"why_not": why_not, "records": ids}));
                    }
                    Found::Nothing => say.err("fleet asks: no earlier words of the owner's found on this"),
                    Found::NoRecord => {}
                    Found::NotChecked(why) => say.err(&format!("fleet asks: the owner's earlier words: not checked ({why})")),
                }
            }
            let source = source.filter(|s| !s.is_empty()).or_else(|| seat.map(str::to_owned));
            // A question for yes or no is a card with those buttons, not a to-do. A card that will not file leaves the ask.
            let yes_or_no = [plain[0].1.as_str(), needs.as_str()].iter().any(|t| asks_yes_or_no(t))
                .then(|| yes_or_no_words(&text, &needs, &plain, due.as_ref()));
            let card = match &yes_or_no {
                Some((title, context)) => Some(readback::view(title, &card_answers(&plain), context, &yes_or_no_options(q).unwrap_or_default())),
                None => (!plain[0].1.is_empty()).then(|| readback::view(&plain[0].1, &card_answers(&plain), &text, &[])),
            }
            .map(|view| Card { view, needs: needs.clone() });
            let seat = seat.map(str::to_owned);
            let file = move |q: &mut Queues, read: Read| {
                if trying {
                    return tried(say, read);
                }
                let unread = match read {
                    Read::Remark(what) => return say.fail(2, &format!("fleet asks: SENT BACK, nothing is filed: {what}\nRead new words first, filing nothing: fleet asks try <the same words as add>")),
                    Read::Unread(why) => {
                        say.err(&format!("fleet asks: the card was not read back ({why}); it is filed all the same, marked {NOT_READ_BACK_KEY}"));
                        Some(why)
                    }
                    Read::Off | Read::Said(_) => None,
                };
                if let Some((title, context)) = &yes_or_no {
                    let to = seat.clone().or_else(|| source.clone()).unwrap_or_default();
                    let mut answers = card_answers(&plain);
                    answers.extend(unread.clone().map(|why| (NOT_READ_BACK_KEY.to_owned(), Value::from(why))));
                    let filed = yes_or_no_options(q)
                        .and_then(|options| q.cards.file_decision(title, context, options, &to, Vec::new(), source.clone(), &answers));
                    if let Ok(row) = filed {
                        say.out(&format!(
                            "decision {} filed for the owner instead of a to-do, because it asks yes or no: he gets Yes, No and a box, and his answer DMs {to}",
                            s(&row, "id")
                        ));
                        super::cards::say_if_unreachable(notifier, &mut say);
                        return say;
                    }
                }
                let said = plain.iter().filter(|(_, words)| !words.is_empty()).map(|(field, words)| (*field, Value::from(words.as_str())));
                // `seat` is who to tell: `--source` may be a task id or a quote's stamp, which no DM reaches.
                let by = seat.as_deref().filter(|seat| source.as_deref() != Some(*seat)).map(|seat| ("seat", Value::from(seat)));
                let extra: Vec<(&str, Value)> = due.map(|d| ("due", d)).into_iter().chain(said).chain(by)
                    .chain(before.map(|b| ("asked_before", b))).chain(unread.map(|why| (NOT_READ_BACK_KEY, Value::from(why)))).collect();
                match add(q, &text, source, &needs, hold.as_deref(), extra) {
                    Ok(row) => {
                        say.out(&format!("ask {} open: {}", s(&row, "id"), s(&row, "ask")));
                        if plain[0].1.is_empty() {
                            say.err("the owner's page folds this ask away: file it with --do \"<the one thing to do>\" --where \"<place>\" --takes \"<how long>\" --if-not \"<what happens if he does nothing>\" and it is drawn as a card");
                        }
                    }
                    Err(Add::Unwritable(why)) => {
                        return say.fail(1, &format!("fleet asks: ledger unwritable ({}) — ask NOT recorded: {why}", q.asks.path()));
                    }
                    Err(Add::Refused(why)) => return say.fail(2, &format!("fleet asks: REFUSED — {why}")),
                }
                say
            };
            match card {
                Some(card) => {
                    *later = Some((card, Box::new(file)));
                    Say::default()
                }
                None => file(q, Read::Off),
            }
        }
        "done" | "report" => {
            if rest.len() < 2 {
                return say.fail(2, ASKS_USAGE);
            }
            let (rid, reference) = (rest[0].clone(), tail(&rest[1..]));
            let reference = reference.trim();
            let (status, field, empty_why) = if verb == "done" {
                ("done", "done_ref", "done needs evidence (a commit sha / artifact ref)")
            } else {
                ("reported", "report_ref", "report needs the chat-post id that told the owner")
            };
            let marked = if reference.is_empty() {
                Err(Halt::No(empty_why.into()))
            } else {
                update(q, &rid, status, field, reference)
            };
            match marked {
                Err(Halt::Same(line)) => say_line(&line),
                Err(Halt::No(why)) => say.fail(1, &format!("fleet asks: {why}")),
                Ok((old_status, row)) => {
                    if let Some(to) = asker_of(&row) {
                        let change = AskStateChange {
                            ask_id: &rid,
                            asker: &to,
                            from_state: &old_status,
                            to_state: status,
                            by: seat.unwrap_or("cli"),
                            reason: reference,
                            key_detail: None,
                        };
                        if let Err(why) = chat.ask_state_notice(&change) {
                            if why != NO_CHAT {
                                say.err(&format!("fleet asks: ask {rid} is {status}, but telling {to} failed: {why}"));
                            }
                        }
                    }
                    if verb == "done" {
                        say.out(&format!("ask {rid} done ({reference}) — still OPEN until the owner hears it: fleet asks report {rid} <chat-post-id>"));
                    } else {
                        say.out(&format!("ask {rid} reported — closed (post {reference})"));
                    }
                    say
                }
            }
        }
        "list" => {
            if let Err(why) = q.asks.read() {
                return say.fail(1, &format!("fleet asks: ledger unavailable; owner debt UNKNOWN: {why}"));
            }
            let open = rest.iter().any(|w| w == "--open");
            let rows = sorted_rows(q.asks.rows.values(), |r| !open || s(r, "status") != "reported");
            if rest.iter().any(|w| w == "--json") {
                say.out(&serde_json::to_string_pretty(&rows).unwrap_or_default());
                return say;
            }
            if rows.is_empty() {
                say.out(if open { "no asks open" } else { "no asks" });
                return say;
            }
            for r in rows {
                let refs: Vec<String> = [("done:", r.get("done_ref")), ("post:", r.get("report_ref"))]
                    .into_iter()
                    .filter(|(_, v)| truthy(*v))
                    .map(|(head, v)| format!("{head}{}", py(v)))
                    .collect();
                let refs = if refs.is_empty() { String::new() } else { format!("  [{}]", refs.join(" ")) };
                say.out(&format!(
                    "{}  {:<8}  {}  {}{refs}",
                    py(r.get("id")),
                    py(r.get("status")),
                    py(r.get("ts")),
                    py(r.get("ask"))
                ));
                // The owner's page shows and sorts by this date; the list says it beside the ask it belongs to.
                if let Some(stamp) = r
                    .get("due")
                    .and_then(|d| d.as_str().map(str::to_owned).or_else(|| d.as_f64().filter(|e| e.is_finite()).map(iso)))
                    .filter(|s| !s.is_empty())
                {
                    say.out(&format!("            due: {stamp}"));
                }
                if truthy(r.get("needs")) {
                    say.out(&format!("            needs: {}", py(r.get("needs"))));
                }
            }
            say.err(INBOX_POINTER);
            say
        }
        _ => say.fail(2, ASKS_USAGE),
    }
}

/// What `fleet asks try` prints of the read: it holds no queue, so it can file nothing.
fn tried(mut say: Say, read: Read) -> Say {
    match read {
        Read::Said(said) => say.out(&format!("a newcomer said it back:\n{said}")),
        Read::Remark(what) => say.out(&what),
        Read::Unread(why) => return say.fail(1, &format!("fleet asks: the card was not read back ({why}); nothing is filed")),
        Read::Off => return say.fail(1, "fleet asks: nothing was read: an ask with no --do is not read, nor is any while asks.read_back_s is 0; nothing is filed"),
    }
    say.out("nothing is filed: this was a try");
    say
}

/// Do the words ask him to answer yes or no?
fn asks_yes_or_no(words: &str) -> bool {
    let words = words.to_lowercase().replace('-', " ");
    words.contains("yes or no") || words.contains("yes/no")
}

fn card_answers(plain: &[(&str, String)]) -> Map<String, Value> {
    plain.iter().filter(|(_, words)| !words.trim().is_empty()).fold(Map::new(), |mut m, (key, words)| {
        m.insert((*key).to_owned(), Value::from(words.as_str()));
        m
    })
}

/// The buttons of an ask that asks yes or no.
fn yes_or_no_options(q: &Queues) -> Result<Vec<Value>, String> {
    parse_body("-\n* Yes :: go ahead\n* No :: do not", q.settings.max_options).map(|(_, options)| options)
}

/// The title and the body of the ask as a decision card: its question for a title, the whole story under it.
fn yes_or_no_words(text: &str, needs: &str, plain: &[(&str, String)], due: Option<&Value>) -> (String, String) {
    let title = text.find('?').map_or_else(|| first_chars(text, 160), |at| text[..=at].to_owned());
    // The card shows the question once: the story under it is what follows, or the whole when the title cut it short.
    let story = if text.contains('?') || title == text { text[title.len()..].trim() } else { text };
    let mut context = format!("{story}\n\nNeeded from you: {}", needs.trim()).trim().to_owned();
    for (at, name) in [(0, "To do"), (1, "Where"), (2, "How long"), (4, "Tried without you")] {
        let (_, words) = &plain[at];
        if !words.is_empty() { context.push_str(&format!("\n{name}: {words}")); }
    }
    if let Some(due) = due {
        context.push_str(&format!("\nDue: {}", due.as_str().map_or_else(|| due.as_f64().map_or_else(String::new, iso), str::to_owned)));
    }
    (title, context)
}

enum Add {
    Unwritable(String),
    Refused(String),
}

fn held(hold: Option<&str>) -> Result<&str, String> {
    hold.filter(|h| HOLD_KINDS.contains(h)).ok_or_else(|| format!("hold kind must be one of: {}", HOLD_KINDS.join(", ")))
}

fn add(
    q: &mut Queues,
    ask: &str,
    source: Option<String>,
    needs: &str,
    hold: Option<&str>,
    extra: Vec<(&str, Value)>,
) -> Result<Row, Add> {
    let row = new_ask(ask, source, needs, hold, extra)?;
    q.asks.append_locked(&row).map_err(Add::Unwritable)?;
    Ok(row)
}

/// The row `add` appends.
fn new_ask(ask: &str, source: Option<String>, needs: &str, hold: Option<&str>, extra: Vec<(&str, Value)>) -> Result<Row, Add> {
    let ask = ask.trim();
    if ask.is_empty() {
        return Err(Add::Refused("an ask needs words".into()));
    }
    let hold = held(hold).map_err(Add::Refused)?;
    let ts = now_ts();
    let id = new_id().map_err(Add::Refused)?;
    let needs = needs.trim();
    let row = json!({
        "id": id, "ts": ts, "ask": ask, "source": source.unwrap_or_else(|| "cli".into()),
        "needs": if needs.is_empty() { Value::Null } else { Value::from(needs) }, "hold_kind": hold, "status": "open",
        "done_ref": null, "report_ref": null, "last_updated": ts,
    });
    let Value::Object(mut row) = row else {
        unreachable!("a json object")
    };
    row.extend(extra.into_iter().map(|(field, value)| (field.to_owned(), value)));
    Ok(row)
}

/// The source of the one ask a refused GitHub sign-in files, followed by the episode's start.
const SIGNIN: &str = "github-signin:";

/// One card and one room row while GitHub refuses the hub's sign-in, one row when it answers again. The asks ledger is
/// the only memory: the ask's source names the episode, `told` says its row went out, and `reported` takes it back.
pub(super) fn signin_notice(q: &mut Queues, since: Option<u64>, say: &dyn Fn(&str, &str) -> Result<(), String>) -> Result<(), String> {
    let Some(since) = since else {
        q.asks.read()?;
        let open: Vec<Row> = q.asks.rows.values().filter(|r| s(r, "source").starts_with(SIGNIN) && s(r, "status") != "reported").cloned().collect();
        for row in &open {
            let key = format!("restored:{}", s(row, "source"));
            say("GitHub takes the hub's sign-in again. What it refused may be handed in again.", &key)?;
            if let Err(Halt::No(why)) = update(q, s(row, "id"), "reported", "report_ref", &key) {
                return Err(why);
            }
        }
        return Ok(());
    };
    let row = signin_card(q, since)?;
    if row.contains_key("told") || s(&row, "status") == "reported" {
        return Ok(());
    }
    // The card's own episode dates the row and keys it, so a retry says the same words.
    let source = s(&row, "source");
    let at = source.strip_prefix(SIGNIN).and_then(|at| at.parse::<u64>().ok()).unwrap_or(since);
    let text = format!("GitHub does not take the hub's sign-in (HTTP 401, or gh has none) since {}. A push or landing that needs the private-repository check is refused until it is signed in again; commits and local work go on. The owner has the card: file no other. Nothing asks GitHub by itself: the first push tried after the new sign-in shows it, and one row here then says so.", iso(at as f64));
    say(&text, source)?;
    // Read again under the lock: the card may have been closed while the row went out.
    let _held = q.asks.lock()?;
    q.asks.read()?;
    let Some(mut now) = q.asks.rows.get(s(&row, "id")).filter(|r| !r.contains_key("told")).cloned() else { return Ok(()) };
    now.insert("told".into(), Value::from(true));
    q.asks.append(&now).map_err(|why| format!("the sign-in ask did not keep that its row went out: {why}"))
}

/// The ask that stands for the episode begun at `since`, filed if none does. Looked for and filed under the ledger's lock.
fn signin_card(q: &mut Queues, since: u64) -> Result<Row, String> {
    let _held = q.asks.lock()?;
    q.asks.read()?;
    let source = format!("{SIGNIN}{since}");
    let mine = || q.asks.rows.values().filter(|r| s(r, "source").starts_with(SIGNIN));
    // An earlier episode's card that still stands is this one's card too.
    if let Some(row) = mine().find(|r| s(r, "source") == source).or_else(|| mine().find(|r| s(r, "status") != "reported")) {
        return Ok(row.clone());
    }
    let card = [("do", "Sign the hub's gh in to GitHub again"), ("where", "the hub"), ("takes", "2 minutes"),
        ("if_not", "pushes of agents' commits and landings stay refused")];
    let row = new_ask("GitHub does not take the hub's sign-in: pushes and landings wait for it.", Some(source.clone()),
        "your sign-in at GitHub", Some("owner-input"), card.map(|(k, v)| (k, Value::from(v))).to_vec())
        .map_err(|e| match e { Add::Unwritable(why) | Add::Refused(why) => why })?;
    q.asks.append(&row)?;
    Ok(row)
}

fn update(q: &mut Queues, rid: &str, status: &str, field: &str, value: &str) -> Result<(String, Row), Halt> {
    let path = q.asks.path();
    let unwritable = |why: &str| Halt::No(format!("ledger unwritable ({path}) — update NOT recorded: {why}"));
    let _held = q.asks.lock().map_err(|why| unwritable(&why))?;
    q.asks.read().map_err(|why| format!("owner-ask ledger unavailable: {why}"))?;
    let Some(r) = q.asks.rows.get(rid).cloned() else {
        return Err(Halt::No(format!("no such ask: {rid} (fleet asks list)")));
    };
    let old_status = s(&r, "status").to_owned();
    if old_status == status && s(&r, field) == value && r.get(field).is_some_and(Value::is_string) {
        return Err(super::same(&format!("ask {rid}"), status));
    }
    if old_status == "reported" {
        return Err(Halt::No(format!("ask {rid} already reported (closed) — add a new ask")));
    }
    let mut row = r;
    row.insert(field.into(), Value::from(value));
    row.insert("status".into(), Value::from(status));
    row.insert("last_updated".into(), Value::from(now_ts()));
    q.asks.append(&row).map_err(|why| unwritable(&why))?;
    Ok((old_status, row))
}

/// Notify the seat on an `owner-ask`-labelled task or goal row (an ask from the owner) via
/// the existing `ask-close` sender whenever its state transitions. Zero disk I/O for unlabelled rows.
pub(crate) fn notify_owner_ask_task_state(
    root: &std::path::Path,
    chat: &dyn Chat,
    row: &Row,
    from_state: &str,
    to_state: &str,
    by: &str,
    reason: &str,
) {
    if from_state.is_empty() || to_state.is_empty() || from_state == to_state {
        return;
    }
    let has_labels = row
        .get("labels")
        .and_then(Value::as_array)
        .is_some_and(|ls| !ls.is_empty());
    if !has_labels {
        return;
    }
    let label = crate::resident::ownerwait::Knobs::of(&crate::resident::values(root)).label;
    if !crate::resident::ownerwait::is_owner_ask(row, &label) {
        return;
    }
    let ask_id = s(row, "id");
    if ask_id.is_empty() {
        return;
    }
    let Some(seat) = ["asker", "owner"].into_iter().find_map(|key| {
        let raw = row.get(key)?.as_str()?.trim();
        if raw.is_empty() || raw.eq_ignore_ascii_case("unowned") || raw == "-" {
            return None;
        }
        canonical(raw).ok()
    }) else {
        return;
    };
    let change = AskStateChange {
        ask_id,
        asker: &seat,
        from_state,
        to_state,
        by,
        reason,
        key_detail: None,
    };
    let _ = chat.ask_state_notice(&change);
}

fn runs_a_command(needs: &str) -> bool {
    if run_mark(needs) || code_span(needs) {
        return true;
    }
    let words: Vec<&str> = needs.split_whitespace().collect();
    let bare = |w: &str| w.trim_matches(PUNCT).to_lowercase();
    for (i, w) in words.iter().enumerate() {
        let word = bare(w);
        if COMMAND_WORDS.contains(&word.as_str())
            && (i == 0 || !PROSE_LEAD.contains(&bare(words[i - 1]).as_str()))
        {
            return true;
        }
    }
    words.iter().any(|w| pathish(w)) && words.iter().any(|w| crate::settings::NEEDS_COMMAND_VERBS.contains(&bare(w).as_str()))
}

fn run_mark(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    chars.iter().enumerate().any(|(i, c)| {
        *c == '!'
            && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_'))
            && chars[i + 1..].iter().find(|c| !c.is_whitespace()).is_some()
    })
}

fn code_span(text: &str) -> bool {
    let ticks: Vec<usize> = text.match_indices('`').map(|(i, _)| i).collect();
    ticks.windows(2).any(|w| {
        let inside = &text[w[0] + 1..w[1]];
        !inside.contains('\n') && inside.chars().any(|c| !c.is_whitespace())
    })
}

fn pathish(word: &str) -> bool {
    word.contains('/')
        && (word.starts_with('/')
            || word.starts_with("./")
            || word.starts_with("~/")
            || word.matches('/').count() >= 2
            || word
                .rsplit('/')
                .next()
                .is_some_and(|last| last.contains('.')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_needs_that_reads_as_a_command_is_one_and_prose_is_not() {
        assert!(runs_a_command("git push"));
        assert!(runs_a_command("ok !go"));
        assert!(!runs_a_command("wow! nice"), "a bang a word runs into is no run mark");
        assert!(runs_a_command("x `y` z"));
        assert!(!runs_a_command("x ` ` z"), "an empty span is none");
        assert!(runs_a_command("restart /etc/x"));
        assert!(!runs_a_command("the git credentials"));
        assert!(runs_a_command("Fleet: decide"), "fleet is always a command word");
        assert!(!runs_a_command("a path a/b"), "a path with no command verb");
    }
}
