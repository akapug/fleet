//! A row is `QUESTION` (named, never answered), `QUESTION => KEYS` or `QUESTION => option: TEXT`. KEYS are words,
//! each a `fleet seat key` name (crate::host::keys, `enter`, never a byte) or printable text typed as written, so
//! Devin's row is `... => 3 enter`. An option is answered by name ([`answer`]): the cursor is walked to the option
//! whose words start with TEXT, the screen read after each arrow key, and Enter pressed only on a screen that shows
//! the cursor there; a bare Enter takes whatever a release draws first (Claude Code 2.1.347 draws "No, exit" first
//! on its folder-trust page). The question matches a line of the pane's bottom screen window (wrapped over up to
//! [`WRAPS`] rows, a word broken at a narrow pane's edge too: [`wrapped`]) that STARTS with it, so a seat quoting
//! the question mid-sentence is not read blocked. An empty list turns both off (the rollback). A start whose new
//! pane asks a question no row answers says which one and what ends it ([`waits`]), and a seat at a trust page
//! reads Cut off ([`trust_page`]): its answer is a person's, never a typed default.


//! CLAUDE CODE'S OWN MENUS: its multiple-choice question and its permission prompt have no heading a row could name, so a pane at one read "shows no prompt" after ten minutes and a typed line's Enter took an option.

use crate::host::Settings;
use serde_json::{Map, Value};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The table setting.
pub const KEY: &str = "seats.blocking_prompts";

mod mark;
pub use mark::{screen_mark, ScreenMark};
/// How long a start watches its new pane for a question it answers (120 s).
pub const WATCH_DEFAULT_S: f64 = 120.0;
/// The bottom screen window a question is looked for in (non-blank lines).
const WINDOW: usize = 30;
/// The most non-blank rows one question or option is read across: a narrow pane wraps it (Claude Code 2.1.355's exit
/// dialog at 13 columns draws "Move to background and exit" over six rows).
const WRAPS: usize = 12;
/// The refusal code of a send that met a question ([`asking`]): nothing was typed, so what it carried is still owed. A page
/// in [`NO_KEY_PAGES`] is refused under this same code, because a no-key page's refusal must read [`ASKING`] in the
/// hold/unsent readers, which match the code and nothing else.
pub const ASKING: &str = "cli_prompt";
pub const NO_KEY_PHRASE: &str = "no key is ever pressed on this page";
/// The head of an answer that names its option.
const OPTION: &str = "option:";
/// A menu's keys: its cursor one row down, one row up, and Enter on the row it is on.
pub(crate) const DOWN: &str = "\x1b[B";
pub(crate) const UP: &str = "\x1b[A";
pub(crate) const ENTER: &str = "\r";

/// The last lines Devin draws under a helper's page: one that has finished, one still running, and the list of helpers. Each is
/// the whole last line. They ship in the code, as a hub that wrote its own table would not get a new row.
pub const HELPER_PAGES: [&str; 3] = ["esc back", "f foreground \u{b7} x cancel \u{b7} esc back", HELPER_LIST];
/// The list of helpers, where Esc on a finished helper's page lands (on a running one's it lands in the chat).
pub const HELPER_LIST: &str = "\u{2191}\u{2193} select \u{b7} \u{21b5} view \u{b7} esc close \u{b7} \u{2190}\u{2192} switch tab";
/// The most pages one walk back leaves, one Esc each: a helper's, then the list.
const PAGES_BACK: usize = 2;

/// Pages whose first option buys credits: NAMED ONLY, never answered by any key (`esc`, `enter`, arrows, or typed text), even if a custom `seats.blocking_prompts` table omits or overrides them.
pub const NO_KEY_PAGES: [&str; 3] = [
    "Antigravity CLI  quota limit reached",
    "Antigravity CLI quota limit reached",
    "Purchase top-up credits in your browser",
];

/// A VENDOR CLI'S OWN SIGN-IN PAGE: the heading its window draws when that CLI has no login, and what a person does IN THE SEAT'S WINDOW to give it one.
pub const SIGNIN_PAGES: &[(&str, &str, &str)] = &[
    ("codex", "Choose how you want to use Codex", "In its window choose 2, Device Code."),
    ("agy", "Select login method", "Choose 1, open the link on your other computer, paste the code back."),
    ("devin", "How would you like to log in", "In its window choose 2, Paste a token manually."),
];

/// The program word a seat record names: its own `cli`, else the CLI its program row runs. None for a seat of no program.
pub fn cli_of(record: &Map<String, Value>) -> Option<&str> {
    record.get("cli").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .or_else(|| crate::recipe::program_row(record).and_then(|row| row.cli))
}

/// The one window command a seat is reached by, as its pane host is: tmux's own for a tmux seat (the pane host docs' own
/// line, `tmux attach -t seat-NAME`), and plain words for a host with no such command. `host` and `seat` are read apart
/// from the record, whose `seat` field the add has not written yet.
pub fn window_word(host: Option<&str>, seat: &str) -> String {
    match host.filter(|h| *h == "tmux") {
        Some(_) => format!("tmux attach -t seat-{seat}"),
        None => "its window".to_owned(),
    }
}

/// The one sentence that says a seat is signed out and what to do about it, written by every reader that sees it
/// ([`blocked`] for the seat list and the turn reader, [`waits`] for a start): it begins with [`crate::state::NOT_SIGNED_IN`],
/// the head [`crate::state::shown_with_reason`] reads to say `Not signed in` in place of the seat's other word.
pub fn not_signed_in(cli: &str, way: &str, host: Option<&str>, seat: &str) -> String {
    format!("{}: {} stands at its own sign-in page, so nothing it is given reaches a model. {} Sign it in there: `{}`",
        crate::state::NOT_SIGNED_IN, cli, way, window_word(host, seat))
}

/// Whether `screen` shows `cli`'s own sign-in page, and the words that say it with what to do: None for a seat whose record
/// names no program of [`SIGNIN_PAGES`], and for any other screen. The heading is read off the page the pane ends in, as
/// [`asking`] reads a question off it, never off the scrollback above it, so a hub that wrote its own
/// `seats.blocking_prompts` table still has its signed-out seats read.
pub fn signed_out(screen: &str, cli: Option<&str>, host: Option<&str>, seat: &str) -> Option<String> {
    let (cli, heading, way) = SIGNIN_PAGES.iter().find(|(word, _, _)| Some(*word) == cli)?;
    let heading = heading.to_lowercase();
    let seen = window(screen);
    let hit = seen.iter().position(|line| words(line).starts_with(&heading))?;
    if crate::host::shows_input_box(&seen[hit + 1..].join("\n")) {
        return None;
    }
    Some(not_signed_in(cli, way, host, seat))
}

/// The menus Claude Code ends with a line of its own, as rows of the table: its multiple-choice question ("Enter to
/// select · ↑/↓ to navigate · Esc to cancel", its keys varying in the middle) and its permission prompt ("Esc to
/// cancel · Tab to amend", more after it). Claude Code 2.1.358 ends every question with "↑/↓ to navigate ·... · esc
/// to cancel" instead, its input box's rule drawn right under it: the first of these two all the same. They ship in
/// the code, as [`HELPER_PAGES`] do. Fleet answers none by its foot; a person may, in the pane or from the console
/// ([`choices`]). The one No it says by itself is [`permission`]'s.
pub const MENU_FEET: [&str; 2] = ["Enter to select, Esc to cancel", "Esc to cancel, Tab to amend"];

/// How a row's question is answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// These bytes, as sent.
    Keys(String),
    /// Enter on the option whose words start with this text ([`choose`]).
    Option(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// The question as its CLI draws it.
    pub text: String,
    /// None: named only (or a row whose KEYS hold a control byte, or whose option is empty: never typed).
    pub answer: Option<Answer>,
    /// The answer as the row spells it, for the words a reader and a log say.
    pub spelled: String,
}

impl Prompt {
    /// One row of the table; None for a row with no question.
    pub fn parse(row: &str) -> Option<Prompt> {
        let (text, answer) = match row.rsplit_once("=>") {
            Some((text, keys)) => (text, Some(keys)),
            None => (row, None),
        };
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let spelled = answer.map(|k| k.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
        let answer = match spelled.strip_prefix(OPTION) {
            Some(option) => Some(option.trim()).filter(|o| !o.is_empty()).map(|o| Answer::Option(o.to_owned())),
            None => keys(&spelled).map(Answer::Keys),
        };
        Some(Prompt { text: text.to_owned(), answer, spelled })
    }

    /// Whether this row is one of [`HELPER_PAGES`], no question: only Esc belongs there.
    pub fn helper_page(&self) -> bool {
        HELPER_PAGES.contains(&self.text.as_str())
    }

    /// Whether this row is one of [`NO_KEY_PAGES`]: a page whose first line buys credits, where no key is ever pressed.
    pub fn no_key_page(&self) -> bool {
        NO_KEY_PAGES.contains(&self.text.as_str())
    }

    /// Whether this row is one of [`MENU_FEET`].
    fn menu_foot(&self) -> bool {
        MENU_FEET.contains(&self.text.as_str())
    }
}

/// Built-in named-only rows for [`NO_KEY_PAGES`], used by [`Typing::over`] even when `seats.blocking_prompts` is empty.
pub fn no_key_prompts() -> Vec<Prompt> {
    NO_KEY_PAGES
        .iter()
        .map(|text| Prompt { text: (*text).to_owned(), answer: None, spelled: String::new() })
        .collect()
}

/// Whether `screen` stands on one of [`NO_KEY_PAGES`], where no key is ever pressed (its first line buys credits).
pub fn no_key_page(screen: &str) -> Option<&'static str> {
    let rows = no_key_prompts();
    let hit = asking(screen, &rows)?;
    NO_KEY_PAGES.into_iter().find(|p| *p == hit.text)
}

/// `rows` with [`HELPER_PAGES`] and [`NO_KEY_PAGES`] ahead of them: a page is truer than a question higher up in the chat
/// it covers, and [`NO_KEY_PAGES`] always stay named-only even if a custom table tries to attach an answer; [`MENU_FEET`]
/// come after them, so a menu a row names keeps that row's answer. An empty table stays empty (the rollback).
fn with_pages(rows: Vec<Prompt>) -> Vec<Prompt> {
    if rows.is_empty() {
        return rows;
    }
    let page = |text: &&str| Prompt { text: (*text).to_owned(), answer: Some(Answer::Keys(crate::relaunchstop::ESCAPE.to_owned())), spelled: "esc".to_owned() };
    let named = |text: &&str| Prompt { text: (*text).to_owned(), answer: None, spelled: String::new() };
    NO_KEY_PAGES.iter().map(named).chain(HELPER_PAGES.iter().map(page)).chain(rows).chain(MENU_FEET.iter().map(named)).collect()
}

/// KEYS' bytes: a `fleet seat key` name's bytes, else the word as typed; None when empty or a word holds a control byte.
fn keys(spelled: &str) -> Option<String> {
    let mut out = String::new();
    for word in spelled.split_whitespace() {
        match crate::host::keys::key_bytes(word) {
            Some(bytes) => out.push_str(std::str::from_utf8(bytes).ok()?),
            None if word.chars().any(char::is_control) => return None,
            None => out.push_str(word),
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The table `settings` names. Unset, unreadable or empty: no rows (nothing is read blocked, nothing answered).
pub fn table(settings: &dyn Settings) -> Vec<Prompt> {
    with_pages(settings.words(KEY).unwrap_or_default().iter().filter_map(|row| Prompt::parse(row)).collect())
}

/// The table a typed send is guarded by: [`table`], and the shipped rows when the setting does not read, since a settings
/// file that does not decode must not let a line into a question.
pub fn guarding(settings: &dyn Settings) -> Vec<Prompt> {
    if settings.words(KEY).is_ok() {
        return table(settings);
    }
    let shipped = crate::duty::shipped_defaults().get(KEY).and_then(serde_json::Value::as_array);
    with_pages(shipped.into_iter().flatten().filter_map(serde_json::Value::as_str).filter_map(Prompt::parse).collect())
}

/// `line` without what a CLI draws before its words: padding, box-drawing strokes and block elements
/// (U+2500–U+259F), arrows (U+2190–U+21FF) and the selector/bullet glyphs dialogs lead rows with (❭ ❯ › » · • ◆ >).
/// Claude Code 2.1.346 draws its dialogs inside a bordered panel, so a question the pane shows reads at a line's
/// start only after the drawing is stripped. Quotes and punctuation are NOT stripped: a pasted or quoted rendering
/// still does not read as the prompt.
fn undecorated(line: &str) -> &str {
    let drawing = |c: char| {
        c.is_whitespace()
            || ('\u{2500}'..='\u{259f}').contains(&c)
            || ('\u{2190}'..='\u{21ff}').contains(&c)
            || matches!(c, '\u{276d}' | '\u{276f}' | '\u{203a}' | '\u{00bb}' | '\u{00b7}' | '\u{2022}' | '\u{25c6}' | '>')
    };
    let mut out = line.trim_start_matches(drawing);
    // A NUMBERED RADIO ROW's chrome is decoration too: Grok Build draws its permission rows right of a bar as ` ┃ 2
    // (●) Yes, proceed` — the number, then the radio mark in parens (● on the highlighted row, ○ off it), then the
    // label — so a row naming the label never matched while the number and the mark led the line. The strip fires only
    // on the whole `N (glyph)` form (`N` a digit or grok's typed-answer `z`), which prose does not lead with; a bare
    // numbered list (`1. text`) keeps its number, since lists are common output.
    while let Some(rest) = radio_row(out) {
        out = rest.trim_start_matches(drawing);
    }
    out
}

/// `line` without a leading numbered radio row's chrome (`2 (●) `, `z (○) `), or None when it does not lead with one:
/// one digit or `z`, whitespace, `(`, one radio glyph (● ○ ◯ or a blank), `)`, whitespace. Anything else is untouched,
/// so a numbered list item or a quoted rendering of the row in prose is not stripped.
fn radio_row(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let label = *bytes.first()?;
    if !(label.is_ascii_digit() || label == b'z') {
        return None;
    }
    let mut at = 1;
    let gap = at;
    while at < bytes.len() && (bytes[at] as char).is_whitespace() {
        at += 1;
    }
    if at == gap || bytes.get(at) != Some(&b'(') {
        return None;
    }
    let mark = line.get(at + 1..)?.chars().next()?;
    if !matches!(mark, '\u{25cf}' | '\u{25cb}' | '\u{25ef}' | ' ') {
        return None;
    }
    let close = at + 1 + mark.len_utf8();
    if bytes.get(close) != Some(&b')') {
        return None;
    }
    let after = &line[close + 1..];
    let trimmed = after.trim_start_matches(|c: char| c.is_whitespace());
    (trimmed.len() != after.len()).then_some(trimmed)
}

/// The screen's bottom window, its top row first, ANSI stripped: every row from the [`WINDOW`]th non-blank one up, or from
/// the top of the page the screen ends in when that is higher ([`page_top`]).
fn window(screen: &str) -> Vec<String> {
    let rows: Vec<String> = screen.lines().map(crate::health::strip_ansi).collect();
    let top = rows.iter().enumerate().rev().filter(|(_, row)| !row.trim().is_empty()).take(WINDOW).last().map_or(rows.len(), |(at, _)| at);
    // A cut asks for another read, not permission to treat indented output as a longer page.
    let page = page_top(&rows).filter(|&at| at > 0 && crate::host::page_edge(&rows[at - 1]));
    rows[page.map_or(top, |at| at.min(top))..].to_vec()
}

/// The last line of a Claude Code page with a menu, spaces and dots left out as [`menu_foot`] does.
const PAGE_FOOT: &str = "entertoconfirmesctocancel";

/// A PAGE LONGER THAN THE WINDOW. The first row of the page `rows` end in: their last line is [`PAGE_FOOT`], a
/// numbered menu with the cursor on it stands over that, and every row of the page is indented under its edge, so
/// the first row above the menu that is not indented ends it. A question further up is never reached. None: the
/// screen ends in no such page.
fn page_top(rows: &[String]) -> Option<usize> {
    let bottom = rows.iter().rposition(|row| !row.trim().is_empty())?;
    let said = |at: usize| rows[at..=bottom].iter().flat_map(|row| words(row).chars().collect::<Vec<_>>()).filter(|c| !c.is_whitespace() && *c != '\u{b7}').collect::<String>();
    let foot = (0..=bottom).rev().take(WRAPS).find(|&at| said(at) == PAGE_FOOT)?;
    let menu = *menu_over(rows, foot)?.first()?;
    Some(rows[..menu].iter().rposition(|row| row.starts_with(|c: char| !c.is_whitespace())).map_or(0, |edge| edge + 1))
}

/// Whether `screen` starts inside the page it ends in, so the page's heading may stand above what was read.
pub(crate) fn cut(screen: &str) -> bool {
    page_top(&screen.lines().map(crate::health::strip_ansi).collect::<Vec<_>>()) == Some(0)
}

/// `row`'s own words: no drawing before them and no box stroke after them.
fn shown(row: &str) -> &str {
    undecorated(row).trim_end_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{259f}').contains(&c))
}

/// [`shown`], lower case.
fn words(row: &str) -> String {
    shown(row).to_lowercase()
}

/// Check whether `said` (starting with `q`) ends on a whole-word boundary.
fn matches_whole_question(q: &str, said: &str) -> bool {
    let rest = &said[q.len()..];
    let sentence = q.ends_with('?') && !rest.starts_with(char::is_alphanumeric);
    sentence || rest.chars().all(|c| !c.is_alphanumeric())
}

fn question_at_lower(lower: &[String], at: usize, q: &str) -> Option<usize> {
    let (end, said) = wrapped_lower(lower, at, q)?;
    matches_whole_question(q, &said).then_some(end)
}

fn wrapped_lower(lower: &[String], at: usize, want: &str) -> Option<(usize, String)> {
    let first = &lower[at];
    if first.starts_with(want) {
        return Some((at, first.clone()));
    }
    if first.is_empty() || !want.starts_with(first.as_str()) {
        return None;
    }
    wrapped_step(lower, at, want, first.clone(), |row| std::borrow::Cow::Borrowed(row.as_str()))
}

/// The last row of the question `q` (lower case) when it starts at row `at`, else None.
/// The question is whole words: what follows it on its line may hold no letters or digits (padding, box strokes, a cursor
/// or punctuation only), so a transcript line that starts with the question and goes on in prose ("Yes, proceed with the
/// migration", or the same words as a longer word) is ordinary output, never the prompt. A row naming only the head of a
/// longer vendor line therefore never matches: name the line's words whole. A row that ends in "?" is a whole sentence, and
/// another may follow it (2.1.347's trust page: "... or one you trust? (Like your own code, ...").
fn question_at(rows: &[String], at: usize, q: &str) -> Option<usize> {
    let (end, said) = wrapped(rows, at, q, words(&rows[at]))?;
    matches_whole_question(q, &said).then_some(end)
}

/// WORDS A PANE WRAPPED: `want` (lower case) read from `first`, row `at`'s words, on through the next non-blank rows of `rows` while they go on saying it, at most [`WRAPS`] of them.
fn wrapped(rows: &[String], at: usize, want: &str, first: String) -> Option<(usize, String)> {
    wrapped_step(rows, at, want, first, |row| std::borrow::Cow::Owned(words(row)))
}

fn wrapped_step<'a>(rows: &'a [String], at: usize, want: &str, first: String, mut row_text: impl FnMut(&'a String) -> std::borrow::Cow<'a, str>) -> Option<(usize, String)> {
    let (mut said, mut end) = (first, at);
    for _ in 1..WRAPS {
        if said.starts_with(want) {
            return Some((end, said));
        }
        let rest = want.strip_prefix(said.as_str()).filter(|_| !said.is_empty())?;
        let gap = &rest[..rest.len() - rest.trim_start_matches(' ').len()];
        let offset = rows.get(end + 1..)?.iter().position(|row| !row_text(row).is_empty())?;
        end += 1 + offset;
        said.push_str(gap);
        said.push_str(&row_text(&rows[end]));
    }
    said.starts_with(want).then_some((end, said))
}

/// The one of [`MENU_FEET`] the pane ends with, and its first row: the last line whole, wrapped or not, nothing under it. A
/// wrap may break a word and drops a dot at a row's start, so spaces and dots are left out of the comparison.
fn menu_foot(rows: &[String]) -> Option<(&'static str, usize)> {
    let bottom = rows.iter().rposition(|row| !row.trim().is_empty())?;
    // 2.1.358 draws one rule under its question, the session's name in it or not.
    let framed = fleetd_bones::seat_passes::rules_off(&rows[bottom]);
    let last = if framed { rows[..bottom].iter().rposition(|row| !row.trim().is_empty())? } else { bottom };
    // A row that is only drawn, a rule or a bare prompt, is the input box coming back: the menu over it is over.
    let drawn = |at: &usize| !rows[*at].trim().is_empty() && words(&rows[*at]).is_empty();
    (0..=last).rev().take_while(|at| !drawn(at)).take(WRAPS).find_map(|at| {
        let said: String = rows[at..=last].iter().flat_map(|row| words(row).chars().collect::<Vec<_>>()).filter(|c| !c.is_whitespace() && *c != '\u{b7}').collect();
        let choices = !framed && said.starts_with("entertoselect") && said.contains("tonavigate") && said.ends_with("esctocancel");
        let choices = choices || said.trim_start_matches(|c: char| !c.is_alphanumeric()).starts_with("tonavigate") && said.ends_with("esctocancel");
        // What the prompt adds after it, whole, so a line drawn under it is never taken for more of it.
        let permission = said.strip_prefix("esctocanceltabtoamend").is_some_and(|more| ["", "ctrl+etoexplain", "ctrl+xctrl+ktwicetostopbackgroundagents"].contains(&more));
        match () {
            () if choices && said.len() <= 160 => Some((MENU_FEET[0], at)),
            () if permission && !framed => Some((MENU_FEET[1], at)),
            () => None,
        }
    })
}

/// The option rows of the menu over row `foot`: numbered in one column, in order, two or more, the cursor on one of them.
fn menu_over(rows: &[String], foot: usize) -> Option<Vec<usize>> {
    let numbered = |at: usize| match option_number(&rows[at])? {
        (n, Some('.')) => Some((n, rows[at].chars().take_while(|c| !c.is_ascii_digit()).count())),
        _ => None,
    };
    let cursor = (0..foot).rev().find(|&at| selected(&rows[at]) && numbered(at).is_some())?;
    let (at_cursor, column) = numbered(cursor)?;
    let mut options = vec![cursor];
    for at in (0..cursor).rev() {
        if at_cursor > options.len() && numbered(at) == Some((at_cursor - options.len(), column)) { options.push(at); }
    }
    options.reverse();
    let mut next = at_cursor + 1;
    for at in cursor + 1..foot {
        if numbered(at) == Some((next, column)) { options.push(at); next += 1; }
    }
    (options.len() > 1).then_some(options)
}

/// The rows `prompt`'s menu is drawn on: over its foot for one of [`MENU_FEET`], else under the question, which ends at `end`.
fn menu_rows(rows: &[String], prompt: &Prompt, end: usize) -> std::ops::Range<usize> {
    let over = || { let (_, foot) = menu_foot(rows)?; Some(*menu_over(rows, foot)?.first()?..foot) };
    match prompt.menu_foot() {
        true => over().unwrap_or(rows.len()..rows.len()),
        false => end + 1..rows.len(),
    }
}

/// The most characters of a question a reader is shown.
const WORDS_SHOWN: usize = 400;

/// WHAT `screen` ASKS, in the page's own words, for a person who does not see the pane: `prompt`'s text when that is the
/// question, else the rows over its menu, from the page's edge (or its line of tabs) down. Empty: they are off the screen.
pub fn asks(screen: &str, prompt: &Prompt) -> String { said_over(&window(screen), prompt).0 }

/// Whether `row` is the rule a permission prompt opens with. What the prompt quotes, a command's own rule too, is indented.
fn opens(row: &str) -> bool {
    let row = row.trim_end();
    row.chars().count() > 2 && row.chars().all(|c| c == '\u{2500}')
}

/// [`asks`], and whether that is all the page says: read from the line one menu of [`MENU_FEET`] opens with, nothing cut.
fn said_over(rows: &[String], prompt: &Prompt) -> (String, bool) {
    let Some(end) = asked_at(rows, prompt).filter(|_| !prompt.text.contains('?')) else { return (prompt.text.clone(), false) };
    let permission = prompt.text == MENU_FEET[1];
    let edge = |row: &String| {
        let row = row.trim();
        let drawn = row.chars().count() > 2 && row.chars().all(|c| ('\u{2500}'..='\u{259f}').contains(&c));
        drawn || fleetd_bones::seat_passes::rules_off(row) || row.starts_with(['\u{2610}', '\u{2612}', '\u{2714}', '\u{2190}'])
            || row.starts_with("Ask \u{b7} ") || row.starts_with("Ask  ")
    };
    let option = |row: &String| selected(row) || option_number(row).is_some() || radio_row(unboxed(row)).is_some();
    let above = |to: usize| rows[..to].iter().rposition(edge).map_or(0, |at| at + 1);
    let menu = if prompt.menu_foot() { menu_rows(rows, prompt, end).start } else { (above(end)..end).find(|&at| option(&rows[at])).unwrap_or(end) };
    // A permission prompt names what it would run under a full-width rule of dashes above its menu, never under an inner
    // or narrower rule inside the command or a rule below the menu.
    let opened = permission.then(|| rows[..menu].iter().rposition(|row| opens(row))).flatten();
    let top = opened.map_or_else(|| above(menu), |at| at + 1);
    let whole = if permission {
        opened.is_some_and(|at| {
            let width = rows[at].trim_end().chars().count();
            let widest = rows[..menu].iter().filter(|r| opens(r)).all(|r| r.trim_end().chars().count() <= width);
            let head_unboxed = rows[top..menu].iter().find(|r| !r.trim().is_empty()).is_some_and(|r| !r.trim_start().starts_with(|c| ('\u{2500}'..='\u{259f}').contains(&c)));
            widest && head_unboxed
        })
    } else {
        // One question's own tab is its first line; a set of them ends in a page of its own, which nobody would see.
        top > 0 && rows[top - 1].trim().starts_with('\u{2610}') && rows[top - 1].matches(['\u{2610}', '\u{2612}', '\u{2714}']).count() == 1
    };
    let said = joined(&rows[top..menu]);
    match said.chars().count() {
        0 if prompt.menu_foot() => (String::new(), false),
        0 => (prompt.text.clone(), false),
        n if n > WORDS_SHOWN => (format!("\u{2026}{}", said.chars().skip(n - WORDS_SHOWN).collect::<String>()), false),
        // What a permission prompt leaves out, it leaves out behind an ellipsis (Unicode or ASCII).
        _ => { let whole = whole && !(permission && (said.contains('\u{2026}') || said.contains("..."))); (said, whole) }
    }
}

/// The words of `rows` on one line.
fn joined(rows: &[String]) -> String { rows.iter().map(|row| shown(row)).filter(|row| !row.is_empty()).collect::<Vec<_>>().join(" ") }

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub label: String,
    /// What the menu says under it.
    pub more: String,
    /// Whether the console may choose it. The others are kept, since a menu that lost one is another menu.
    pub offered: bool,
}

/// A question or option that speaks of one of these is answered in its window alone: logins, trust, standing rights and money.
const IN_ITS_WINDOW: [&str; 17] = ["log in", "login", "logged in", "sign in", "signed in", "password", "trust", "permission", "account", "bypass", "credit", "payment", "billing", "purchase", "subscription", "api key", "token"];

/// THE OPTIONS A PERSON MAY CHOOSE FROM AWAY FROM THE PANE: those of one of [`MENU_FEET`], when the question and every option read
/// whole from `screen` and none speaks of [`IN_ITS_WINDOW`]. Never one that opens a box to type in, and of a permission prompt
/// only this one yes and the no: an answer for every later time is given in the pane. Empty: it is answered there.
pub fn choices(screen: &str, prompt: &Prompt) -> Vec<Choice> {
    let rows = window(screen);
    let read = || {
        let (_, foot) = menu_foot(&rows).filter(|(foot, _)| *foot == prompt.text)?;
        let starts = menu_over(&rows, foot).filter(|at| option_number(&rows[at[0]]).is_some_and(|(n, _)| n == 1))?;
        let (said, whole) = said_over(&rows, prompt);
        let choice = |(i, &at): (usize, &usize)| {
            let label = shown(&rows[at]).trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches('.').trim().to_owned();
            let more = joined(&rows[at + 1..starts.get(i + 1).copied().unwrap_or(foot)]);
            let low = label.to_lowercase();
            let offered = match prompt.text == MENU_FEET[1] {
                true => (low == "yes" && more.is_empty()) || low == "no" || low.starts_with("no,"),
                false => !["type something", "chat about this", "other"].contains(&low.trim_end_matches('.')),
            };
            Choice { label, more, offered }
        };
        let choices: Vec<Choice> = starts.iter().enumerate().map(choice).collect();
        let text = choices.iter().fold(said, |all, c| format!("{all} {} {}", c.label, c.more)).to_lowercase();
        // A box to tick, or a second column beside the options, is no plain menu.
        let plain = choices.iter().all(|c| !c.label.starts_with('[')) && !text.contains(|c| ('\u{2500}'..='\u{259f}').contains(&c));
        (whole && plain && !IN_ITS_WINDOW.iter().any(|word| text.contains(word)) && choices.iter().any(|c| c.offered)).then_some(choices)
    };
    read().unwrap_or_default()
}

/// Whether the cursor of `prompt`'s menu on `screen` is on `option`, where Enter chooses it.
pub(crate) fn stands_on(screen: &str, prompt: &Prompt, option: &str) -> bool {
    menu(screen, prompt, option).is_ok_and(|at| at.cursor == at.option)
}

/// The last row of `prompt`'s question where `rows` show it lowest, else None.
/// A helper's page is its last line whole, nothing else on it and nothing under it.
fn asked_at(rows: &[String], prompt: &Prompt) -> Option<usize> {
    if prompt.helper_page() {
        return rows.iter().rposition(|row| !row.trim().is_empty()).filter(|&at| rows[at].trim() == prompt.text);
    }
    if prompt.menu_foot() {
        menu_foot(rows).filter(|(foot, at)| *foot == prompt.text && menu_over(rows, *at).is_some())?;
        return rows.iter().rposition(|row| !row.trim().is_empty());
    }
    said_at(rows, prompt).or_else(|| headed(rows, prompt).map(|(_, end)| end))
}

/// The last row of `prompt`'s own words where `rows` show them lowest, else None.
fn said_at(rows: &[String], prompt: &Prompt) -> Option<usize> {
    let q = prompt.text.to_lowercase();
    (0..rows.len()).rev().find_map(|at| question_at(rows, at, &q))
}

fn headed(rows: &[String], prompt: &Prompt) -> Option<(usize, usize)> {
    if prompt.answer.is_some() || prompt.helper_page() || prompt.menu_foot() {
        return None;
    }
    let q = prompt.text.to_lowercase();
    let first = *menu_over(rows, rows.len())?.first()?;
    let end = rows[..first].iter().rposition(|row| !words(row).is_empty())?;
    if !shown(&rows[end]).ends_with('?') || !option_number(&rows[first]).is_some_and(|(n, _)| n == 1) {
        return None;
    }
    let mut paragraph = (0..=end).rev().take(WRAPS).take_while(|&at| !words(&rows[at]).is_empty());
    paragraph.find(|&at| wrapped(rows, at, &q, words(&rows[at])).is_some()).map(|at| (at, end))
}

/// THE NO OF A PERMISSION PAGE, said to whoever is told of it: the "Do you want to ...?" line, and how to answer No. Keys are
/// named only when No is the option right under the cursor, as a third option may stand for a yes to every later time.
fn permission_no(screen: &str) -> Option<String> {
    let rows = window(screen);
    let head = Prompt::parse("Do you want to")?;
    let (at, end) = headed(&rows, &head)?;
    let options = menu_over(&rows, rows.len())?;
    let down = options.len() == 2 && selected(&rows[options[0]]) && option_words(&rows[options[1]]) == "no";
    let keys = if down { "No (down, then Enter), or " } else { "" };
    Some(format!("blocked at a CLI prompt: {:?}; a person answers it: {keys}`fleet seat key <seat> esc` dismisses it", joined(&rows[at..=end])))
}

pub const PROCEED: &str = "Do you want to proceed?";

/// The No of [`PROCEED`] as a row for the gated typer: Esc and no other key, so no path of it can say Yes.
pub fn dismiss_row() -> Prompt {
    Prompt { text: PROCEED.to_owned(), answer: Some(Answer::Keys(crate::relaunchstop::ESCAPE.to_owned())), spelled: "esc".to_owned() }
}

/// A [`PROCEED`] page as it stands: all its rows, which name the one question, and the row naming its command.
#[derive(Debug, Clone, PartialEq)]
pub struct Permission {
    pub page: String,
    pub command: String,
}

/// `screen`'s [`PROCEED`] page: that line exactly, over "Yes" first and "No" last with nothing but further yeses between, and
/// no input box under it. Every other page (trust, login, limit, bypass, an agent's own choices) is None.
pub fn permission(screen: &str) -> Option<Permission> {
    let rows = window(screen);
    let options = menu_over(&rows, rows.len())?;
    let first = *options.first()?;
    if !option_number(&rows[first]).is_some_and(|(n, _)| n == 1) {
        return None;
    }
    asking(screen, std::slice::from_ref(&dismiss_row()))?;
    let (at, end) = headed(&rows, &Prompt::parse("Do you want to")?)?;
    let said: Vec<String> = options.iter().map(|&row| option_words(&rows[row])).collect();
    let (last, yes) = said.split_last()?;
    if joined(&rows[at..=end]) != PROCEED || last != "no" || yes.first()? != "yes" || !yes.iter().all(|o| o.starts_with("yes")) {
        return None;
    }
    let top = rows[..at].iter().rposition(|row| opens(row)).map_or(0, |rule| rule + 1);
    let title = rows[top..at].iter().position(|row| shown(row) == "Bash command").map_or(top, |title| top + title + 1);
    let command = rows[title..at].iter().map(|row| shown(row)).find(|row| !row.is_empty()).unwrap_or(PROCEED).chars().take(60).collect();
    Some(Permission { page: joined(&rows[top..]), command })
}

/// Fast O(1)-line pre-check: whether `screen`'s last non-blank ANSI-stripped line equals one of the helper pages in `rows`.
/// When false, `asking(screen, rows).filter(|p| p.helper_page())` is guaranteed None.
pub(crate) fn has_helper_page_tail(screen: &str, rows: &[Prompt]) -> bool {
    if !rows.iter().any(Prompt::helper_page) {
        return false;
    }
    let Some(last) = screen.lines().rev().map(crate::health::strip_ansi).find(|row| !row.trim().is_empty()) else {
        return false;
    };
    let trimmed = last.trim();
    rows.iter().any(|p| p.helper_page() && p.text == trimmed)
}

/// The row whose question `screen` is waiting on: shown at the start of a line of its bottom window, its CLI's drawing
/// stripped, with no input box drawn under it. A question above its CLI's box is one already answered, still in the rows
/// the CLI has not scrolled away.
pub fn asking<'a>(screen: &str, rows: &'a [Prompt]) -> Option<&'a Prompt> {
    if rows.is_empty() {
        return None;
    }
    let seen = window(screen);
    let lower: Vec<String> = seen.iter().map(|r| words(r)).collect();
    let last_non_blank = seen.iter().rposition(|row| !row.trim().is_empty());
    let mut cached_foot: Option<Option<(&'static str, usize)>> = None;
    let mut foot_of = || -> Option<(&'static str, usize)> {
        *cached_foot.get_or_insert_with(|| menu_foot(&seen))
    };
    let open = |end: usize| !crate::host::shows_input_box(&seen[end + 1..].join("\n"));
    // A whole line first, so a menu known by its foot keeps its words and options; then a row that is only a question's head.
    let whole_hit = rows.iter().find(|row| {
        let whole = if row.helper_page() {
            last_non_blank.filter(|&at| seen[at].trim() == row.text)
        } else if row.menu_foot() {
            foot_of()
                .filter(|(foot, at)| *foot == row.text && menu_over(&seen, *at).is_some())
                .and(last_non_blank)
        } else {
            let q = row.text.to_lowercase();
            (0..lower.len()).rev().find_map(|at| question_at_lower(&lower, at, &q))
        };
        whole.is_some_and(open)
    });
    if whole_hit.is_some() {
        return whole_hit;
    }
    // Headed fallback: precompute menu_over once for all prompts instead of per prompt.
    let first = *menu_over(&seen, seen.len())?.first()?;
    let end = lower[..first].iter().rposition(|w| !w.is_empty())?;
    if !shown(&seen[end]).ends_with('?') || !option_number(&seen[first]).is_some_and(|(n, _)| n == 1) || !open(end) {
        return None;
    }
    rows.iter().find(|row| {
        if row.answer.is_some() || row.helper_page() || row.menu_foot() {
            return false;
        }
        let q = row.text.to_lowercase();
        let mut paragraph = (0..=end).rev().take(WRAPS).take_while(|&at| !lower[at].is_empty());
        paragraph.any(|at| wrapped_lower(&lower, at, &q).is_some())
    })
}

/// What a start says when the pane it made asks a question no row answers, in place of "started". Nothing is
/// pressed.
pub fn waits(screen: &str, rows: &[Prompt], seat: &str, handle: &str, record: &Map<String, Value>) -> Option<String> {
    if let Some(signed) = signed_out(screen, cli_of(record), record.get("pane_host").and_then(Value::as_str), seat) {
        return Some(format!("{signed} The start is left running and nothing was pressed; \
`fleet seat close {seat} --force --because TEXT` ends it instead"));
    }
    let page = asking(screen, rows).filter(|p| p.answer.is_none() && !p.helper_page())?;
    Some(format!("WAITS at its CLI's page {:?} in pane {handle} and takes no turn until a person answers it there. Its process is left running and nothing was pressed; \
`fleet seat close {seat} --force --because TEXT` ends it instead", page.text))
}

/// Whether `screen` waits at a CLI's trust page: a row of the table that asks for trust.
pub fn trust_page(screen: &str, rows: &[Prompt]) -> bool {
    asking(screen, rows).is_some_and(|p| p.text.to_lowercase().contains("trust"))
}

/// How long a start watches its new pane, in seconds (default 120 s; overrideable in tests). Zero: it does not.
pub fn watch_s(override_s: Option<f64>) -> f64 {
    override_s.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(WATCH_DEFAULT_S).min(86_400.0)
}

/// Claude Code's folder-trust page under each heading an installed release may draw, with its option that trusts. The first
/// two are older releases'; since 2.1.357 a main checkout is asked for its folder and a linked worktree for its repository.
pub const TRUST_PAGES: [(&str, &str); 4] = [
    ("Do you trust the files in this folder?", "Yes, proceed"),
    ("Quick safety check: Is this a project you created or one you trust?", "Yes, I trust this folder"),
    ("Trust this folder?", "Yes, I trust this folder"),
    TRUST_REPOSITORY,
];
pub const TRUST_REPOSITORY: (&str, &str) = ("Trust this repository?", "Yes, I trust this repository");

/// Whether the row of `rows` that reads the trust page `(heading, yes)` walks to the option that trusts.
pub fn trusts(rows: &[Prompt], (heading, yes): &(&str, &str)) -> bool {
    let page = format!("{heading}\n \u{276f} No, exit\n   {yes}\n");
    let Some(row) = asking(&page, rows) else { return false };
    matches!(&row.answer, Some(Answer::Option(option)) if menu(&page, row, option).is_ok_and(|at| at.option == 2))
}

/// WHETHER A START'S WATCH TRUSTS THE FOLDER for a pane that stops at Claude Code's folder-trust page: every heading the page
/// may have in this folder (`linked`: a linked worktree) is read here by the readers the watch itself uses ([`asking`],
/// [`menu`]), and the row that reads it must walk to the option that trusts. -> the seconds the watch lasts, else what the
/// table does not answer. A row that only names the page, keys, another option, or a table that does not read: not answered.
pub fn answers_trust(settings: &dyn Settings, linked: bool, watch_override_s: Option<f64>) -> Result<f64, String> {
    let window_s = watch_s(watch_override_s);
    if window_s == 0.0 {
        return Err("no start watches its pane (watch window is 0)".to_owned());
    }
    settings.words(KEY).map_err(|why| format!("{KEY} does not read ({why})"))?;
    let rows = table(settings);
    match TRUST_PAGES.iter().filter(|page| linked || **page != TRUST_REPOSITORY).find(|page| !trusts(&rows, page)) {
        Some((heading, _)) => Err(format!("no row of {KEY} answers {heading:?}, which Claude Code may ask there")),
        None => Ok(window_s),
    }
}

/// Why a send that met `prompt` typed nothing.
pub fn unsent(prompt: &Prompt) -> String {
    if prompt.helper_page() {
        return format!("its pane stands in a helper's page (its last line is {:?}), where a typed letter is a key of the page and `x` cancels the helper, so nothing was typed; `fleet seat key <seat> esc` goes back one page and the line can go in at the input box", prompt.text);
    }
    if prompt.no_key_page() {
        return format!("its pane shows {:?} (whose first line buys credits); {} so nothing was typed; stop and start the seat (`fleet seat relaunch <seat> --no-drain`) instead", prompt.text, NO_KEY_PHRASE);
    }
    format!("its pane is at its CLI's own question {:?} (seats.blocking_prompts), where a typed Enter picks an option, so nothing was typed; answer it in the pane and the line can go in", prompt.text)
}

/// Where a menu's cursor and the option an answer names sit, as rows of the screen's window.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Menu {
    cursor: usize,
    option: usize,
}

/// `row` without its padding and the box strokes before its selector or radio mark.
fn unboxed(row: &str) -> &str {
    row.trim_start_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{259f}').contains(&c))
}

/// Whether the CLI draws its cursor on `row`: a selector glyph before the words, or a filled radio mark (grok).
fn selected(row: &str) -> bool {
    let row = unboxed(row);
    row.starts_with(['\u{276f}', '\u{276d}', '\u{203a}', '>']) || (radio_row(row).is_some() && row.split_once('(').is_some_and(|(_, mark)| mark.starts_with('\u{25cf}')))
}

/// The one row of a menu's `cursors`, or why it is unknown.
fn the_cursor(cursors: &[usize]) -> Result<usize, String> {
    match cursors {
        [cursor] => Ok(*cursor),
        cursors => Err(format!("its menu shows {} cursors, so where Enter would land is unknown", cursors.len())),
    }
}

/// What a screen's question reads for a person's next key: its words, and the option row its menu's cursor is on, as drawn;
/// `Err`: that row is UNKNOWN, and why.
pub type Asked = (String, Result<String, String>);

/// The question of `rows` that `screen` waits on and the row its cursor is on; None when none shows. A row of the table may
/// name an option and not a heading (Claude Code's "Go Back", grok's "Yes, proceed"): with no cursor under it, the cursor is
/// looked for in the unbroken run of rows it stands in, among radio rows alone when it is one.
pub fn cursor(screen: &str, rows: &[Prompt]) -> Option<Asked> {
    let prompt = asking(screen, rows)?;
    if prompt.helper_page() {
        return Some((prompt.text.clone(), Err("a helper's page asks nothing; `esc` goes back one page".to_owned())));
    }
    let seen = window(screen);
    let end = asked_at(&seen, prompt)?;
    let mut cursors: Vec<usize> = menu_rows(&seen, prompt, end).filter(|&at| selected(&seen[at])).collect();
    if cursors.is_empty() {
        let blank = |row: &String| words(row).is_empty();
        let radio = |at: usize| radio_row(unboxed(&seen[at])).is_some();
        let top = seen[..end].iter().rposition(blank).map_or(0, |at| at + 1);
        let bottom = seen[end..].iter().position(blank).map_or(seen.len(), |n| end + n);
        cursors = (top..bottom).filter(|&at| selected(&seen[at]) && (radio(at) || !radio(end))).collect();
    }
    Some((prompt.text.clone(), the_cursor(&cursors).map(|at| shown(&seen[at]).to_owned())))
}

/// THE ROW A PERSON'S KEY LEFT THE CURSOR ON. `before` is [`cursor`] of the screen ahead of the key. The CLI draws the key when
/// it gets to it, so the screen is read again until it shows another row than `before`, for at most `settle_s`; the last
/// reading is the answer. With no question ahead of the key there is no row to move, and one look is enough.
pub fn after_key(rows: &[Prompt], before: &Result<Option<Asked>, String>, settle_s: f64, read: &dyn Fn() -> Result<String, String>, sleep: &mut dyn FnMut(f64)) -> Result<Option<Asked>, String> {
    let look_s = crate::host::KEY_SETTLE_S.min(settle_s);
    let mut waited = 0.0;
    loop {
        sleep(look_s);
        waited += look_s;
        let now = read().map(|screen| cursor(&screen, rows));
        let moved = before.is_ok() && now != *before && matches!(&now, Ok(Some((_, Ok(_)))));
        if moved || waited >= settle_s || look_s <= 0.0 || matches!(before, Ok(None)) {
            return now;
        }
    }
}

/// An option's own words, lower case: [`words`], its number (`1. `, `2) `, `3 `) dropped.
fn option_words(row: &str) -> String {
    let words = words(row);
    let rest = words.trim_start_matches(|c: char| c.is_ascii_digit());
    let numbered = rest.strip_prefix(['.', ')']).unwrap_or(rest);
    if rest.len() < words.len() && numbered.starts_with(' ') { numbered.trim_start().to_owned() } else { words }
}

/// A numbered option row's leading 1-based number and separator (`.`, `)` or `None` for space-only like Devin's `1 ...`),
/// after stripping leading padding, box strokes and one selector glyph (`❯`, `❭`, `›`, `>`). Bullet items (`· 1 shell:`)
/// and Grok radio rows (`2 (●) `) return `None`.
fn option_number(row: &str) -> Option<(usize, Option<char>)> {
    let raw = unboxed(row);
    if radio_row(raw).is_some() {
        return None;
    }
    let trimmed = raw
        .strip_prefix(['\u{276f}', '\u{276d}', '\u{203a}', '>'])
        .map_or(raw, str::trim_start);
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let num: usize = trimmed.get(..digits)?.parse().ok()?;
    let after = &trimmed[digits..];
    let (delim, rest) = match after.as_bytes().first() {
        Some(b'.') => (Some('.'), &after[1..]),
        Some(b')') => (Some(')'), &after[1..]),
        _ => (None, after),
    };
    (num >= 1 && rest.starts_with(' ') && !shown(rest).is_empty()).then_some((num, delim))
}

/// The rows of `seen` in `under` an option starts on, each with the end of the rows its words may wrap over: when the menu
/// numbers its options (2.1.355's exit dialog: "❯ 1. Exit and stop tasks"), only the sequential numbered option starts
/// matching the menu's separator, so a wrapped option's later rows ("and exit" at 30 columns, or a continuation starting
/// with a count like "2 tasks") are never an option of their own, and a digit-led body line ("· 1 shell:") never drops an
/// unnumbered or radio menu's options; else every row, each wrapping to the window's end.
fn option_rows(seen: &[String], under: std::ops::Range<usize>) -> Vec<(usize, usize)> {
    let cursors: Vec<usize> = under.clone().filter(|&at| selected(&seen[at])).collect();
    let starts: Vec<usize> = match cursors.as_slice() {
        [cursor] => {
            let Some((cursor_num, delim)) = option_number(&seen[*cursor]) else {
                return under.map(|at| (at, seen.len())).collect();
            };
            let col = seen[*cursor].chars().take_while(|c| !c.is_ascii_digit()).count();
            let at_col = |row: &String, n: usize| {
                option_number(row) == Some((n, delim)) && row.chars().take_while(|c| !c.is_ascii_digit()).count() == col
            };
            let mut before = Vec::new();
            let mut want = cursor_num.saturating_sub(1);
            for (offset, row) in seen[under.start..*cursor].iter().enumerate().rev() {
                if want == 0 {
                    break;
                }
                if at_col(row, want) {
                    before.push(under.start + offset);
                    want -= 1;
                }
            }
            before.reverse();
            let mut starts = before;
            starts.push(*cursor);
            let mut want = cursor_num.checked_add(1);
            for (offset, row) in seen[*cursor + 1..under.end].iter().enumerate() {
                let Some(next) = want else { break };
                if at_col(row, next) {
                    starts.push(*cursor + 1 + offset);
                    want = next.checked_add(1);
                }
            }
            starts
        }
        _ => {
            let numbered: Vec<(usize, usize, Option<char>)> = under
                .clone()
                .filter_map(|at| option_number(&seen[at]).map(|(n, d)| (at, n, d)))
                .collect();
            let best = [Some('.'), Some(')'), None].into_iter().find_map(|delim| {
                let mut run = Vec::new();
                let mut want = Some(1usize);
                for &(at, n, d) in &numbered {
                    if d != delim {
                        continue;
                    }
                    if Some(n) == want {
                        run.push(at);
                        want = n.checked_add(1);
                    } else if n == 1 && run.len() == 1 {
                        run[0] = at;
                    }
                }
                (run.len() >= 2).then_some(run)
            });
            match best {
                Some(run) => run,
                None => return under.map(|at| (at, seen.len())).collect(),
            }
        }
    };
    starts.iter().enumerate().map(|(i, &at)| (at, starts.get(i + 1).copied().unwrap_or(seen.len()))).collect()
}

/// The options in `under` whose words, read across the rows they wrap over ([`wrapped`]), are `want` (lower case) or start
/// with it as whole words: each one's first row, the one its cursor is drawn on, and whether its words are `want` whole.
fn options_named(seen: &[String], under: std::ops::Range<usize>, want: &str) -> Vec<(usize, bool)> {
    if want.is_empty() {
        return Vec::new();
    }
    option_rows(seen, under).into_iter().filter_map(|(at, to)| {
        let (_, said) = wrapped(&seen[..to], at, want, option_words(&seen[at]))?;
        let rest = &said[want.len()..];
        (!rest.starts_with(char::is_alphanumeric)).then_some((at, rest.is_empty()))
    }).collect()
}

/// Read the menu under `prompt`'s question on `screen`: the one row the cursor is on, and the one option whose words are
/// `option`, else the one whose words start with it. Anything else is an Err that says what the screen shows.
fn menu(screen: &str, prompt: &Prompt, option: &str) -> Result<Menu, String> {
    if asking(screen, std::slice::from_ref(prompt)).is_none() {
        return Err("its question left the screen".to_owned());
    }
    let seen = window(screen);
    let under = asked_at(&seen, prompt).map_or(seen.len()..seen.len(), |end| menu_rows(&seen, prompt, end));
    let cursors: Vec<usize> = under.clone().filter(|&at| selected(&seen[at])).collect();
    let named = options_named(&seen, under, &option.to_lowercase());
    let whole: Vec<usize> = named.iter().filter(|(_, whole)| *whole).map(|(at, _)| *at).collect();
    let option = match (whole.as_slice(), named.as_slice()) {
        ([at], _) | ([], [(at, _)]) => *at,
        ([], []) => return Err(format!("its menu draws no option {option:?}")),
        _ => return Err(format!("its menu draws more than one option {option:?}")),
    };
    the_cursor(&cursors).map(|cursor| Menu { cursor, option })
}

/// Whether `prompt`'s question on `screen` draws `option` among the rows under it, wherever the cursor is: a reader that acts
/// on one page alone (the relaunch's exit dialog, crate::relaunchstop::exit_dialog) knows that page by an option it draws, as
/// [`menu`] finds the option it walks to.
pub fn draws_option(screen: &str, prompt: &Prompt, option: &str) -> bool {
    let seen = window(screen);
    let Some(end) = asked_at(&seen, prompt) else { return false };
    !options_named(&seen, end + 1..seen.len(), &option.to_lowercase()).is_empty()
}

/// Type `prompt`'s answer: an option by its name ([`choose`]), or its keys as written. Keys that are Enter alone are not pressed
/// while the page draws a menu, since they take whatever option the cursor starts on (2.1.347's trust page: "No, exit").
/// Keys carrying Escape re-read the screen right before sending so a question that left the screen never sends a stray Escape
/// into a live turn.
pub fn answer(prompt: &Prompt, step_s: f64, read: &dyn Fn() -> Result<String, String>, send: &dyn Fn(&str) -> Result<(), String>, sleep: &mut dyn FnMut(f64)) -> Result<(), String> {
    if prompt.no_key_page() {
        return Err("no key is ever pressed on this page (its first line buys credits)".to_owned());
    }
    match &prompt.answer {
        None => Err("the row carries no answer".to_owned()),
        Some(_) if prompt.helper_page() => leave_pages(&prompt.text, step_s, read, send, sleep),
        Some(Answer::Option(option)) => choose(prompt, option, step_s, read, send, sleep),
        Some(Answer::Keys(keys)) => {
            if keys.contains('\u{1b}') {
                let screen = read()?;
                if asking(&screen, std::slice::from_ref(prompt)).is_none() {
                    return Err("its question left the screen; no key was pressed".to_owned());
                }
            }
            if keys == ENTER {
                let seen = window(&read()?);
                let under = asked_at(&seen, prompt).map_or(seen.len(), |end| end + 1);
                if let Some(row) = seen[under..].iter().find(|row| selected(row)) {
                    return Err(format!("its page draws a menu with the cursor on {:?}, which a bare Enter would take; name the option in its row (`=> option: TEXT`); no key was pressed", option_words(row)));
                }
            }
            send(keys)
        }
    }
}

/// ANSWER A MENU BY ITS OPTION'S NAME: one arrow key toward `option`, the screen read until the cursor moved (for at most
/// `step_s`), again until a screen shows the cursor on the option, and only then Enter. An option the menu does not draw, a
/// cursor that does not move nearer, or a question that left the screen presses no Enter, and the Err says so.
fn choose(prompt: &Prompt, option: &str, step_s: f64, read: &dyn Fn() -> Result<String, String>, send: &dyn Fn(&str) -> Result<(), String>, sleep: &mut dyn FnMut(f64)) -> Result<(), String> {
    let look_s = crate::host::KEY_SETTLE_S.min(step_s).max(0.001);
    let mut pressed = 0;
    let mut walk = || -> Result<(), String> {
        let mut at = menu(&read()?, prompt, option)?;
        while at.cursor != at.option {
            let gap = at.cursor.abs_diff(at.option);
            send(if at.cursor < at.option { DOWN } else { UP })?;
            pressed += 1;
            let mut waited = 0.0;
            let now = loop {
                sleep(look_s);
                waited += look_s;
                let now = read().and_then(|screen| menu(&screen, prompt, option));
                if waited >= step_s || now.as_ref().is_ok_and(|now| now.cursor != at.cursor) {
                    break now?;
                }
            };
            if now.cursor.abs_diff(now.option) >= gap {
                return Err(format!("its cursor did not move toward {option:?}"));
            }
            at = now;
        }
        Ok(())
    };
    let walked = walk();
    walked.map_err(|why| match pressed {
        0 => format!("{why}; no key was pressed"),
        n => format!("{why}; {n} arrow key(s) were pressed and Enter was not"),
    })?;
    send(ENTER)
}

/// The idle table.
pub const IDLE_KEY: &str = "seats.vendor_cli_idle_marker";
pub fn idle_markers(settings: &dyn Settings, cli: Option<&str>) -> Vec<String> {
    markers_for(&settings.words(IDLE_KEY).unwrap_or_default(), cli)
}

/// [`idle_markers`] over the table's `<cli>=<regex>` words already read (the seat-health pane sensor reads them once a tick).
pub fn markers_for(words: &[String], cli: Option<&str>) -> Vec<String> {
    let pairs = words.iter().filter_map(|word| word.split_once('=')).map(|(c, m)| (c.trim(), m.trim())).filter(|(c, m)| !c.is_empty() && !m.is_empty());
    pairs.filter(|(c, _)| cli.is_none_or(|cli| cli == *c)).map(|(_, m)| m.to_owned()).collect()
}

/// The one empty-prompt reader, fleetd_bones' (the turn reader here and both seat-health pane readers ask it).
pub use fleetd_bones::seat_passes::at_idle_prompt;

/// The status bars a CLI draws under its input box (`seats.pane_chrome_patterns`, fleetd_bones [`PaneChrome`]): the file,
/// else the shipped default; a table that does not read keeps the shipped bars. The empty-prompt reader and the pane sensor
/// read the same table.
pub fn chrome(settings: &dyn Settings) -> fleetd_bones::seat_passes::PaneChrome {
    match settings.words(fleetd_bones::seat_passes::PANE_CHROME_KEY) {
        Ok(patterns) => fleetd_bones::seat_passes::PaneChrome::new(&patterns),
        Err(_) => fleetd_bones::seat_passes::PaneChrome::default(),
    }
}

/// The turn reader's words for a pane at its CLI's empty prompt (`hit`, the marker's match).
pub fn idle(hit: &str) -> String {
    format!("between turns: its screen shows its CLI's empty prompt {hit:?} (seats.vendor_cli_idle_marker)")
}

/// Which of [`HELPER_PAGES`] `screen` ends with.
fn page_on(screen: &str) -> Option<&'static str> {
    let last = screen.lines().rev().map(crate::health::strip_ansi).find(|row| !row.trim().is_empty())?;
    HELPER_PAGES.into_iter().find(|page| *page == last.trim())
}

/// BACK TO THE CHAT FROM A HELPER'S PAGE, ONE ESC A PAGE, AT MOST [`PAGES_BACK`]. The screen is read right before each Esc, and
/// the second goes in only while it ends with the list's line, never into the chat, where Esc ends a turn. No other key is
/// ever sent. Ok once the input box is drawn; Err says how many went in and what the screen shows.
fn leave_pages(first: &str, step_s: f64, read: &dyn Fn() -> Result<String, String>, send: &dyn Fn(&str) -> Result<(), String>, sleep: &mut dyn FnMut(f64)) -> Result<(), String> {
    let look_s = crate::host::KEY_SETTLE_S.min(step_s).max(0.001);
    let mut at = first;
    for pressed in 0..PAGES_BACK {
        let said = |why: &str| format!("{why}; esc was pressed {pressed} time(s)");
        if page_on(&read().map_err(|why| said(&why))?) != Some(at) {
            return Err(said("the helper's page left the screen"));
        }
        send(crate::relaunchstop::ESCAPE).map_err(|why| said(&why))?;
        let said = |why: &str| format!("{why}; esc was pressed {} time(s) and no more", pressed + 1);
        let mut waited = 0.0;
        loop {
            sleep(look_s);
            waited += look_s;
            let screen = read().map_err(|why| said(&why))?;
            let page = page_on(&screen);
            if page.is_none() && crate::host::shows_input_box(&window(&screen).join("\n")) {
                return Ok(());
            }
            if page == Some(HELPER_LIST) && at != HELPER_LIST && pressed + 1 < PAGES_BACK {
                at = HELPER_LIST;
                break;
            }
            if waited >= step_s {
                return Err(said(&format!("its input box is not back ({})", page.map_or_else(|| "no page fleet knows is on the screen".to_owned(), |page| format!("the screen ends {page:?}")))));
            }
        }
    }
    Err(format!("its input box is not back; esc was pressed {PAGES_BACK} time(s) and no more"))
}

/// The turn reader's words for a pane at `prompt`.
pub fn blocked(screen: &str, prompt: &Prompt, record: &Map<String, Value>, seat: &str) -> String {
    if let Some(signed) = signed_out(screen, cli_of(record), record.get("pane_host").and_then(Value::as_str), seat) { return signed; }
    if prompt.helper_page() {
        return format!("stands in a helper's page: its last line is {:?} and no input box shows, so no line reaches it. The seat-health sensor presses esc once the same screen has stood seats.frame_stale_s, for a seat with rows owed and no turn running; `fleet seat key <seat> esc` goes back one page now", prompt.text);
    }
    if prompt.no_key_page() {
        return format!("blocked at a CLI prompt: {:?}; {} (its first line buys credits): stop and start the seat instead", prompt.text, NO_KEY_PHRASE);
    }
    if let Some(said) = permission_no(screen).filter(|_| prompt.answer.is_none()) {
        return said;
    }
    let next = match &prompt.answer {
        Some(_) => format!("a start's watch or the seat-health sensor answers it `{}` once per dialog appearance (seats.blocking_prompts)", prompt.spelled),
        None => "no row answers it (seats.blocking_prompts): a person answers it in its pane".to_owned(),
    };
    format!("blocked at a CLI prompt: {:?}; {next}", prompt.text)
}

pub struct AccountWatch {
    pub pages: crate::accountpage::Pages,
    pub last_rows: usize,
    pub may_copy: crate::accountpage::MayCopy,
}

/// A START ANSWERS ITS CLI'S QUESTION ONCE. On a thread, until `deadline`, looking every `poll`: while `bound` (the record
/// still names the new pane), it reads the pane (`tail`); the first time a row's question shows, it sends that row's
/// answer once (`send`) and ends, or ends naming a question no row answers. Nothing is sent past the window, after a
/// rebind, or twice. An option is walked to, one `poll` at most a key ([`answer`]). With `account`, Claude Code's account
/// question is read first, row for row, and walked to its copy and "Continue" ([`crate::accountpage::answer`]) when the start
/// may choose it; otherwise nothing is pressed there and the outcome says why, the autoswitch pass and the pane sensor
/// telling the seat's lead as they do of every such page. `done` gets the outcome. None: no row carries an answer and
/// there is no account question to answer, or the window is zero (nothing to watch).
#[allow(clippy::too_many_arguments)]
pub fn answer_watch<T, S, B, D>(seat: &str, rows: Vec<Prompt>, account: Option<AccountWatch>, deadline: Duration, poll: Duration, tail: T, send: S, bound: B, done: D) -> Option<JoinHandle<()>>
where
    T: Fn() -> Result<String, String> + Send + 'static,
    S: Fn(&str) -> Result<(), String> + Send + 'static,
    B: Fn() -> bool + Send + 'static,
    D: FnOnce(String) + Send + 'static,
{
    // A page of helpers is no question of a start: nothing is pressed on it here.
    let rows: Vec<Prompt> = rows.into_iter().filter(|row| !row.helper_page()).collect();
    if deadline.is_zero() || (account.is_none() && !rows.iter().any(|r| r.answer.is_some())) {
        return None;
    }
    let step = poll.max(Duration::from_millis(5));
    let duty = format!("cli-prompt-{seat}");
    thread::Builder::new().name(duty.clone()).spawn(move || {
        fleetd_infra::dutyio::fold(&duty, || {
        let until = Instant::now() + deadline;
        let said = loop {
            if !bound() {
                break "no CLI prompt answered: its record names another pane".to_owned();
            }
            let screen = tail().ok();
            if let Some((acct, question)) = account.as_ref().and_then(|a| Some((a, crate::accountpage::read(screen.as_deref()?, a.last_rows, &a.pages)?))) {
                let chosen = format!("\"{}\", then \"Continue\"", question.options[question.target]);
                break match (acct.may_copy)(&question) {
                    Err(why) => format!("its pane asks Claude Code's account question, which this start does not answer: {why}; pressed nothing (the autoswitch pass and the pane sensor tell its lead)"),
                    Ok(()) => match crate::accountpage::answer(question, &acct.pages, acct.last_rows, crate::host::KEY_SETTLE_S.min(step.as_secs_f64()), step.as_secs_f64(),
                        &tail, &send, &mut |s| thread::sleep(fleetd_infra::time::safe_duration_secs(s))) {
                        Ok(()) => format!("its pane asked Claude Code's account question after its rehome; chose {chosen}, and the page left its screen"),
                        Err(why) => format!("its pane asked Claude Code's account question after its rehome; the walk to {chosen} stopped: {why} (the autoswitch pass and the pane sensor tell its lead)"),
                    },
                };
            }
            if let Some(prompt) = screen.as_deref().and_then(|t| asking(t, &rows)) {
                // A row's own answer never goes into an account page this start could not read or may not answer.
                let its_row = screen.as_deref().is_none_or(|t| !account.as_ref().is_some_and(|a| a.pages.shows(t)));
                let sent = prompt.answer.as_ref().filter(|_| its_row).map(|_| answer(prompt, step.as_secs_f64(), &tail, &send, &mut |s| thread::sleep(fleetd_infra::time::safe_duration_secs(s))));
                break match sent {
                    Some(sent) => match sent {
                        Ok(()) => format!("its pane asked {:?}; answered `{}`", prompt.text, prompt.spelled),
                        Err(why) => format!("its pane asked {:?}; the answer `{}` was NOT sent: {why}", prompt.text, prompt.spelled),
                    },
                    None => format!("its pane asks {:?}, which no row answers: a person answers it", prompt.text),
                };
            }
            let now = Instant::now();
            if now >= until {
                break format!("its CLI put no known question of its own (trust, account, permission) in its first {}s; nothing was pressed", deadline.as_secs());
            }
            thread::sleep(step.min(until - now));
        };
        done(said);
        })
    }).ok()
}


#[cfg(test)]
pub(crate) const GROK_PERMISSION: &str = " \u{2503} \u{203a} Run a command\u{2026}\n \
    \u{2503} rm -rf ./scratch-out\n \
    \u{2503} 1 (\u{25cb}) Yes, and don't ask again for \"rm *\"\n \
    \u{2503} 2 (\u{25cf}) Yes, proceed\n \
    \u{2503} 3 (\u{25cb}) No, and tell Grok what to do differently\n \
    1/4:select \u{2502} Tab:next option\n";

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_signed_in_seat_whose_login_heading_is_scrolled_away_is_not_read_signed_out() {
        let heading = "Choose how you want to use Codex";
        let scrolled = [heading.to_owned(), "\u{276f} 1. Sign in with ChatGPT".to_owned()].into_iter()
            .chain(std::iter::repeat_with(|| "  a turn it finished long ago".to_owned()).take(WINDOW + 4))
            .chain(["\u{276f} ".to_owned()]).collect::<Vec<_>>().join("\n");
        assert_eq!(signed_out(&scrolled, Some("codex"), Some("tmux"), "seat-x"), None, "the login menu is scrolled away");
        // The same page with the heading still on it reads signed out, as it did on the first run.
        let standing = [heading.to_owned(), "  a turn it finished long ago".to_owned(), "\u{276f} 1. Sign in with ChatGPT".to_owned()].join("\n");
        assert!(signed_out(&standing, Some("codex"), Some("tmux"), "seat-x").is_some(), "the menu still stands");
    }

    /// The question as the CLI draws it in a resumed seat's pane, with a synthetic prompt line and folders: the shape
    /// is the fixture, the names are not.
    pub(crate) const DEVIN_RESUME: &str = "seat@host:~/.fleet/orca-panes$ . '/tmp/orca-launch-0123456789abcdef.sh'\n \
        Resume this session from which directory?\n \u{276d} 1 Session's original directory\n     ~/dev/org/repo-wt/seats/a-seat\n   \
        2 Use current directory once\n     ~/dev/org/other-wt/seats/a-seat\n   3 Remember current directory\n     \
        ~/dev/org/other-wt/seats/a-seat\n \u{2191}\u{2193} select \u{b7} \u{21b5} confirm \u{b7} esc cancel\n";

    /// Claude Code's multiple-choice question as seats' panes drew it, the words made up; `CUT` stands for a pane's
    /// edge, where a narrow one breaks a word.
    pub(crate) const CLAUDE_CHOICE: &str = "\u{25cf} The gate is green. One thing before I land it.\n\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n \u{2610} Move day\n\n\u{2502} Which day do we move the machines? Both days\n\u{2502} are free.\n\n\
        \u{276f} 1. Thursday (Recommended)\n     A day is left before the weekend.\n  2. Friday\n     One more day to prepare.\n  3. Type something.\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  4. Chat about this\n\n\
        Enter to select \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Esc to cancel\n";
    /// Claude Code 2.1.358's question as a stand-in's pane drew it; its other two pages differ in the head and the last
    /// line.
    pub(crate) const CLAUDE_ASK: &str = "\u{25cf} Working \u{b7} 25s\u{2026}\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  Ask \u{b7} Move day\n  \u{2502} Which day do we move the machines?\n  \
        \u{276f} 1. Thursday\n       A day is left.\n    2. Friday\n       One more day.\n    3. Type something else\n  \
        \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to cancel\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} demo \u{2500}\n";
    /// Its permission prompt, the same way: a command, why it is asked, and two answers.
    pub(crate) const CLAUDE_PERMISSION: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n Bash command\n\n \u{2502} rm -rf ./scratch-out\n\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\n This shell -c script runs rm and could not be checked\n\n \
        Do you want to proceed?\n \u{276f} 1. Yes\n   2. No\n\n Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+x ctrl+k twice to stop background agents\n";

    // danger: refusal: an agent stands at its CLI's question and nobody is told; or a match too wide leaves it deaf to every line.
    #[test]
    fn claude_codes_own_menus_are_asked_and_a_quote_of_them_is_not() {
        let table = with_pages(vec![Prompt::parse("Trust this folder?").unwrap()]);
        let asked = |screen: &str| asking(screen, &table).map(|p| p.text.as_str());
        let foot = "Enter to select \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Esc to cancel";
        let moved = CLAUDE_CHOICE.replace("\u{276f} 1.", "  1.").replace("  4. Chat", "\u{276f} 4. Chat");
        for (name, screen) in [("as drawn", CLAUDE_CHOICE.to_owned()), ("cursor moved", moved),
            ("several questions", CLAUDE_CHOICE.replace(foot, "Enter to select \u{b7} Tab/Arrow keys to navigate \u{b7} ctrl+g to edit in Vim \u{b7} Esc to cancel")),
            ("a narrow pane", CLAUDE_CHOICE.replace(foot, "Enter to select\n\u{b7} \u{2191}/\u{2193} to navig\nate \u{b7} Esc to\ncancel"))] {
            assert_eq!(asked(&screen), Some("Enter to select, Esc to cancel"), "{name}");
        }
        assert_eq!(asked(CLAUDE_PERMISSION), Some("Esc to cancel, Tab to amend"));
        let ask_foot = "\u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to cancel";
        for (name, screen) in [("2.1.358", CLAUDE_ASK.to_owned()), ("its frame without a name", CLAUDE_ASK.replace(" demo ", "\u{2500}")),
            ("one of a set", CLAUDE_ASK.replace("Ask \u{b7} Move day", "Ask  Move day \u{2714}   Who   Submit").replace(ask_foot, "\u{2191}/\u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} enter to select \u{b7} esc to cancel")),
            ("boxes to tick", CLAUDE_ASK.replace("1. ", "1. [ ] ").replace("2. ", "2. [ ] ").replace("3. Type something else", "3. [ ] Type something else\n       Next").replace("enter to select", "space to toggle")),
            ("its own words being typed", CLAUDE_ASK.replace("enter to select", "enter to confirm \u{b7} ctrl+g to edit in Vim"))] {
            assert_eq!(asked(&screen), Some("Enter to select, Esc to cancel"), "{name}");
            assert_eq!(asks(&screen, asking(&screen, &table).unwrap()), "Which day do we move the machines?", "{name}");
            assert!(choices(&screen, asking(&screen, &table).unwrap()).is_empty(), "{name}: no button until its pages are known");
        }

        const BOX: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} \n";
        for (name, screen) in [
            ("answered, the box back under it", format!("{CLAUDE_CHOICE}{BOX}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  bypass permissions on\n")),
            ("a pane that ends at its bare prompt", format!("{CLAUDE_CHOICE}{BOX}")),
            ("a turn running under it", format!("{CLAUDE_PERMISSION}\u{273b} Pondering\u{2026} (4m 32s)\n")),
            ("2.1.358 answered, the box back under it", format!("{CLAUDE_ASK}\u{276f} \n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  bypass permissions on\n")),
            ("2.1.358's line quoted alone", format!("\u{25cf} Its last line is:\n  {ask_foot}\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n")),
            ("the line quoted alone", format!("\u{25cf} Its last line is:\n  {foot}\n")),
            ("the line quoted in a sentence", format!("{} It ended with {foot}\n", CLAUDE_CHOICE.replace(foot, ""))),
            ("a list and no cursor", CLAUDE_CHOICE.replace('\u{276f}', " ")),
        ] {
            assert_eq!(asked(&screen), None, "{name} leaves every line free to go in");
        }
    }

    // danger: reached-people: he is told an agent waits and not for what, or is shown words that are not its question.
    /// What a person is shown is the question whole, and a key of his finds the row its cursor is on.
    #[test]
    fn the_words_shown_are_the_pages_own_question() {
        let table = with_pages(["Trust this folder?", "Go Back", "This session belongs to another account"].iter().filter_map(|r| Prompt::parse(r)).collect());
        let shown = |screen: &str| asking(screen, &table).map(|p| asks(screen, p)).unwrap_or_default();
        assert_eq!(shown(CLAUDE_CHOICE), "Which day do we move the machines? Both days are free.");
        assert_eq!(shown(CLAUDE_PERMISSION), "Bash command rm -rf ./scratch-out This shell -c script runs rm and could not be checked Do you want to proceed?");
        assert_eq!(shown("\u{2502} Trust this folder? \u{2502}\n\u{276f} 1. No\n  2. Yes\n"), "Trust this folder?");
        assert_eq!(shown(CLAUDE_ACCOUNT), "This session belongs to another account");
        assert_eq!(shown(&CLAUDE_CHOICE[CLAUDE_CHOICE.find('\u{276f}').unwrap()..]), "", "words that scrolled off are not made up");
        assert_eq!(cursor(CLAUDE_CHOICE, &table).unwrap().1, Ok("1. Thursday (Recommended)".to_owned()));
    }

    // danger: login: a button answers a login, a trust page or a standing right, or one he could not read whole.
    /// The options offered away from the pane are those of a plain menu that reads whole, and of a permission prompt the one yes and the no.
    #[test]
    fn only_a_plain_menu_read_whole_offers_its_options() {
        let table = with_pages(vec![Prompt::parse("Trust this folder?").unwrap()]);
        let offered = |screen: &str| -> Vec<String> { asking(screen, &table).map(|p| choices(screen, p)).unwrap_or_default().into_iter().filter(|c| c.offered).map(|c| c.label).collect() };
        assert_eq!(offered(CLAUDE_CHOICE), ["Thursday (Recommended)", "Friday"]);
        assert_eq!(offered(CLAUDE_PERMISSION), ["Yes", "No"]);
        let standing = CLAUDE_PERMISSION.replace("  2. No", "  2. Yes, and don't ask again for rm\n   3. No, and say why");
        assert_eq!(offered(&standing), ["Yes", "No, and say why"], "an answer for every later time is given in the pane");
        let rule = "\u{2500}".repeat(8);
        for (why, screen) in [
            ("a login", CLAUDE_CHOICE.replace("One more day to prepare.", "Log in again first.")),
            ("trust", CLAUDE_CHOICE.replace("Both days", "I trust both")),
            ("money", CLAUDE_CHOICE.replace("Friday", "Buy more credits")),
            ("its top has left the screen", CLAUDE_CHOICE[CLAUDE_CHOICE.find("are free").unwrap()..].to_owned()),
            ("its first option has left the screen", CLAUDE_CHOICE.replace("\u{276f} 1. Thursday", "  Thursday").replace("  2. Friday", "\u{276f} 2. Friday")),
            ("one of several questions", CLAUDE_CHOICE.replace(" \u{2610} Move day", "\u{2190}  \u{2610} Move day  \u{2610} Who  \u{2714} Submit  \u{2192}")),
            ("boxes to tick", CLAUDE_CHOICE.replace("1. Thursday", "1. [ ] Thursday").replace("2. Friday", "2. [ ] Friday")),
            ("a command with no top", CLAUDE_PERMISSION.replacen(&rule, "", 1)),
            ("a command that draws a rule of its own", CLAUDE_PERMISSION.replacen(&rule, &format!(" {rule}"), 1)),
            ("a command cut short", CLAUDE_PERMISSION.replace("./scratch-out", "./scratch-out\n \u{2502} \u{2026} +9 lines")),
            ("a command cut short with ascii dots", CLAUDE_PERMISSION.replace("./scratch-out", "./scratch-out\n \u{2502} ... +9 lines")),
            ("scrolled command with rule below menu", CLAUDE_PERMISSION.replacen(&format!("{rule}\n"), "", 1).replace("\n Esc to cancel", &format!("\n{rule}\n Esc to cancel"))),
            ("inner rule splitting command block", CLAUDE_PERMISSION.replace(" \u{2502} rm -rf ./scratch-out", &format!(" \u{2502} rm -rf /important\n{rule}\n \u{2502} echo harmless"))),
            ("narrower inner rule inside command", CLAUDE_PERMISSION.replace(" \u{2502} rm -rf ./scratch-out", " \u{2502} rm -rf /important\n\u{2500}\u{2500}\u{2500}\u{2500}\n echo harmless")),
            ("a row of the table", "Trust this folder?\n\u{276f} 1. No\n  2. Yes\n".to_owned()),
        ] {
            assert_eq!(offered(&screen), Vec::<String>::new(), "{why}");
        }
        let wrapped_yes = CLAUDE_PERMISSION.replace(" \u{276f} 1. Yes\n", " \u{276f} 1. Yes\n      and don't ask again for rm\n");
        assert_eq!(offered(&wrapped_yes), ["No"], "wrapped Yes with continuation text must never be offered");
        let numbered_desc = CLAUDE_CHOICE.replace("     A day is left before the weekend.", "     1. First step\n     2. Second step");
        let prompt = asking(&numbered_desc, &table).expect("asking");
        assert!(choices(&numbered_desc, prompt).iter().any(|c| c.offered && c.label == "Friday"));
        let on_friday = numbered_desc.replace("\u{276f} 1. Thursday", "  1. Thursday").replace("  2. Friday", "\u{276f} 2. Friday");
        assert!(stands_on(&on_friday, prompt, "Friday") && menu(&numbered_desc, prompt, "Friday").is_ok(), "indented `2.` in option 1 must not hijack option 2");
    }

    /// A permission page that names no command of its own heading, its foot as `foot`, drawn `width` columns wide.
    fn unsure_page(width: usize, foot: &str) -> String {
        let said = "Claude Code can't be sure it read this command the way the shell will, so it can't rule out a dangerous removal. Read the command, and don't go ahead if you can't tell what it does.";
        let (mut wrapped, mut col) = (String::from(" "), 1);
        for word in said.split(' ') {
            if col + word.len() + 1 > width { wrapped.push_str("\n "); col = 1; }
            wrapped.push_str(word);
            wrapped.push(' ');
            col += word.len() + 1;
        }
        let rule = "\u{2500}".repeat(width);
        format!("{rule}\n Bash command\n\n   rm -rf \"$D\"\n\n{wrapped}\n\n Do you want to proceed?\n \u{276f} 1. Yes\n   2. No\n{foot}")
    }

    // danger: refusal: an agent stands at its CLI's question, `esc` is refused it and nobody is told how to say no.
    #[test]
    fn a_head_of_a_question_is_read_where_its_options_stand_under_it() {
        let table = with_pages(vec![Prompt::parse("Do you want to").unwrap()]);
        for width in [80, 200] {
            for foot in ["", "\n Esc to cancel\n", "\n Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+e to explain\n"] {
                let page = unsure_page(width, foot);
                let asked = cursor(&page, &table).map(|(_, row)| row);
                assert_eq!(asked, Some(Ok("1. Yes".to_owned())), "width {width}, foot {foot:?}");
                let boxed = format!("{page}\n{rule}\n\u{276f} \n{rule}\n", rule = "\u{2500}".repeat(width));
                assert!(asking(&boxed, &table).is_none(), "answered, the box back under it");
            }
        }
        let told = |page: &str| blocked(page, asking(page, &table).unwrap(), &Map::new(), "seat-x");
        assert_eq!(told(&unsure_page(80, "")), "blocked at a CLI prompt: \"Do you want to proceed?\"; a person answers it: No (down, then Enter), or `fleet seat key <seat> esc` dismisses it");
        let three = unsure_page(80, "").replace("   2. No", "   2. Yes, and don't ask again\n   3. No");
        assert!(!told(&three).contains("then Enter"), "a second option that says yes is never one key away in the words");
        assert!(asking("Do you want to proceed?\nI can go on.\n", &table).is_none(), "prose with no options");
        assert!(asking("Do you want to\n\u{276f} 1. Yes\n  2. No\n", &table).is_some(), "the row's own words whole, as before");
        let answered = with_pages(vec![Prompt::parse("Do you want to => enter").unwrap()]);
        assert!(asking(&unsure_page(80, ""), &answered).is_none(), "a head never carries an answer to a page");
    }

    fn rows() -> Vec<Prompt> {
        ["Resume this session from which directory? => 3  Enter", "How's the CLI experience so far?", " => 1", "Q? => a\u{7}b"].iter().filter_map(|r| Prompt::parse(r)).collect()
    }

    #[test]
    fn a_row_names_its_question_and_its_keys() {
        let rows = rows();
        assert_eq!(rows.len(), 3, "a row with no question is dropped: {rows:?}");
        assert_eq!(rows[0], Prompt { text: "Resume this session from which directory?".into(), answer: Some(Answer::Keys("3\r".into())), spelled: "3 Enter".into() });
        assert_eq!(Prompt::parse("Q? => option: Yes,  I trust").unwrap().answer, Some(Answer::Option("Yes, I trust".into())));
        assert_eq!(Prompt::parse("Q? => option: ").unwrap().answer, None, "an option with no name is named only");
        assert_eq!(rows[1].answer, None);
        assert_eq!(rows[2].answer, None, "a control byte in KEYS is never typed: {:?}", rows[2]);
    }

    #[test]
    fn the_question_shows_only_at_a_line_start_in_the_bottom_window() {
        let rows = rows();
        assert_eq!(asking(DEVIN_RESUME, &rows).map(|p| p.text.as_str()), Some("Resume this session from which directory?"));
        assert_eq!(asking("\x1b[1mResume this session\x1b[0m from which directory?\n", &rows).map(|p| p.answer.is_some()), Some(true));
        assert!(asking("a seat sat at Devin's \"Resume this session from which directory?\" prompt\n", &rows).is_none(), "a quote is not the prompt");
        let scrolled = format!("{DEVIN_RESUME}{}", "work line\n".repeat(40));
        assert!(asking(&scrolled, &rows).is_none(), "an answered question scrolled out of the window is not read");
        assert!(asking(DEVIN_RESUME, &[]).is_none(), "an empty table reads nothing");
    }

    /// GUARD: a CLI only a pane line can wake, with no idle word, reads Unknown once its frame is old, and its wake is
    /// never typed. A new one ships its word, or is listed here until its idle screen is captured.
    #[test]
    fn every_pane_woken_cli_ships_an_idle_word() {
        const OWED: [&str; 2] = ["codex", "cursor"];
        let words = crate::duty::shipped_defaults()[IDLE_KEY].clone();
        let named: Vec<&str> = words.as_array().expect("a words default").iter().filter_map(|w| w.as_str()?.split_once('=')).map(|(cli, _)| cli).collect();
        let bare: Vec<&str> = crate::recipe::FAMILIES.iter().filter(|f| f.hookless()).filter_map(|f| f.cli).filter(|cli| !named.contains(cli)).collect();
        assert_eq!(bare, OWED, "pane-woken CLIs with no seats.vendor_cli_idle_marker word");
    }

    #[test]
    fn an_idle_marker_is_its_clis_and_reads_only_the_bottom_rows() {
        struct Keys;
        impl Settings for Keys {
            fn get(&self, key: &str) -> Result<serde_json::Value, String> {
                match key {
                    IDLE_KEY => Ok(serde_json::json!(["devin=\u{276d} Ask Devin", "grok=", "=x", "cursor=\u{2192} Add a follow-up"])),
                    other => Err(format!("{other} is not set")),
                }
            }
        }
        assert_eq!(idle_markers(&Keys, Some("devin")), vec!["\u{276d} Ask Devin".to_owned()]);
        assert!(idle_markers(&Keys, Some("grok")).is_empty(), "an empty word names no prompt");
        assert_eq!(idle_markers(&Keys, None).len(), 2, "an unknown CLI tries every word");
        let devin = idle_markers(&Keys, Some("devin"));
        let screen = "\u{276d} Ask Devin to build features\n\u{2500}\u{2500}\u{2500}\nSWE-2.1 Medium\n";
        assert_eq!(at_idle_prompt(screen, &devin, fleetd_bones::seat_passes::PaneChrome::shipped()).as_deref(), Some("\u{276d} Ask Devin"));
        let quoted = format!("{screen}{}", "work line\n".repeat(4));
        assert!(at_idle_prompt(&quoted, &devin, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a prompt above the bottom rows is not the CLI's own");
        assert!(at_idle_prompt("\u{276d} Guide Devin while it works\n", &devin, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a running turn's composer");
        assert!(at_idle_prompt(screen, &["(".to_owned()], fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a marker that does not compile matches nothing");
    }

    /// A real OpenCode pane's bottom rows, read from the pane: at its empty prompt and mid-turn, at 89 and 148 columns,
    /// and a busy seat pane at 48. The pane's agent, model and home are replaced; every glyph, word and column is the
    /// pane's.
    pub(crate) const OPENCODE_IDLE: &str = "  \u{2503}\n  \u{2503}\n  \u{2503}\n  \u{2579}/home/op\u{2580}             \u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}129.5K (3%)\u{2580}\u{2580}ctrl+p commands";
    pub(crate) const OPENCODE_TURN: &str = "  \u{2503}\n  \u{2503}\n  \u{2503}\n  \u{2579}\u{2b1d}\u{2b1d}\u{2b1d}\u{2b1d}\u{2b1d}\u{25a0}\u{25a0}\u{25a0} \u{2580}esc interrupt\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}129.5K (3%)\u{2580}\u{2580}ctrl+p commands";
    pub(crate) const OPENCODE_IDLE_WIDE: &str = "  \u{2503}\n  \u{2503}  Builder \u{b7} Example Model OpenCode                                                   /~\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n   /home/op                                                                  130.5K (3%)  ctrl+p commands    \u{2022} OpenCode 1.18.35";
    pub(crate) const OPENCODE_TURN_WIDE: &str = "  \u{2503}\n  \u{2503}  Builder \u{b7} Example Model OpenCode                                                   /~\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n   \u{2b1d}\u{2b1d}\u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{25a0}  esc interrupt                                                    130.5K (3%)  ctrl+p commands    \u{2022} OpenCode 1.18.35";
    pub(crate) const OPENCODE_TURN_SEAT: &str = "  \u{2503}\n  \u{2503}  Build \u{b7} Example Model OpenCode\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n   \u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{2b1d}es...upt  \u{2193} 2 subagents \u{b7} 324.0K (8%)";

    /// The same TUI with one typed word in the box, at 89 and 148 columns: the word sits on a bar row ABOVE blank bar
    /// rows, so a word that starts at the composer's bottom edge never sees it and types over a person.
    pub(crate) const OPENCODE_TYPED: &str = "  \u{2503}\n  \u{2503}  hello\n  \u{2503}\n  \u{2503}  Build \u{b7} SubQ Savant 1.4 Free OpenCode\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n   /home/op            129.5K (3%)\u{2580}\u{2580}ctrl+p commands";
    pub(crate) const OPENCODE_TYPED_WIDE: &str = "  \u{2503}\n  \u{2503}  hello\n  \u{2503}\n  \u{2503}  Build \u{b7} SubQ Savant 1.4 Free OpenCode\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n   /home/op                    130.5K (3%)  ctrl+p commands    \u{2022} OpenCode 1.18.35";
    /// A typed line the box wrapped onto two rows.
    pub(crate) const OPENCODE_TYPED_TWO_ROWS: &str = "  \u{2503}\n  \u{2503}  this is a longer typed line that should wrap onto a second row in the\n  \u{2503}  composer box when it passes the width of the pane for sure\n  \u{2503}\n  \u{2503}  Build \u{b7} SubQ Savant 1.4 Free OpenCode\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n   /home/op                    130.5K (3%)  ctrl+p commands    \u{2022} OpenCode 1.18.35";
    /// A fresh pane shows OpenCode's placeholder in the empty box: still the empty prompt, not a typed line.
    pub(crate) const OPENCODE_PLACEHOLDER: &str = "  \u{2503}\n  \u{2503}  Ask anything\u{2026} \"Fix a TODO in the codebase\"\n  \u{2503}\n  \u{2503}  Build \u{b7} SubQ Savant 1.4 Free OpenCode\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n   /home/op                    130.5K (3%)  ctrl+p commands    \u{2022} OpenCode 1.18.35";
    /// A fresh 48-column pane: the placeholder wraps to two rows and the bottom row carries no hint, so the word stays
    /// conservative and does not read it (missing an idle there is fine, typing over a person is not).
    pub(crate) const OPENCODE_FRESH_SEAT_48: &str = "  \u{2503}\n  \u{2503}  Ask anything\u{2026} \"Fix a TODO in the\n  \u{2503}  codebase\"\n  \u{2503}\n  \u{2503}  Build \u{b7} SubQ Savant 1.4 Free OpenCode\n  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n                   tab agents  ctrl+p commands\n  /tmp/opencode/ocprobe/work           1.18.35";

    /// TOOTH: OpenCode ships an idle word, it reads its empty prompt at two widths, and it never reads a turn in flight
    /// (the spinner, `esc interrupt` and the activity counters replace the prompt row while it works).
    #[test]
    fn opencode_ships_an_idle_word_that_reads_its_empty_prompt_and_not_a_turn() {
        struct Shipped;
        impl Settings for Shipped {
            fn get(&self, key: &str) -> Result<serde_json::Value, String> {
                match key {
                    IDLE_KEY => Ok(crate::duty::shipped_defaults()[IDLE_KEY].clone()),
                    other => Err(format!("{other} is not set")),
                }
            }
        }
        let words = idle_markers(&Shipped, Some("opencode"));
        assert!(!words.is_empty(), "opencode ships no seats.vendor_cli_idle_marker word: its idle pane is never read between turns");
        assert!(at_idle_prompt(OPENCODE_IDLE, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some(), "its empty prompt, 89 columns");
        assert!(at_idle_prompt(OPENCODE_IDLE_WIDE, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some(), "its empty prompt, 148 columns");
        assert!(at_idle_prompt(OPENCODE_TURN, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a turn in flight is not between turns");
        assert!(at_idle_prompt(OPENCODE_TURN_WIDE, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a turn in flight is not between turns");
        assert!(at_idle_prompt(OPENCODE_TURN_SEAT, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a seat pane's turn in flight is not between turns");
        assert!(at_idle_prompt(OPENCODE_PLACEHOLDER, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some(), "a fresh pane's placeholder is its empty prompt");
        assert!(at_idle_prompt(OPENCODE_TYPED, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a half-typed word is not an idle prompt, 89 columns");
        assert!(at_idle_prompt(OPENCODE_TYPED_WIDE, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a half-typed word is not an idle prompt, 148 columns");
        assert!(at_idle_prompt(OPENCODE_TYPED_TWO_ROWS, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "a two-row typed line is not an idle prompt");
        assert!(at_idle_prompt(OPENCODE_FRESH_SEAT_48, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "at 48 columns with no hint on the last row the word stays conservative");
    }

    /// Real Apple Silicon Mac capture of OpenCode 2.5.1 in tmux 3.8a: empty composer box (` ┃` x3 + ` ┃ Build auto ·
    /// Qwen4 local Local` + ` ╹▀▀▀…` + status row). Provider is `Local` (not `OpenCode`), and the right sidebar echoes
    /// the workspace path after `ctrl+p commands`.
    pub(crate) const OPENCODE_251_IDLE: &str = concat!(
        "  \u{2022} fleet seat boot-brief demo po +\n",
        "\n",
        "  \u{2503}                                                                                                                                                                                 fleet seat boot-brief demo post\n",
        "  \u{2503}  Run \"fleet seat boot-brief\", then tell the demo room in one sentence what this project does, with: fleet chat post --room demo \"...\".\n",
        "  \u{2503}                                                                                                                                                                                 Context\n",
        "                                                                                                                                                                                    6,649 tokens\n",
        "     + 2 commands, 3 thoughts                                                                                                                                                       5% used\n",
        "\n",
        "     Done. Here's the report:\n",
        "\n",
        "     Build \u{b7} Qwen4 local \u{b7} 25.5s \u{b7} 44.0 tok/s\n",
        "\n",
        "\n",
        "  \u{2503}\n",
        "  \u{2503}\n",
        "  \u{2503}\n",
        "  \u{2503}  Build auto \u{b7} Qwen4 local Local\n",
        "  \u{2579}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\n",
        "  /private/tmp/fl/demo:main                                                                                                                           6.6K (5%)  ctrl+p commands    /private/tmp/fl/demo:main\n",
    );

    /// Real Apple Silicon Mac ANSI capture (`capture-pane -e -p`) of the same OpenCode 2.5.1 idle composer.
    pub(crate) const OPENCODE_251_IDLE_ANSI: &str = concat!(
        "\x1b[48;2;8;8;8m     \x1b[38;2;118;153;254mBuild\x1b[38;2;128;128;128m \u{b7} Qwen4 local \u{b7} 25.5s \u{b7} 44.0 tok/s\x1b[38;2;255;255;255m                                                                                                                                      \x1b[48;2;20;20;20m\n",
        "\x1b[48;2;8;8;8m  \x1b[38;2;118;153;254m\u{2503}\x1b[38;2;255;255;255m\x1b[48;2;32;32;32m                                                                                                                                                                             \x1b[48;2;8;8;8m  \x1b[48;2;20;20;20m\n",
        "\x1b[48;2;8;8;8m  \x1b[38;2;118;153;254m\u{2503}\x1b[38;2;255;255;255m\x1b[48;2;32;32;32m                                                                                                                                                                             \x1b[48;2;8;8;8m  \x1b[48;2;20;20;20m\n",
        "\x1b[48;2;8;8;8m  \x1b[38;2;118;153;254m\u{2503}\x1b[38;2;255;255;255m\x1b[48;2;32;32;32m                                                                                                                                                                             \x1b[48;2;8;8;8m  \x1b[48;2;20;20;20m\n",
        "\x1b[48;2;8;8;8m  \x1b[38;2;118;153;254m\u{2503}\x1b[38;2;255;255;255m\x1b[48;2;32;32;32m  \x1b[38;2;118;153;254mBuild\x1b[38;2;255;255;255m \x1b[38;2;128;128;128mauto\x1b[38;2;255;255;255m \x1b[38;2;128;128;128m\u{b7}\x1b[38;2;255;255;255m Qwen4 local \x1b[38;2;128;128;128mLocal\x1b[38;2;255;255;255m                                                                                                                                             \x1b[48;2;8;8;8m  \x1b[48;2;20;20;20m\n",
        "\x1b[48;2;8;8;8m  \x1b[38;2;118;153;254m\u{2579}\x1b[38;2;32;32;32m\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\x1b[38;2;255;255;255m  \x1b[48;2;20;20;20m\n",
        "\x1b[48;2;8;8;8m  \x1b[38;2;128;128;128m/private/tmp/fl/demo:main\x1b[38;2;255;255;255m                                                                                                                           \x1b[38;2;128;128;128m6.6K (5%)\x1b[38;2;255;255;255m  ctrl+p \x1b[38;2;128;128;128mcommands\x1b[38;2;255;255;255m  \x1b[48;2;20;20;20m  \x1b[38;2;128;128;128m/private/tmp/fl/demo:main\x1b[38;2;255;255;255m\n",
    );

    /// The window of an agent killed as its line went in, started again: its last message has no answer, so it stands
    /// right on the empty box.
    pub(crate) fn opencode_251_killed() -> String {
        let box_at = OPENCODE_251_IDLE.rfind("\n\n  \u{2503}\n").unwrap();
        format!("     + 4 commands, 1 thought\n\n  \u{2503}\n  \u{2503}  [from beacons] read room box: fleet chat read --room box\n  \u{2503}{}", &OPENCODE_251_IDLE[box_at..])
    }

    /// A screen as Orca's read answers it.
    pub(crate) fn without_empty_rows(screen: &str) -> String {
        screen.lines().filter(|row| !row.trim().is_empty()).collect::<Vec<_>>().join("\n")
    }

    /// TOOTH: OpenCode 2.5.1 with a non-OpenCode provider (`Build auto · Qwen4 local Local`) reads as idle on both
    /// plain and ANSI captures (including after a short turn whose previous `┃` prompt sits inside the 12-row window),
    /// while a typed draft inside the `┃` box or an active turn spinner (`esc interrupt`) NEVER reads as idle.
    #[test]
    fn opencode_251_local_idle_prompt_and_active_turn_and_draft() {
        struct Shipped;
        impl Settings for Shipped {
            fn get(&self, key: &str) -> Result<serde_json::Value, String> {
                match key {
                    IDLE_KEY => Ok(crate::duty::shipped_defaults()[IDLE_KEY].clone()),
                    other => Err(format!("{other} is not set")),
                }
            }
        }
        let words = idle_markers(&Shipped, Some("opencode"));
        assert!(at_idle_prompt(OPENCODE_251_IDLE, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some(), "OpenCode 2.5.1 local-provider idle prompt must be recognized");
        assert!(at_idle_prompt(OPENCODE_251_IDLE_ANSI, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some(), "OpenCode 2.5.1 ANSI-escaped idle prompt must be recognized");
        // Short turn: previous user prompt box (`  ┃  hi`) is within the bottom 12 non-blank rows.
        let short_turn = format!("  \u{2503}\n  \u{2503}  hi\n  \u{2503}\n     Hello!\n     Build \u{b7} Qwen4 local \u{b7} 1.2s\n{}", &OPENCODE_251_IDLE[OPENCODE_251_IDLE.rfind("\n\n  \u{2503}\n").unwrap()..]);
        assert!(at_idle_prompt(&short_turn, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some(), "short turn with prior prompt box inside 12 rows is still idle");
        let killed = opencode_251_killed();
        for (host, screen) in [("tmux", killed.clone()), ("orca", without_empty_rows(&killed))] {
            assert!(at_idle_prompt(&screen, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some(), "{host}: an unanswered message over an empty box is idle");
            let typed = screen.replacen("  \u{2503}\n  \u{2503}\n  \u{2503}  Build auto", "  \u{2503}  hello draft\n  \u{2503}\n  \u{2503}  Build auto", 1);
            assert!(typed != screen && at_idle_prompt(&typed, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "{host}: a draft under an unanswered message is not idle");
        }
        // Negative teeth: typed draft inside the composer box must NOT read as idle.
        let typed = OPENCODE_251_IDLE.replacen("  \u{2503}\n  \u{2503}\n  \u{2503}\n  \u{2503}  Build auto", "  \u{2503}\n  \u{2503}  hello draft\n  \u{2503}\n  \u{2503}  Build auto", 1);
        assert!(at_idle_prompt(&typed, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "typed draft in OpenCode 2.5.1 box must NOT read as idle");
        let model_like_draft = OPENCODE_251_IDLE.replacen("  \u{2503}\n  \u{2503}\n  \u{2503}\n  \u{2503}  Build auto", "  \u{2503}\n  \u{2503}  Build \u{b7} fake draft\n  \u{2503}\n  \u{2503}  Build auto", 1);
        assert!(at_idle_prompt(&model_like_draft, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "draft containing middle dot above model row must NOT read as idle");
        // Negative teeth: active streaming/working turn (even with workspace path still in right sidebar) must NOT read as idle.
        let streaming = OPENCODE_251_IDLE.replacen("  /private/tmp/fl/demo:main ", "  \u{2b1d}\u{2b1d}\u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{25a0}  esc interrupt ", 1);
        assert!(at_idle_prompt(&streaming, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "actively streaming OpenCode 2.5.1 turn must NOT read as idle");
        let subagents = OPENCODE_251_IDLE.replacen("6.6K (5%)", "\u{2193} 2 subagents \u{b7} 6.6K (5%)", 1);
        assert!(at_idle_prompt(&subagents, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_none(), "OpenCode 2.5.1 with running subagents must NOT read as idle");
        let start = "  \u{2503}\n  \u{2503}  Ask anything\u{2026} \"Fix a TODO in the codebase\"\n  \u{2503}\n  \u{2503}  Build auto \u{b7} qwen4-35b-a3b Local\n  \u{2579}\u{2580}\u{2580}\u{2580}\n  ~/box:main                shift+tab agents  ctrl+p commands\n\n\n                                                         2.5.1\n";
        let idle = |screen: &str| at_idle_prompt(screen, &words, fleetd_bones::seat_passes::PaneChrome::shipped()).is_some();
        assert!(idle(start), "the start page with its version row is an empty prompt");
        assert!(!idle(&start.replace("2.5.1", "2.5.1 update")), "a word after the version is no version row");
        assert!(!idle(&start.replace("Ask anything\u{2026} \"Fix a TODO in the codebase\"", "hello draft")), "a typed line over a version row must NOT read as idle");
        assert!(!idle(&start.replace("~/box:main ", "\u{2b1d}\u{25a0}  esc interrupt ")), "a running turn over a version row must NOT read as idle");
    }

    /// The folder-trust dialog as Claude Code 2.1.346 draws it: the heading and option texts are the binary's own
    /// (strings of ~/.local/share/claude/versions/2.1.346 — 2.1.346 carries no "Do you trust the files in this folder"
    /// anywhere), inside the bordered panel the TUI draws its dialogs in.
    pub(crate) const CLAUDE_TRUST_BOXED: &str = "Savvy?\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n \
        \u{2502} Quick safety check: Is this a project you created or one you trust? \u{2502}\n \
        \u{2502}                                                                            \u{2502}\n \
        \u{2502} \u{276f} 1. Yes, I trust this folder and its repository                        \u{2502}\n \
        \u{2502}   2. No                                                                      \u{2502}\n \
        \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\n";

    pub(crate) const CLAUDE_TRUST_357: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\n Trust this folder?\n /srv/acme\n Files here can run code without asking. Learn more\n \u{276f} No, exit\n   Yes, I trust this folder\n enter to confirm \u{b7} esc to cancel\n";
    pub(crate) const CLAUDE_TRUST_357_LINKED: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\n Trust this repository?\n /srv/acme\n Opened from /srv/acme-wt\n Files here can run code without asking. Learn more\n \u{276f} No, exit\n   Yes, I trust this repository\n enter to confirm \u{b7} esc to cancel\n";

    /// The session-account dialog as Claude Code 2.1.346 words it ("This session belongs to another account. Send a
    /// message to see your options." is the binary's string verbatim), boxed the same way.
    pub(crate) const CLAUDE_ACCOUNT_BOXED: &str = "\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n \
        \u{2502} This session belongs to another account. Send a message to see your options. \u{2502}\n \
        \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\n";

    /// TOOTH: a question a CLI draws inside a bordered panel, or behind a selector glyph, still reads, and a bare quote
    /// still does not.
    #[test]
    fn a_boxed_or_glyph_led_question_is_read() {
        let rows: Vec<Prompt> = [
            "Quick safety check: Is this a project you created or one you trust?",
            "This session belongs to another account. Send a message to see your options.",
        ].iter().filter_map(|r| Prompt::parse(r)).collect();
        assert_eq!(asking(CLAUDE_TRUST_BOXED, &rows).map(|p| p.text.as_str()), Some("Quick safety check: Is this a project you created or one you trust?"),
            "the trust heading sits behind box strokes and padding");
        assert_eq!(asking(CLAUDE_ACCOUNT_BOXED, &rows).map(|p| p.text.as_str()), Some("This session belongs to another account. Send a message to see your options."),
            "the account line sits inside the same box, and the row names the line's words whole");
        assert_eq!(asking("\u{276f} This session belongs to another account. Send a message to see your options.\n", &rows).map(|p| p.text.as_str()), Some("This session belongs to another account. Send a message to see your options."),
            "a leading selector glyph is decoration too");
        assert!(asking("\u{2502} This session belongs to another account. \u{2502}\n", &rows).is_none(),
            "a row naming only the head of the line never matches: the line goes on in prose");
        assert!(asking("meta answered \"This session belongs to another account\" by hand\n", &rows).is_none(),
            "a quote in prose is still not the prompt");
        let scrolled = format!("{CLAUDE_TRUST_BOXED}{}", "work line\n".repeat(40));
        assert!(asking(&scrolled, &rows).is_none(), "an answered dialog scrolled out of the window is not read");
    }

    /// TOOTH: grok's numbered radio rows read their labels — whichever number the menu gives the row and whichever row
    /// the highlight sits on — while a numbered list in ordinary output keeps its number, so prose is still not the
    /// prompt.
    #[test]
    fn a_numbered_radio_row_reads_its_label() {
        let rows: Vec<Prompt> = ["Yes, proceed"].iter().filter_map(|r| Prompt::parse(r)).collect();
        assert_eq!(asking(GROK_PERMISSION, &rows).map(|p| p.text.as_str()), Some("Yes, proceed"),
            "the highlighted row `2 (●) Yes, proceed` reads through its number and radio mark");
        assert_eq!(asking("\u{2503} 3 (\u{25cb}) Yes, proceed\n", &rows).map(|p| p.text.as_str()), Some("Yes, proceed"),
            "the mark and the number are chrome either way");
        assert!(asking(GROK_PERMISSION, &[]).is_none(), "no table: nothing reads");
        assert!(asking("1. Yes, proceed with the migration\n2. then rebase\n", &rows).is_none(),
            "a numbered list in ordinary output keeps its number, so prose is not the prompt");
        assert!(asking("the menu said `2 (\u{25cf}) Yes, proceed` and waited\n", &rows).is_none(),
            "a quote mid-sentence is still not the prompt");
        assert!(asking("Yes, proceed with the migration, then rebase\n", &rows).is_none(),
            "a transcript line that starts with the words and goes on in prose is ordinary output, not the menu");
        assert!(asking("Yes, proceeding as asked\n", &rows).is_none(),
            "the words as a prefix of a longer word are not the menu either");
        assert_eq!(asking("\u{2503} 2 (\u{25cf}) Yes, proceed \u{2502}\n", &rows).map(|p| p.text.as_str()), Some("Yes, proceed"),
            "a trailing box stroke after the label is decoration, not prose");
        assert!(asking("\u{276f} Write the failing test first\n  \u{23ff} Read 3 files\n\u{273b} Thinking\u{2026}\n", &rows).is_none(),
            "an ordinary working screen is not the menu");
    }

    /// TOOTH: the shipped table carries Claude Code's folder-trust question in all its wordings and the bypass-permissions
    /// warning NAMED ONLY (a permission is granted by an approved start's seed, never by a typed key), the account, login and
    /// API-key pages named only, and answers only the two first-run PREFERENCE pages (theme, terminal setup), each on its option and
    /// never by a bare Enter. The 2.1.346 wording reads through the bordered panel it draws (the captured screen above).
    #[test]
    fn the_shipped_table_carries_both_claude_trust_wordings() {
        let rows = shipped();
        for (question, answer) in [
            ("Do you trust the files in this folder?", None),
            ("Quick safety check: Is this a project you created or one you trust?", None),
            ("Trust this folder?", None),
            ("Trust this repository?", None),
            ("WARNING: Claude Code running in Bypass Permissions mode", None),
            ("This session belongs to another account", None),
            ("Select login method", None),
            ("Choose how you want to use Codex", None),
            ("How would you like to log in", None),
            ("Detected a custom API key in your environment", None),
            ("Go Back", None),
            ("Background work is running", None),
            ("Choose the text style that looks best with your terminal", Some("Dark mode")),
            ("Use Claude Code's terminal setup?", Some("No, maybe later with /terminal-setup")),
        ] {
            let row = rows.iter().find(|row| row.text == question).unwrap_or_else(|| panic!("shipped seats.blocking_prompts carries {question:?}"));
            assert_eq!(row.answer, answer.map(|option: &str| Answer::Option(option.to_owned())), "{question:?}");
        }
        assert_eq!(asking(CLAUDE_TRUST_BOXED, &rows).map(|p| p.text.as_str()), Some("Quick safety check: Is this a project you created or one you trust?"),
            "the captured 2.1.346 screen reads through its box");
        let old_boxed = "\u{2502} Do you trust the files in this folder? \u{2502}\n";
        assert_eq!(asking(old_boxed, &rows).map(|p| p.text.as_str()), Some("Do you trust the files in this folder?"),
            "the older wording is read too");
        assert_eq!(asking(CLAUDE_TRUST_357_LINKED, &rows).map(|p| p.text.as_str()), Some("Trust this repository?"));
        assert_eq!(asking(CLAUDE_TRUST_357, &rows).map(|p| p.text.as_str()), Some("Trust this folder?"));
    }

    /// TOOTH: the shipped table names it, NAMED ONLY, so a pane at it reads asking (every typed line refused, the seat
    /// read blocked) and a start's watch sends no key; the relaunch knows that page by the option its menu draws, and
    /// no other question's page, nor a dialog already answered above the box, is taken for it.
    #[test]
    fn the_shipped_table_names_claude_codes_exit_dialog_and_answers_nothing() {
        let rows = shipped();
        let row = asking(CLAUDE_EXIT_DIALOG, &rows).expect("the exit dialog reads as its CLI's question");
        assert_eq!((row.text.as_str(), &row.answer), ("Background work is running", &None));
        let read = |screen: &str| crate::relaunchstop::exit_dialog(screen, &rows, "Exit and stop tasks").map(|(p, is)| (p.text.clone(), is));
        assert_eq!(read(CLAUDE_EXIT_DIALOG), Some(("Background work is running".to_owned(), true)));
        assert_eq!(read(CLAUDE_ACCOUNT), Some(("This session belongs to another account".to_owned(), false)), "another question is not the exit dialog");
        assert_eq!(read(CLAUDE_BOX), None, "a seat at its box shows no dialog");
        assert_eq!(read(&format!("{CLAUDE_EXIT_DIALOG}{CLAUDE_BOX}")), None, "a dialog answered above the box is gone");
        assert_eq!(crate::relaunchstop::exit_dialog(CLAUDE_EXIT_DIALOG, &rows, ""), Some((row, false)), "no option set: no page is the exit dialog");
        let (menu, said) = watched(Menu { text: "Background work is running\n\n The following will stop when you exit:".into(), options: vec!["Exit and stop tasks", "Move to background and exit"], ..Menu::default() });
        assert!(menu.keys.is_empty() && menu.chose.is_none(), "no key is sent: {said} ({:?})", menu.keys);
    }

    /// Claude Code 2.1.355's exit dialog, CAPTURED: its options are numbered and a third, "Stay", is drawn; below about
    /// 30 columns an option wraps under its label's column, and below about 15 a word breaks where the row ends
    /// ("Backgroun" / "d work is").
    const CLAUDE_EXIT_DIALOG_355: &str = include_str!("../tests/fixtures/claude-exit-dialog-2.1.355.txt");

    /// Each width's capture in [`CLAUDE_EXIT_DIALOG_355`]: its columns and its rows.
    fn exit_dialog_355() -> Vec<(usize, String)> {
        let mut pages: Vec<(usize, String)> = Vec::new();
        for line in CLAUDE_EXIT_DIALOG_355.lines() {
            match line.strip_prefix("=== ").and_then(|w| w.strip_suffix(" columns")) {
                Some(width) => pages.push((width.parse().expect("a width"), String::new())),
                None => { let page = &mut pages.last_mut().expect("a width first").1; page.push_str(line); page.push('\n'); }
            }
        }
        pages
    }

    /// TOOTH: the page is read and answered BY NAME at every width it is drawn at, its question and its option each read across the rows the pane wrapped it over, mid-word too; and a wrapped option's later rows are never an option of their own.
    #[test]
    fn the_exit_dialog_is_read_and_answered_by_name_at_every_pane_width() {
        let rows = shipped();
        let pages = exit_dialog_355();
        assert_eq!(pages.iter().map(|(w, _)| *w).collect::<Vec<_>>(), vec![100, 80, 60, 40, 30, 20, 13], "every captured width");
        for (width, page) in &pages {
            let read = crate::relaunchstop::exit_dialog(page, &rows, "Exit and stop tasks").map(|(p, is)| (p.text.clone(), is));
            assert_eq!(read, Some(("Background work is running".to_owned(), true)), "{width} columns:\n{page}");
            let row = asking(page, &rows).expect("asking");
            for option in ["Exit and stop tasks", "Move to background and exit", "Stay"] {
                assert!(draws_option(page, row, option), "{width} columns draws {option:?}");
            }
            assert!(!draws_option(page, row, "and exit"), "{width} columns: a wrapped option's last row is not an option");
            // The cursor on option 1, as drawn; Ink moves its glyph to option 2 on Down.
            let below = page.replacen("\u{276f} 1.", "  1.", 1).replacen("  2.", "\u{276f} 2.", 1);
            let screens = std::cell::RefCell::new(vec![page.clone(), below]);
            let sent = std::cell::RefCell::new(Vec::<String>::new());
            let read = || Ok(screens.borrow()[0].clone());
            let send = |k: &str| { sent.borrow_mut().push(k.to_owned()); if k == DOWN { screens.borrow_mut().remove(0); } Ok(()) };
            let exit = crate::relaunchstop::exit_dialog_answer(row, Answer::Option("Exit and stop tasks".into()));
            answer(&exit, 0.01, &read, &send, &mut |_| {}).unwrap_or_else(|e| panic!("{width} columns: {e}"));
            assert_eq!(*sent.borrow(), vec![ENTER.to_owned()], "{width} columns: Enter on the option the cursor is on");
            sent.borrow_mut().clear();
            let background = crate::relaunchstop::exit_dialog_answer(row, Answer::Option("Move to background and exit".into()));
            answer(&background, 0.01, &read, &send, &mut |_| {}).unwrap_or_else(|e| panic!("{width} columns: {e}"));
            assert_eq!(*sent.borrow(), vec![DOWN.to_owned(), ENTER.to_owned()], "{width} columns: walked to the option by its name");
        }
    }

    /// Claude Code 2.1.357's exit dialog with 27 things running, as a pane drew it.
    pub(crate) const CLAUDE_EXIT_DIALOG_LONG: &str = include_str!("../tests/fixtures/claude-exit-dialog-2.1.357-long.txt");

    /// The same page over 60 things: more rows than any reader asks for.
    pub(crate) fn claude_exit_dialog_of_60() -> String {
        CLAUDE_EXIT_DIALOG_LONG.replacen("  shell \u{b7} background item 10\n", &"  shell \u{b7} one more thing\n".repeat(34), 1)
    }

    /// RED: the page is read from its own top edge however long its list is, and a page answered above the input box,
    /// or one that scrolled away, is still not read.
    #[test]
    fn an_exit_dialog_longer_than_the_bottom_window_is_read_from_its_edge() {
        let rows = shipped();
        let read = |screen: &str| crate::relaunchstop::exit_dialog(screen, &rows, "Exit and stop tasks").map(|(p, is)| (p.text.clone(), is));
        assert_eq!(read(CLAUDE_EXIT_DIALOG_LONG), Some(("Background work is running".to_owned(), true)));
        let row = asking(CLAUDE_EXIT_DIALOG_LONG, &rows).expect("asking");
        assert!(stands_on(CLAUDE_EXIT_DIALOG_LONG, row, "Exit and stop tasks"));
        let sixty = claude_exit_dialog_of_60();
        assert_eq!(read(&sixty), Some(("Background work is running".to_owned(), true)), "a list of 60");
        let last_40: String = sixty.lines().skip(sixty.lines().count() - 40).map(|row| format!("{row}\n")).collect();
        assert!(cut(&last_40) && read(&last_40).is_none() && !cut(&sixty) && !cut(CLAUDE_BOX), "a page cut above its menu is known as cut");
        // An answered question over another page, or over plain work, stays silent.
        let other = CLAUDE_EXIT_DIALOG_LONG.replace("Background work is running", "Some other page");
        assert_eq!(read(&format!("Background work is running\n{other}")), None, "a question above the page's edge");
        assert_eq!(read(&format!("{CLAUDE_EXIT_DIALOG_LONG}{}", "work line\n".repeat(40))), None, "scrolled out of the window");
        assert_eq!(read(&format!("{CLAUDE_EXIT_DIALOG_LONG}{CLAUDE_BOX}")), None, "answered above the box");
        assert_eq!(read(&format!("{CLAUDE_EXIT_DIALOG_LONG}{}{CLAUDE_BOX}", "work line\n".repeat(20))), None, "answered, and scrolled away");
    }

    /// Review tooth: a digit-led body line (such as `· 1 shell: ...` in an unnumbered exit dialog or a digit-led command
    /// in a radio menu) must never classify an unnumbered/radio menu as numbered and drop its unselected options; and in
    /// a numbered menu, a wrapped continuation row that happens to start with `<digits> ` must stay part of its option.
    #[test]
    fn digit_led_body_or_continuation_rows_do_not_break_option_reading() {
        let rows = shipped();
        let exit_row = asking(CLAUDE_EXIT_DIALOG, &rows).expect("unnumbered exit dialog");
        assert!(draws_option(CLAUDE_EXIT_DIALOG, exit_row, "Move to background and exit"),
            "a bulleted `· 1 shell:` body line must not drop unselected unnumbered options");
        let cursor_on_two = CLAUDE_EXIT_DIALOG
            .replacen("\u{276f} Exit and stop tasks", "  Exit and stop tasks", 1)
            .replacen("  Move to background and exit", "\u{276f} Move to background and exit", 1);
        assert_eq!(
            crate::relaunchstop::exit_dialog(&cursor_on_two, &rows, "Exit and stop tasks").map(|(p, is)| (p.text.clone(), is)),
            Some(("Background work is running".to_owned(), true)),
            "unnumbered exit dialog with cursor on option 2 still draws option 1"
        );
        let screens = std::cell::RefCell::new(vec![cursor_on_two, CLAUDE_EXIT_DIALOG.to_owned()]);
        let sent = std::cell::RefCell::new(Vec::<String>::new());
        let read = || Ok(screens.borrow()[0].clone());
        let send = |k: &str| { sent.borrow_mut().push(k.to_owned()); if k == UP { screens.borrow_mut().remove(0); } Ok(()) };
        let pick_exit = crate::relaunchstop::exit_dialog_answer(exit_row, Answer::Option("Exit and stop tasks".into()));
        answer(&pick_exit, 0.01, &read, &send, &mut |_| {}).expect("walks up to option 1");
        assert_eq!(*sent.borrow(), vec![UP.to_owned(), ENTER.to_owned()]);

        let grok_digit_body = GROK_PERMISSION.replacen("rm -rf ./scratch-out", "2 files to remove", 1);
        let grok_row = Prompt::parse("Run a command\u{2026} => option: Yes, and don't ask again").unwrap();
        assert!(draws_option(&grok_digit_body, &grok_row, "Yes, and don't ask again"),
            "a digit-led body line must not drop unselected radio options");
        assert!(draws_option(&grok_digit_body, &grok_row, "No, and tell Grok"),
            "all unselected radio options remain visible");

        let wrapped_digit_opt = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
            \x20 Background work is running\n\
            \n\
            \x20 \u{276f} 1. Stop\n\
            \x20      2 tasks\n\
            \x20   2. Move to\n\
            \x20      background\n\
            \x20      and exit\n\
            \x20   3. Stay\n\
            \n\
            \x20 enter to confirm \u{b7} esc to cancel\n";
        let narrow_row = asking(wrapped_digit_opt, &rows).expect("narrow numbered dialog");
        assert!(draws_option(wrapped_digit_opt, narrow_row, "Stop 2 tasks"),
            "a continuation row starting with `<digits> ` stays part of its numbered option");
        assert!(!draws_option(wrapped_digit_opt, narrow_row, "tasks"),
            "a continuation row starting with `<digits> ` is not an option of its own");
        assert!(draws_option(wrapped_digit_opt, narrow_row, "Move to background and exit"));
        assert!(!draws_option(wrapped_digit_opt, narrow_row, "and exit"));

        let stray_body_num = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
            \x20 Background work is running\n\
            \x20   1. shell task\n\
            \n\
            \x20   1. Exit and stop tasks\n\
            \x20 \u{276f} 2. Move to background and exit\n\
            \x20   3. Stay\n";
        let stray_row = asking(stray_body_num, &rows).expect("stray body num dialog");
        assert!(draws_option(stray_body_num, stray_row, "Exit and stop tasks"));
        assert!(!draws_option(stray_body_num, stray_row, "shell task"),
            "a stray `1.` in the body above the menu is not mistaken for option 1");

        let double_space_wrapped = "\u{2191}\u{2193} select\nenter submit  esc dismiss\n";
        assert_eq!(
            asking(double_space_wrapped, &rows).map(|p| p.text.as_str()),
            Some("select  enter submit  esc dismiss"),
            "a prompt wrapped at a multi-space gap still reads"
        );
    }

    /// Review tooth: an Escape answer must re-read the screen right before sending so a dialog that left the screen
    /// (dismissed by a person or replaced by a live turn during presence settle) never receives a stray Escape.
    #[test]
    fn an_escape_answer_never_sends_when_the_question_left_the_screen() {
        let rows = shipped();
        let row = asking(CLAUDE_EXIT_DIALOG, &rows).expect("exit dialog row");
        let esc = crate::relaunchstop::exit_dialog_answer(row, Answer::Keys(crate::relaunchstop::ESCAPE.to_owned()));
        let sent = std::cell::RefCell::new(Vec::<String>::new());
        let send = |k: &str| { sent.borrow_mut().push(k.to_owned()); Ok(()) };
        let err = answer(&esc, 0.05, &|| Ok(CLAUDE_BOX.to_owned()), &send, &mut |_| {}).unwrap_err();
        assert!(err.contains("left the screen"), "{err}");
        assert!(sent.borrow().is_empty(), "no stray Escape sent when dialog left: {:?}", sent.borrow());
        let err = answer(&esc, 0.05, &|| Err("pane unreadable".to_owned()), &send, &mut |_| {}).unwrap_err();
        assert!(err.contains("pane unreadable"), "{err}");
        assert!(sent.borrow().is_empty(), "no stray Escape sent when screen is unreadable: {:?}", sent.borrow());
        answer(&esc, 0.05, &|| Ok(CLAUDE_EXIT_DIALOG.to_owned()), &send, &mut |_| {}).expect("sends while dialog still shows");
        assert_eq!(*sent.borrow(), vec!["\u{1b}".to_owned()]);
    }

    /// A Devin pane in a helper's page: the last two lines of each page as Devin 3000.15.14 draws them, and the chat's
    /// input box. `then` is where each Esc lands, `keys` what was pressed.
    #[derive(Default)]
    pub(crate) struct HelperPane { pub at: String, pub then: Vec<String>, pub keys: Vec<String> }
    impl HelperPane {
        pub(crate) fn finished() -> String { format!("{}\nesc back\n", "\u{2500}".repeat(120)) }
        pub(crate) fn running() -> String { format!("{}\nf foreground \u{b7} x cancel \u{b7} esc back\n", "\u{2500}".repeat(120)) }
        pub(crate) fn list() -> String { "     General \u{b7} 4m 3s \u{b7} 2 tools \u{b7} SWE-2 Flash Medium\n\n\n\n\n\u{2191}\u{2193} select \u{b7} \u{21b5} view \u{b7} esc close \u{b7} \u{2190}\u{2192} switch tab\n".to_owned() }
        pub(crate) fn chat() -> String {
            let rule = "\u{2500}".repeat(120);
            format!("{rule}\n\u{276d} Ask Devin to build features, fix bugs, or work on your code\n{rule}\nSWE-2 Flash Medium \u{b7} bypass \u{b7} 1 subagent \u{2193}\n")
        }
        pub(crate) fn new(at: String, then: Vec<String>) -> Self { HelperPane { at, then, keys: Vec::new() } }
        pub(crate) fn press(&mut self, key: &str) {
            self.keys.push(key.to_owned());
            if !self.then.is_empty() { self.at = self.then.remove(0); }
        }
    }

    // danger: reached-people: a seat stands in its helper's page for good, or an Esc past the helper's pages lands in the chat, where it ends the running turn.
    /// One Esc a page, two at most, the second only on the list of helpers; none once the page is gone.
    #[test]
    fn a_helpers_page_is_left_by_one_esc_a_page_and_never_a_third() {
        let rows = shipped();
        let (finished, running, list, chat) = (HelperPane::finished(), HelperPane::running(), HelperPane::list(), HelperPane::chat());
        for (name, at, then, presses, said) in [
            ("finished", &finished, vec![&list, &chat], 2, ""),
            ("running", &running, vec![&chat], 1, ""),
            ("the list", &list, vec![&chat], 1, ""),
            ("a list that stays", &finished, vec![&list, &list, &chat], 2, "input box is not back"),
            ("a page that stays", &finished, vec![&finished, &list, &chat], 1, "input box is not back"),
            ("a page back in a helper's", &list, vec![&finished, &chat], 1, "input box is not back"),
            ("a page fleet does not know", &finished, vec![&"something else\n".to_owned(), &chat], 1, "no page fleet knows"),
        ] {
            let page = asking(at, &rows).unwrap_or_else(|| panic!("{name}: not read"));
            assert!(page.helper_page() && blocked("", page, &Map::new(), "seat-x").starts_with("stands in a helper's page"), "{name}");
            let pane = std::cell::RefCell::new(HelperPane::new(at.clone(), then.into_iter().cloned().collect()));
            let left = answer(page, 1.0, &|| Ok(pane.borrow().at.clone()), &|key| { pane.borrow_mut().press(key); Ok(()) }, &mut |_| {});
            assert_eq!(pane.borrow().keys, vec!["\u{1b}".to_owned(); presses], "{name}: {left:?}");
            assert_eq!(left.is_ok(), said.is_empty(), "{name}: {left:?}");
            assert!(left.is_ok() || left.as_ref().unwrap_err().contains(said), "{name}: {left:?}");
        }
        let page = asking(&finished, &rows).unwrap();
        let none = |_: &str| -> Result<(), String> { panic!("a key went into the chat") };
        assert!(answer(page, 1.0, &|| Ok(chat.clone()), &none, &mut |_| {}).unwrap_err().contains("0 time(s)"));
        // The whole last line and nothing else: words under it, more on it, or the chat's box are no page.
        for other in [chat.clone(), format!("{finished}{chat}"), format!("{finished}work line\n"), "press esc back\n".to_owned(), "esc back to the list\n".to_owned()] {
            assert!(asking(&other, &rows).is_none(), "{other}");
        }
        assert!(asking(&finished, &with_pages(Vec::new())).is_none(), "an empty table reads no page");
    }

    /// TOOTH (the SHIPPED table, not a hand-built one): a pane at either folder-trust wording or the bypass-permissions warning
    /// is read as asking, and a start's watch ends naming a question no row answers and sends NO key, however the page is
    /// drawn (boxed, narrow, 2.1.347's cursor on "No, exit"). The two preference pages are still answered.
    #[test]
    fn the_shipped_table_reads_trust_and_bypass_pages_and_sends_no_key_but_answers_preferences() {
        const BYPASS: &str = "WARNING: Claude Code running in Bypass Permissions mode\n\n \u{276f} 1. No, exit\n   2. Yes, I accept\n\n enter to confirm \u{b7} esc to cancel\n";
        let old_boxed = "\u{2502} Do you trust the files in this folder? \u{2502}\n\u{2502} \u{276f} 1. Yes, proceed \u{2502}\n";
        for (page, text) in [
            (CLAUDE_TRUST, "Quick safety check: Is this a project you created or one you trust?"),
            (CLAUDE_TRUST_NARROW, "Quick safety check: Is this a project you created or one you trust?"),
            (CLAUDE_TRUST_BOXED, "Quick safety check: Is this a project you created or one you trust?"),
            (old_boxed, "Do you trust the files in this folder?"),
            (BYPASS, "WARNING: Claude Code running in Bypass Permissions mode"),
        ] {
            let rows = shipped();
            let row = asking(page, &rows).unwrap_or_else(|| panic!("no shipped row reads {page}"));
            assert_eq!((row.text.as_str(), &row.answer), (text, &None), "{page}");
        }
        for (text, options) in [
            ("Do you trust the files in this folder?", vec!["No, exit", "Yes, proceed"]),
            ("Quick safety check: Is this a project you created or one you trust? (Like your own code)", vec!["No, exit", "Yes, I trust this folder and its repository"]),
            ("WARNING: Claude Code running in Bypass Permissions mode", vec!["No, exit", "Yes, I accept"]),
        ] {
            let (menu, said) = watched(Menu { text: text.into(), options, ..Menu::default() });
            assert!(menu.keys.is_empty() && menu.chose.is_none(), "{text}: no key is sent: {said} ({:?})", menu.keys);
            assert!(said.contains("no row answers") && said.contains("a person answers it"), "{text}: {said}");
        }
        for (text, options, want) in [
            ("Choose the text style that looks best with your terminal", vec!["Auto (match terminal)", "Dark mode"], "Dark mode"),
            ("Use Claude Code's terminal setup?", vec!["Yes, use recommended settings", "No, maybe later with /terminal-setup"], "No, maybe later with /terminal-setup"),
        ] {
            let (menu, said) = watched(Menu { text: text.into(), options, ..Menu::default() });
            assert_eq!(menu.chose, Some(want), "{text}: {said} ({:?})", menu.keys);
        }
    }

    /// TOOTH: a start whose pane asks the question sends its row's answer once, and nothing more.
    #[test]
    fn the_watch_answers_once_and_a_quiet_pane_gets_nothing() {
        for (screen, want) in [(DEVIN_RESUME, vec!["3\r".to_owned()]), ("devin> ready\n", vec![])] {
            let sent = Arc::new(Mutex::new(Vec::<String>::new()));
            let said = Arc::new(Mutex::new(String::new()));
            let (s, d) = (Arc::clone(&sent), Arc::clone(&said));
            let screen = screen.to_owned();
            let w = answer_watch("dv", rows(), None, Duration::from_millis(200), Duration::from_millis(10), move || Ok(screen.clone()),
                move |k| { s.lock().unwrap().push(k.to_owned()); Ok(()) }, || true, move |out| *d.lock().unwrap() = out).expect("armed");
            w.join().unwrap();
            assert_eq!(*sent.lock().unwrap(), want, "{}", said.lock().unwrap());
        }
        assert!(answer_watch("dv", vec![Prompt::parse("Q?").unwrap()], None, Duration::from_secs(1), Duration::from_millis(10),
            || Ok(String::new()), |_| Ok(()), || true, |_| {}).is_none(), "no answerable row: nothing is watched");
    }

    pub(crate) const CLAUDE_TRUST: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        \x20Accessing workspace:\n\
        \n\
        \x20/home/dev/repo-wt/seat-x\n\
        \n\
        \x20Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open\n\
        \x20source project, or work from your team). If not, take a moment to review what's in this folder first.\n\
        \n\
        \x20Claude Code'll be able to read, edit, and execute files here.\n\
        \n\
        \x20This folder is part of the repository at:\n\
        \x20/home/dev/repo\n\
        \n\
        \x20\u{276f} No, exit\n\
        \x20  Yes, I trust this folder and its repository\n\
        \n\
        \x20enter to confirm \u{b7} esc to cancel\n";

    /// The same page in a pane 60 columns wide: the question wraps.
    pub(crate) const CLAUDE_TRUST_NARROW: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        \x20Accessing workspace:\n\
        \x20/home/dev/repo-wt/seat-x\n\
        \x20Quick safety check: Is this a project you created or one\n\
        \x20you trust? (Like your own code, a well-known open source\n\
        \x20project, or work from your team). If not, take a moment to\n\
        \x20review what's in this folder first.\n\
        \x20\u{276f} No, exit\n\
        \x20  Yes, I trust this folder\n\
        \x20enter to confirm \u{b7} esc to cancel\n";

    /// The question Claude Code 2.1.347 asks on a session's next message after its account changed. Enter on its first
    /// option ends the seat.
    pub(crate) const CLAUDE_ACCOUNT: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        \x20This session belongs to another account\n\
        \n\
        \x20Started as another account\n\
        \x20Logged in as seat-x@example.com\n\
        \n\
        \x20\u{276f} Exit Claude Code\n\
        \x20  Change login\n\
        \x20  Copy to seat-x@example.com (Seat X) and continue\n\
        \n\
        \x20enter to confirm \u{b7} esc to exit\n";

    /// The page its "Copy to" option opens, which names the account in its question.
    pub(crate) const CLAUDE_ACCOUNT_COPY: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        \x20Copy this session to seat-x@example.com?\n\
        \n\
        \x20  Continue\n\
        \x20\u{276f} Go Back\n\
        \n\
        \x20enter to confirm \u{b7} esc to go back\n";

    /// Claude Code's empty input box over its status bar.
    pub(crate) const CLAUDE_BOX: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        \u{276f} \n\
        \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        \x20 opus | ~/dev\n\
        \x20 \u{23f5}\u{23f5} bypass permissions on\n";

    /// Claude Code's exit dialog, the page a typed `/exit` opens while background work runs: its words are 2.1.353's
    /// own strings (read out of its binary: "Background work is running", "The following will stop when you exit:",
    /// "Exit and stop tasks", "Move to background and exit"), drawn as the captured 2.1.347 pages above are. Not a
    /// capture: the live page was gone before it was read.
    pub(crate) const CLAUDE_EXIT_DIALOG: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        \x20Background work is running\n\
        \n\
        \x20The following will stop when you exit:\n\
        \x20  \u{b7} 1 shell: fleet chat wait --seat me\n\
        \n\
        \x20\u{276f} Exit and stop tasks\n\
        \x20  Move to background and exit\n\
        \n\
        \x20enter to confirm \u{b7} esc to cancel\n";

    fn shipped() -> Vec<Prompt> {
        with_pages(crate::duty::shipped_defaults()[KEY].as_array().expect("a words default").iter()
            .filter_map(|row| row.as_str()).filter_map(Prompt::parse).collect())
    }

    /// A menu a CLI draws: `text` over its options, the cursor moved by the arrow keys unless it is `stuck`, and the option
    /// an Enter chose.
    #[derive(Default)]
    pub(crate) struct Menu { pub text: String, pub options: Vec<&'static str>, pub cursor: usize, pub stuck: bool, pub keys: Vec<String>, pub chose: Option<&'static str> }
    impl Menu {
        pub(crate) fn draw(&self) -> String {
            if self.chose.is_some() { return "starting\n".into(); }
            let rows = self.options.iter().enumerate().map(|(i, o)| format!(" {} {o}\n", if i == self.cursor { '\u{276f}' } else { ' ' }));
            format!("{}\n\n{}\n enter to confirm \u{b7} esc to cancel\n", self.text, rows.collect::<String>())
        }
        pub(crate) fn press(&mut self, key: &str) {
            self.keys.push(key.to_owned());
            match key {
                "\x1b[B" if !self.stuck => self.cursor = (self.cursor + 1).min(self.options.len() - 1),
                "\x1b[A" if !self.stuck => self.cursor = self.cursor.saturating_sub(1),
                "\r" => self.chose = self.options.get(self.cursor).copied(),
                _ => {}
            }
        }
    }

    /// Rows that ANSWER a folder-trust page on its option: the option-walking mechanism's fixture, not the shipped table (which
    /// names those pages only: a trust is granted by an approved start's seed, never by a typed key).
    fn option_rows() -> Vec<Prompt> {
        ["Do you trust the files in this folder? => option: Yes, proceed", "Quick safety check: Is this a project you created or one you trust? => option: Yes, I trust this folder"]
            .iter().filter_map(|r| Prompt::parse(r)).collect()
    }

    /// Run a start's watch with the shipped table over `menu`; -> the menu after it, and what the watch said.
    fn watched(menu: Menu) -> (Menu, String) { watched_by(shipped(), menu) }

    fn watched_by(rows: Vec<Prompt>, menu: Menu) -> (Menu, String) {
        let pane = Arc::new(Mutex::new(menu));
        let said = Arc::new(Mutex::new(String::new()));
        let (t, s, d) = (Arc::clone(&pane), Arc::clone(&pane), Arc::clone(&said));
        answer_watch("seat-x", rows, None, Duration::from_millis(300), Duration::from_millis(20), move || Ok(t.lock().unwrap().draw()),
            move |k| { s.lock().unwrap().press(k); Ok(()) }, || true, move |out| *d.lock().unwrap() = out).expect("armed").join().unwrap();
        let menu = std::mem::take(&mut *pane.lock().unwrap());
        let said = said.lock().unwrap().clone();
        (menu, said)
    }

    /// TOOTH: the shipped table reads the pages Claude Code 2.1.347 really draws. Its folder-trust row never did: the
    /// question's line goes on after the "?", and a narrow pane wraps it. The account question had no row at all.
    #[test]
    fn the_shipped_rows_read_the_pages_claude_code_2_1_347_draws() {
        let rows = shipped();
        for (page, text) in [
            (CLAUDE_TRUST, "Quick safety check: Is this a project you created or one you trust?"),
            (CLAUDE_TRUST_NARROW, "Quick safety check: Is this a project you created or one you trust?"),
            (CLAUDE_ACCOUNT, "This session belongs to another account"),
            (CLAUDE_ACCOUNT_COPY, "Go Back"),
        ] {
            assert_eq!(asking(page, &rows).map(|p| p.text.as_str()), Some(text), "{page}");
        }
    }

    /// Grok Build's weekly-limit page as a pane drew it for 32 hours: Enter submits Buy Credits or Upgrade Plan.
    const GROK_LIMIT: &str = " \u{2506} workspace`                                              \u{2506}\n\
        \x20                             \u{25bc}\n\
        \x20 \u{2503}\n\
        \x20 \u{2503}  Weekly usage limit reached. It resets in 2 days.\n\
        \x20 \u{2503}\n\
        \x20 \u{2503}  Buy credits to keep going now, or upgrade your plan\n\
        \x20 \u{2503}  for more weekly usage.\n\
        \x20 \u{2503}\n\
        \x20 \u{2503}  1 (\u{25cb}) Buy Credits   example.com/dashboard?tab=billing\n\
        \x20 \u{2503}  2 (\u{25cb}) Upgrade Plan\n\
        \x20 \u{2503}\n\
        \x20 \u{2503}  \u{2191}/\u{2193} navigate \u{b7} y copy                 Enter:submit\n\
        \x20 \u{2503}\n\
        \x20 Tab:question  \u{2502}  Ctrl+e:expand thinking         [unified]\n";

    /// TOOTH: no typed line may reach a page that sells something. The shipped table reads grok's limit page, wrapped
    /// as a narrow pane wraps it and on one line, names no answer for it, and the watch presses nothing there. Its
    /// heading alone would be no row: the line goes on with the days left ([`question_at`]).
    #[test]
    fn the_shipped_rows_read_groks_limit_page_and_press_nothing_on_it() {
        const SELLS: &str = "Buy credits to keep going now, or upgrade your plan for more weekly usage.";
        let wide = GROK_LIMIT.replace("upgrade your plan\n  \u{2503}  for more", "upgrade your plan for more");
        assert_ne!(wide, GROK_LIMIT);
        let rows = shipped();
        for page in [GROK_LIMIT, wide.as_str()] {
            let row = asking(page, &rows).unwrap_or_else(|| panic!("no row reads {page}"));
            assert_eq!((row.text.as_str(), &row.answer), (SELLS, &None));
        }
        let heading = [Prompt::parse("Weekly usage limit reached").unwrap()];
        assert_eq!(asking(GROK_LIMIT, &heading), None);
        assert_eq!(asking(&format!("{GROK_LIMIT}{CLAUDE_BOX}"), &rows), None, "a page above an input box is one already left");
        let (menu, said) = watched(Menu { text: SELLS.into(), options: vec!["Buy Credits", "Upgrade Plan"], ..Menu::default() });
        assert!(menu.keys.is_empty() && menu.chose.is_none(), "{said} ({:?})", menu.keys);
    }

    /// TOOTH: Claude Code 2.1.347 draws "No, exit" first on its folder-trust page, so a bare Enter exits. The answer
    /// moves to the option its row names and presses Enter only there, whichever option the cursor starts on.
    #[test]
    fn a_trust_page_is_answered_on_the_option_its_row_names() {
        for (question, options, cursor, want) in [
            ("Quick safety check: Is this a project you created or one you trust? (Like your own code)", vec!["No, exit", "Yes, I trust this folder and its repository"], 0, "Yes, I trust this folder and its repository"),
            ("Quick safety check: Is this a project you created or one you trust?", vec!["1. Yes, I trust this folder", "2. No"], 1, "1. Yes, I trust this folder"),
            ("Do you trust the files in this folder?", vec!["No, exit", "Yes, proceed"], 0, "Yes, proceed"),
        ] {
            let (menu, said) = watched_by(option_rows(), Menu { text: question.into(), options, cursor, ..Menu::default() });
            assert_eq!(menu.chose, Some(want), "{question}: {said} ({:?})", menu.keys);
        }
    }

    /// TOOTH: an answer whose option the page does not draw, or whose cursor does not move, never presses Enter.
    #[test]
    fn an_answer_that_cannot_reach_its_option_presses_no_enter_and_says_so() {
        let question = "Do you trust the files in this folder?";
        let (menu, said) = watched_by(option_rows(), Menu { text: question.into(), options: vec!["No, exit", "Ask later"], ..Menu::default() });
        assert_eq!((menu.chose, menu.keys.len()), (None, 0), "{said}");
        assert!(said.contains("NOT") && said.contains("no option"), "{said}");
        let (menu, said) = watched_by(option_rows(), Menu { text: question.into(), options: vec!["No, exit", "Yes, proceed"], stuck: true, ..Menu::default() });
        assert_eq!((menu.chose, menu.keys), (None, vec!["\x1b[B".to_owned()]), "{said}");
        assert!(said.contains("NOT") && said.contains("Enter was not"), "{said}");
    }

    /// TOOTH: a bare-Enter row written for an older page (`... => enter`, as a settings file may still carry) reads
    /// 2.1.347's trust page too, whose cursor starts on "No, exit". It presses nothing and says to name the option;
    /// with no menu drawn it is pressed as before.
    #[test]
    fn a_bare_enter_row_never_takes_the_option_a_menu_happens_to_start_on() {
        let rows = || vec![Prompt::parse("Quick safety check: Is this a project you created or one you trust? => enter").unwrap()];
        let text = "Quick safety check: Is this a project you created or one you trust? (Like your own code)";
        let (menu, said) = watched_by(rows(), Menu { text: text.into(), options: vec!["No, exit", "Yes, I trust this folder"], ..Menu::default() });
        assert_eq!((menu.chose, menu.keys.len()), (None, 0), "{said}");
        assert!(said.contains("NOT") && said.contains("option: "), "{said}");
        let (menu, said) = watched_by(rows(), Menu { text: text.into(), options: vec!["press Enter"], cursor: 9, ..Menu::default() });
        assert_eq!(menu.keys, vec!["\r".to_owned()], "{said}");
    }

    /// Antigravity CLI's quota limit page as captured in production: its first option is `> Add AI credits`, so any
    /// Enter or key buys credits.
    pub(crate) const AGY_LIMIT_PAGE: &str = concat!(
        "Antigravity CLI  quota limit reached\n",
        "Quota limit reached  (Google AI Ultra)\n",
        "You are subscribed to the best Google AI plan.\n",
        "> Add AI credits\n",
        "  Purchase top-up credits in your browser\n",
        "  Switch model\n",
        "  Continue with another available model (/model)\n",
        "  Not now\n",
        "  Wait until quota resets Dec 29 at 7:45 PM\n",
        "Keyboard: \u{2191}/\u{2193} Navigate  enter Select  esc Close\n",
        "                      Gemini Neon \u{b7} high\n",
    );

    // danger: money: agy's quota limit page opens with the cursor on "> Add AI credits", so any key or Enter pressed on it buys credits.
    #[test]
    fn agys_limit_page_is_caught_named_only_with_zero_keys_pressed() {
        let rule = "\u{2500}".repeat(88);
        let refused = "⚠ You've reached your Google AI Ultra quota limit. Resets Dec 29 at 7:45 PM.\nYou are subscribed to the best Google AI plan.\nAdd AI credits:\nhttps://antigravity.google/g1-credits\n";
        let with_header = format!("{refused}{rule}\n>\n{rule}\n{AGY_LIMIT_PAGE}");
        let agy_chrome = format!("{rule}\n>\n{rule}\n? for shortcuts\n");

        let custom = with_pages(vec![Prompt::parse("Trust this folder?").unwrap()]);
        let hostile = with_pages(vec![
            Prompt::parse("Antigravity CLI  quota limit reached => enter").unwrap(),
            Prompt::parse("Purchase top-up credits in your browser => esc").unwrap(),
        ]);
        let with_helper_footer = format!("{AGY_LIMIT_PAGE}esc back\n");
        for (name, rows) in [("shipped", shipped()), ("custom", custom), ("hostile", hostile)] {
            for screen in [AGY_LIMIT_PAGE, with_header.as_str(), with_helper_footer.as_str()] {
                let row = asking(screen, &rows).unwrap_or_else(|| panic!("{name}: agy limit page not caught:\n{screen}"));
                assert_eq!(row.answer, None, "{name}: limit page must be named-only (answer == None): {row:?}");
                assert!(choices(screen, row).is_empty(), "{name}: console choices must be empty on limit page");
                let pressed = std::cell::RefCell::new(Vec::<String>::new());
                let err = answer(row, 0.01, &|| Ok(screen.to_owned()), &|k| { pressed.borrow_mut().push(k.to_owned()); Ok(()) }, &mut |_| {});
                assert!(err.is_err() && pressed.borrow().is_empty(), "{name}: zero keys may be pressed: {err:?} {:?}", pressed.borrow());
            }
            let dismissed = format!("{AGY_LIMIT_PAGE}{agy_chrome}");
            assert!(asking(&dismissed, &rows).is_none(), "{name}: once agy's input box returns below it, the page is gone");
        }
        let (menu, said) = watched(Menu {
            text: "Antigravity CLI  quota limit reached\nQuota limit reached  (Google AI Ultra)".into(),
            options: vec!["Add AI credits", "Switch model", "Not now"],
            ..Menu::default()
        });
        assert!(menu.keys.is_empty() && menu.chose.is_none(), "start watch must press zero keys on limit page: {said} ({:?})", menu.keys);
    }
}
