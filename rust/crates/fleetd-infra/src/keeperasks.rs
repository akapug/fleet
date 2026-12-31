
/// One ask offered to the keeper lookup, trimmed of the punctuation a check-in wraps it in; skipped
/// when empty, an URL, or already asked.
pub fn push_ask(asks: &mut Vec<String>, ask: &str) {
    let ask = ask.trim().trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '"' | '\'' | '`'));
    if ask.len() > 2 && !ask.contains("://") && !asks.iter().any(|a| a == ask) {
        asks.push(ask.to_owned());
    }
}