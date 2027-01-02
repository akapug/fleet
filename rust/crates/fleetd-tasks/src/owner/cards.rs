
use super::readback::{self, Card, Later, Read};
use super::{pop_valued, say_line, sorted_rows, tail, Chat, OwnerNotifier, Queues, DECIDE_USAGE, INBOX_POINTER, NO_PUSH};
use crate::ledger::Row;
use crate::text::repr;
use crate::verbs::Say;
use fleetd_infra::owner_wait::NOT_READ_BACK_KEY;
use fleetd_chat::askedbefore::{self, Asker, Found};
use fleetd_chat::owner_cards::{
    card_rev, claimed, close_tail, filed_by_owner, objects, options, or, parse_body, pushed, py, pyrepr, s, sub, truthy,
    By, Refused, ANSWERED, DISMISSED, FOR, NO_CHAT, RIGHT, WITHDRAWN,
};
use serde_json::{json, Map, Value};

/// A card that hands the owner a command to paste is refused with 2, as `fleet asks` and `fab goal` refuse it.
fn refused(say: Say, why: &str) -> Say {
    say.fail(if why.starts_with("REFUSED") { 2 } else { 1 }, &format!("fleet decide: {why}"))
}

/// What a card says beside its title, its flag for each: where, how long, what happens if not, and what was tried.
fn answer_flags() -> impl Iterator<Item = (&'static str, String)> {
    let keys = fleetd_infra::owner_wait::CARD_ANSWERS.into_iter().map(|(key, _)| key).filter(|key| *key != "do").chain([fleetd_infra::owner_wait::TRIED_KEY]);
    keys.map(|key| (key, fleetd_infra::owner_wait::card_flag(key)))
}

fn card_done<T>(say: Say, res: Result<T, Refused>, ok: impl FnOnce(&mut Say, T)) -> Say {
    match res {
        Err(Refused::Same(line)) => say_line(&line),
        Err(why) => refused(say, why.text()),
        Ok(val) => {
            let mut say = say;
            ok(&mut say, val);
            say
        }
    }
}

pub(crate) fn command<'a>(
    q: &mut Queues,
    chat: &dyn Chat,
    notifier: Option<&'a dyn OwnerNotifier>,
    args: &[String],
    seat: Option<&str>,
    body: Option<&str>,
    asker_is: &Asker,
    later: &mut Option<Later<'a>>,
) -> Say {
    let mut say = Say::default();
    let Some((verb, rest)) = args.split_first() else {
        return say.fail(2, DECIDE_USAGE);
    };
    let mut rest = rest.to_vec();
    let fail = |say: Say, code: i32, why: &str| say.fail(code, &format!("fleet decide: {why}"));
    let by = By::seat(seat);
    match verb.as_str() {
        "file" => {
            let asker = pop_valued(&mut rest, "--asker");
            let source = pop_valued(&mut rest, "--source");
            let why_not = pop_valued(&mut rest, "--asked-before").map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
            let mut answers: Map<String, Value> = answer_flags().map(|(key, flag)| (key.to_owned(), Value::from(pop_valued(&mut rest, &flag).unwrap_or_default()))).collect();
            for (key, flag) in [(FOR, "--for"), (RIGHT, "--right")] {
                if rest.iter().any(|w| w == flag) {
                    answers.insert(key.to_owned(), Value::from(pop_valued(&mut rest, flag).unwrap_or_default()));
                }
            }
            let mut refs = Vec::new();
            while rest.iter().any(|w| w == "--ref") {
                if let Some(r) = pop_valued(&mut rest, "--ref").filter(|r| !r.is_empty()) {
                    refs.push(r);
                }
            }
            let title = tail(&rest).trim().to_owned();
            if title.is_empty() {
                return say.fail(2, DECIDE_USAGE);
            }
            let (mut context, options) = match parse_body(body.unwrap_or(""), q.settings.max_options) {
                Ok(parsed) => parsed,
                Err(why) => return fail(say, 2, &why),
            };
            let Some(asker) = asker.filter(|a| !a.is_empty()).or_else(|| seat.map(str::to_owned)) else {
                return fail(say, 2, "no seat identity in this process — pass --asker <your seat> so the verdict has a return address");
            };
            let source = source.filter(|s| !s.is_empty()).or_else(|| seat.map(str::to_owned));
            // What he already said is read here and shown to the asker. A match never holds the card: it is a pointer that can be
            // wrong, never a grant.
            let mut beside = None;
            if askedbefore::enabled(&asker_is.global) {
                let asked = format!("{title}\n{context}");
                match askedbefore::look(asker_is, &asked, None) {
                    Found::Said { lines, ids } => {
                        beside = Some(format!("fleet decide: what the owner said before that may be on this; if it answers the card, withdraw the card:\n{lines}"));
                        refs.extend(ids.iter().map(|id| format!("owner-words:{id}")));
                        if let Some(why) = &why_not {
                            context = format!("{context}\n\nDifferent from what you said before: {why}").trim().to_owned();
                        }
                    }
                    Found::Nothing | Found::NoRecord => {}
                    Found::NotChecked(why) => beside = Some(format!("fleet decide: the owner's earlier words: not checked ({why}); the card is filed")),
                }
            }
            let card = serde_json::json!({"do": title, "where": answers["where"], "takes": answers["takes"], "if_not": answers["if_not"], "tried": answers["tried"]});
            let judged = fleetd_infra::owner_wait::judge_card(&card);
            if !judged.enters() {
                return refused(say, &fleetd_infra::owner_wait::card_refusal("fleet decide", &card, &judged));
            }
            let view = readback::view(&title, &answers, &context, &options);
            let file = move |q: &mut Queues, read: Read| {
                match read {
                    Read::Remark(what) => return refused(say, &format!("SENT BACK, nothing is filed: {what}")),
                    Read::Unread(why) => {
                        say.err(&format!("fleet decide: the card was not read back ({why}); it is filed all the same, marked {NOT_READ_BACK_KEY}"));
                        answers.insert(NOT_READ_BACK_KEY.to_owned(), serde_json::Value::from(why));
                    }
                    Read::Off | Read::Said(_) => {}
                }
                match q.cards.file_decision(&title, &context, options, &asker, refs, source, &answers) {
                    Err(why) => refused(say, &why),
                    Ok(row) => {
                        if let Some(line) = &beside {
                            say.err(line);
                        }
                        if let Some(note) = fleetd_infra::owner_wait::card_note("fleet decide", &judged) {
                            say.err(&note);
                        }
                        say.out(&format!(
                            "decision {} filed for the owner{}: {} ({}) — verdict will DM {}",
                            s(&row, "id"),
                            whose(&row),
                            s(&row, "title"),
                            labels(&row),
                            s(&row, "asker")
                        ));
                        say_if_unreachable(notifier, &mut say);
                        say
                    }
                }
            };
            *later = Some((Card { view, needs: String::new() }, Box::new(file)));
            Say::default()
        }
        "list" => {
            if let Err(why) = q.cards.book.read() {
                return fail(say, 1, &format!("ledger unavailable; owner decisions UNKNOWN: {why}"));
            }
            let open = rest.iter().any(|w| w == "--open");
            let rows = sorted_rows(q.cards.book.rows.values(), |r| {
                !open || !["delivered", WITHDRAWN, DISMISSED, ANSWERED].contains(&s(r, "status"))
            });
            if rest.iter().any(|w| w == "--json") {
                say.out(&serde_json::to_string_pretty(&rows).unwrap_or_default());
                return say;
            }
            if rows.is_empty() {
                say.out(if open { "no decision cards open" } else { "no decision cards" });
                return say;
            }
            for r in rows {
                print_card(&mut say, r);
            }
            say.err(INBOX_POINTER);
            say
        }
        "show" => {
            let Some(rid) = rest.first() else {
                return say.fail(2, DECIDE_USAGE);
            };
            if let Err(why) = q.cards.book.read() {
                return fail(say, 1, &format!("ledger unavailable: {why}"));
            }
            let Some(r) = q.cards.book.rows.get(rid) else {
                return fail(say, 1, &format!("no such card: {rid}"));
            };
            if rest.iter().any(|w| w == "--json") {
                say.out(&serde_json::to_string_pretty(r).unwrap_or_default());
            } else {
                show(&mut say, r, chat);
            }
            say
        }
        "verdict" => {
            let comment = pop_valued(&mut rest, "--comment").unwrap_or_default();
            if rest.len() < 2 {
                return say.fail(2, DECIDE_USAGE);
            }
            card_done(say, q.cards.decide(&rest[0], &rest[1], &comment, by, None), |say, row| {
                say.out(&format!("card {} decided: {}", s(&row, "id"), py(sub(&row, "verdict").get("label"))));
            })
        }
        "deliver" => {
            let Some(rid) = rest.first() else {
                return say.fail(2, DECIDE_USAGE);
            };
            card_done(say, q.cards.deliver(chat, rid), |say, (row, reused)| {
                if reused {
                    say.out(&crate::verbs::said(
                        &format!("card {rid}"),
                        &format!("delivered to {} (dm {})", s(&row, "asker"), py(row.get("delivered_ref"))),
                    ));
                } else {
                    say.out(&format!("card {rid} delivered to {} (dm {})", s(&row, "asker"), s(&row, "delivered_ref")));
                }
            })
        }
        "comment" => {
            if rest.len() < 2 {
                return say.fail(2, DECIDE_USAGE);
            }
            card_done(say, q.cards.comment(chat, &rest[0], &tail(&rest[1..]), by), |say, (row, problem)| {
                say.out(&format!("card {} comment recorded (card stays {})", rest[0], py(row.get("status"))));
                if let Some(problem) = problem {
                    say.err(&format!("fleet decide: {problem}"));
                }
            })
        }
        "answer" => {
            let mut text = String::new();
            if let Some(cut) = rest.iter().position(|w| w == "--comment") {
                text = rest[cut + 1..].join(" ");
                rest.truncate(cut);
            }
            let rev = match take_rev(&mut rest) {
                Ok(rev) => rev,
                Err(why) => return fail(say, 2, &why),
            };
            if rest.len() < 2 || rest[0].starts_with('-') {
                return say.fail(2, DECIDE_USAGE);
            }
            card_done(say, q.cards.answer(chat, &rest[0], rest[1].trim(), &text, by, rev), |say, (row, problem)| {
                let a = sub(&row, "answer");
                say.out(&format!(
                    "card {} answered by {}: {}{}",
                    s(&row, "id"),
                    py(a.get("by")),
                    py(a.get("label")),
                    if problem.is_none() { " — the owner is told" } else { " — telling the owner failed" }
                ));
                if let Some(problem) = problem {
                    say.err(&format!("fleet decide: {problem}"));
                }
            })
        }
        "revise" => {
            if rest.is_empty() || rest[0].starts_with('-') {
                return say.fail(2, DECIDE_USAGE);
            }
            let rid = rest.remove(0);
            if rest.iter().take_while(|w| *w != "--").any(|w| w == "--for" || w == "--right") {
                return fail(say, 2, "a card keeps the project it was filed for: withdraw it, and file it again with --for PROJECT. Nothing was recorded");
            }
            let rev = match take_rev(&mut rest) {
                Ok(rev) => rev,
                Err(why) => return fail(say, 2, &why),
            };
            // The same flags as `file`, each of them where it stands before the title's words; one that is not named stays as it is.
            let cut = rest.iter().position(|w| w == "--").unwrap_or(rest.len());
            let (mut head, words) = (rest[..cut].to_vec(), rest[cut..].to_vec());
            let mut answers = Map::new();
            for (key, flag) in answer_flags() {
                if !head.contains(&flag) { continue; }
                match pop_valued(&mut head, &flag).map(|said| said.trim().to_owned()).filter(|said| !said.is_empty()) {
                    Some(said) => answers.insert(key.to_owned(), Value::from(said)),
                    None => return fail(say, 2, &format!("{flag} needs its words after it. Nothing was recorded")),
                };
            }
            let rest = [head, words].concat();
            let (context, options) = match parse_body(body.unwrap_or(""), q.settings.max_options) {
                Ok(parsed) => parsed,
                Err(why) => return fail(say, 2, &why),
            };
            card_done(say, q.cards.revise(chat, &rid, &context, options, &tail(&rest), rev, by, None, &answers), move |say, (row, _)| {
                say.out(&format!(
                    "decision {} revised to rev {}: {} ({}){}",
                    s(&row, "id"),
                    py(row.get("rev")),
                    py(row.get("title")),
                    labels(&row),
                    fmt_answering(row.get("answering_comment_ts"))
                ));
                say_if_unreachable(notifier, say);
            })
        }
        "withdraw" => {
            let cut = rest.iter().position(|w| w == "--because");
            let ids: Vec<String> = cut.map(|c| rest[..c].to_vec()).unwrap_or_default();
            let because = cut.map(|c| rest[c + 1..].join(" ").trim().to_owned()).unwrap_or_default();
            if ids.is_empty() || because.is_empty() || ids.iter().any(|i| i.starts_with('-')) {
                return say.fail(2, DECIDE_USAGE);
            }
            let mut seen = Vec::new();
            let mut refused = 0;
            for rid in ids {
                if seen.contains(&rid) {
                    continue;
                }
                seen.push(rid.clone());
                match q.cards.withdraw(chat, &rid, &because, by) {
                    Err(Refused::Same(line)) => return say_line(&line),
                    Err(why) => {
                        refused += 1;
                        say.err(&format!("fleet decide: card {rid} NOT withdrawn: {}", why.text()));
                    }
                    Ok((row, _)) => say.out(&format!("card {rid} withdrawn: {}{}", py(row.get("title")), close_tail(&row))),
                }
            }
            say.code = if refused > 0 { 1 } else { 0 };
            say
        }
        "board-sync" => {
            let n = q.waiting_on_him();
            let (mut owes, mut says) = (0, 0);
            for card in q.cards.book.rows.values() {
                if s(card, "status") != "open" { continue; }
                let (owed, said) = fleetd_infra::owner_wait::owes_tried(&serde_json::Value::Object(card.clone()));
                if owed { owes += 1; if said { says += 1; } }
            }
            say.out(&format!("no board on this version: the owner's queue is the ledger ({n} rows; {owes} open cards owe what was tried without him, {says} say it)"));
            say
        }
        _ => say.fail(2, DECIDE_USAGE),
    }
}

pub(crate) fn card_push_body(row: &Row) -> String {
    let mut lines = vec![py(row.get("title"))];
    if let Some(rev) = card_rev(row).filter(|&r| r > 1) {
        let after = if truthy(row.get("answering_comment_ts")) {
            "after your comment "
        } else {
            ""
        };
        lines.push(format!("revised {after}(rev {rev})"));
    }
    for o in options(row) {
        lines.push(format!("  {}. {}", py(o.get("key")), py(o.get("label"))));
    }
    lines.push(format!(
        "card {} (asked by {}): answer it on the work tab at your computer; a reply to this push records no verdict yet",
        py(row.get("id")),
        py(row.get("asker"))
    ));
    lines.join("\n")
}

pub(super) fn say_if_unreachable(notifier: Option<&dyn OwnerNotifier>, say: &mut Say) {
    let note = notifier.map_or_else(|| Some(NO_PUSH.to_owned()), OwnerNotifier::unreachable_note);
    if let Some(note) = note {
        say.err(&format!("fleet decide: {note}"));
    }
}

/// `--rev N` taken out of the words: None when not named, the refusal when it names no revision.
fn take_rev(rest: &mut Vec<String>) -> Result<Option<i64>, String> {
    if !rest.iter().any(|w| w == "--rev") {
        return Ok(None);
    }
    let raw = pop_valued(rest, "--rev");
    match raw.as_deref().map(|r| (r, r.parse::<i64>())) {
        Some((r, Ok(n))) if n >= 1 && r.bytes().all(|b| b.is_ascii_digit()) => Ok(Some(n)),
        _ => Err(format!(
            "--rev takes the card's revision number (1, 2, ...), not {}",
            raw.as_deref().map_or("None".into(), repr)
        )),
    }
}

fn labels(row: &Row) -> String {
    options(row)
        .iter()
        .map(|o| py(o.get("label")))
        .collect::<Vec<_>>()
        .join("/")
}

fn print_card(say: &mut Say, r: &Row) {
    let v = sub(r, "verdict");
    let rev = card_rev(r);
    let mut extra = String::new();
    if rev != Some(1) {
        extra.push_str(&format!(
            "  [rev {}{}]",
            rev.map_or("UNREADABLE".into(), |n| n.to_string()),
            if truthy(r.get("answering_comment_ts")) {
                ", after the owner's comment"
            } else {
                ""
            }
        ));
    }
    if !v.is_empty() {
        extra.push_str(&format!(" -> {}", py(or(v.get("label"), v.get("choice")))));
    }
    let a = sub(r, "answer");
    if !a.is_empty() {
        extra.push_str(&format!(
            " -> {} (answered by {})",
            py(or(a.get("label"), a.get("choice"))),
            py(or(a.get("by"), Some(&json!("its seat"))))
        ));
    }
    if s(r, "status") == "open" && !pushed(r) && !filed_by_owner(r) {
        extra.push_str(&format!(
            "  [NOT PUSHED to the owner{}]",
            if claimed(r) { ": claimed, sending" } else { "" }
        ));
    }
    let who = if filed_by_owner(r) {
        format!("to: {}", py(r.get("to")))
    } else {
        format!("asker: {}{}", py(r.get("asker")), whose(r))
    };
    say.out(&format!(
        "{}  {:<9}  {}  {}{extra}  ({who})",
        py(r.get("id")),
        py(r.get("status")),
        py(r.get("ts")),
        py(r.get("title"))
    ));
}

/// Whose card it is beside the owner's: ", for PROJECT (right: kept)", or nothing.
fn whose(row: &Row) -> String {
    match s(row, FOR) { "" => String::new(), project => format!(", for {project} (right: {})", s(row, RIGHT)) }
}

fn indented(v: Option<&Value>, pad: &str) -> String {
    let text = if truthy(v) { py(v) } else { String::new() };
    format!("{pad}{}", text.replace('\n', &format!("\n{pad}")))
}

fn fmt_grant(g: &Row) -> String {
    let base = format!(
        "{} {} {}{}",
        py(g.get("kind")),
        py(g.get("action")),
        py(g.get("key")),
        g.get("value").map_or(String::new(), |v| format!(" {}", pyrepr(Some(v))))
    );
    match (g.get("op").and_then(Value::as_str), g.get("word").and_then(Value::as_str)) {
        (Some(op), Some(word)) => format!("{base} ({op} {})", pyrepr(Some(&Value::String(word.to_owned())))),
        _ => base,
    }
}

fn fmt_option(o: &Row, pad: &str, with_grant: bool) -> String {
    let grant = match o.get("authorize") {
        Some(Value::Object(g)) if with_grant => format!(" :: authorize {}", fmt_grant(g)),
        _ => String::new(),
    };
    let rec = if truthy(o.get("recommended")) { " (recommended)" } else { "" };
    format!("{pad}[{}] {}{rec} :: {}{grant}", py(o.get("key")), py(o.get("label")), py(o.get("consequence")))
}

fn fmt_answering(v: Option<&Value>) -> String {
    if truthy(v) { format!(" — answering the owner's comment of {}", py(v)) } else { String::new() }
}

fn fmt_comment(row: &Row) -> String {
    if truthy(row.get("comment")) { format!(" — {}", py(row.get("comment"))) } else { String::new() }
}

fn show(say: &mut Say, r: &Row, chat: &dyn Chat) {
    print_card(say, r);
    say.out(&indented(r.get("context"), "  "));
    for o in options(r) {
        say.out(&fmt_option(&o, "  ", true));
    }
    for c in objects(r, "comments") {
        let on = if truthy(c.get("rev")) { format!(", on rev {}", py(c.get("rev"))) } else { String::new() };
        say.out(&format!("  comment {} ({}{on}): {}", py(c.get("ts")), py(c.get("by")), py(c.get("text"))));
    }
    for m in objects(r, "custody") {
        say.out(&format!(
            "  asker moved {}: {} -> {} (goal {})",
            py(m.get("ts")),
            py(m.get("from")),
            py(m.get("to")),
            py(m.get("goal"))
        ));
    }
    for p in objects(r, "revisions") {
        say.out(&format!(
            "  was rev {} ({}){}: {}",
            py(p.get("rev")),
            py(p.get("ts")),
            fmt_answering(p.get("answering_comment_ts")),
            py(p.get("title"))
        ));
        say.out(&indented(p.get("context"), "    "));
        for o in options(&p) {
            say.out(&fmt_option(&o, "    ", false));
        }
    }
    for (key, word) in [(WITHDRAWN, "withdrawn"), (DISMISSED, "dismissed")] {
        if let Some(Value::Object(w)) = r.get(key) {
            say.out(&format!(
                "  {word} {} ({}, on rev {}): {}",
                py(w.get("ts")),
                py(w.get("by")),
                py(w.get("rev")),
                py(w.get("because"))
            ));
        }
    }
    let a = sub(r, "answer");
    if !a.is_empty() {
        say.out(&format!(
            "  answer {} ({}, on rev {}): {}{}",
            py(a.get("ts")),
            py(a.get("by")),
            py(a.get("rev")),
            py(a.get("label")),
            fmt_comment(&a)
        ));
    }
    let v = sub(r, "verdict");
    if !v.is_empty() {
        let p = sub(&v, "person");
        let who = if p.is_empty() { py(v.get("by")) } else { format!("{}, {} of {} on {}, id {}", s(&p, "name"), s(&p, "role"), s(&v, "project"), s(&v, "home"), s(&p, "id")) };
        say.out(&format!("  verdict {} ({who}): {}{}", py(v.get("ts")), py(v.get("label")), fmt_comment(&v)));
        if let Some(Value::Object(g)) = v.get("authorize") {
            say.out(&format!("  authorized: {}", fmt_grant(g)));
            if truthy(v.get("set")) { say.out(&format!("  set at his press: {}", py(v.get("set")))); }
        }
    }
    if s(r, "status") == "delivered" {
        let (asker, dm) = (py(r.get("asker")), py(r.get("delivered_ref")));
        match chat.dm_present(&asker, &dm) {
            Some(true) => {}
            Some(false) => say.out(&format!("  WARNING: delivered evidence GONE — dm {dm} is no longer in {asker}'s lane; `fleet decide deliver {}` re-sends from the ledger", py(r.get("id")))),
            None => say.out(&format!("  delivered evidence UNKNOWN: whether dm {dm} is still in {asker}'s lane cannot be read ({})", NO_CHAT)),
        }
    }
    if let Some(Value::Array(refs)) = r.get("refs").filter(|&v| truthy(Some(v))) {
        say.out(&format!("  refs: {}", refs.iter().map(|x| py(Some(x))).collect::<Vec<_>>().join(" ")));
    }
    if r.contains_key("cited_by") {
        let cited: Vec<String> = match r.get("cited_by") {
            Some(Value::Array(c)) => c.iter().map(|x| py(Some(x))).collect(),
            _ => Vec::new(),
        };
        say.out(&format!(
            "  cited by: {}{}{}",
            if cited.is_empty() { "nothing".to_owned() } else { cited.join(" ") },
            if truthy(r.get("update_due")) { format!(" — update by {}", py(r.get("update_due"))) } else { String::new() },
            if truthy(r.get("cited_scan")) { format!(" ({})", py(r.get("cited_scan"))) } else { String::new() }
        ));
    }
}
