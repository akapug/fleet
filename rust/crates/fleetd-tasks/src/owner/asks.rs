
use super::{
    new_id, now_ts, pop_valued, py, s, say_line, sorted_rows, tail, truthy, Halt, Queues,
    ASKS_USAGE, INBOX_POINTER,
};
use crate::ledger::Row;
use crate::verbs::Say;
use serde_json::{json, Value};

const HOLD_KINDS: [&str; 2] = ["owner-input", "usage-reset"];
const PLAIN: [(&str, &str); 3] = [("--do", "do"), ("--where", "where"), ("--takes", "takes")];
const PROSE_LEAD: [&str; 50] = [
    "a", "an", "the", "this", "that", "these", "those", "your", "our", "its", "his", "her",
    "their", "of", "in", "on", "for", "to", "with", "about", "which", "what", "whose", "some",
    "any", "no", "every", "each", "do", "does", "did", "is", "are", "was", "were", "be", "been",
    "being", "can", "could", "will", "would", "shall", "should", "may", "might", "must", "has",
    "have", "had",
];
const PUNCT: &[char] = &['\'', '"', '`', '.', ',', ';', ':', '(', ')', '[', ']', '<', '>'];

pub(crate) fn command(
    q: &mut Queues,
    args: &[String],
    seat: Option<&str>,
    body: Option<&str>,
) -> Say {
    let mut say = Say::default();
    let Some((verb, rest)) = args.split_first() else {
        return say.fail(2, ASKS_USAGE);
    };
    let mut rest = rest.to_vec();
    match verb.as_str() {
        "add" => {
            let source = pop_valued(&mut rest, "--source");
            let needs = pop_valued(&mut rest, "--needs");
            let plain = PLAIN.map(|(flag, field)| (field, pop_valued(&mut rest, flag).map(|v| v.trim().to_owned()).unwrap_or_default()));
            if plain.iter().any(|(_, v)| !v.is_empty()) && plain.iter().any(|(_, v)| v.is_empty()) {
                return say.fail(2, "fleet asks: --do, --where and --takes go together: the one thing to do, where, and how long it takes.");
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
            if runs_a_command(&needs, &q.settings.needs_command_words, &q.settings.needs_command_verbs) {
                return say.fail(2, "fleet asks: REFUSED — the owner does not run commands; an agent with the right path does it (a stuck shared checkout is task/5977), or ask the owner for a DECISION in words. This ledger keeps decisions, credentials, money and hardware.");
            }
            let source = source.filter(|s| !s.is_empty()).or_else(|| seat.map(str::to_owned));
            match add(q, &text, source, &needs, hold.as_deref(), &plain) {
                Ok(row) => {
                    say.out(&format!("ask {} open: {}", s(&row, "id"), s(&row, "ask")));
                    if plain[0].1.is_empty() {
                        say.err("the owner's page folds this ask away: file it with --do \"<the one thing to do>\" --where \"<place>\" --takes \"<how long>\" and it is drawn as a card");
                    }
                }
                Err(Add::Unwritable) => {
                    return say.fail(1, &format!("fleet asks: ledger unwritable ({}) — ask NOT recorded", q.asks.path()));
                }
                Err(Add::Refused(why)) => return say.fail(2, &format!("fleet asks: REFUSED — {why}")),
            }
            say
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
                Ok(_) if verb == "done" => {
                    say.out(&format!("ask {rid} done ({reference}) — still OPEN until the owner hears it: fleet asks report {rid} <chat-post-id>"));
                    say
                }
                Ok(_) => {
                    say.out(&format!("ask {rid} reported — closed (post {reference})"));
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

enum Add {
    Unwritable,
    Refused(String),
}

fn add(
    q: &mut Queues,
    ask: &str,
    source: Option<String>,
    needs: &str,
    hold: Option<&str>,
    plain: &[(&str, String)],
) -> Result<Row, Add> {
    let ask = ask.trim();
    if ask.is_empty() {
        return Err(Add::Refused("an ask needs words".into()));
    }
    let Some(hold) = hold.filter(|h| HOLD_KINDS.contains(h)) else {
        return Err(Add::Refused(format!(
            "hold kind must be one of: {}",
            HOLD_KINDS.join(", ")
        )));
    };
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
    for (field, words) in plain.iter().filter(|(_, words)| !words.is_empty()) {
        row.insert((*field).into(), Value::from(words.as_str()));
    }
    if !q.asks.append_locked(&row) {
        return Err(Add::Unwritable);
    }
    Ok(row)
}

fn update(q: &mut Queues, rid: &str, status: &str, field: &str, value: &str) -> Result<Row, Halt> {
    let path = q.asks.path();
    let unwritable = || Halt::No(format!("ledger unwritable ({path}) — update NOT recorded"));
    let Some(_held) = q.asks.lock() else {
        return Err(unwritable());
    };
    q.asks.read().map_err(|why| format!("owner-ask ledger unavailable: {why}"))?;
    let Some(r) = q.asks.rows.get(rid).cloned() else {
        return Err(Halt::No(format!("no such ask: {rid} (fleet asks list)")));
    };
    if s(&r, "status") == status && s(&r, field) == value && r.get(field).is_some_and(Value::is_string) {
        return Err(super::same(&format!("ask {rid}"), status));
    }
    if s(&r, "status") == "reported" {
        return Err(Halt::No(format!("ask {rid} already reported (closed) — add a new ask")));
    }
    let mut row = r;
    row.insert(field.into(), Value::from(value));
    row.insert("status".into(), Value::from(status));
    row.insert("last_updated".into(), Value::from(now_ts()));
    if !q.asks.append(&row) {
        return Err(unwritable());
    }
    Ok(row)
}

fn runs_a_command(needs: &str, command_words: &[String], command_verbs: &[String]) -> bool {
    if run_mark(needs) || code_span(needs) {
        return true;
    }
    let words: Vec<&str> = needs.split_whitespace().collect();
    let bare = |w: &str| w.trim_matches(PUNCT).to_lowercase();
    for (i, w) in words.iter().enumerate() {
        let word = bare(w);
        if (word == "fleet" || command_words.contains(&word))
            && (i == 0 || !PROSE_LEAD.contains(&bare(words[i - 1]).as_str()))
        {
            return true;
        }
    }
    words.iter().any(|w| pathish(w)) && words.iter().any(|w| command_verbs.iter().any(|v| *v == bare(w)))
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

    fn cmd(needs: &str) -> bool {
        let words: Vec<String> = ["git", "ssh"].iter().map(|w| w.to_string()).collect();
        let verbs: Vec<String> = ["restart", "push"].iter().map(|w| w.to_string()).collect();
        runs_a_command(needs, &words, &verbs)
    }

    #[test]
    fn a_needs_that_reads_as_a_command_is_one_and_prose_is_not() {
        assert!(cmd("git push"));
        assert!(cmd("ok !go"));
        assert!(!cmd("wow! nice"), "a bang a word runs into is no run mark");
        assert!(cmd("x `y` z"));
        assert!(!cmd("x ` ` z"), "an empty span is none");
        assert!(cmd("restart /etc/x"));
        assert!(!cmd("the git credentials"));
        assert!(cmd("Fleet: decide"), "fleet is always a command word");
        assert!(!cmd("a path a/b"), "a path with no command verb");
    }
}
