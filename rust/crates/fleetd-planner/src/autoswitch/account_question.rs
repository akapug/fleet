//! Claude Code's account question, the last thing an account switch leaves open. After the fleet home moved, a
//! running seat's next message is answered by two pages: "This session belongs to another account", its cursor on
//! "Exit Claude Code", and after "Copy to <email> (<name>) and continue" a second one, "Copy this session to
//! <email>?", its cursor on "Go Back". A bare Enter ends the seat on the first page and undoes the choice on the
//! second, so no key goes that a read of the screen did not place. The rows, as each of those versions draws them,
//! and the only ones a key goes into: "Exit Claude Code", "Change login", "Copy to <email> (<name>) and continue",
//! then "enter to confirm"; and "Copy this session to <email>?" over "Continue", "Go Back", then "enter to
//! confirm".
//!
//! Copying shares the conversation with another account, so `autoswitch.account_copy_auto_send` is off as shipped: the seat's
//! lead is told once, with the exact choice. On, it is answered only for the account the fleet home points at now, in the
//! switch pool and not in `switchrule.excluded_homes`, and only for a conversation that came from such an account.
//!
//! WHERE A CONVERSATION CAME FROM is in its own transcript, the record Claude Code raises the question from (measured on
//! 2.1.347): a `session-owner` row names the account and organization it belongs to, and a `derived-from` row the session it
//! was resumed, compacted or copied from. Nothing else proves it: the switch's last target, the seat record's homes and the
//! transcript's place (the homes share one projects dir) say where a seat ran, never whose the conversation is. The account
//! says nothing of what it holds: a seat whose project has an account of its own is a person's, and
//! `autoswitch.account_copy_never` names the seats and projects fleet answers for nobody.
use super::{email_of, login, read_json, real, rule, safe_secs, DialogBinding, DialogKey, DialogPane, HostAccount, Pass, DIALOG_SPENT};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const HEAD: &str = "This session belongs to another account";
/// The family a Claude Code account's pool is listed under in capacity.homed_pools (publisher/mod.rs FAMILIES).
const CLAUDE_POOL_FAMILY: &str = "anthropic";
const SIGNED_IN: &str = "Logged in as ";
const EXIT: &str = "Exit Claude Code";
const CHANGE: &str = "Change login";
const COPY: &str = "Copy to ";
const COPY_END: &str = " and continue";
const CONFIRM_HEAD: &str = "Copy this session to ";
const CONTINUE: &str = "Continue";
const BACK: &str = "Go Back";
const CHOOSE_FOOTER: &str = "enter to confirm \u{b7} esc to exit";
const CONFIRM_FOOTER: &str = "enter to confirm \u{b7} esc to go back";
/// Why a page is refused for how it is drawn, whatever its cursor: kept with the rows that were seen ([`drawn`]).
const NOT_WHOLE: &str = "its question does not read whole";
const NOT_KNOWN: &str = "its options are not the ones fleet knows, row for row";
/// How many more settles the last page gets to leave the screen.
const COPY_READS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Choose,
    Confirm,
}

/// One page of the question as a read of the screen places it: its option rows, the one its cursor is on, and the one that
/// carries the session over. `cursor` is `Err` with what the read could not prove; such a page gets no key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Question {
    page: Page,
    email: String,
    /// The account the page says it is logged in as; the second page names none of its own.
    signed_in: Option<String>,
    options: Vec<String>,
    cursor: Result<usize, String>,
    target: usize,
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

/// A row a page offers, by its words.
type Shape = fn(&str) -> bool;

/// A row that offers a copy at all: enough to know the page is the question.
fn copies(text: &str) -> bool {
    text.starts_with(COPY) && address(&text[COPY.len()..]).is_some()
}

/// The copy row whole: "Copy to <email> and continue", or "Copy to <email> (<name>) and continue" with <name> one group
/// that holds no parentheses of its own. More words may change what the row does.
fn copies_whole(text: &str) -> bool {
    let Some(offer) = text.strip_prefix(COPY).and_then(|t| t.strip_suffix(COPY_END)) else { return false };
    let (email, name) = offer.split_once(' ').map_or((offer, None), |(email, name)| (email, Some(name)));
    let bare = |s: &str| !s.is_empty() && !s.contains(['(', ')']);
    email.contains('@') && bare(email) && name.is_none_or(|n| n.strip_prefix('(').and_then(|n| n.strip_suffix(')')).is_some_and(bare))
}

/// Each page's options, in the order Claude Code draws them (2.1.347 to 2.1.353), and the one that carries the session over.
static CHOOSE: [Shape; 3] = [|t| t == EXIT, |t| t == CHANGE, copies_whole];
static CONFIRM: [Shape; 2] = [|t| t == CONTINUE, |t| t == BACK];

/// The question page `screen` ends on, or None. Its last option is within `last_rows` non-blank rows of the end and no
/// cursor row follows: below a page only quoted in a conversation, the seat's own input box draws one.
pub(super) fn read(screen: &str, last_rows: usize) -> Option<Question> {
    let rows: Vec<(bool, &str)> = screen.lines().map(row).filter(|(cursor, text)| *cursor || !text.is_empty()).collect();
    let head = rows.iter().rposition(|(_, t)| t.starts_with(HEAD) || (t.starts_with(CONFIRM_HEAD) && address(&t[CONFIRM_HEAD.len()..]).is_some()))?;
    let (asked, body) = (rows[head].1, &rows[head + 1..]);
    let find = |want: Shape| body.iter().position(|(_, t)| want(t));
    let (page, shapes, footer, target, email, signed_in, whole) = if let Some(rest) = asked.strip_prefix(CONFIRM_HEAD) {
        let email = address(rest)?;
        let whole = rest.strip_suffix('?').is_some_and(|a| !a.contains(char::is_whitespace));
        find(CONFIRM[1])?;
        (Page::Confirm, &CONFIRM[..], CONFIRM_FOOTER, find(CONFIRM[0])?, email.clone(), Some(email), whole)
    } else {
        let copy = find(copies)?;
        let email = address(&body[copy].1[COPY.len()..])?;
        let signed_in = find(|t| t.starts_with(SIGNED_IN)).and_then(|at| address(&body[at].1[SIGNED_IN.len()..]));
        (Page::Choose, &CHOOSE[..], CHOOSE_FOOTER, copy, email, signed_in, asked == HEAD && copies_whole(body[copy].1))
    };
    let seen: Vec<usize> = shapes.iter().filter_map(|shape| find(*shape)).collect();
    // The row that offers the copy bounds the page even when it does not read whole, so its cursor there is a cursor on the
    // page, a fault, and never a question unseen.
    let span = || seen.iter().copied().chain([target]);
    let (first, last) = (span().min()?, span().max()?);
    let known = seen.len() == shapes.len()
        && seen.iter().enumerate().all(|(i, at)| *at == first + i)
        && shapes.iter().all(|shape| body.iter().filter(|(_, t)| shape(t)).count() == 1)
        && body.get(last + 1).is_some_and(|(cursor, t)| !cursor && t.to_lowercase() == footer);
    let fault = if !whole {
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
pub(super) fn drawn(screen: &str, last_rows: usize, max: usize) -> Vec<String> {
    if !read(screen, last_rows).is_some_and(|q| q.cursor.as_ref().is_err_and(|why| why == NOT_WHOLE || why == NOT_KNOWN)) {
        return Vec::new();
    }
    let rows: Vec<(bool, &str)> = screen.lines().map(row).filter(|(cursor, text)| *cursor || !text.is_empty()).collect();
    let head = rows.iter().rposition(|(_, t)| t.starts_with(HEAD) || t.starts_with(CONFIRM_HEAD)).unwrap_or(0);
    let footer = |t: &str| t.to_lowercase().starts_with("enter to ");
    // Without the end marker, subsequent rows may belong to the surrounding conversation.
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

/// A transcript's `session-owner` and `derived-from` rows, the whole file read a line at a time. A row that names either and
/// does not parse is an `Err`, never a row passed over; a last line still being written is left out.
fn provenance(path: &Path) -> Result<Vec<Value>, String> {
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(|e| e.to_string())?;
    let (mut reader, mut line, mut rows) = (BufReader::with_capacity(1 << 20, file), Vec::new(), Vec::new());
    while reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())? > 0 && line.ends_with(b"\n") {
        let text = String::from_utf8_lossy(&line);
        if text.contains("\"session-owner\"") || text.contains("\"derived-from\"") {
            let row: Value = serde_json::from_str(&text).map_err(|e| format!("a row of it does not read ({e})"))?;
            if row["type"] == "session-owner" || row["type"] == "derived-from" { rows.push(row); }
        }
        line.clear();
    }
    Ok(rows)
}

/// Why the question was not answered: no key went (a later pass may try again), or one did and nothing more will.
enum Halt {
    Untouched(String),
    Stuck(String),
}

impl Pass<'_> {
    fn question_on(&self, screen: &str) -> Option<Question> {
        read(screen, self.num("autoswitch.dialog_last_rows").max(1.0) as usize)
    }

    /// Whether a read shows the account question at all.
    pub(super) fn asks_account(&self, screen: &str) -> bool {
        self.question_on(screen).is_some()
    }

    /// Why `email`, signed in at `home`, is not an account fleet shares conversations among: excluded, or off the pool plan.
    fn pool_account(&self, email: &str, home: &Path) -> Result<(), String> {
        if self.rule.excluded.iter().any(|e| e.trim().eq_ignore_ascii_case(email)) {
            return Err(format!("{email} is in switchrule.excluded_homes"));
        }
        let plan = login(home, self.now, self.num("autoswitch.token_margin_s"), self.bytes("autoswitch.claude_json_max_bytes")).map(|l| l.plan);
        if self.rule.pool_plan.is_empty() || !plan.is_some_and(|p| p.starts_with(&self.rule.pool_plan)) {
            return Err(format!("{email} is not in the switch pool"));
        }
        Ok(())
    }

    /// Why `autoswitch.account_copy_never` keeps this seat's question for a person, or Ok.
    fn never_copied(&self, seat: &str, rec: &Value) -> Result<(), String> {
        let never = self.s.words("autoswitch.account_copy_never");
        let project = rec["project"].as_str().map(str::trim).filter(|p| !p.is_empty());
        let folder = project.and_then(|p| Path::new(p).file_name()).and_then(|n| n.to_str());
        if let Some(word) = never.iter().find(|w| [Some(seat), project, folder].into_iter().flatten().any(|n| n.eq_ignore_ascii_case(w.trim()))) {
            return Err(format!("autoswitch.account_copy_never names {word}"));
        }
        Ok(())
    }

    /// Why `seat`'s project keeps its conversations to itself, or Ok: a seat of that project runs on an account the owner
    /// excluded, so the project has an account of its own. A seat whose project is not recorded is a person's to place. Only a
    /// Claude Code seat is on a Claude account: another vendor's seat of the project names none and says nothing here.
    ///
    /// An excluded account `capacity.homed_pools` homes to ANOTHER project is that project's, by the owner's word, and
    /// a seat of this one placed on it is a guest there. Whose the conversation itself is stays `came_from_pool`'s to
    /// prove.
    fn project_shares(&self, rec: &Value) -> Result<(), String> {
        // By its folder's name, as never_copied reads it: a record may name the project or its path.
        let folder = |p: &str| Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or(p).to_lowercase();
        let of = |r: &Value| r["project"].as_str().map(str::trim).map(folder).filter(|p| !p.is_empty());
        let project = of(rec).ok_or("its record names no project to hold against excluded accounts and autoswitch.account_copy_never")?;
        let records = self.seams.records().map_err(|e| format!("the seat register did not read ({e})"))?;
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        let native = self.s.text("seats.native_harness");
        let owners = fleetd_seats::rehome::homed_owners(Some(&json!(self.s.words("capacity.homed_pools"))));
        // A guest only on positive, unambiguous evidence: the account (by address or its m- measured key) is homed by
        // Claude pools only to one other project, named. Another vendor's pool on the same address says nothing about the
        // Claude account; a blank project, this project, or two projects keep the refusal.
        let guest = |email: &str| {
            let key = super::rule::measured_key(email);
            let mine: Vec<&str> = owners.iter()
                .filter(|(family, a, _)| family.as_str() == CLAUDE_POOL_FAMILY && (if a.starts_with("m-") { a.clone() } else { super::rule::measured_key(a) }) == key)
                .map(|(_, _, p)| p.as_str()).collect();
            let Some(first) = mine.first().map(|p| folder(p)) else { return false };
            !first.is_empty() && first != project && mine.iter().all(|p| folder(p) == first)
        };
        for (seat, r) in records.iter().filter(|(_, r)| of(r).as_ref() == Some(&project) && r["harness"].as_str().is_none_or(|h| h.starts_with(&native))) {
            let Some(home) = r["config_home"].as_str().filter(|h| !h.trim().is_empty()) else { continue };
            // An account that does not read may be the excluded one: it refuses.
            let email = email_of(Path::new(home), max).ok_or_else(|| format!("the account of {seat}, a seat of its project {project}, did not read"))?;
            if self.rule.excluded.iter().any(|e| e.trim().eq_ignore_ascii_case(&email)) && !guest(&email) {
                return Err(format!("its project {project} has an account of its own ({email}, in switchrule.excluded_homes)"));
            }
        }
        Ok(())
    }

    /// Why fleet cannot show that `session` came from switch-pool accounts alone, or Ok: every account its transcript names,
    /// and every session it was derived from, all the way back.
    fn came_from_pool(&self, session: &str, accounts: &[HostAccount]) -> Result<(), String> {
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        let homes: Vec<PathBuf> = accounts.iter().filter(|a| !a.home.is_empty()).map(|a| PathBuf::from(&a.home)).collect();
        let mut owners = BTreeMap::new();
        for home in &homes {
            let Ok(doc) = read_json(&home.join(".claude.json"), max) else { continue };
            let id = |k: &str| doc["oauthAccount"][k].as_str().filter(|v| !v.is_empty()).map(str::to_owned);
            if let (Some(account), Some(org), Some(email)) = (id("accountUuid"), id("organizationUuid"), email_of(home, max)) {
                owners.insert((account, org), (email, home));
            }
        }
        // The homes usually share one projects dir: each is searched once.
        let stores: BTreeMap<PathBuf, PathBuf> = homes.iter().cloned().chain(self.alias_target()).filter_map(|h| Some((real(&h.join("projects"))?, h))).collect();
        let (mut todo, mut seen) = (vec![session.to_owned()], BTreeSet::new());
        while let Some(id) = todo.pop() {
            if !seen.insert(id.clone()) { continue; }
            let short: String = id.chars().take(8).collect();
            let files: Vec<PathBuf> = stores.values().flat_map(|h| Self::session_files(h, &id, false)).collect();
            if files.is_empty() { return Err(format!("no transcript on disk shows whose its session {short} is")); }
            for file in files {
                let rows = provenance(&file).map_err(|e| format!("the transcript of its session {short} did not read: {e}"))?;
                if !rows.iter().any(|r| r["type"] == "session-owner") { return Err(format!("the transcript of its session {short} names no account")); }
                for row in rows {
                    if row["type"] == "session-owner" {
                        let of = |k: &str| row[k].as_str().unwrap_or_default().to_owned();
                        let (email, home) = owners.get(&(of("accountUuid"), of("organizationUuid")))
                            .ok_or_else(|| format!("its session {short} belongs to an account the pane host does not manage"))?;
                        self.pool_account(email, home).map_err(|why| format!("its session {short} cannot be shared: {why}"))?;
                    } else {
                        let from = row["sessions"].as_array().filter(|s| !s.is_empty()).ok_or_else(|| format!("what its session {short} was derived from does not read"))?;
                        for s in from {
                            let id = s["id"].as_str().filter(|_| s["type"] == "claude_code_session").ok_or_else(|| format!("its session {short} was derived from something that is no Claude Code session"))?;
                            todo.push(id.to_owned());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Why fleet may not copy a session where `question` offers, or Ok: to the account the seat is logged in as and the fleet
    /// home points at now, a pool account the pane host manages, and not one the owner excluded.
    fn may_copy(&self, question: &Question, accounts: Result<&[HostAccount], &String>) -> Result<(), String> {
        let email = question.email.as_str();
        if question.signed_in.as_deref() != Some(email) {
            return Err(format!("it offers {email}, and says the seat is logged in as {}", question.signed_in.as_deref().unwrap_or("no account it names")));
        }
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        let home = self.alias_target().ok_or("the fleet home names no account")?;
        let here = email_of(&home, max).ok_or("the fleet home names no account")?;
        if email != here {
            return Err(format!("it offers {email}, and the fleet home is on {here}"));
        }
        let managed = accounts.map_err(|e| format!("the pane host's accounts did not read ({e})"))?.iter().any(|a| a.email.eq_ignore_ascii_case(email));
        if !managed {
            return Err(format!("{email} is not in the switch pool"));
        }
        self.pool_account(email, &home)
    }

    /// `pane` shows the account question: answer it when the setting and every check allow, else press nothing and tell the
    /// seat's lead once per conversation generation. -> the pane read after the answer, or None while the question stands.
    /// `asked` is the state file's `account_question`: what was told, answered or left stuck, by seat and generation.
    pub(super) fn account_question(&self, seat: &str, rec: &Value, pane: &DialogPane, accounts: Result<&[HostAccount], &String>,
                                   asked: &mut Map<String, Value>, lines: &mut Vec<String>) -> Option<DialogPane> {
        let question = self.question_on(&pane.screen)?;
        let binding = pane.binding.as_ref().filter(|b| b.known());
        let bound = binding.map_or_else(|| json!({"session": rec["session"]}), |b| json!(b));
        let held = asked.get(seat).filter(|r| r["binding"] == bound || r["after"] == bound).cloned().unwrap_or(Value::Null);
        let on = self.s.flag("autoswitch.account_copy_auto_send");
        let mut allowed = self.never_copied(seat, rec).and_then(|()| self.may_copy(&question, accounts));
        let hold = (on && allowed.is_ok() && binding.is_some()).then(|| self.seams.held(seat));
        // Its whole transcript is read, so only where a key could go (a known generation, no hold), and a refusal is kept with
        // the row that told it.
        let mut source = held["source"].as_str().map(str::to_owned);
        let mut checked = source.is_some();
        if let (Some(Ok(None)), Some(binding), Ok(accounts), false) = (&hold, binding, accounts, matches!(held["kind"].as_str(), Some("stuck" | "answered"))) {
            source = source.or_else(|| self.project_shares(rec).and_then(|()| self.came_from_pool(&binding.session, accounts)).err());
            checked = true;
        }
        if let (true, Ok(()), Some(why)) = (on, &allowed, &source) { allowed = Err(why.clone()); }
        let blocked = match (held["kind"].as_str(), binding) {
            (Some("stuck"), _) => Err(Halt::Stuck(held["why"].as_str().unwrap_or("stuck").to_owned())),
            (Some("answered"), _) => Err(Halt::Stuck("a second account question in a conversation already answered".into())),
            _ if !on => Err(Halt::Untouched("autoswitch.account_copy_auto_send is off".into())),
            (_, None) => Err(Halt::Untouched("its pane or conversation generation is UNKNOWN".into())),
            (_, Some(binding)) => allowed.clone().map_err(Halt::Untouched).and_then(|()| match &hold {
                Some(Ok(None)) if checked => Ok(binding),
                Some(Ok(Some(why))) => Err(Halt::Untouched(format!("the seat is held ({why})"))),
                Some(Err(e)) => Err(Halt::Untouched(format!("its hold did not read ({e})"))),
                _ => Err(Halt::Untouched("what its conversation is was not checked".into())),
            }),
        };
        if self.dry {
            lines.push(match &blocked {
                Ok(_) => format!("account question {seat}: WOULD choose \"Copy to {} and continue\", then \"Continue\"", question.email),
                Err(Halt::Untouched(why) | Halt::Stuck(why)) => format!("account question {seat}: {why}; WOULD press nothing and tell its lead once"),
            });
            return None;
        }
        let (kind, why) = match blocked.and_then(|binding| self.answer_account(seat, binding, question.clone(), lines)) {
            Ok(after) => {
                asked.insert(seat.to_owned(), json!({"binding": bound, "after": after.binding, "kind": "answered", "name": "owed", "at": self.now}));
                lines.push(format!("account question {seat}: its session was copied to {} and goes on there", question.email));
                return Some(after);
            }
            Err(Halt::Untouched(why)) => ("told", why),
            Err(Halt::Stuck(why)) => ("stuck", why),
        };
        if held["kind"] == kind {
            lines.push(format!("account question {seat}: {why}; pressed nothing, its lead was told"));
            return None;
        }
        let choice = match &allowed {
            Ok(()) if question.page == Page::Confirm => format!("\"{CONTINUE}\""),
            Ok(()) => format!("\"{COPY}{}{COPY_END}\", then \"{CONTINUE}\"", question.email),
            Err(no) => format!("a person decides, because fleet cannot vouch for \"{COPY}{}{COPY_END}\" ({no})", question.email),
        };
        // Off, held, or of an unknown generation, nothing looked at what the conversation is.
        let unchecked = if allowed.is_ok() && !checked { " Copy it only if its project has no account of its own and it holds no customer data: fleet did not check that." } else { "" };
        let pressed = if kind == "stuck" { "fleet sends it nothing more" } else { "fleet pressed nothing" };
        let body = format!("fleet-autoswitch: {seat} is stopped at Claude Code's account question ({HEAD}); {pressed}: {why}. The exact choice its pane \
needs: {choice}. Move the cursor there before Enter: it starts on \"{EXIT}\", then on \"{BACK}\".{unchecked}");
        let generation = fleetd_infra::crypto::sha256_hex(bound.to_string().as_bytes());
        let told = self.tell_question(seat, &body, &format!("autoswitch/account-question/{kind}/{seat}/{}", generation.get(..16).unwrap_or_default()), lines);
        lines.push(format!("account question {seat}: {why}; {pressed}; {told}"));
        // A page that did not go is owed: the next pass tells it. A stuck attempt is kept either way, so it is never replayed.
        if kind == "stuck" || told.starts_with("page: ") || told.ends_with("posted") {
            let mut row = json!({"binding": bound, "kind": kind, "why": why, "source": source, "at": self.now});
            let kept = drawn(&pane.screen, self.num("autoswitch.dialog_last_rows").max(1.0) as usize, self.num("autoswitch.account_question_rows_max").max(0.0) as usize);
            if !kept.is_empty() { row["rows"] = json!(kept); }
            asked.insert(seat.to_owned(), row);
        }
        None
    }

    /// Whom a question fleet leaves standing is told to: the seat's lead, unless the seat is its own lead or has none.
    /// Then no seat can read the page, since its pane is the one the question blocks. The owner is phoned instead, when
    /// `autoswitch.push_alarm_classes` names `account_question`, and the room is told either way.
    fn tell_question(&self, seat: &str, body: &str, key: &str, lines: &mut Vec<String>) -> String {
        let who = match self.seams.lead(seat) {
            Ok(Some(lead)) if lead != seat => return self.page_to(Ok(Some(lead)), body, key),
            Ok(Some(_)) => "it is its own lead",
            Ok(None) => "it has no lead",
            Err(e) => return self.page_to(Err(e), body, key),
        };
        let posted = self.say(body);
        if !self.phone_alarm_enabled("account_question") {
            return format!("{who} and autoswitch.push_alarm_classes does not name account_question, so the owner's phone was not paged; the room: {posted}");
        }
        // The phone's words name no account or path.
        let phone = format!("{seat} is stopped at Claude Code's account question, and fleet pressed nothing: its pane needs a person. Fleet alerts has the exact choice.");
        if self.phone_alarm(&phone, lines) {
            format!("page: the owner's phone, as {who}; the room: {posted}")
        } else {
            format!("{who}, and the owner's phone page did not go; the room: {posted}")
        }
    }

    pub(super) fn name_copy(&self, seat: &str, read: &Result<Option<DialogPane>, String>, asked: &mut Map<String, Value>, lines: &mut Vec<String>) {
        let Some(row) = asked.get_mut(seat).filter(|row| row["name"] == "owed") else { return };
        let last_rows = self.num("autoswitch.dialog_last_rows").max(1.0) as usize;
        let clear = |screen: &str| !screen.trim().is_empty() && !self.asks_account(screen) && rule::dialog_state(screen, last_rows) == "none";
        let (kind, why) = match read {
            Err(e) => ("unread", format!("its pane did not read ({e})")),
            Ok(None) => ("no-pane", "it has no live pane".to_owned()),
            Ok(Some(pane)) if !clear(&pane.screen) => ("screen", "its screen is blank or shows a question".to_owned()),
            Ok(Some(pane)) => match pane.binding.as_ref().filter(|b| b.known()) {
                None => ("owner", "its pane or conversation generation is UNKNOWN".to_owned()),
                Some(_) if self.dry => {
                    lines.push(format!("session name {seat}: WOULD type /rename and the seat's name into its copied session"));
                    return;
                }
                Some(binding) => match self.seams.rename(seat, binding, &clear) {
                    Ok(None) => return,
                    Ok(Some(sent)) if sent.confirmed => {
                        row["name"] = json!("typed");
                        lines.push(format!("session name {seat}: /rename typed into its copied session ({})", sent.window));
                        return;
                    }
                    Ok(Some(sent)) => {
                        row["name"] = json!("unknown");
                        lines.push(format!("session name {seat}: /rename UNKNOWN ({}); it is never typed again", sent.why.as_deref().unwrap_or("no reason given")));
                        return;
                    }
                    Err(e) if e.contains(DIALOG_SPENT) => {
                        row["name"] = json!("unknown");
                        lines.push(format!("session name {seat}: typed nothing more: {e}"));
                        return;
                    }
                    Err(e) => ("refused", e),
                },
            },
        };
        if row["name_why"] != kind {
            row["name_why"] = json!(kind);
            lines.push(format!("session name {seat}: {why}; typed nothing, a later pass names its copied session"));
        }
    }

    /// The keys, each chosen from the page read last and pressed only while the fence still reads that very page: the cursor
    /// to the copy, Enter, the cursor to Continue, Enter. After each the pane is read again, and only the one page that key
    /// should have made lets the next go, so an Enter never lands on a row no read proved.
    fn answer_account(&self, seat: &str, binding: &DialogBinding, mut now: Question, lines: &mut Vec<String>) -> Result<DialogPane, Halt> {
        let settle = safe_secs(self.num("autoswitch.dialog_settle_s"), 60.0, 0.0);
        let mut pressed = false;
        loop {
            let at = now.cursor.clone().map_err(|why| if pressed { Halt::Stuck(why) } else { Halt::Untouched(why) })?;
            let (key, next) = match at.cmp(&now.target) {
                std::cmp::Ordering::Less => (DialogKey::Down, at + 1),
                std::cmp::Ordering::Greater => (DialogKey::Up, at - 1),
                std::cmp::Ordering::Equal => (DialogKey::Enter, at),
            };
            let step = format!("{:?}/{key:?}/{at}", now.page).to_lowercase();
            let sent = self.seams.account_key(seat, binding, key, &step, &|screen| self.question_on(screen).as_ref() == Some(&now)).map_err(|e| {
                let why = format!("{key:?} on \"{}\" was not sent ({e})", now.options[at]);
                if pressed || e.contains(DIALOG_SPENT) { Halt::Stuck(why) } else { Halt::Untouched(why) }
            })?;
            pressed = true;
            lines.push(format!("account question {seat}: {key:?} on \"{}\" {} ({})", now.options[at], if sent.confirmed { "sent" } else { "UNKNOWN" }, sent.window));
            if !sent.confirmed {
                return Err(Halt::Stuck(format!("the host did not confirm {key:?} on \"{}\" ({})", now.options[at], sent.why.as_deref().unwrap_or("no reason given"))));
            }
            std::thread::sleep(settle);
            let unproven = || Halt::Stuck(format!("{key:?} on \"{}\" was sent, but no read proved what it did", now.options[at]));
            let read = || self.seams.pane(seat).ok().flatten().filter(|p| !p.screen.trim().is_empty());
            let mut pane = read().ok_or_else(unproven)?;
            // Claude Code draws the copied conversation anew, which can outlast one settle.
            for _ in 0..COPY_READS {
                if key != DialogKey::Enter || now.page != Page::Confirm || self.question_on(&pane.screen).is_none() { break; }
                std::thread::sleep(settle);
                pane = read().ok_or_else(unproven)?;
            }
            let seen = self.question_on(&pane.screen);
            if key == DialogKey::Enter && now.page == Page::Confirm {
                // The copy is a conversation of its own, so the generation may change here, and only here; the pane may not.
                let same_pane = pane.binding.as_ref().is_none_or(|b| b.pane == binding.pane);
                return if seen.is_none() && same_pane { Ok(pane) } else { Err(unproven()) };
            }
            let expected = |q: &Question| if key == DialogKey::Enter { q.page == Page::Confirm && q.email == now.email } else { *q == Question { cursor: Ok(next), ..now.clone() } };
            now = seen.filter(|q| pane.binding.as_ref() == Some(binding) && expected(q)).ok_or_else(unproven)?;
        }
    }
}
