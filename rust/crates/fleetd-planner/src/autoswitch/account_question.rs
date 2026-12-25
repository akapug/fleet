//! Claude Code's account question, the last thing an account switch leaves open. After the fleet home moved, a
//! running seat's next message is answered by two pages: "This session belongs to another account", its cursor on
//! "Exit Claude Code", and after "Copy to <email> (<name>) and continue" a second one, "Copy this session to
//! <email> (<name>)?", its cursor on "Go Back". A bare Enter ends the seat on the first page and undoes the choice
//! on the second, so no key goes that a read of the screen did not place. The rows, as each of those versions draws
//! them, and the only ones a key goes into: "Exit Claude Code", "Change login", "Copy to <email> (<name>) and
//! continue", then "enter to confirm"; and "Copy this session to <email>?" over "Continue", "Go Back", then "enter
//! to confirm". The pages are read by fleetd_seats::accountpage, from `seats.account_question_pages` (2.1.354's
//! second page ends "esc to cancel"), with the steps toward the pick; a start's watch reads and walks the same
//! pages after a rehome.
//!
//! Copying shares the conversation with another account, so `autoswitch.account_copy_auto_send` is off as shipped: the seat's
//! lead is told once, with the exact choice. On, it is answered only for the account the fleet home points at now, and only for
//! a conversation that came from such accounts: each in the switch pool and named by the owner.
//!
//! WHOSE CONVERSATIONS MAY BE COPIED is one rule, fleetd_seats::accountpage::Closed, for this pass and for the
//! homes that ask no question: an account is open only when the owner's burn order (`switchrule.fallback_order`) or
//! `autoswitch.account_copy_shared` names it, whatever `switchrule.excluded_homes` holds out of the switch; every
//! other one is closed, and so are a project's own (`capacity.homed_pools`) and one `autoswitch.account_copy_never`
//! names.
//!
//! WHERE A CONVERSATION CAME FROM is in its own transcript, the record Claude Code raises the question from (measured on
//! 2.1.347): a `session-owner` row names the account and organization it belongs to, and a `derived-from` row the session it
//! was resumed, compacted or copied from. Nothing else proves it: the switch's last target, the seat record's homes and the
//! transcript's place (the homes share one projects dir) say where a seat ran, never whose the conversation is. The account
//! says nothing of what it holds: a seat homed off the fleet home whose project has an account of its own is a person's (one homed
//! on the fleet home was moved by the switch, and its transcript answers for it), and
//! `autoswitch.account_copy_never` names the seats, projects and accounts fleet answers for nobody.
use super::{helpers, email_of, login, read_json, real, rule, safe_secs, DialogBinding, DialogKey, DialogPane, HostAccount, Pass, DIALOG_SPENT};
use fleetd_seats::duty::process_of;
use fleetd_seats::host::claude_box_live;
use fleetd_seats::accountpage::{
    drawn, forget_told, front_target, lists_read, never_names, note_told, phone_words, phone_words_unknown,
    post_copy_live, question_id, read, same_question, told_by, unknown, unproven_key, walk, Closed, Key, Page, Pages,
    Question, SendErr, StepSeam, WalkHalt, ALARM_CLASS, AUTOSWITCH_TELLER, COPY_READS, FRONT_KEY, PUSH_CLASSES_KEY,
    SENSOR, SHARED_KEY, UNNAMED,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// A transcript's `session-owner` and `derived-from` rows, cached incrementally via `filecache::AppendLogCache`
/// so repeated passes over large transcripts read 0 bytes when settled and only newly appended complete lines on growth.
/// A row that names either and does not parse is an `Err`, never a row passed over; a last line still being written is left out.
pub(super) fn provenance(path: &Path) -> Result<Vec<Value>, String> {
    use fleetd_infra::filecache::{AppendLogCache, FileStamp};
    use std::io::{Seek, SeekFrom};
    use std::sync::OnceLock;

    const PROVENANCE_CACHE_CAP: usize = 32;
    static CACHE: OnceLock<AppendLogCache<Vec<Value>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| AppendLogCache::new(PROVENANCE_CACHE_CAP));

    if let Some(rows) = cache.settled_hit(path) {
        return Ok(rows);
    }

    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    let post_stamp = FileStamp::from_meta(&meta);

    let (mut rows, mut read_to) = match cache.resume_or_hit(path, &mut file, post_stamp) {
        Ok(rows) => return Ok(rows),
        Err(resume) => resume,
    };

    file.seek(SeekFrom::Start(read_to)).map_err(|e| e.to_string())?;
    let (mut reader, mut line) = (BufReader::with_capacity(64 << 10, &file), Vec::new());
    while reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())? > 0 && line.ends_with(b"\n") {
        let n = line.len() as u64;
        let text = String::from_utf8_lossy(&line);
        if text.contains("\"session-owner\"") || text.contains("\"derived-from\"") {
            let row: Value = serde_json::from_str(&text).map_err(|e| format!("a row of it does not read ({e})"))?;
            if row["type"] == "session-owner" || row["type"] == "derived-from" {
                rows.push(row);
            }
        }
        read_to = read_to.saturating_add(n);
        line.clear();
    }
    cache.store(path, &mut file, post_stamp, read_to, rows.clone());
    Ok(rows)
}

/// Why the question was not answered: no key went (a later pass may try again), or one did and nothing more will. `Unread` is
/// the last Enter gone with no read that proved it: a later pass may still read that it did ([`Pass::copy_went_through`]).
enum Halt {
    Untouched(String),
    Stuck(String),
    Unread(String),
}

/// The row of a question fleet answered: the seat's copied session is owed its name, and its helpers when it had any
/// ([`helpers::before_copy`]). `email` is the account it was copied to: the next switch asks again, for another one.
fn answered(bound: &Value, after: &Option<DialogBinding>, helpers: &Value, email: &Value, at: f64) -> Value {
    let mut row = json!({"binding": bound, "after": after, "kind": "answered", "email": email, "name": "owed", "at": at});
    if !helpers.is_null() { row["helpers"] = helpers.clone(); }
    row
}

/// How many more settles a pass gives the copied session to stand, so that its helpers follow at once: Claude Code
/// took 7 s to copy a session of 230 MB. A later pass does what is still owed then.
const FOLLOW_READS: usize = 10;

/// Whether `now` was read whole and of the process that `asked` names (its pid and birth). Unknown is no proof.
fn same_process(asked: &str, now: Option<&DialogBinding>) -> bool {
    process_of(asked).is_some_and(|was| now.filter(|b| b.known()).and_then(|b| process_of(&b.generation)) == Some(was))
}

/// Seat metadata inspected by [`Pass::unknown_page`].
pub(super) struct UnknownPageSeat<'a> {
    pub(super) seat: &'a str,
    pub(super) rec: &'a Value,
    pub(super) home: Option<&'a Path>,
}

impl Pass<'_> {
    /// The question's pages (`seats.account_question_pages`, fleetd_seats::accountpage): the shipped ones when unset or unread.
    pub(super) fn pages(&self) -> Pages {
        Pages::of(Some(&self.s.get(fleetd_seats::accountpage::KEY))).0
    }

    fn question_on(&self, screen: &str) -> Option<Question> {
        read(screen, self.num("autoswitch.dialog_last_rows").max(1.0) as usize, &self.pages())
    }

    /// Whether a read shows the account question at all.
    pub(super) fn asks_account(&self, screen: &str) -> bool {
        self.question_on(screen).is_some()
    }

    /// AN UNPROVEN OWNER IS LOOKED AT AGAIN, in the same look: a pane whose owner changed while it was read is often a
    /// question being answered. Read again until the owner is known, the question left, or [`COPY_READS`] reads are
    /// spent; only then is anyone told. Where no key could go whoever owns it, nothing is read again.
    pub(super) fn owner_proven(&self, seat: &str, mut pane: DialogPane, lines: &mut Vec<String>) -> DialogPane {
        let known = |p: &DialogPane| p.binding.as_ref().is_some_and(DialogBinding::known);
        if self.dry || !self.s.flag("autoswitch.account_copy_auto_send") || !self.asks_account(&pane.screen) {
            return pane;
        }
        let settle = safe_secs(self.num("autoswitch.dialog_settle_s"), 60.0, 0.0);
        for _ in 0..COPY_READS {
            if known(&pane) { break; }
            std::thread::sleep(settle);
            let was = pane.unproven();
            match self.seams.pane(seat) {
                Ok(Some(now)) if !now.screen.trim().is_empty() => pane = now,
                Ok(_) => pane.why = Some("read again, it showed no screen".into()),
                Err(e) => pane.why = Some(format!("read again, its pane did not read: {e}")),
            }
            if !self.asks_account(&pane.screen) {
                lines.push(format!("account question {seat}: {was}, and read again the question had left the screen; fleet pressed nothing and told nobody"));
                break;
            }
        }
        pane
    }

    /// The accounts whose conversations are closed, by the settings now (fleetd_seats::accountpage::Closed).
    fn closed(&self) -> Closed {
        Closed::read(|key| self.s.words(key))
    }

    /// Why `email`, signed in at `home`, is not an account fleet shares conversations among: closed, or off the pool plan.
    fn pool_account(&self, email: &str, home: &Path) -> Result<(), String> {
        if let Some(why) = self.closed().why(email) { return Err(why); }
        let plan = login(home, self.now, self.num("autoswitch.token_margin_s"), self.bytes("autoswitch.claude_json_max_bytes")).map(|l| l.plan);
        if self.rule.pool_plan.is_empty() || !plan.is_some_and(|p| p.starts_with(&self.rule.pool_plan)) {
            return Err(format!("{email} is not in the switch pool"));
        }
        Ok(())
    }

    /// Why `autoswitch.account_copy_never` keeps this seat's question for a person, or Ok.
    fn never_copied(&self, seat: &str, rec: &Value) -> Result<(), String> {
        let never = self.s.words(fleetd_seats::accountpage::NEVER_KEY);
        if let Some(word) = never_names(seat, rec["project"].as_str(), &never) {
            return Err(format!("autoswitch.account_copy_never names {word}"));
        }
        Ok(())
    }

    /// Whether the record homes the seat on the fleet home itself (`accounts.fleet_home_path`), as written: the one home the
    /// switch moves. The profile home that path leads to now is not it.
    fn on_fleet_home(&self, rec: &Value) -> bool {
        rec["config_home"].as_str().map(str::trim).zip(self.alias()).is_some_and(|(home, alias)| !home.is_empty() && Path::new(home) == alias)
    }

    /// Why `seat`'s project keeps its conversations to itself, or Ok: a seat of that project runs on an excluded account
    /// nobody opened, so the project has an account of its own. A seat whose project is not recorded is a person's to place. Only a
    /// Claude Code seat is on a Claude account: another vendor's seat of the project names none and says nothing here.
    ///
    /// An excluded account `capacity.homed_pools` homes to ANOTHER project is that project's, by the owner's word, and
    /// a seat of this one placed on it is a guest there. Whose the conversation itself is stays `came_from_pool`'s to
    /// prove.
    ///
    /// A SEAT HOMED ON THE FLEET HOME IS NOT HELD BY ANOTHER SEAT'S HOME: the switch moved it, between accounts that
    /// are each asked for here, so its project's own account is neither the one it leaves nor the one it goes to.
    fn project_shares(&self, rec: &Value) -> Result<(), String> {
        // By its folder's name, as never_copied reads it: a record may name the project or its path.
        let folder = |p: &str| Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or(p).to_lowercase();
        let of = |r: &Value| r["project"].as_str().map(str::trim).map(folder).filter(|p| !p.is_empty());
        let project = of(rec).ok_or("its record names no project to hold against excluded accounts and autoswitch.account_copy_never")?;
        if self.on_fleet_home(rec) { return Ok(()); }
        let records = self.pass_records().map_err(|e| format!("the seat register did not read ({e})"))?;
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        let native = self.s.text("seats.native_harness");
        let closed = self.closed();
        // A guest only on positive, unambiguous evidence: the account (by address or its m- measured key) is homed by
        // Claude pools only to one other project, named. Another vendor's pool on the same address says nothing about the
        // Claude account; a blank project, this project, or two projects keep the refusal.
        let guest = |email: &str| {
            let mine = closed.homed_to(email);
            let Some(first) = mine.first().map(|p| folder(p)) else { return false };
            !first.is_empty() && first != project && mine.iter().all(|p| folder(p) == first)
        };
        for (seat, r) in records.iter().filter(|(_, r)| of(r).as_ref() == Some(&project) && r["harness"].as_str().is_none_or(|h| h.starts_with(&native))) {
            let Some(home) = r["config_home"].as_str().filter(|h| !h.trim().is_empty()) else { continue };
            // An account that does not read may be the excluded one: it refuses.
            let email = email_of(Path::new(home), max).ok_or_else(|| format!("the account of {seat}, a seat of its project {project}, did not read"))?;
            if let Some(why) = closed.keeps_project(&email).filter(|_| !guest(&email)) {
                return Err(format!("its project {project} has an account of its own: {why}"));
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
    /// seat's lead once per conversation generation, unless the pane sensor told of it first ([`told_by`]). -> the pane read
    /// after the answer, or None while the question stands.
    /// `asked` is the state file's `account_question`: what was told, answered or left stuck, by seat and generation.
    pub(super) fn account_question(&self, seat: &str, rec: &Value, pane: &DialogPane, accounts: Result<&[HostAccount], &String>,
                                   asked: &mut Map<String, Value>, lines: &mut Vec<String>) -> Option<DialogPane> {
        let question = self.question_on(&pane.screen)?;
        let binding = pane.binding.as_ref().filter(|b| b.known());
        let bound = binding.map_or_else(|| json!({"session": rec["session"]}), |b| json!(b));
        let id = question_id(rec.as_object().unwrap_or(&Map::new()), Some(&question.email));
        let told = |r: &Value| match r["kind"].as_str() {
            Some("told") => r["question"].is_null() || same_question(&r["question"], &id),
            Some("answered") => r["email"].is_null() || r["email"] == json!(question.email),
            _ => true,
        };
        let held = asked.get(seat).filter(|r| (r["binding"] == bound || r["after"] == bound) && told(r)).cloned().unwrap_or(Value::Null);
        let on = self.s.flag("autoswitch.account_copy_auto_send");
        let lists = lists_read(|key| Some(self.s.get(key)));
        let mut allowed = lists.clone().and_then(|()| self.never_copied(seat, rec)).and_then(|()| self.may_copy(&question, accounts));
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
            (_, None) => Err(Halt::Untouched(pane.unproven())),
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
                Err(Halt::Untouched(why) | Halt::Stuck(why) | Halt::Unread(why)) => format!("account question {seat}: {why}; WOULD press nothing and tell its lead once"),
            });
            return None;
        }
        let mut last_enter = false;
        let mut ran = Value::Null;
        let (kind, why) = match blocked.and_then(|binding| {
            ran = helpers::before_copy(self, rec, &binding.session, lines).unwrap_or_default();
            self.answer_account(seat, binding, question.clone(), lines)
        }) {
            Ok(after) => {
                forget_told(&self.root, seat);
                asked.insert(seat.to_owned(), answered(&bound, &after.binding, &ran, &json!(question.email), self.now));
                lines.push(format!("account question {seat}: its session was copied to {} and goes on there", question.email));
                let settle = safe_secs(self.num("autoswitch.dialog_settle_s"), 60.0, 0.0);
                self.helpers_follow(seat, rec, after.binding.as_ref(), asked, lines);
                for _ in 0..FOLLOW_READS {
                    if asked[seat]["helpers"].is_null() { break; }
                    std::thread::sleep(settle);
                    let owner = self.seams.pane(seat).ok().flatten().and_then(|p| p.binding);
                    self.helpers_follow(seat, rec, owner.as_ref(), asked, lines);
                }
                return Some(after);
            }
            Err(Halt::Untouched(why)) => ("told", why),
            Err(Halt::Stuck(why)) => ("stuck", why),
            Err(Halt::Unread(why)) => { last_enter = true; ("stuck", why) }
        };
        if held["kind"] == kind {
            // A list that does not read stops every seat at the question: said once, not on every pass until it reads.
            if lists.is_err() {
                if held["why"] == why.as_str() { return None; }
                let mut row = held.clone();
                row["why"] = json!(why);
                asked.insert(seat.to_owned(), row);
            }
            lines.push(format!("account question {seat}: {why}; pressed nothing, its lead was told"));
            return None;
        }
        let pages = self.pages();
        let (copy, go_on) = pages.pick_texts(Some(&question.email)).unwrap_or_default();
        let choice = match &allowed {
            Ok(()) if question.page == Page::Confirm => format!("\"{go_on}\""),
            Ok(()) => format!("\"{copy}\", then \"{go_on}\""),
            Err(no) => format!("a person decides, because fleet cannot vouch for \"{copy}\" ({no})"),
        };
        // The one refusal the owner can end himself.
        let ends = if why.contains(UNNAMED) || allowed.as_ref().is_err_and(|no| no.contains(UNNAMED)) {
            format!(" Naming that account in {SHARED_KEY} ends this question for good; name it only if it is the owner's own.")
        } else { String::new() };
        // Where the cursor starts on each page: its first option, then the second page's other one.
        let (first_at, then_at) = pages.cursor_starts();
        // Off, held, or of an unknown generation, nothing looked at what the conversation is.
        let unchecked = if allowed.is_ok() && !checked { " Copy it only if its project has no account of its own and it holds no customer data: fleet did not check that." } else { "" };
        let pressed = if kind == "stuck" { "fleet sends it nothing more" } else { "fleet pressed nothing" };
        let body = format!("fleet-autoswitch: {seat} is stopped at Claude Code's account question ({}); {pressed}: {why}. The exact choice its pane \
needs: {choice}. Move the cursor there before Enter: it starts on \"{first_at}\", then on \"{then_at}\".{unchecked}{ends}", pages.choose.question);
        let generation = fleetd_infra::crypto::sha256_hex(json!([bound, id]).to_string().as_bytes());
        let key = format!("autoswitch/account-question/{kind}/{seat}/{}", generation.get(..16).unwrap_or_default());
        // The pane sensor told of this very question first: once is enough, unless fleet's own keys left it stuck since.
        let sensor = told_by(&self.root, seat, &id).filter(|by| kind == "told" && by == SENSOR);
        let (told, front, front_told) = match &sensor {
            Some(by) => (format!("page: none, {by} told of it"), String::new(), true),
            None => {
                let told = self.tell_question(seat, &body, &key, &phone_words(seat), lines);
                let (front, front_told) = self.tell_front(seat, &body, &key);
                (told, front, front_told)
            }
        };
        lines.push(format!("account question {seat}: {why}; {pressed}; {told}{front}.{ends}"));
        // A row in the room alone woke nobody, so the pane sensor still pages for it.
        if sensor.is_none() && (told.starts_with("page: ") || front.starts_with("; page: ")) {
            if let Err(e) = note_told(&self.root, seat, AUTOSWITCH_TELLER, &id, self.now) { lines.push(format!("account question {seat}: its telling was not kept ({e})")); }
        }
        // A page that did not go is owed: the next pass tells it. A stuck attempt is kept either way, so it is never replayed.
        if kind == "stuck" || (front_told && (told.starts_with("page: ") || told.ends_with("posted"))) {
            let mut row = json!({"binding": bound, "question": id, "kind": kind, "why": why, "source": source, "at": self.now});
            let kept = drawn(&pane.screen, self.num("autoswitch.dialog_last_rows").max(1.0) as usize, self.num("autoswitch.account_question_rows_max").max(0.0) as usize, &pages);
            if !kept.is_empty() { row["rows"] = json!(kept); }
            if last_enter {
                row["last_enter"] = json!(true);
                if !ran.is_null() { row["helpers"] = ran; }
            }
            asked.insert(seat.to_owned(), row);
        }
        None
    }

    /// Clear a seat's latched `unknown` row once the unknown page has left its pane.
    pub(super) fn forget_unknown(&self, seat: &str, asked: &mut Map<String, Value>) {
        if self.dry { return; }
        if let Some(row) = asked.get_mut(seat).and_then(Value::as_object_mut) {
            row.remove("unknown");
            if row.is_empty() { asked.remove(seat); }
        }
    }

    /// Fast screen-only check matching [`Self::unknown_page`]'s screen predicate: true when the screen is not a live
    /// Claude box or limit dialog and looks like an unknown account-choice page.
    pub(super) fn screen_may_be_unknown(&self, screen: &str, known: &[fleetd_seats::cliprompt::Prompt]) -> bool {
        if claude_box_live(screen) || rule::dialog_state(screen, self.num("autoswitch.dialog_last_rows").max(1.0) as usize) != "none" {
            return false;
        }
        let (max, pages) = (self.num("autoswitch.account_question_rows_max").max(0.0) as usize, self.pages());
        unknown(screen, max, &pages, known).is_some()
    }

    pub(super) fn unknown_page(&self, target: &UnknownPageSeat<'_>, pane: &DialogPane, known: &[fleetd_seats::cliprompt::Prompt], asked: &mut Map<String, Value>, lines: &mut Vec<String>) -> bool {
        let seat = target.seat;
        if claude_box_live(&pane.screen) || rule::dialog_state(&pane.screen, self.num("autoswitch.dialog_last_rows").max(1.0) as usize) != "none" {
            self.forget_unknown(seat, asked);
            return false;
        }
        let (max, pages) = (self.num("autoswitch.account_question_rows_max").max(0.0) as usize, self.pages());
        let on = |pane: &DialogPane| unknown(&pane.screen, max, &pages, known);
        let Some(page) = on(pane) else {
            self.forget_unknown(seat, asked);
            return false;
        };
        let Some(binding) = pane.binding.as_ref().filter(|b| b.known()) else { return false };
        let begins = if page.heading.is_empty() { "its first words did not read".to_owned() } else { format!("{:?}", page.heading) };
        let body = format!("fleet-autoswitch: after the account switch {seat} shows a page fleet does not know: {begins}; fleet pressed nothing. A person answers it in its pane.");
        let bound = json!(binding);
        let stamp = fleetd_infra::crypto::sha256_hex(json!([bound, page.rows, page.heading]).to_string().as_bytes());
        let key = format!("autoswitch/account-page/{seat}/{}", stamp.get(..16).unwrap_or_default());
        if asked.get(seat).is_some_and(|row| row["unknown"]["binding"] == bound) {
            if asked.get(seat).is_some_and(|row| row["unknown"]["front_owed"] == true) && !self.dry {
                let (front, front_told) = self.tell_front(seat, &body, &key);
                lines.push(format!("account question {seat}: the page fleet does not know still stands; pressed nothing{front}"));
                if front_told {
                    if let Some(u) = asked.get_mut(seat).and_then(|r| r.get_mut("unknown")).and_then(Value::as_object_mut) { u.remove("front_owed"); }
                }
                return true;
            }
            lines.push(format!("account question {seat}: the page fleet does not know still stands; pressed nothing, it was told"));
            return true;
        }
        let calls = |(row, _): (Value, f64)| row["type"] == "assistant" && row["message"]["content"].as_array().is_some_and(|parts| parts.iter().any(|p| p["type"] == "tool_use"));
        if target.home.and_then(|home| self.last_word(home, &binding.session)).is_some_and(calls) { return false; }
        if self.dry {
            lines.push(format!("account question {seat}: a page fleet does not know ({:?}); WOULD press nothing and tell its lead once", page.heading));
            return true;
        }
        let settle = safe_secs(self.num("autoswitch.dialog_settle_s"), 60.0, 0.0);
        for _ in 0..COPY_READS {
            std::thread::sleep(settle);
            let stands = matches!(self.seams.pane(seat), Ok(Some(now)) if now.binding.as_ref() == Some(binding) && on(&now).is_some_and(|p| p.heading == page.heading));
            if !stands {
                lines.push(format!("account question {seat}: a page fleet does not know showed and did not stand; pressed nothing and told nobody"));
                return false;
            }
        }
        let id = question_id(target.rec.as_object().unwrap_or(&Map::new()), None);
        let sensor = told_by(&self.root, seat, &id).filter(|by| by == SENSOR);
        let (told, front, front_told) = match &sensor {
            Some(by) => (format!("page: none, {by} told of it"), String::new(), true),
            None => {
                let told = self.tell_question(seat, &body, &key, &phone_words_unknown(seat), lines);
                let (front, front_told) = self.tell_front(seat, &body, &key);
                (told, front, front_told)
            }
        };
        lines.push(format!("account question {seat}: a page fleet does not know ({begins}); fleet pressed nothing; {told}{front}"));
        if sensor.is_none() && (told.starts_with("page: ") || front.starts_with("; page: ")) {
            if let Err(e) = note_told(&self.root, seat, AUTOSWITCH_TELLER, &id, self.now) {
                lines.push(format!("account question {seat}: its telling was not kept ({e})"));
            }
        }
        // Once the primary lead/phone was told (or the pane sensor already told), latch so the owner is never re-phoned; if front delivery failed, retry only front.
        if sensor.is_some() || told.starts_with("page: ") || told.ends_with("posted") {
            let mut row = json!({"kind": "told", "binding": bound, "heading": page.heading, "rows": page.rows, "at": self.now});
            if !front_told { row["front_owed"] = json!(true); }
            if let Some(held) = asked.entry(seat.to_owned()).or_insert_with(|| json!({})).as_object_mut() { held.insert("unknown".into(), row); }
        }
        true
    }

    /// Nothing when none is named, or it is the stopped seat or its lead. -> the words for the pass's line, and whether
    /// nothing more is owed to it (the page's own key keeps a second try from posting twice).
    fn tell_front(&self, seat: &str, body: &str, key: &str) -> (String, bool) {
        let front = self.s.text(FRONT_KEY);
        let lead = self.seams.lead(seat).ok().flatten();
        let Some(front) = front_target(&front, seat, lead.as_deref()) else {
            return (String::new(), true);
        };
        if super::resting(&self.root, front, self.now) {
            return (format!("; {FRONT_KEY} {front} rests or is archived, so it was not paged"), true);
        }
        match self.seams.say(&self.s.text("autoswitch.chat_room"), body, Some(front), Some(&format!("{key}/front"))) {
            Ok(()) => (format!("; page: {FRONT_KEY} {front}"), true),
            Err(e) => (format!("; page to {FRONT_KEY} {front} failed ({e})"), false),
        }
    }

    /// Whom a question fleet leaves standing is told to: the seat's lead, unless the seat is its own lead or has none.
    /// Then no seat can read the page, since its pane is the one the question blocks. The owner is phoned instead, when
    /// `autoswitch.push_alarm_classes` names `account_question`, and the room is told either way.
    fn tell_question(&self, seat: &str, body: &str, key: &str, phone: &str, lines: &mut Vec<String>) -> String {
        let who = match self.seams.lead(seat) {
            Ok(Some(lead)) if lead != seat => return self.page_to(Ok(Some(lead)), body, key),
            Ok(Some(_)) => "it is its own lead",
            Ok(None) => "it has no lead",
            Err(e) => return self.page_to(Err(e), body, key),
        };
        let posted = self.say(body);
        if !self.phone_alarm_enabled(ALARM_CLASS) {
            return format!("{who} and {PUSH_CLASSES_KEY} does not name {ALARM_CLASS}, so the owner's phone was not paged; the room: {posted}");
        }
        if self.phone_alarm(phone, lines) {
            format!("page: the owner's phone, as {who}; the room: {posted}")
        } else {
            format!("{who}, and the owner's phone page did not go; the room: {posted}")
        }
    }

    /// The helpers a copy fleet made is owed ([`helpers::follow_copy`]), once `owner` reads the copied session.
    pub(super) fn helpers_follow(&self, seat: &str, rec: &Value, owner: Option<&DialogBinding>, asked: &mut Map<String, Value>, lines: &mut Vec<String>) {
        let Some(row) = asked.get_mut(seat).filter(|row| row["kind"] == "answered" && row["helpers"].is_array()) else { return };
        let Some(owner) = owner.filter(|b| b.known()) else { return };
        if helpers::follow_copy(self, seat, rec, &owner.session, row, lines) {
            if let Some(row) = row.as_object_mut() { row.remove("helpers"); }
        }
    }

    pub(super) fn name_copy(&self, seat: &str, read: &Result<Option<DialogPane>, String>, asked: &mut Map<String, Value>, lines: &mut Vec<String>) {
        let Some(row) = asked.get_mut(seat).filter(|row| row["name"] == "owed") else { return };
        // The name is owed to the copy alone: resumed, closed or left for another conversation, it is owed no more.
        if let (Ok(Some(DialogPane { binding: Some(now), .. })), Some(copy), Some(of)) = (read, row["after"]["session"].as_str(), row["after"]["generation"].as_str()) {
            if now.known() && (now.session != copy || !same_process(of, Some(now))) { row["name"] = json!("ended"); return; }
        }
        let last_rows = self.num("autoswitch.dialog_last_rows").max(1.0) as usize;
        let clear = |screen: &str| !screen.trim().is_empty() && !self.asks_account(screen) && rule::dialog_state(screen, last_rows) == "none";
        let (kind, why) = match read {
            Err(e) => ("unread", format!("its pane did not read ({e})")),
            Ok(None) => ("no-pane", "it has no live pane".to_owned()),
            Ok(Some(pane)) if !clear(&pane.screen) => ("screen", "its screen is blank or shows a question".to_owned()),
            Ok(Some(pane)) => match pane.binding.as_ref().filter(|b| b.known()) {
                None => ("owner", pane.unproven()),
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
        // The words of the last try, whatever was logged: a reason that changed within its kind would stand nowhere else.
        row["name_said"] = json!(why);
        if row["name_why"] != kind {
            row["name_why"] = json!(kind);
            lines.push(format!("session name {seat}: {why}; typed nothing, a later pass names its copied session"));
        }
    }

    /// The keys, each chosen from the page read last and pressed only while the fence still reads that very page: delegates
    /// to [`fleetd_seats::accountpage::walk`] over this pass's fenced `account_key` seam, `COPY_READS` settle window, and
    /// process/pane ownership checks.
    fn answer_account(&self, seat: &str, binding: &DialogBinding, now: Question, lines: &mut Vec<String>) -> Result<DialogPane, Halt> {
        struct AutoswitchSeam<'a, 'b> {
            pass: &'a Pass<'b>,
            seat: &'a str,
            binding: &'a DialogBinding,
            pages: Pages,
            last_rows: usize,
            settle: std::time::Duration,
            lines: &'a mut Vec<String>,
        }
        impl StepSeam for AutoswitchSeam<'_, '_> {
            type Read = DialogPane;
            fn pages(&self) -> &Pages { &self.pages }
            fn last_rows(&self) -> usize { self.last_rows }
            fn send(&mut self, now: &Question, step_key: Key, at: usize) -> Result<(), SendErr> {
                let key = match step_key { Key::Down => DialogKey::Down, Key::Up => DialogKey::Up, Key::Enter => DialogKey::Enter };
                let step = format!("{:?}/{key:?}/{at}", now.page).to_lowercase();
                let sent = self.pass.seams.account_key(self.seat, self.binding, key, &step, &|screen| self.pass.question_on(screen).as_ref() == Some(now)).map_err(|e| SendErr {
                    why: format!("{key:?} on \"{}\" was not sent ({e})", now.options[at]),
                    halt: e.contains(DIALOG_SPENT).then_some(WalkHalt::Stuck),
                })?;
                self.lines.push(format!("account question {}: {key:?} on \"{}\" {} ({})", self.seat, now.options[at], if sent.confirmed { "sent" } else { "UNKNOWN" }, sent.window));
                if !sent.confirmed {
                    let last = step_key == Key::Enter && now.page == Page::Confirm;
                    return Err(SendErr {
                        why: format!("the host did not confirm {key:?} on \"{}\" ({})", now.options[at], sent.why.as_deref().unwrap_or("no reason given")),
                        halt: Some(if last { WalkHalt::Unread } else { WalkHalt::Stuck }),
                    });
                }
                Ok(())
            }
            fn max_reads(&self, last: bool) -> usize { if last { COPY_READS + 1 } else { 1 } }
            fn sleep(&mut self) { std::thread::sleep(self.settle); }
            fn read(&mut self) -> Option<DialogPane> {
                self.pass.seams.pane(self.seat).ok().flatten().filter(|p| !p.screen.trim().is_empty())
            }
            fn screen<'a>(&self, pane: &'a DialogPane) -> &'a str { &pane.screen }
            fn same_owner(&self, pane: &DialogPane) -> bool { pane.binding.as_ref() == Some(self.binding) }
            fn copy_ready(&self, pane: &DialogPane) -> bool {
                self.pass.goes_on(&pane.screen)
                    && same_process(&self.binding.generation, pane.binding.as_ref())
                    && pane.binding.as_ref().is_some_and(|b| b.pane == self.binding.pane)
            }
        }
        let mut seam = AutoswitchSeam {
            pass: self,
            seat,
            binding,
            pages: self.pages(),
            last_rows: self.num("autoswitch.dialog_last_rows").max(1.0) as usize,
            settle: safe_secs(self.num("autoswitch.dialog_settle_s"), 60.0, 0.0),
            lines,
        };
        walk(now, &mut seam).map_err(|err| match err.kind {
            WalkHalt::Untouched => Halt::Untouched(err.why),
            WalkHalt::Stuck => Halt::Stuck(err.why),
            WalkHalt::Unread => Halt::Unread(err.why),
        })
    }

    /// Whether `screen` is Claude Code's own after the copy: no account question, and its input box live or the old limit menu
    /// over it. A shell or a page fleet does not know is neither.
    fn goes_on(&self, screen: &str) -> bool {
        let last_rows = self.num("autoswitch.dialog_last_rows").max(1.0) as usize;
        post_copy_live(screen, last_rows, &self.pages())
            || (!self.asks_account(screen) && rule::dialog_state(screen, last_rows) != "none")
    }

    /// A SEAT FILED STUCK WHOSE COPY WAS MADE, read by a later pass: no read proved its last Enter, on "Continue", and now the
    /// question is gone, Claude Code's input box is live and the process is the one that was asked, on another conversation than it
    /// was asked on. It is filed as answered and no key goes for it. A shell, another page, another process and a person who went
    /// back to the old conversation stay stuck.
    pub(super) fn copy_went_through(&self, seat: &str, read: &Result<Option<DialogPane>, String>, asked: &mut Map<String, Value>, lines: &mut Vec<String>) {
        let Some(row) = asked.get_mut(seat).filter(|row| row["kind"] == "stuck") else { return };
        let confirm = self.pages().confirm;
        // A row from before `last_enter` was kept names that key in its reason alone.
        if row["last_enter"] != true && confirm.options.get(confirm.pick).is_none_or(|pick| row["why"] != unproven_key(Key::Enter, pick).as_str()) { return; }
        let Ok(Some(pane)) = read else { return };
        let copied = same_process(row["binding"]["generation"].as_str().unwrap_or_default(), pane.binding.as_ref())
            && pane.binding.as_ref().is_some_and(|b| row["binding"]["session"].as_str().is_some_and(|old| old != b.session));
        if self.asks_account(&pane.screen) || !claude_box_live(&pane.screen) || !copied { return; }
        if self.dry {
            lines.push(format!("account question {seat}: its session was copied after all; WOULD file it as answered and press nothing"));
            return;
        }
        forget_told(&self.root, seat);
        *row = answered(&row["binding"], &pane.binding, &row["helpers"], &row["question"]["email"], self.now);
        lines.push(format!("account question {seat}: its session was copied after all: the question is gone and the same process shows its input box; pressed nothing"));
    }
}

#[cfg(test)]
mod provenance_cache_tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn provenance_caches_settled_transcript_and_reads_only_growth() {
        let dir = std::env::temp_dir().join(format!("aq-prov-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tx = dir.join("sess.jsonl");
        let pad = "p".repeat(32_768);
        let body = format!("{}\n{}\n", json!({"type": "session-owner", "account": "a"}), json!({"type": "user", "pad": pad}));
        std::fs::write(&tx, &body).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        assert_eq!(provenance(&tx).unwrap().len(), 1);
        #[cfg(target_os = "linux")]
        {
            let rchar = || -> u64 {
                std::fs::read_to_string("/proc/thread-self/io")
                    .ok()
                    .and_then(|t| t.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
                    .unwrap_or(0)
            };
            let before = rchar();
            for _ in 0..10 {
                assert_eq!(provenance(&tx).unwrap().len(), 1);
            }
            let delta = rchar().saturating_sub(before);
            assert!(delta < 32_768, "10 settled provenance calls must hit cache (read {delta} bytes)");
        }
        std::fs::OpenOptions::new().append(true).open(&tx).unwrap()
            .write_all(format!("{}\n", json!({"type": "derived-from", "sessions": [{"id": "old"}]})).as_bytes()).unwrap();
        assert_eq!(provenance(&tx).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
