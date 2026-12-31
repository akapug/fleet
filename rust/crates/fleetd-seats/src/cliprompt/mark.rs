
use super::{asked_at, asking, asks, menu_over, menu_rows, option_number, radio_row, selected, shown, unboxed, window, Prompt, KEY};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenMark {
    pub mark: String,
    /// The window stands at a plain input box: a line of words goes there whatever mark it was written under.
    pub plain_box: bool,
}

/// The rows of a screen nothing here knows that its mark is made of, so that it does not turn on how many rows were read.
const UNKNOWN_ROWS: usize = 30;
/// The rows over a list the table does not know that name it.
const HEADING_ROWS: usize = 8;

/// The mark of `screen`, a pane's last rows (60 of them, or its whole screen). The questions are the shipped
/// [`KEY`] rows, so whoever shows a screen and whoever presses on it make one mark of it.
pub fn screen_mark(screen: &str) -> ScreenMark {
    let prompts = shipped();
    let seen = window(screen);
    let made = |parts: &[&str], plain_box| ScreenMark { mark: fleetd_infra::crypto::sha256_hex(parts.join("\u{0}").as_bytes())[..24].to_owned(), plain_box };
    if let Some(prompt) = asking(screen, &prompts) {
        let under = asked_at(&seen, prompt).map_or(0..seen.len(), |end| menu_rows(&seen, prompt, end));
        return made(&["question", &prompt.text, &asks(screen, prompt), &listed(&seen, under)], false);
    }
    // A numbered list the table does not know, with no input box drawn under it.
    if let Some(options) = menu_over(&seen, seen.len()) {
        let (first, last) = (options[0], options[options.len() - 1]);
        if !crate::host::shows_input_box(&seen[last + 1..].join("\n")) {
            // The paragraph over it: what scrolls above a blank row or a rule is not the list's.
            let heading = seen[..first].iter().rev().map(|row| shown(row)).skip_while(|row| row.is_empty()).take_while(|row| !row.is_empty()).take(HEADING_ROWS).collect::<Vec<_>>().join("\n");
            return made(&["list", &heading, &listed(&seen, first..last + 1)], false);
        }
    }
    if let Some(held) = crate::host::box_words(screen) {
        return made(&["box", held.trim()], true);
    }
    let rows: Vec<&str> = seen.iter().map(|row| row.trim_end()).filter(|row| !row.is_empty()).collect();
    if rows.iter().any(|row| selected(row)) {
        return made(&["list", &listed(&seen, 0..seen.len())], false);
    }
    made(&["other", &rows[rows.len().saturating_sub(UNKNOWN_ROWS)..].join("\n")], false)
}

fn shipped() -> Vec<Prompt> {
    let rows = crate::duty::shipped_defaults().get(KEY).and_then(serde_json::Value::as_array);
    super::with_pages(rows.into_iter().flatten().filter_map(serde_json::Value::as_str).filter_map(Prompt::parse).collect())
}

/// The options among `under` and where the cursor is: the numbered and radio rows, and the unbroken run of rows the cursor
/// stands in (a menu with no numbers).
fn listed(seen: &[String], under: std::ops::Range<usize>) -> String {
    let blank = |at: usize| shown(&seen[at]).is_empty();
    let mut rows: std::collections::BTreeSet<usize> = under.clone().filter(|&at| option_number(&seen[at]).is_some() || radio_row(unboxed(&seen[at])).is_some()).collect();
    if rows.is_empty() {
        for cursor in under.clone().filter(|&at| selected(&seen[at])) {
            rows.extend((under.start..=cursor).rev().take_while(|&at| !blank(at)));
            rows.extend((cursor..under.end).take_while(|&at| !blank(at)));
        }
    }
    rows.into_iter().map(|at| format!("{}{}", if selected(&seen[at]) { "> " } else { "  " }, shown(&seen[at]))).collect::<Vec<_>>().join("\n")
}
