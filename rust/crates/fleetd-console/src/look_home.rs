
use crate::render::esc;
use std::fmt::Write as _;

/// The page's answer in one line: `lead` stands out, `rest` (escaped by its caller) says what is behind it.
pub(crate) fn headline(id: &str, lead: &str, rest: &str, warn: bool) -> String {
    let tone = if warn { " warn" } else { "" };
    format!("<p class=\"headline{tone}\" id=\"{}\"><b>{}</b> {rest}</p>", esc(id), esc(lead))
}

/// What is wrong, at most `shown` of it (each escaped by its caller), then how many more there are.
pub(crate) fn reasons(all: &[String], shown: usize) -> String {
    let mut out = String::from("<ul class=\"reasons\">");
    for one in all.iter().take(shown) {
        let _ = write!(out, "<li>{one}</li>");
    }
    if all.len() > shown {
        let _ = write!(out, "<li>and {} more</li>", all.len() - shown);
    }
    out + "</ul>"
}

/// The first screen's tiles, three across on a desktop and two on a phone.
pub(crate) fn status_tiles(tiles: &str) -> String {
    format!("<div class=\"tiles status\">{tiles}</div>")
}

/// The first `max` characters of a line, with an ellipsis when it was longer.
pub(crate) fn clipped(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", line[..at].trim_end()),
        None => line.to_owned(),
    }
}
