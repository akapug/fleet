//! THE PAGES ARE A SETTING, `seats.account_question_pages`: each word is `PAGE PART: TEXT`, PAGE `choose` (the first page)
//! or `confirm` (the second), PART `question`, `signed in`, `option`, `pick` (the option fleet chooses, itself an option in
//! its place) or `footer` (each a footer the page may draw), `<email>` standing for the address the page names. A list
//! that does not read, or leaves a page without its question, pick or footer, is said and the shipped pages are read
//! instead, since a page fleet cannot read is one whose cursor it never proves.
//!
//! TWO READERS SHARE THE PAGES AND THE STEPS ([`read`], [`Question::next_key`], [`Question::moved_to`]): the autoswitch
//! pass (fleetd-planner autoswitch/account_question.rs), which answers the question an account switch leaves, through
//! its own fence and checks; and every start's watch (crate::cliprompt::answer_watch, through [`answer`]), which answers
//! the question a rehome leaves when the seat's record names the home it moved onto and that home's account is the one
//! the page offers and is logged in as ([`start_may_copy`]). A page that differs from these row for row gets no key.
//!
//! right after the address and refused the page as one whose question does not read whole. A display name is read
//! wherever an address is.

use crate::host::Settings;
use serde_json::{Map, Value};
use std::path::Path;

/// The setting.
pub const KEY: &str = "seats.account_question_pages";
/// What a page's words carry where the account goes.
pub const EMAIL: &str = "<email>";
/// The owner's list of seats and projects whose question fleet answers for nobody.
pub const NEVER_KEY: &str = "autoswitch.account_copy_never";
/// Why a page is refused for how it is drawn, whatever its cursor: kept with the rows that were seen ([`drawn`]).
pub const NOT_WHOLE: &str = "its question does not read whole";
pub const NOT_KNOWN: &str = "its options are not the ones fleet knows, row for row";
/// Whether a start may choose the copy a page offers ([`start_may_copy`] over the record it read).
pub type MayCopy = Box<dyn Fn(&Question) -> Result<(), String> + Send>;
/// How many settles the last Enter gets for the page to leave the screen: Claude Code draws the copy anew.
pub const COPY_READS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Choose,
    Confirm,
}

/// A key a page is answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Enter,
}

impl Key {
    /// The bytes a pane is sent for it.
    pub fn bytes(self) -> &'static str {
        match self {
            Key::Up => crate::cliprompt::UP,
            Key::Down => crate::cliprompt::DOWN,
            Key::Enter => crate::cliprompt::ENTER,
        }
    }
}

/// One page's words, as the setting names them, whitespace squashed and footers lower case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageText {
    pub question: String,
    pub signed_in: Option<String>,
    pub options: Vec<String>,
    pub pick: usize,
    pub footers: Vec<String>,
}

/// Both pages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pages {
    pub choose: PageText,
    pub confirm: PageText,
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Pages {
    /// The pages `words` name, or why they do not read.
    pub fn parse(words: &[String]) -> Result<Pages, String> {
        let mut pages = [PageText::default(), PageText::default()];
        let mut picks = [None, None];
        for word in words {
            let (name, text) = word.split_once(':').ok_or_else(|| format!("{word:?} names no PAGE PART before a colon"))?;
            let text = squash(text);
            let mut parts = name.split_whitespace();
            let at = match parts.next() {
                Some("choose") => 0,
                Some("confirm") => 1,
                _ => return Err(format!("{word:?} names no page (choose, confirm)")),
            };
            let part = parts.collect::<Vec<_>>().join(" ");
            let page = &mut pages[at];
            match part.as_str() {
                _ if text.is_empty() => return Err(format!("{word:?} names no words")),
                "question" if page.question.is_empty() => page.question = text,
                "signed in" if page.signed_in.is_none() => page.signed_in = Some(text),
                "option" => page.options.push(text),
                "pick" if picks[at].is_none() => {
                    picks[at] = Some(page.options.len());
                    page.options.push(text);
                }
                "footer" => page.footers.push(text.to_lowercase()),
                _ => return Err(format!("{word:?}: {part:?} is no part (question, signed in, pick: once each; option, footer)")),
            }
        }
        for (at, page) in pages.iter_mut().enumerate() {
            let name = ["choose", "confirm"][at];
            page.pick = picks[at].ok_or_else(|| format!("the {name} page names no pick"))?;
            if page.question.is_empty() || page.footers.is_empty() {
                return Err(format!("the {name} page names no question or no footer"));
            }
            let mut rows = std::iter::once(&page.question).chain(&page.options).chain(&page.signed_in);
            if rows.any(|r| r.matches(EMAIL).count() > 1) {
                return Err(format!("a row of the {name} page names {EMAIL} twice"));
            }
        }
        let [choose, confirm] = pages;
        if !choose.options[choose.pick].contains(EMAIL) || choose.question.contains(EMAIL) {
            return Err(format!("the choose page's pick names {EMAIL} and its question does not"));
        }
        if !confirm.question.contains(EMAIL) {
            return Err(format!("the confirm page's question names {EMAIL}"));
        }
        Ok(Pages { choose, confirm })
    }

    /// The pages as shipped (fleetd-store shipped_fleet.json).
    pub fn shipped() -> Pages {
        let words: Vec<String> = crate::duty::shipped_defaults().get(KEY).and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect();
        Pages::parse(&words).unwrap_or_default()
    }

    /// The pages a setting's value names; the shipped ones, and why, for a value that is unset or does not read.
    pub fn of(value: Option<&Value>) -> (Pages, Option<String>) {
        let Some(Value::Array(items)) = value else { return (Pages::shipped(), None) };
        let words: Vec<String> = items.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        match Pages::parse(&words) {
            Ok(pages) => (pages, None),
            Err(why) => (Pages::shipped(), Some(format!("{KEY} does not read ({why}), so the shipped pages are read"))),
        }
    }

    /// [`Pages::of`] as `settings` resolve it.
    pub fn from_settings(settings: &dyn Settings) -> (Pages, Option<String>) {
        Pages::of(settings.get(KEY).ok().as_ref())
    }
}

/// One page of the question as a read of the screen places it: its option rows, the one its cursor is on, and the one
/// fleet chooses. `cursor` is `Err` with what the read could not prove; such a page gets no key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub page: Page,
    pub email: String,
    /// The account the page says it is logged in as; the second page names its own address.
    pub signed_in: Option<String>,
    pub options: Vec<String>,
    pub cursor: Result<usize, String>,
    pub target: usize,
}

impl Question {
    /// The key that moves this page toward its pick, and the row the cursor should then be on: Enter on the pick itself.
    pub fn next_key(&self) -> Result<(Key, usize), String> {
        let at = self.cursor.clone()?;
        Ok(match at.cmp(&self.target) {
            std::cmp::Ordering::Less => (Key::Down, at + 1),
            std::cmp::Ordering::Greater => (Key::Up, at - 1),
            std::cmp::Ordering::Equal => (Key::Enter, at),
        })
    }

    /// Whether `after` is the page `key` should have made of this one: after an arrow the same page with its cursor on
    /// `next`; after Enter on the first page the second, for the same account. Enter on the second leaves no page.
    pub fn moved_to(&self, key: Key, next: usize, after: &Question) -> bool {
        match key {
            Key::Enter => self.page == Page::Choose && after.page == Page::Confirm && after.email == self.email,
            _ => *after == Question { cursor: Ok(next), ..self.clone() },
        }
    }

    /// The option the cursor is on, as drawn, or the page's pick when it is unproven.
    pub fn at(&self) -> &str {
        self.cursor.as_ref().ok().and_then(|at| self.options.get(*at)).unwrap_or(&self.options[self.target])
    }
}

/// A screen row without its padding and box strokes: whether the cursor leads it, and its words.
fn row(line: &str) -> (bool, &str) {
    let drawn = |c: char| c.is_whitespace() || ('\u{2500}'..='\u{259f}').contains(&c);
    let text = line.trim_matches(drawn);
    text.strip_prefix(['\u{276f}', '>']).map_or((false, text), |rest| (true, rest.trim_start_matches(drawn)))
}

/// The address that starts `text`, lower-cased as the homes' own are.
fn address(text: &str) -> Option<String> {
    let word = text.split_whitespace().next()?.trim_end_matches('?').to_lowercase();
    word.contains('@').then_some(word)
}

/// The address a row names where `pattern` has [`EMAIL`], when the row starts as the pattern does: enough to know what
/// the row offers, not that it reads whole.
fn opens(pattern: &str, text: &str) -> Option<String> {
    let (head, _) = pattern.split_once(EMAIL)?;
    address(squash(text).strip_prefix(head)?)
}

/// Whether `text` reads whole as `pattern`: its words exactly, or, where the pattern has [`EMAIL`], one address and at most
/// one "(<name>)" group after it, any words that hold no parentheses of their own: the display name Claude Code draws after
/// an address on every row that names one (2.1.355 on the second page's question too). More words may change what the row
/// does.
fn whole(pattern: &str, text: &str) -> bool {
    let text = squash(text);
    let Some((head, tail)) = pattern.split_once(EMAIL) else { return text == pattern };
    let Some(offer) = text.strip_prefix(head).and_then(|t| t.strip_suffix(tail)) else { return false };
    let (email, name) = offer.split_once(' ').map_or((offer, None), |(email, name)| (email, Some(name)));
    let bare = |s: &str| !s.is_empty() && !s.contains(['(', ')']);
    email.contains('@') && bare(email) && name.is_none_or(|n| n.strip_prefix('(').and_then(|n| n.strip_suffix(')')).is_some_and(bare))
}

/// The question page `screen` ends on, or None. Its last option is within `last_rows` non-blank rows of the end and no
/// cursor row follows: below a page only quoted in a conversation, the seat's own input box draws one.
pub fn read(screen: &str, last_rows: usize, pages: &Pages) -> Option<Question> {
    let rows: Vec<(bool, &str)> = screen.lines().map(row).filter(|(cursor, text)| *cursor || !text.is_empty()).collect();
    let (choose, confirm) = (&pages.choose, &pages.confirm);
    if choose.options.is_empty() || confirm.options.is_empty() {
        return None;
    }
    let head = rows.iter().rposition(|(_, t)| squash(t).starts_with(&choose.question) || opens(&confirm.question, t).is_some())?;
    let (asked, body) = (rows[head].1, &rows[head + 1..]);
    let offered = opens(&confirm.question, asked);
    let (page, text) = if offered.is_some() { (Page::Confirm, confirm) } else { (Page::Choose, choose) };
    let shape = |i: usize, t: &str| whole(&text.options[i], t);
    let find = |i: usize| body.iter().position(|(_, t)| shape(i, t));
    let pick = &text.options[text.pick];
    // The pick bounds the page even when it does not read whole, so its cursor there is a cursor on the page, a fault,
    // and never a question unseen. A pick that names no account is no proof of the page alone: every option must show.
    let target = if pick.contains(EMAIL) {
        body.iter().position(|(_, t)| opens(pick, t).is_some())?
    } else {
        (0..text.options.len()).map(find).collect::<Option<Vec<_>>>()?[text.pick]
    };
    let email = match &offered {
        Some(email) => email.clone(),
        None => opens(pick, body[target].1)?,
    };
    let signed_in = match page {
        Page::Confirm => Some(email.clone()),
        Page::Choose => text.signed_in.as_ref().and_then(|p| body.iter().find_map(|(_, t)| opens(p, t))),
    };
    let is_whole = match page {
        Page::Confirm => whole(&confirm.question, asked),
        Page::Choose => squash(asked) == choose.question && shape(text.pick, body[target].1),
    };
    let seen: Vec<usize> = (0..text.options.len()).filter_map(find).collect();
    let span = || seen.iter().copied().chain([target]);
    let (first, last) = (span().min()?, span().max()?);
    let known = seen.len() == text.options.len()
        && seen.iter().enumerate().all(|(i, at)| *at == first + i)
        && (0..text.options.len()).all(|i| body.iter().filter(|(_, t)| shape(i, t)).count() == 1)
        && body.get(last + 1).is_some_and(|(cursor, t)| !cursor && text.footers.contains(&squash(t).to_lowercase()));
    let fault = if !is_whole {
        Some(NOT_WHOLE)
    } else if !known {
        Some(NOT_KNOWN)
    } else {
        None
    };
    if last + last_rows < body.len() || body[last + 1..].iter().any(|(cursor, _)| *cursor) {
        return None;
    }
    let on: Vec<usize> = (0..=last).filter(|at| body[*at].0).collect();
    let cursor = match on[..] {
        [at] if at >= first && fault.is_none() => Ok(at - first),
        _ => Err(fault.unwrap_or("its cursor is not proven on one option").to_owned()),
    };
    Some(Question { page, email, signed_in, options: body[first..=last].iter().map(|(_, t)| (*t).to_owned()).collect(), cursor, target: target - first })
}

/// The rows of a page fleet refused for how it is drawn, as the next cure's fixture: the non-empty rows from the question
/// through the footer, the cursor's marked "> ", each address masked to `<acct>@domain`, at most `max` of them. Empty for a
/// page whose cursor was refused for any other reason, or that is not a question.
pub fn drawn(screen: &str, last_rows: usize, max: usize, pages: &Pages) -> Vec<String> {
    if !read(screen, last_rows, pages).is_some_and(|q| q.cursor.as_ref().is_err_and(|why| why == NOT_WHOLE || why == NOT_KNOWN)) {
        return Vec::new();
    }
    let rows: Vec<(bool, &str)> = screen.lines().map(row).filter(|(cursor, text)| *cursor || !text.is_empty()).collect();
    let confirm_head = pages.confirm.question.split_once(EMAIL).map_or("", |(h, _)| h);
    let head = rows.iter().rposition(|(_, t)| squash(t).starts_with(&pages.choose.question) || squash(t).starts_with(confirm_head)).unwrap_or(0);
    // A footer's first hint ("enter to confirm"), which every page's footer draws, ends what is kept: without the end
    // marker, later rows may belong to the surrounding conversation.
    let leads: Vec<&str> = pages.choose.footers.iter().chain(&pages.confirm.footers).map(|f| f.split(" \u{b7} ").next().unwrap_or(f)).collect();
    let footer = |t: &str| {
        let t = squash(t).to_lowercase();
        leads.iter().any(|l| t.starts_with(l))
    };
    let Some(at) = rows[head..].iter().position(|(_, t)| footer(t)) else { return Vec::new() };
    rows[head..=head + at].iter().take(max).map(|(cursor, text)| format!("{}{}", if *cursor { "> " } else { "" }, mask(text))).collect()
}

/// `text` with the local part of every address replaced by `<acct>`; the domain and every run of spaces stay, since a
/// column's padding is part of how a page is drawn.
fn mask(text: &str) -> String {
    // Preserve separators and padding, never an interior prefix. If several addresses are
    // joined by an unknown separator, keep only the last domain rather than a local part.
    text.split_inclusive(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
        .map(|word| match word.rsplit_once('@') {
            Some((local, domain)) => {
                let opening = local.len() - local.trim_start_matches(['(', '<', '[', '"']).len();
                format!("{}<acct>@{domain}", &local[..opening])
            }
            None => word.to_owned(),
        })
        .collect()
}

/// The word of `never` (`autoswitch.account_copy_never`) that names `seat`, its record's `project` or that project's last
/// path part, in any case.
pub fn never_names<'a>(seat: &str, project: Option<&str>, never: &'a [String]) -> Option<&'a String> {
    let project = project.map(str::trim).filter(|p| !p.is_empty());
    let folder = project.and_then(|p| Path::new(p).file_name()).and_then(|n| n.to_str());
    never.iter().find(|w| [Some(seat), project, folder].into_iter().flatten().any(|n| n.eq_ignore_ascii_case(w.trim())))
}

/// Why a start may not choose the copy `question` offers, or Ok. Fleet's own rehome is what made the question: the record
/// the start read names the home it moved from (`rehomed_from`, which the rehome writes when it carries the session), and
/// the page offers, and says it is logged in as, the account of the home the record names now. `never`, the owner's
/// `autoswitch.account_copy_never`, keeps the question for a person whatever moved it.
pub fn start_may_copy(seat: &str, record: &Map<String, Value>, never: &[String], question: &Question) -> Result<(), String> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let home = text("config_home").ok_or("its record names no config_home")?;
    if text("rehomed_from").is_none_or(|from| from == home) {
        return Err("its record names no home a rehome moved it from, so which account it goes on is the autoswitch pass's to decide".into());
    }
    if let Some(word) = never_names(seat, text("project"), never) {
        return Err(format!("{NEVER_KEY} names {word}"));
    }
    let account = crate::rehome::account_of(Path::new(home)).ok_or_else(|| format!("the account of its config home {home} does not read"))?;
    if question.email != account {
        return Err(format!("it offers {}, and its config home {home} is on {account}", question.email));
    }
    match question.signed_in.as_deref() {
        Some(signed) if signed == account => Ok(()),
        signed => Err(format!("it says the seat is logged in as {}, and its config home {home} is on {account}", signed.unwrap_or("no account it names"))),
    }
}

/// ANSWER THE QUESTION `now` SHOWS, one key at a time (the start's watch): the key toward the page's pick, then reads of
/// the screen (each `look_s`, for at most `settle_s`) until one shows the page that key should have made, and only then the
/// next key; after the second page's Enter, until the question has left the screen. A key no read proves stops the walk:
/// no further key goes, and the Err says how many went.
#[allow(clippy::too_many_arguments)]
pub fn answer(mut now: Question, pages: &Pages, last_rows: usize, look_s: f64, settle_s: f64,
              read_screen: &dyn Fn() -> Result<String, String>, send: &dyn Fn(&str) -> Result<(), String>, sleep: &mut dyn FnMut(f64)) -> Result<(), String> {
    let look_s = look_s.max(0.001);
    let mut pressed = 0usize;
    let said = |why: String, pressed: usize| match pressed {
        0 => format!("{why}; no key was pressed"),
        n => format!("{why}; {n} key(s) were pressed, and no more go"),
    };
    loop {
        let (key, next) = now.next_key().map_err(|why| said(why, pressed))?;
        let option = now.at().to_owned();
        send(key.bytes()).map_err(|e| said(format!("{key:?} on {option:?} was not sent ({e})"), pressed))?;
        pressed += 1;
        let last = key == Key::Enter && now.page == Page::Confirm;
        let window = settle_s.max(look_s) * if last { COPY_READS as f64 } else { 1.0 };
        let mut waited = 0.0;
        now = loop {
            sleep(look_s);
            waited += look_s;
            if let Ok(screen) = read_screen() {
                match read(&screen, last_rows, pages) {
                    None if last && !screen.trim().is_empty() => return Ok(()),
                    Some(after) if !last && now.moved_to(key, next, &after) => break after,
                    _ => {}
                }
            }
            if waited >= window {
                return Err(said(format!("{key:?} on {option:?} was sent, but no read proved what it did"), pressed));
            }
        };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    pub(crate) fn choose_354(email: &str, at: usize) -> String {
        let row = |i: usize, text: String| format!(" {} {text}\n", if i == at { '\u{276f}' } else { ' ' });
        format!(" This session belongs to another account\n\n Started as    another account\n Logged in as  {email}\n\n{}{}{}\n enter to confirm \u{b7} esc to exit\n",
            row(0, "Exit Claude Code".into()), row(1, "Change login".into()), row(2, format!("Copy to {email} and continue")))
    }

    /// Its second page: "esc to cancel", where 2.1.347 to 2.1.353 drew "esc to go back".
    pub(crate) fn confirm_354(email: &str, at: usize) -> String {
        let row = |i: usize, text: &str| format!(" {} {text}\n", if i == at { '\u{276f}' } else { ' ' });
        format!(" Copy this session to {email}?\n Continuing this conversation in a new account shares its history, including the files that Claude read, with that account.\n\n{}{}\n enter to confirm \u{b7} esc to cancel\n",
            row(0, "Continue"), row(1, "Go Back"))
    }

    const EMAIL_X: &str = "seat-x@example.com";

    /// 2.1.355 names the account "<email> (<name>)" on every row that names it, the second page's question too: "Copy
    /// this session to <email> (<name>)?".
    pub(crate) const CHOOSE_355: &str = include_str!("../tests/fixtures/claude-2.1.355-account-choose.txt");
    pub(crate) const CONFIRM_355: &str = include_str!("../tests/fixtures/claude-2.1.355-account-confirm.txt");
    const EMAIL_355: &str = "b@example.org";

    /// A 2.1.355 page with its cursor moved to `at`, and with or without the display name.
    fn page_355(capture: &str, rows: &[&str], at: usize, named: bool) -> String {
        let mut screen = if named { capture.to_owned() } else { capture.replace(" (Example B)", "") };
        for (i, text) in rows.iter().enumerate() {
            let (drawn, want) = ([format!("  \u{276f} {text}\n"), format!("    {text}\n")], if i == at { format!("  \u{276f} {text}\n") } else { format!("    {text}\n") });
            for d in drawn { screen = screen.replace(&d, &want); }
        }
        screen
    }

    /// TOOTH: both captured pages read with their cursor proven, with the display name it draws and without one, and
    /// the steps a read places from the captured cursors are down, down, Enter on the copy, then up, Enter on
    /// "Continue". 2.1.355's "Copy this session to <email> (<name>)?" read as a question that does not read whole, so
    /// the second page got no key.
    #[test]
    fn claude_code_2_1_355s_captured_pages_are_answered_down_down_enter_up_enter() {
        let pages = Pages::shipped();
        let choose = ["Exit Claude Code", "Change login", "Copy to b@example.org (Example B) and continue"];
        let confirm = ["Continue", "Go Back"];
        assert!(CHOOSE_355.contains("  \u{276f} Exit Claude Code\n") && CONFIRM_355.contains("  \u{276f} Go Back\n"), "the captures' own cursors");
        for named in [true, false] {
            let mut keys = Vec::new();
            for at in 0..3 {
                let screen = page_355(CHOOSE_355, &choose.map(|r| if named { r.to_owned() } else { r.replace(" (Example B)", "") }).iter().map(String::as_str).collect::<Vec<_>>(), at, named);
                let q = read(&screen, 6, &pages).unwrap_or_else(|| panic!("2.1.355's first page reads (named {named}, at {at})"));
                assert_eq!((q.page, q.email.as_str(), q.signed_in.as_deref(), q.cursor.clone(), q.target), (Page::Choose, EMAIL_355, Some(EMAIL_355), Ok(at), 2), "named {named}: {q:?}");
                keys.push(q.next_key().map(|(k, _)| k));
            }
            for at in [1, 0] {
                let q = read(&page_355(CONFIRM_355, &confirm, at, named), 6, &pages).unwrap_or_else(|| panic!("2.1.355's second page reads (named {named}, at {at})"));
                assert_eq!((q.page, q.email.as_str(), q.cursor.clone(), q.target), (Page::Confirm, EMAIL_355, Ok(at), 0), "named {named}: {q:?}");
                keys.push(q.next_key().map(|(k, _)| k));
            }
            assert_eq!(keys, [Ok(Key::Down), Ok(Key::Down), Ok(Key::Enter), Ok(Key::Up), Ok(Key::Enter)], "named {named}");
        }
        // The address must still be the one the page offers: another account's copy is another question.
        let q = read(&CONFIRM_355.replace("b@example.org (Example B)?", "c@example.org (Example B)?"), 6, &pages).expect("it reads");
        assert_eq!(q.email, "c@example.org");
    }

    #[test]
    fn the_shipped_pages_read() {
        let pages = Pages::shipped();
        assert_eq!(pages.choose.options.len(), 3, "{pages:?}");
        assert_eq!(pages.choose.options[pages.choose.pick], "Copy to <email> and continue");
        assert_eq!(pages.confirm.options[pages.confirm.pick], "Continue");
        let (_, why) = Pages::of(Some(&serde_json::json!(["choose question: Q"])));
        assert!(why.is_some_and(|why| why.contains("does not read")), "a list that leaves a page incomplete is said");
    }

    /// TOOTH: both of 2.1.354's pages read with their cursor proven, and its second page's footer is one fleet knows.
    #[test]
    fn claude_code_2_1_354s_pages_read_row_for_row() {
        let pages = Pages::shipped();
        let first = read(&choose_354(EMAIL_X, 0), 6, &pages).expect("the first page reads");
        assert_eq!((first.page, first.email.as_str(), first.signed_in.as_deref(), first.cursor.clone(), first.target), (Page::Choose, EMAIL_X, Some(EMAIL_X), Ok(0), 2), "{first:?}");
        let second = read(&confirm_354(EMAIL_X, 1), 6, &pages).expect("the second page reads");
        assert_eq!((second.page, second.cursor.clone(), second.target), (Page::Confirm, Ok(1), 0), "{second:?}");
        let other = confirm_354(EMAIL_X, 1).replace("esc to cancel", "esc to delete the original");
        assert_eq!(read(&other, 6, &pages).map(|q| q.cursor), Some(Err(NOT_KNOWN.to_owned())), "a footer fleet does not know proves no cursor");
    }

    /// The two pages as a pane draws them under the keys it is sent, and the keys.
    struct Dialog {
        page: usize,
        at: usize,
        keys: Vec<String>,
    }

    fn walk(stuck_after: Option<usize>) -> (Result<(), String>, Vec<String>) {
        let state = Arc::new(Mutex::new(Dialog { page: 0, at: 0, keys: Vec::new() }));
        let (r, s) = (Arc::clone(&state), Arc::clone(&state));
        let draw = move || -> Result<String, String> {
            let d = r.lock().unwrap();
            Ok(match d.page {
                0 => choose_354(EMAIL_X, d.at),
                1 => confirm_354(EMAIL_X, d.at),
                _ => " \u{276f} \n".to_owned(),
            })
        };
        let send = move |key: &str| -> Result<(), String> {
            let mut d = s.lock().unwrap();
            d.keys.push(key.to_owned());
            if stuck_after.is_some_and(|n| d.keys.len() > n) {
                return Ok(());
            }
            let rows = if d.page == 0 { 3 } else { 2 };
            match key {
                "\x1b[B" => d.at = (d.at + 1).min(rows - 1),
                "\x1b[A" => d.at = d.at.saturating_sub(1),
                "\r" if d.page == 0 && d.at == 2 => {
                    d.page = 1;
                    d.at = 1;
                }
                "\r" if d.page == 1 && d.at == 0 => d.page = 2,
                "\r" => d.page = 9,
                _ => {}
            }
            Ok(())
        };
        let pages = Pages::shipped();
        let now = read(&draw().unwrap(), 6, &pages).unwrap();
        let out = answer(now, &pages, 6, 0.001, 0.01, &draw, &send, &mut |_| {});
        let keys = state.lock().unwrap().keys.clone();
        (out, keys)
    }

    /// TOOTH: down, down, Enter on the copy, up, Enter on "Continue".
    #[test]
    fn a_start_walks_both_pages_to_the_copy_and_continue() {
        let (out, keys) = walk(None);
        assert_eq!(out, Ok(()));
        assert_eq!(keys, ["\x1b[B", "\x1b[B", "\r", "\x1b[A", "\r"]);
        let (out, keys) = walk(Some(1));
        assert!(out.as_ref().is_err_and(|e| e.contains("Down on \"Change login\" was sent, but no read proved") && e.contains("2 key(s)")), "{out:?}");
        assert_eq!(keys.len(), 2, "a key no read proves ends the walk: {keys:?}");
    }

    fn record(rehomed: bool, home: &Path, project: &str) -> Map<String, Value> {
        let mut rec = serde_json::json!({"config_home": home.to_string_lossy(), "project": project});
        if rehomed {
            rec["rehomed_from"] = serde_json::json!("/old/home");
        }
        rec.as_object().unwrap().clone()
    }

    #[test]
    fn a_start_copies_only_onto_its_rehomed_homes_own_account() {
        let home = std::env::temp_dir().join(format!("accountpage-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".claude.json"), serde_json::json!({"oauthAccount": {"emailAddress": EMAIL_X}}).to_string()).unwrap();
        let pages = Pages::shipped();
        let q = read(&choose_354(EMAIL_X, 0), 6, &pages).unwrap();
        assert_eq!(start_may_copy("s", &record(true, &home, "p"), &[], &q), Ok(()));
        assert!(start_may_copy("s", &record(false, &home, "p"), &[], &q).is_err_and(|e| e.contains("no home a rehome moved it from")));
        assert!(start_may_copy("s", &record(true, &home, "dev/p"), &["P".into()], &q).is_err_and(|e| e.contains("account_copy_never names P")));
        let other = read(&choose_354("seat-y@example.com", 0), 6, &pages).unwrap();
        assert!(start_may_copy("s", &record(true, &home, "p"), &[], &other).is_err_and(|e| e.contains("its config home")));
        let _ = std::fs::remove_dir_all(&home);
    }
}
