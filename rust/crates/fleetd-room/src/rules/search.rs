//! Which rows say the words somebody looks for.

use super::*;

/// The words looked for, in small letters. One letter would find every row.
pub(super) fn words(query: &str) -> Got<Vec<String>> {
    let long = query.trim().chars().count() >= 2 && query.len() <= WORD_MAX;
    check(long, "words are at least 2 letters, and at most 200 bytes")?;
    Ok(query.split_whitespace().map(str::to_lowercase).collect())
}

/// Whether somebody said all of `words` in this row, by what stands there now. A message under its new words is found once,
/// not its edits.
pub(super) fn says(rules: &Rules, row: &Entry, words: &[String]) -> bool {
    let look = rules.snap.looks.get(&row.n);
    let now = look
        .and_then(|look| look.body.as_ref())
        .or(row.said.body.as_ref());
    matches!(
        row.said.kind,
        Kind::Message | Kind::Card | Kind::Answer | Kind::Work
    ) && look.is_none_or(|look| look.deleted_by.is_none())
        && now.is_some_and(|now| {
            let now = now.to_lowercase();
            words.iter().all(|word| now.contains(word.as_str()))
        })
}
