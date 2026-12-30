//! THE SHIPPED PAGES (`SHIPPED_PAGES`): each word is `PAGE PART: TEXT`, PAGE `choose` (the first page) or `confirm`
//! (the second), PART `question`, `signed in`, `option`, `pick` (the option fleet chooses, itself an option in its place)
//! or `footer` (each a footer the page may draw), `<email>` standing for the address the page names.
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
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Shipped account-question page definitions for Claude Code 2.1.347–2.1.355+.
const SHIPPED_PAGES: &[&str] = &[
    "choose question: This session belongs to another account",
    "choose signed in: Logged in as <email>",
    "choose option: Exit Claude Code",
    "choose option: Change login",
    "choose pick: Copy to <email> and continue",
    "choose footer: enter to confirm \u{00b7} esc to exit",
    "confirm question: Copy this session to <email>?",
    "confirm pick: Continue",
    "confirm option: Go Back",
    "confirm footer: enter to confirm \u{00b7} esc to go back",
    "confirm footer: enter to confirm \u{00b7} esc to cancel",
];
/// What a page's words carry where the account goes.
pub const EMAIL: &str = "<email>";
/// The owner's list of seats, projects and login addresses whose question fleet answers for nobody.
pub const NEVER_KEY: &str = "autoswitch.account_copy_never";
/// The lists that keep an account or a seat out of the copy, each with what it names.
const REFUSING_LISTS: [(&str, &str); 4] = [(ORDER_KEY, "the owner's burn order"), ("switchrule.excluded_homes", "excluded accounts"), ("capacity.homed_pools", "accounts homed to a project"),
    (NEVER_KEY, "seats, projects and accounts fleet answers for nobody")];
/// Accounts the switch may be told not to pick (`switchrule.excluded_homes`) whose conversations the owner shares all the same.
pub const SHARED_KEY: &str = "autoswitch.account_copy_shared";
/// The seat that fronts the owner: a question fleet leaves standing is told to it beside the seat's lead.
pub const FRONT_KEY: &str = "console.voice_front_lead";
/// The push-alarm class, classes, and title shared by the autoswitch pass and the pane sensor when paging the owner's phone.
pub const ALARM_CLASS: &str = "account_question";
pub const PUSH_ALARM_CLASSES: &[&str] = &["verify", "headroom", "account_question"];
pub const PUSH_TITLE: &str = "fleet autoswitch";
/// The autoswitch pass's name in [`note_told`].
pub const AUTOSWITCH_TELLER: &str = "the autoswitch pass";
/// The owner's burn order: the accounts he spends as his own.
const ORDER_KEY: &str = "switchrule.fallback_order";
/// Why an account the owner names nowhere is closed: the one reason he can end himself, by naming it.
pub const UNNAMED: &str = "is named neither in switchrule.fallback_order nor in autoswitch.account_copy_shared";
/// The family a Claude Code account's pool is listed under in capacity.homed_pools.
pub(crate) const CLAUDE_FAMILY: &str = "anthropic";

/// A seat record may carry a project name or its checkout path. Compare it the same way at start and at rehome.
pub(crate) fn project_folder(p: &str) -> String {
    Path::new(p.trim()).file_name().and_then(|n| n.to_str()).unwrap_or_default().to_lowercase()
}
/// Between a project's name and the projects that have that name too and are not meant (`NAME!=PATH`).
pub(crate) const APART: &str = "!=";
/// Whether two words name one folder: as they are written, or by what stands on the disk.
pub(crate) fn same_place(one: &str, other: &str) -> bool {
    one == other || (one.starts_with('/') && other.starts_with('/') && crate::rehome::same_dir(Path::new(one), Path::new(other)))
}
/// Whether a word of `list` says that `project`, as a seat's record says it, is not the project of its name there: one that
/// [`crate::ownaccount`] lays beside a bound project's words, never a person.
pub(crate) fn apart(list: &[String], project: &str) -> bool {
    let (own, folder) = (project.trim().trim_end_matches('/'), project_folder(project));
    list.iter().filter_map(|w| w.split_once(APART)).any(|(name, others)| project_folder(name) == folder && others.split(APART).any(|other| same_place(other, own)))
}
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
    fn parse(words: &[&str]) -> Result<Pages, String> {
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

    /// Whether a row of `screen` opens one of the pages, however the rest of it is drawn.
    pub fn shows(&self, screen: &str) -> bool {
        !self.choose.question.is_empty() && screen.lines().map(row).any(|(_, t)| squash(t).starts_with(&self.choose.question) || opens(&self.confirm.question, t).is_some())
    }

    /// Whether `text` (a `seats.blocking_prompts` row) is one of this account question's own markers
    /// (`choose.question`, `confirm.question` prefix, or a non-pick option of `confirm` such as `"Go Back"`).
    pub fn is_own_prompt(&self, text: &str) -> bool {
        self.prompt_page(text).is_some()
    }

    /// Which page (`Choose` or `Confirm`) a `seats.blocking_prompts` prompt text belongs to, if any.
    pub fn prompt_page(&self, text: &str) -> Option<Page> {
        let t = squash(text);
        if t.is_empty() || self.choose.question.is_empty() {
            return None;
        }
        if t.eq_ignore_ascii_case(&self.choose.question) {
            return Some(Page::Choose);
        }
        let confirm_head = self.confirm.question.split_once(EMAIL).map_or("", |(h, _)| h).trim();
        let is_confirm = (!confirm_head.is_empty() && t.eq_ignore_ascii_case(confirm_head))
            || self.confirm.options.iter().enumerate().any(|(i, o)| i != self.confirm.pick && t.eq_ignore_ascii_case(o));
        is_confirm.then_some(Page::Confirm)
    }

    /// Whether a pane sensor `reading` (`blocked at a CLI prompt: "<prompt>"; ...` or `... (its pane was read ...)`)
    /// names one of this account question's own prompts.
    pub fn is_own_prompt_reading(&self, reading: &str) -> bool {
        prompt_in_reading(reading).is_some_and(|p| self.is_own_prompt(p))
    }

    /// Which page a pane sensor `reading` names when the secondary pane read is unavailable.
    pub fn reading_page(&self, reading: &str) -> Option<Page> {
        if let Some(page) = prompt_in_reading(reading).and_then(|p| self.prompt_page(p)) {
            return Some(page);
        }
        (!self.choose.question.is_empty() && reading.contains(&self.choose.question)).then_some(Page::Choose)
    }

    /// Whether `screen` still waits on one of the pages: a row opens it and no live Claude input box is drawn under that row.
    /// A heading quoted earlier in conversation output sits above the live input box and is not active.
    pub fn shows_active(&self, screen: &str) -> bool {
        if self.choose.question.is_empty() {
            return false;
        }
        let lines: Vec<&str> = screen.lines().collect();
        let Some(head) = lines.iter().rposition(|line| {
            let plain = crate::health::strip_ansi(line);
            let (_, t) = row(&plain);
            squash(t).starts_with(&self.choose.question) || opens(&self.confirm.question, t).is_some()
        }) else {
            return false;
        };
        !crate::host::claude_box_live(&lines[head + 1..].join("\n"))
    }

    /// The shipped pages (inline `SHIPPED_PAGES`).
    pub fn shipped() -> Pages {
        Pages::parse(SHIPPED_PAGES).unwrap_or_default()
    }

    /// The shipped pages (settings parameter retained for existing callers).
    pub fn from_settings(_settings: &dyn Settings) -> (Pages, Option<String>) {
        (Pages::shipped(), None)
    }

    /// The `(copy, go_on)` option texts for the two pages, with `email` substituted into `choose`'s pick when given.
    pub fn pick_texts(&self, email: Option<&str>) -> Option<(String, &str)> {
        let pick = self.choose.options.get(self.choose.pick)?;
        let copy = match email {
            Some(addr) => pick.replace(EMAIL, addr),
            None => pick.clone(),
        };
        let go_on = self.confirm.options.get(self.confirm.pick)?.as_str();
        Some((copy, go_on))
    }

    /// Where the cursor starts on each page: the first page's first option, and the second page's non-pick option.
    pub fn cursor_starts(&self) -> (&str, &str) {
        let first = self.choose.options.first().map_or("", String::as_str);
        let then = self.confirm.options.iter().enumerate().find(|(i, _)| *i != self.confirm.pick).map_or("", |(_, o)| o.as_str());
        (first, then)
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

/// A page of Claude Code's own that offers a choice about an account and is none fleet knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unknown {
    /// Its first plain words ([`crate::host::heading_of`]), which name no path or address; empty when it opens with none.
    pub heading: String,
    /// Its rows as [`drawn`] keeps a known page's, under the edge it is drawn with: this reader reads them back.
    pub rows: Vec<String>,
}

/// Whether `text` names an email address (e.g. `dev@example.invalid`), never a bare `@mention` (`@seat`, `@scope/pkg`) or `user@host`.
fn has_email(text: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>' | '[' | ']' | ',' | ';' | '"' | '\''))
        .any(|tok| {
            let tok = tok.trim_end_matches(['.', '?', '!', ':']);
            let Some((local, domain)) = tok.split_once('@') else { return false };
            !local.is_empty()
                && !local.starts_with('.')
                && !local.ends_with('.')
                && local.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-'))
                && domain.contains('.')
                && domain.split('.').all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                && domain.rsplit('.').next().is_some_and(|tld| tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()))
        })
}

/// Claude Code's built-in interactive slash-command pages a person opens (`/config`, `/status`, `/usage`, `/resume`,
/// `/permissions`, `/agents`, `/mcp`, `/hooks`, `/memory`, `/tasks`, `/plugin`, `/model`, `/help`), never an account question.
const PERSON_MENU_HEADS: [&str; 12] = [
    "settings", "resume session", "permissions", "agents", "manage mcp", "mcp servers",
    "hooks", "memory", "background tasks", "plugins", "select model", "help",
];

fn is_person_menu(body: &[(bool, &str)]) -> bool {
    let head = squash(body[0].1).to_lowercase();
    if head.contains("tab to cycle") {
        return true;
    }
    if PERSON_MENU_HEADS.iter().any(|p| head == *p || head.strip_prefix(p).is_some_and(|r| r.starts_with([' ', ':']))) {
        return true;
    }
    body.last().is_some_and(|(_, t)| squash(t).to_lowercase().contains("enter to resume"))
}

pub fn unknown(screen: &str, max: usize, pages: &Pages, known: &[crate::cliprompt::Prompt]) -> Option<Unknown> {
    let plain: Vec<String> = screen.lines().map(crate::health::strip_ansi).collect();
    let clean = plain.join("\n");
    if crate::host::claude_box_live(&clean) {
        return None;
    }
    let lines: Vec<&str> = plain.iter().map(String::as_str).collect();
    let account = |t: &str| has_email(t) || t.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| w == "account" || w == "accounts");
    // The lowest edge with a cursor under it: a page may draw a rule over its footer too.
    let cursor = lines.iter().rposition(|l| row(l).0 && !row(l).1.is_empty())?;
    let edge = lines[..cursor].iter().rposition(|l| crate::host::page_edge(l))?;
    let body: Vec<(bool, &str)> = lines[edge + 1..].iter().map(|l| row(l)).filter(|(cursor, text)| *cursor || !text.is_empty()).collect();
    if body.len() < 3 || body[0].0 || body.iter().filter(|(c, _)| *c).count() != 1 || is_person_menu(&body) {
        return None;
    }
    let non_account: Vec<_> = known.iter().filter(|p| !pages.is_own_prompt(&p.text)).cloned().collect();
    let look = crate::health::PaneSettings { prompts: non_account, ..Default::default() };
    if crate::health::pane_mark(&clean, &look).is_none_or(|(kind, _)| kind != "frozen") {
        return None;
    }
    let under = lines[edge + 1..].join("\n");
    // A known account page under the edge is `read()`'s to handle, not `unknown()`'s; a page quoted in scrollback above the
    // edge, or one whose options drifted so `read()` returns None, still reads here.
    if read(&under, body.len(), pages).is_some() || !body.iter().any(|(_, t)| account(t)) {
        return None;
    }
    let mut rows: Vec<String> = body.iter().take(max).map(|(cursor, text)| format!("{}{}", if *cursor { "> " } else { "" }, mask(text))).collect();
    if !rows.is_empty() { rows.insert(0, "\u{2594}".repeat(8)); }
    Some(Unknown { heading: crate::host::heading_of(&lines[edge + 1..]).unwrap_or_default(), rows })
}

/// Whether the autoswitch pass told of the unknown page `seat` stands at, by `state`, its own state file: `binding`'s process and
/// session are the seat's own. The pane sensor says nothing beside it.
pub fn unknown_told(state: &Path, seat: &str, session: Option<&str>) -> bool {
    // fail-open-allow: an unread state file only lets the pane sensor page as it always did
    let doc = std::fs::read(state).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).unwrap_or_default();
    let told = &doc["account_question"][seat]["unknown"];
    told["kind"] == "told" && session.is_some_and(|s| told["binding"]["session"] == s)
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

/// What the owner's phone says of `seat`'s question. It names no account or path.
pub fn phone_words(seat: &str) -> String {
    format!("{seat} is stopped at Claude Code's account question, and fleet pressed nothing: its pane needs a person. Copy only if its conversation may be shared with the account its pane names.")
}

/// What it says of a page fleet does not know. It names no account or path.
pub fn phone_words_unknown(seat: &str) -> String {
    format!("{seat} stands at a page of Claude Code fleet does not know, after an account switch, and fleet pressed nothing: its pane needs a person.")
}

/// The `console.voice_front_lead` seat to copy on a standing account question, or None when unset, the stopped seat
/// itself, or already the lead being paged.
pub fn front_target<'a>(front: &'a str, seat: &str, lead: Option<&str>) -> Option<&'a str> {
    let front = front.trim();
    (!front.is_empty() && front != seat && lead != Some(front)).then_some(front)
}

/// The `(title, body)` for an owner phone page on `seat`'s account question.
pub fn phone_alarm_target(seat: &str, is_unknown: bool) -> (String, String) {
    let body = if is_unknown { phone_words_unknown(seat) } else { phone_words(seat) };
    (PUSH_TITLE.to_owned(), body)
}

/// Whether `screen` proves Claude Code came back live after the final Enter on "Continue": no account question stands
/// and Claude Code's own input box is live (a shell prompt, crash, or unknown page is never proof).
pub fn post_copy_live(screen: &str, last_rows: usize, pages: &Pages) -> bool {
    read(screen, last_rows, pages).is_none() && crate::host::claude_box_live(screen)
}

/// Where the telling of a standing question is kept, a file a seat, under the fleet global dir.
const TOLD_DIR: &str = ".state/account-question-told";

fn told_file(global: &Path, seat: &str) -> PathBuf {
    global.join(TOLD_DIR).join(format!("{seat}.json"))
}

/// Where the first sight of a question the pane sensor holds back is kept: a file of its own, as the pass writes the telling's.
const SEEN_DIR: &str = ".state/account-question-seen";

fn seen_file(global: &Path, seat: &str) -> PathBuf {
    global.join(SEEN_DIR).join(format!("{seat}.json"))
}

/// The pane sensor's name in such a note.
pub const SENSOR: &str = "the pane sensor";

/// ONE STANDING QUESTION IS TOLD ONCE. Its two tellers, the autoswitch pass and the pane sensor, each note here
/// that somebody other than the seat was told, and of which question ([`question_id`]), and neither tells what the
/// other has.
// writes: fleet's own
pub fn note_told(global: &Path, seat: &str, by: &str, id: &Value, now: f64) -> Result<(), String> {
    crate::wake::write_atomic_json(&told_file(global, seat), &json!({"by": by, "question": id, "at": now}))
}

/// Who told of the question `id` that `seat` stands at, or None: nobody, another question, or a note that does not read, which is
/// told again rather than never.
pub fn told_by(global: &Path, seat: &str, id: &Value) -> Option<String> {
    // fail-open-allow: a note that does not read is told once more, and never keeps a question from being told
    let bytes = std::fs::read(told_file(global, seat)).ok()?;
    let note = serde_json::from_slice::<Value>(&bytes).ok()?;
    note["by"].as_str().filter(|_| same_question(&note["question"], id)).map(str::to_owned)
}

/// When the question `id` was first seen at `seat`: each redraw of the page is a new episode to the pane
/// sensor, and a question it holds back must not start its time anew with every one, or with a new front. The question
/// gone, [`forget_told`] ends it.
// writes: fleet's own
pub fn first_sight(global: &Path, seat: &str, id: &Value, at: f64) -> f64 {
    let file = seen_file(global, seat);
    // fail-open-allow: a note that does not read starts the time at this sight, and the question is told that much later
    let seen = std::fs::read(&file).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|note| same_question(&note["question"], id)).and_then(|note| note["seen"].as_f64()).filter(|seen| *seen <= at);
    seen.unwrap_or_else(|| {
        let _ = crate::wake::write_atomic_json(&file, &json!({"question": id, "seen": at}));
        at
    })
}

/// What the autoswitch pass filed of the question `id` in `state`, its own state file: "told" or "stuck", the two after which it
/// presses nothing more. None: no pass met it, or one answered it, or the file does not read (the sensor's own time ends then).
pub fn pass_gave_up(state: &Path, seat: &str, id: &Value) -> Option<String> {
    // fail-open-allow: an unread state file leaves the question to the end of the sensor's wait, never untold
    let doc = serde_json::from_slice::<Value>(&std::fs::read(state).ok()?).ok()?;
    let row = &doc["account_question"][seat];
    row["kind"].as_str().filter(|kind| ["told", "stuck"].contains(kind) && same_question(&row["question"], id)).map(str::to_owned)
}

/// WHICH QUESTION A SEAT STANDS AT, as both tellers can name it: the start its record names (pane, session, home, when) and the account the page offers, null where the page did not read.
pub fn question_id(record: &Map<String, Value>, email: Option<&str>) -> Value {
    let of = |k: &str| record.get(k).cloned().unwrap_or(Value::Null);
    json!({"handle": of("handle"), "session": of("session"), "config_home": of("config_home"), "started_at": of("started_at"), "email": email})
}

/// Whether two [`question_id`]s are one question; an account no page named agrees with any.
pub fn same_question(a: &Value, b: &Value) -> bool {
    ["handle", "session", "config_home", "started_at"].iter().all(|k| a.get(k).is_some() && a[k] == b[k]) && (a["email"].is_null() || b["email"].is_null() || a["email"] == b["email"])
}

/// A look at `seat`'s pane showed no question: the next one is a new one.
// writes: fleet's own
pub fn forget_told(global: &Path, seat: &str) {
    let _ = std::fs::remove_file(told_file(global, seat));
    let _ = std::fs::remove_file(seen_file(global, seat));
}

/// Whether a words setting reads: a list of nothing but strings.
pub fn words_read(value: &Value) -> bool {
    value.as_array().is_some_and(|a| a.iter().all(Value::is_string))
}

/// Why nothing may be copied, or Ok: a list that keeps an account or a seat out of the copy is set to something that does
/// not read. Its readers take such a value as an empty list, and an account it holds out would then read as shared. An
/// unset list (`get` answers None) refuses nothing here.
pub fn lists_read(get: impl Fn(&str) -> Option<Value>) -> Result<(), String> {
    match REFUSING_LISTS.iter().find(|(key, _)| get(key).is_some_and(|v| !words_read(&v))) {
        Some((key, what)) => Err(format!("the list of {what} did not read ({key}); nothing copied")),
        None => Ok(()),
    }
}

/// Whose account a start would spend ([`Closed::start_on`]): the seat's own project's or a shared one, somebody else's (in
/// words), or not known (why). No word here carries a login address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOn { Open, Foreign(String), NotKnown(String) }

/// WHOSE CONVERSATIONS MAY BE COPIED, the one rule of the autoswitch pass that answers the question and of the
/// render that turns it off in a home. An account is open only when the owner names it: in his burn order
/// (`switchrule.fallback_order`), or in `autoswitch.account_copy_shared`. Every other one is closed, known or new,
/// on the pool's plan or not: it may be somebody else's, and a copy cannot be taken back where a refusal costs one
/// page. An account Claude pools home to a project (`capacity.homed_pools`) and one `autoswitch.account_copy_never`
/// names stay closed whatever names them open. An address is matched whole, in any case.
#[derive(Debug, Clone, Default)]
pub struct Closed {
    open: Vec<String>,
    excluded: Vec<String>,
    never: Vec<String>,
    homed: Vec<(String, String, String)>,
    /// The words `homed` was read from: some keep a project of the same name apart ([`apart`]).
    pools: Vec<String>,
}

impl Closed {
    /// [`lists_read`], then the rule, over the settings `get` reads by key (None: unset).
    pub fn of(get: impl Fn(&str) -> Option<Value>) -> Result<Closed, String> {
        lists_read(&get)?;
        Ok(Closed::read(|key| get(key).and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())).unwrap_or_default()))
    }

    /// The rule over the settings `words` reads by key; a list that does not read is [`lists_read`]'s to refuse first.
    pub fn read(words: impl Fn(&str) -> Vec<String>) -> Closed {
        let pools = words("capacity.homed_pools");
        let homed = crate::rehome::homed_owners(Some(&json!(pools)));
        Closed { open: [words(ORDER_KEY), words(SHARED_KEY)].concat(), excluded: words("switchrule.excluded_homes"), never: words(NEVER_KEY), homed, pools }
    }

    /// The projects Claude pools home `email` to, by its address or its m- measured key; another vendor's pool says nothing.
    pub fn homed_to(&self, email: &str) -> Vec<&str> {
        let key = crate::rehome::measured_key(email);
        self.homed.iter().filter(|(family, a, _)| family == CLAUDE_FAMILY && (*a == key || crate::rehome::measured_key(a) == key)).map(|(_, _, p)| p.as_str()).collect()
    }

    /// Whether the owner names `email` as one every project may use.
    pub fn shared(&self, email: &str) -> bool { named(&self.open, email) }

    /// Whether these settings name no account at all: nothing to hold a start against.
    pub fn names_nobody(&self) -> bool { self.open.is_empty() && self.never.is_empty() && self.homed.is_empty() }

    /// Whether a seat of `project` may start on `email`: on its own project's account always (an address in
    /// `autoswitch.account_copy_never` keeps its conversations at home, and its own project IS its home), else on one the
    /// owner shares. One homed to another project, or named by `autoswitch.account_copy_never`, is somebody else's. One no
    /// setting names is nobody's known: never refused on a guess.
    pub fn start_on(&self, project: Option<&str>, email: &str) -> StartOn {
        let folder = project_folder;
        let own = project.filter(|p| !apart(&self.pools, p)).map(folder).filter(|p| !p.is_empty());
        let owners: Vec<&str> = self.homed_to(email).into_iter().filter(|p| !folder(p).is_empty()).collect();
        if own.is_some_and(|own| owners.iter().any(|p| folder(p) == own)) { return StartOn::Open; }
        if !owners.is_empty() { return StartOn::Foreign(format!("the account of project {}", owners.join(" and "))); }
        if named(&self.never, email) { return StartOn::Foreign(format!("an account {NEVER_KEY} keeps apart, whose project no setting names")); }
        // `capacity.homed_pools` homes it and leaves the project blank: whose it is does not read, shared or not.
        if !self.homed_to(email).is_empty() { return StartOn::NotKnown("capacity.homed_pools homes its account to a project it does not name".into()); }
        if named(&self.open, email) { return StartOn::Open; }
        StartOn::NotKnown(format!("its account {UNNAMED}, and capacity.homed_pools homes it to no project"))
    }

    /// Why a seat of `project` does not pay for a model turn with the account `email` (None: the login does not read), or
    /// None: an account the switch holds out, or another project's, pays only for its own project.
    pub fn not_payer(&self, project: Option<&str>, email: Option<&str>) -> Option<String> {
        let Some(email) = email else {
            return (!(self.excluded.is_empty() && self.never.is_empty() && self.homed.is_empty())).then(|| "its account does not read".to_owned());
        };
        let folder = project_folder;
        if project.filter(|p| !apart(&self.pools, p)).map(folder).is_some_and(|own| !own.is_empty() && self.homed_to(email).iter().any(|p| folder(p) == own)) { return None; }
        if named(&self.excluded, email) { return Some(format!("switchrule.excluded_homes names {email}")); }
        match self.start_on(project, email) { StartOn::Foreign(whose) => Some(format!("{email} is {whose}")), _ => None }
    }

    /// Why no conversation of `email` is copied and none goes to it, or None.
    pub fn why(&self, email: &str) -> Option<String> {
        if named(&self.never, email) { return Some(format!("{NEVER_KEY} names {email}")); }
        if !self.homed_to(email).is_empty() { return Some(format!("{email} is a project's own account (capacity.homed_pools)")); }
        (!named(&self.open, email)).then(|| format!("{email} {UNNAMED}"))
    }

    /// Why a seat living on `email` keeps its whole project's conversations to itself, or None: the switch holds that account out
    /// or fleet answers for it never, and it is closed.
    pub fn keeps_project(&self, email: &str) -> Option<String> {
        self.why(email).filter(|_| named(&self.excluded, email) || named(&self.never, email))
    }
}

/// Whether `list` names the login address `email`, whole and in any case.
fn named(list: &[String], email: &str) -> bool {
    list.iter().any(|w| w.trim().eq_ignore_ascii_case(email.trim()))
}

/// The word of `never` (`autoswitch.account_copy_never`) that names `seat`, its record's `project` or that project's last
/// path part, in any case.
pub fn never_names<'a>(seat: &str, project: Option<&str>, never: &'a [String]) -> Option<&'a String> {
    let project = project.map(str::trim).filter(|p| !p.is_empty() && !apart(never, p));
    let folder = project.and_then(|p| Path::new(p).file_name()).and_then(|n| n.to_str());
    never.iter().find(|w| [Some(seat), project, folder].into_iter().flatten().any(|n| n.eq_ignore_ascii_case(w.trim())))
}

/// Why a start may not choose the copy `question` offers, or Ok. Fleet's own rehome is what made the question: the record
/// the start read names the home it moved from (`rehomed_from`, which the rehome writes when it carries the session), and
/// the page offers, and says it is logged in as, the account of the home the record names now. A rehome proves neither
/// account the owner's, since his burn order only sorts the homes it picks from, so `closed` answers for both.
pub fn start_may_copy(seat: &str, record: &Map<String, Value>, closed: &Closed, question: &Question) -> Result<(), String> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let home = text("config_home").ok_or("its record names no config_home")?;
    if text("rehomed_from").is_none_or(|from| from == home) {
        return Err("its record names no home a rehome moved it from, so which account it goes on is the autoswitch pass's to decide".into());
    }
    let account = crate::rehome::account_of(Path::new(home)).ok_or_else(|| format!("the account of its config home {home} does not read"))?;
    copy_joins(seat, record, closed, &account)?;
    if question.email != account {
        return Err(format!("it offers {}, and its config home {home} is on {account}", question.email));
    }
    match question.signed_in.as_deref() {
        Some(signed) if signed == account => Ok(()),
        signed => Err(format!("it says the seat is logged in as {}, and its config home {home} is on {account}", signed.unwrap_or("no account it names"))),
    }
}

/// Why `seat`'s conversation may not go on with `account`, or Ok: fleet answers for that seat never, `account` is closed, or
/// the account of the home a rehome moved the seat from is closed or does not read.
fn copy_joins(seat: &str, record: &Map<String, Value>, closed: &Closed, account: &str) -> Result<(), String> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(word) = never_names(seat, text("project"), &closed.never) { return Err(format!("{NEVER_KEY} names {word}")); }
    if let Some(why) = closed.why(account) { return Err(why); }
    if let Some(from) = text("rehomed_from").filter(|from| text("config_home") != Some(*from)) {
        let left = crate::rehome::account_of(Path::new(from)).ok_or_else(|| format!("the account of the home it was moved from, {from}, does not read"))?;
        if let Some(why) = closed.why(&left) { return Err(why); }
    }
    Ok(())
}

/// Why `fleet seat key SEAT enter` may not go into `screen`, or Ok: Enter there would choose the copy, or may, and
/// [`copy_joins`] refuses it. `row` is the option the cursor is on as the pane's reader sees it. An option that copies nothing
/// ("Exit Claude Code", "Go Back") takes its Enter; a page that does not read whole has no other option fleet can vouch for.
pub fn enter_may_go(seat: &str, record: &Map<String, Value>, rule: Result<Closed, String>, screen: &str, row: Option<&str>, last_rows: usize, pages: &Pages) -> Result<(), String> {
    let question = read(screen, last_rows, pages);
    if question.is_none() && !pages.shows_active(screen) { return Ok(()); }
    let row = question.as_ref().and_then(|q| q.cursor.is_ok().then(|| q.at())).or(row);
    let harmless = [&pages.choose, &pages.confirm].into_iter().flat_map(|p| p.options.iter().enumerate().filter(|(i, _)| *i != p.pick)).any(|(_, o)| row.is_some_and(|r| squash(r) == *o));
    if harmless { return Ok(()); }
    let question = question.ok_or("the account it offers does not read")?;
    copy_joins(seat, record, &rule?, &question.email)
}

/// Extract the prompt text from a pane sensor reading (`blocked at a CLI prompt: "<prompt>"; ...` or `... (its pane was read ...)`).
fn prompt_in_reading(reading: &str) -> Option<&str> {
    let rest = reading.strip_prefix("blocked at a CLI prompt: ")?;
    if let Some(after_quote) = rest.strip_prefix('"') {
        return after_quote.split_once('"').map(|(p, _)| p);
    }
    Some(rest.split(';').next().unwrap_or(rest).split(" (its pane was read ").next().unwrap_or(rest))
}

/// What is filed when a sent key had no proving read.
pub fn unproven_key(key: Key, option: &str) -> String {
    format!("{key:?} on \"{option}\" was sent, but no read proved what it did")
}

/// Why [`walk`] stopped before the question left the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalkHalt {
    /// No key went (and no fenced slot was spent); a later pass may try again.
    Untouched,
    /// At least one key went (or a fenced slot was spent) and a step failed or was unproven; nothing more goes.
    Stuck,
    /// The final Enter on the confirm page went, but no read proved the copy went through yet.
    Unread,
}

/// Error returned by [`walk`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkErr {
    pub kind: WalkHalt,
    pub why: String,
    pub pressed: usize,
}

/// Error returned by [`StepSeam::send`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendErr {
    pub why: String,
    /// Optional explicit halt classification (`Some(WalkHalt::Stuck)` when a one-shot fence was spent,
    /// or `Some(WalkHalt::Unread)` when an unconfirmed final Enter was sent). `None` classifies by `pressed`.
    pub halt: Option<WalkHalt>,
}

/// Seam for [`walk`]: how a caller sends one key, waits, reads the pane, and validates the resulting state.
pub trait StepSeam {
    type Read;
    fn pages(&self) -> &Pages;
    fn last_rows(&self) -> usize;
    fn send(&mut self, now: &Question, key: Key, at: usize) -> Result<(), SendErr>;
    fn max_reads(&self, last: bool) -> usize;
    fn sleep(&mut self);
    fn read(&mut self) -> Option<Self::Read>;
    fn screen<'a>(&self, item: &'a Self::Read) -> &'a str;
    fn same_owner(&self, _item: &Self::Read) -> bool { true }
    fn copy_ready(&self, item: &Self::Read) -> bool {
        post_copy_live(self.screen(item), self.last_rows(), self.pages())
    }
}

/// ONE STEPPER FOR CLAUDE CODE'S ACCOUNT QUESTION (shared by the start watch [`answer`] and the autoswitch pass):
/// picks the next cursor key from `now`, sends it through `seam`, waits up to `seam.max_reads(last)` reads, and
/// advances only on a screen that proves `now.moved_to(key, next, &after)` (or, after Confirm+Enter, when
/// `seam.copy_ready` holds). Any unproven or failed step stops immediately; no further key goes.
pub fn walk<S: StepSeam>(mut now: Question, seam: &mut S) -> Result<S::Read, WalkErr> {
    let mut pressed = 0usize;
    loop {
        let halt_before = if pressed > 0 { WalkHalt::Stuck } else { WalkHalt::Untouched };
        let at = now.cursor.clone().map_err(|why| WalkErr { kind: halt_before, why, pressed })?;
        let (key, next) = now.next_key().map_err(|why| WalkErr { kind: halt_before, why, pressed })?;
        let option = now.options[at].clone();
        let last = key == Key::Enter && now.page == Page::Confirm;
        seam.send(&now, key, at).map_err(|e| WalkErr {
            kind: e.halt.unwrap_or(halt_before),
            why: e.why,
            pressed,
        })?;
        pressed += 1;
        let reads = seam.max_reads(last).max(1);
        let mut next_q = None;
        for _ in 0..reads {
            seam.sleep();
            let Some(item) = seam.read() else { continue };
            if last {
                if seam.copy_ready(&item) {
                    return Ok(item);
                }
            } else if let Some(after) = read(seam.screen(&item), seam.last_rows(), seam.pages()) {
                if seam.same_owner(&item) && now.moved_to(key, next, &after) {
                    next_q = Some(after);
                    break;
                }
            }
        }
        now = next_q.ok_or_else(|| WalkErr {
            kind: if last { WalkHalt::Unread } else { WalkHalt::Stuck },
            why: unproven_key(key, &option),
            pressed,
        })?;
    }
}

/// ANSWER THE QUESTION `now` SHOWS, one key at a time (the start's watch): delegates to [`walk`] over plain pane
/// reads and sends, formatting the error with how many keys went.
#[allow(clippy::too_many_arguments)]
pub fn answer(now: Question, pages: &Pages, last_rows: usize, look_s: f64, settle_s: f64,
              read_screen: &dyn Fn() -> Result<String, String>, send: &dyn Fn(&str) -> Result<(), String>, sleep: &mut dyn FnMut(f64)) -> Result<(), String> {
    struct WatchSeam<'a> {
        pages: &'a Pages,
        last_rows: usize,
        look_s: f64,
        settle_s: f64,
        read_screen: &'a dyn Fn() -> Result<String, String>,
        send: &'a dyn Fn(&str) -> Result<(), String>,
        sleep: &'a mut dyn FnMut(f64),
    }
    impl StepSeam for WatchSeam<'_> {
        type Read = String;
        fn pages(&self) -> &Pages { self.pages }
        fn last_rows(&self) -> usize { self.last_rows }
        fn send(&mut self, now: &Question, key: Key, at: usize) -> Result<(), SendErr> {
            (self.send)(key.bytes()).map_err(|e| SendErr { why: format!("{key:?} on \"{}\" was not sent ({e})", now.options[at]), halt: None })
        }
        fn max_reads(&self, last: bool) -> usize {
            let window = self.settle_s.max(self.look_s) * if last { COPY_READS as f64 } else { 1.0 };
            (window / self.look_s).ceil().max(1.0) as usize
        }
        fn sleep(&mut self) { (self.sleep)(self.look_s); }
        fn read(&mut self) -> Option<String> { (self.read_screen)().ok() }
        fn screen<'a>(&self, item: &'a String) -> &'a str { item }
    }
    let mut seam = WatchSeam { pages, last_rows, look_s: look_s.max(0.001), settle_s, read_screen, send, sleep };
    walk(now, &mut seam).map(|_| ()).map_err(|err| match err.pressed {
        0 => format!("{}; no key was pressed", err.why),
        n => format!("{}; {n} key(s) were pressed, and no more go", err.why),
    })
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
        assert!(Pages::parse(&["choose question: Q"]).is_err(), "a list that leaves a page incomplete is rejected");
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

    fn walk(stuck_after: Option<usize>, after: &str) -> (Result<(), String>, Vec<String>) {
        let state = Arc::new(Mutex::new(Dialog { page: 0, at: 0, keys: Vec::new() }));
        let (r, s) = (Arc::clone(&state), Arc::clone(&state));
        let after = after.to_owned();
        let draw = move || -> Result<String, String> {
            let d = r.lock().unwrap();
            Ok(match d.page {
                0 => choose_354(EMAIL_X, d.at),
                1 => confirm_354(EMAIL_X, d.at),
                _ => after.clone(),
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
        let live_box = "────────────────────\n\u{276f} \n";
        let (out, keys) = walk(None, live_box);
        assert_eq!(out, Ok(()));
        assert_eq!(keys, ["\x1b[B", "\x1b[B", "\r", "\x1b[A", "\r"]);
        let (out, keys) = walk(Some(1), live_box);
        assert!(out.as_ref().is_err_and(|e| e.contains("Down on \"Change login\" was sent, but no read proved") && e.contains("2 key(s)")), "{out:?}");
        assert_eq!(keys.len(), 2, "a key no read proves ends the walk: {keys:?}");
    }

    #[test]
    fn answer_refuses_shell_or_crash_after_final_enter() {
        for (case, after) in [("shell", "user@host:~$ \n"), ("crash", "panicked at 'boom'\n")] {
            let (out, _) = walk(None, after);
            assert!(out.is_err(), "{case}: exiting to {after:?} must not report Ok(()): {out:?}");
        }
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
        let closed = |order: &[&str], never: &[&str]| Closed::of(|key| match key { ORDER_KEY => Some(json!(order)), NEVER_KEY => Some(json!(never)), _ => None }).unwrap();
        let both = [EMAIL_X, "left@example.org"];
        let left = home.join("left");
        std::fs::create_dir_all(&left).unwrap();
        let mut moved = record(true, &home, "dev/p");
        moved.insert("rehomed_from".into(), json!(left.to_string_lossy()));
        let refused = |order: &[&str], never: &[&str]| start_may_copy("s", &moved, &closed(order, never), &q).err().unwrap_or_default();
        assert!(refused(&both, &[]).contains("does not read"), "{}", refused(&both, &[]));
        std::fs::write(left.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "left@example.org"}}).to_string()).unwrap();
        assert_eq!(refused(&both, &["z@example.org"]), "");
        // Named nowhere: the account it goes on, and the one it left.
        assert!(refused(&both[1..], &[]).contains(&format!("{EMAIL_X} {UNNAMED}")) && refused(&both[..1], &[]).contains(&format!("left@example.org {UNNAMED}")));
        assert!(refused(&both, &["Left@example.org"]).contains("account_copy_never names left@example.org") && refused(&both, &[&EMAIL_X.to_uppercase()]).contains("account_copy_never names"));
        assert!(refused(&both, &["P"]).contains("account_copy_never names P"));
        assert!(start_may_copy("s", &record(false, &home, "p"), &closed(&both, &[]), &q).is_err_and(|e| e.contains("no home a rehome moved it from")));
        let other = read(&choose_354("seat-y@example.com", 0), 6, &pages).unwrap();
        assert!(start_may_copy("s", &moved, &closed(&both, &[]), &other).is_err_and(|e| e.contains("its config home")));
        let _ = std::fs::remove_dir_all(&home);
    }

    // danger: stuck: quoted own-prompt readings and walk halt classifications must stay aligned across callers.
    #[test]
    fn quoted_prompt_readings_and_walk_halt_kinds_hold() {
        let pages = Pages::shipped();
        assert!(pages.is_own_prompt_reading("blocked at a CLI prompt: \"Go Back\"; no row answers it"));
        assert_eq!(pages.reading_page("blocked at a CLI prompt: \"Go Back\"; no row answers it"), Some(Page::Confirm));
        assert_eq!(pages.reading_page("blocked at a CLI prompt: \"This session belongs to another account\"; no row answers it"), Some(Page::Choose));
        assert!(!pages.is_own_prompt_reading("blocked at a CLI prompt: \"Trust this folder?\"; no row answers it"));
        struct Stub { pages: Pages, reject: bool }
        impl StepSeam for Stub {
            type Read = String;
            fn pages(&self) -> &Pages { &self.pages }
            fn last_rows(&self) -> usize { 6 }
            fn send(&mut self, _: &Question, _: Key, _: usize) -> Result<(), SendErr> {
                if self.reject { Err(SendErr { why: "no".into(), halt: None }) } else { Ok(()) }
            }
            fn max_reads(&self, _: bool) -> usize { 1 }
            fn sleep(&mut self) {}
            fn read(&mut self) -> Option<String> { Some("   ".into()) }
            fn screen<'a>(&self, s: &'a String) -> &'a str { s }
        }
        let q = read(&choose_354(EMAIL_X, 0), 6, &pages).unwrap();
        assert_eq!(super::walk(q, &mut Stub { pages: pages.clone(), reject: true }).unwrap_err().kind, WalkHalt::Untouched);
        let qc = read(&confirm_354(EMAIL_X, 0), 6, &pages).unwrap();
        assert_eq!(super::walk(qc, &mut Stub { pages, reject: false }).unwrap_err().kind, WalkHalt::Unread);
    }
}
