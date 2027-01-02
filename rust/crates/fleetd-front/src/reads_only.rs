
use fleetd_infra::duty::{words, WORDS_OP};
use serde_json::{Map, Value};

/// The ops that read, whatever their fields say.
const OPS: &[&str] = &["chat.read", "chat.rooms", "chat.search", "seats.list", "session.whoami", "task.health", "task.list", "task.show", "team.read"];
/// Of `cli.run`, without the product's name, and how many words may follow: `seat mood NAME` reads, `seat mood set WORD` writes.
const WORDS: &[(&str, usize)] = &[
    ("capacity board", 0), ("land where", 8), ("projects", 0), ("projects list", 1), ("projects say", 1), ("q lands", 0), ("q main", 0), ("q stack", 0),
    ("release follow status", 0), ("release proofs", 0), ("seat board", 0), ("seat helpers", 1), ("seat list", 0), ("seat mood", 1), ("seat who", 1), ("team", 1),
];
/// The options that choose what is read, and of these the ones whose next word is their value.
const OPTIONS: &[&str] = &["--all", "--all-projects", "--full", "--help", "--json", "--open", "--places", "--running"];
const WITH_VALUE: &[&str] = &["--hours", "--last", "--limit", "--project", "--seat", "--since"];

pub(crate) fn may_ask(op: &str, request: &Map<String, Value>) -> bool {
    let args = || request.get("args").and_then(Value::as_array).into_iter().flatten().map_while(Value::as_str);
    match op {
        WORDS_OP => words(request).is_some_and(|words| reads(&words)),
        "owner.run" => request.get("verb").and_then(Value::as_str) == Some("fleet decide") && args().next() == Some("list"),
        // What the client sends for `fleet store search`.
        "store.command" => args().next() == Some("resolve"),
        op => OPS.contains(&op),
    }
}

fn reads(words: &[String]) -> bool {
    let begins = |phrase: &str| phrase.split(' ').eq(words.iter().map(String::as_str).take(phrase.split(' ').count()));
    let Some((phrase, most)) = WORDS.iter().filter(|(phrase, _)| begins(phrase)).max_by_key(|(phrase, _)| phrase.len()) else { return false };
    let (mut rest, mut more) = (words[phrase.split(' ').count()..].iter(), 0);
    while let Some(word) = rest.next() {
        let (name, value) = word.split_once('=').map_or((word.as_str(), None), |(name, value)| (name, Some(value)));
        if !word.starts_with('-') {
            // `seat mood`, `team` and their like write with these, wherever an option pushed the word to.
            if matches!(word.as_str(), "set" | "kudos") { return false; }
            more += 1;
        } else if WITH_VALUE.contains(&name) {
            if value.is_none() { rest.next(); }
        } else if !OPTIONS.contains(&name) {
            return false;
        }
    }
    more <= *most
}
