
use super::{findings, reviewrows::{apply_event, resolve, Rows}, verdict, Say, Settings, Tasks};
use fleetd_chat::names::recipient_matches;
use fleetd_infra::{duty::{Call, Refusal}, fabhome, fs::chain, ledger::{Bounds, Fault, Ledger}};
use serde_json::Value;
use std::{path::Path, time::Instant};

pub(super) mod send;

pub(super) const LEDGER: &str = "dispatches.jsonl";
pub(crate) const CENSUS_BOUND: &str = "dispatches (latest row per id)";

pub(super) const USAGE: &str = "usage: fab dispatch send <recipient> <lane> <message...> --ref TIP --kind build|review --new-work|--supersedes ID [--repo PATH] [--task T] [--deadline-s S] [--plan-cases PATH [--part PART] [--plan-rev REV]] [--to-named] (or OMIT the message and pipe the body on stdin)
       fab dispatch send <recipient> <lane> <message...> --ref TIP --kind build --new-work --repo PATH --unit task/<parent>:<op> (requires bound unit authority)
       fab dispatch send auto <lane> <message> --ref TIP --kind review --new-work --repo PATH [--land-ticket ID --land-author SEAT]  (the paired family's reader, by land.read.pairs; a review naming the lead goes there too unless --to-named or dispatch.review_lead_redirect is off; a seat whose family is rationed, as SIP, is passed over by name unless the message opens with READ FIRST: logins, release tools, deletes, money)
       fab dispatch list [--open] [--held] [--json] [--id-prefix P]... [--mine] [--issued] [--to SEAT] [--lane L] [--all] [--all-projects]
       fab dispatch show <row-id-prefix>  (triage is the same verb)
       fab dispatch verdict <row-id-prefix> <tip> --concur|--fix [--measured|--inferred|--unverified] [--patch-tip SHA] [--finding TEXT]... [--reviewer-model M --reviewer-run R [--author-model A]] <evidence...>
       fab dispatch verify ROW FULL_PATCH_SHA EVIDENCE...
       fab dispatch cancel <row-id-prefix> [<reason...>]
       fab dispatch melds [--hours N]
       fab dispatch weekly [--days N] [--json]
A read is asked in the pair's room; a row is its record (docs/meld-first.md).";

fn unknown_command(op: &str, args: &[String]) -> Say {
    const FLAGS: crate::argv::FlagSpec = crate::argv::FlagSpec {
        switches: &["--new-work", "--unit", "--open", "--held", "--json", "--mine", "--issued", "--all", "--all-projects",
            "--concur", "--fix", "--measured", "--inferred", "--unverified"],
        valued: &["--ref", "--kind", "--supersedes", "--repo", "--task", "--deadline-s", "--plan-cases", "--plan-rev", "--part", "--land-ticket", "--land-author", "--id-prefix",
            "--to", "--lane", "--patch-tip", "--finding", "--reviewer-model", "--reviewer-run", "--author-model", "--hours", "--days"],
        rest: &[],
    };
    // Per-subverb narrowing: each subverb's usage line in USAGE names its own flags; an unnamed subverb keeps FLAGS.
    let spec = match args.first().map(String::as_str) {
        Some("send") => &crate::argv::FlagSpec {
            switches: &["--new-work", "--to-named"],
            valued: &["--ref", "--kind", "--repo", "--task", "--deadline-s", "--plan-cases", "--plan-rev", "--part", "--supersedes", "--unit", "--land-ticket", "--land-author"],
            rest: &[],
        },
        Some("list") => &crate::argv::FlagSpec {
            switches: &["--open", "--held", "--json", "--mine", "--issued", "--all", "--all-projects"],
            valued: &["--id-prefix", "--to", "--lane"],
            rest: &[],
        },
        Some("show") | Some("triage") => &crate::argv::FlagSpec { switches: &[], valued: &[], rest: &[] },
        Some("verdict") => &crate::argv::FlagSpec {
            switches: &["--concur", "--fix", "--measured", "--inferred", "--unverified"],
            valued: &["--patch-tip", "--finding", "--reviewer-model", "--reviewer-run", "--author-model"],
            rest: &[],
        },
        Some("cancel") => &crate::argv::FlagSpec { switches: &[], valued: &[], rest: &[] },
        Some("melds") => &crate::argv::FlagSpec { switches: &[], valued: &["--hours"], rest: &[] },
        Some("weekly") => &crate::argv::FlagSpec { switches: &["--json"], valued: &["--days"], rest: &[] },
        _ => &FLAGS,
    };
    if let Some(why) = crate::argv::guard("fab dispatch", args, spec, super::no_text) {
        return Say::default().fail(2, &why);
    }
    let successor = match op {
        "hold" => "a read that waits on someone else is said in the room (`fleet chat meld say ROOM --marker HOLD`), and the row stays its record",
        "retip" => "a read on a new tip is a new ask in the room (`fleet chat meld invite PEER TOPIC --tip SHA`), and `fab dispatch send --supersedes ID` writes the row",
        "rebind" => "moving a read to another seat is inviting that seat to the room (`fleet chat meld invite PEER TOPIC`), and `fab dispatch send` writes the row to it",
        "close" => "a read ends in the room's AGREED (`fleet chat meld agree ROOM SHA ...`), which is what the land reads",
        "cured" => "a cure is read in the room (`fleet chat meld invite PEER TOPIC --tip SHA`), and `fab dispatch send --supersedes ID` writes the row",
        "lead-context" => "who can take a read is `fleet chat seats --for TIP`, which names the one reason each other seat cannot",
        "also" => "a second read on the same work is another ask in the room (`fleet chat meld invite PEER TOPIC`)",
        _ => return Say::default().fail(2, &format!("fab dispatch: `{op}` isn't on this version. {USAGE}")),
    };
    Say::default().fail(2, &format!("fab dispatch: `{op}` isn't on this version: {successor}. `fab dispatch --help` lists the verbs this version serves."))
}

pub(crate) struct Book {
    ledger: Ledger,
    rows: Rows,
}

fn unavailable(fault: Fault) -> String {
    format!("dispatch ledger unavailable: {fault:?}")
}

impl Book {
    // A cursor is reusable only while the chain proves the cached prefix.
    // Take the book out of its slot: a failed read discards the cursor too.
    fn refresh<'a>(slot: &'a mut Option<Book>, path: &Path, bounds: Bounds) -> Result<&'a mut Book, String> {
        let mut cached = slot.take();
        let reuse = match &mut cached {
            Some(book) if book.ledger.path() == path => book.ledger.witness().map_err(unavailable)?,
            _ => false,
        };
        let mut book = if reuse {
            cached.unwrap()
        } else {
            Book { ledger: Ledger::open(path.to_owned(), bounds).map_err(unavailable)?, rows: Rows::new() }
        };
        book.ledger.set_bounds(bounds);
        let tail = book.ledger.read().map_err(unavailable)?;
        if tail.reset { book.rows.clear(); }
        for event in tail.rows {
            let event = event.ok_or("unreadable dispatch event; nothing was written")?;
            apply_event(&mut book.rows, &Value::Object(event));
        }
        Ok(slot.insert(book))
    }

    /// Fold the lines this writer just appended into `self.rows` while still holding the chain and
    /// book locks, so readers and `Duty::census` see the new state immediately without re-reading
    /// the whole file.
    pub(super) fn absorb_tail(&mut self) {
        let Ok(tail) = self.ledger.read() else { return };
        if tail.reset {
            self.rows.clear();
        }
        for event in tail.rows.into_iter().flatten() {
            apply_event(&mut self.rows, &Value::Object(event));
        }
    }

    pub(crate) fn census(slot: &std::sync::Mutex<Option<Book>>) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, peek, take_sampled, Reading};
        let reading = Reading::new("tasks.dispatches", "lib.rs:Tasks::dispatches", CENSUS_BOUND);
        match peek(slot) {
            Ok(held) => match held.as_ref() {
                Some(book) => {
                    take_sampled();
                    reading.entries(book.rows.len()).bytes(bytes_of(&book.rows))
                }
                None => reading.bytes(0),
            },
            Err(why) => reading.skipped(why),
        }
    }
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str { row[key].as_str().unwrap_or_default() }
fn short(s: &str) -> String { s.chars().take(12).collect() }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanAssignment {
    pub dispatch_id: String,
    pub recipient: String,
    pub lane: String,
    pub task: Option<String>,
    pub repo_root: Option<String>,
    pub plan_cases: String,
    pub plan_rev: Option<String>,
    pub plan_part: Option<String>,
}

fn same_repo(repo_root: &str, cwd: &str) -> bool {
    let repo = Path::new(repo_root);
    let here = Path::new(cwd);
    if here.starts_with(repo) {
        return true;
    }
    if let (Ok(r), Ok(h)) = (repo.canonicalize(), here.canonicalize()) {
        if h.starts_with(&r) {
            return true;
        }
        if let (Some(rg), Some(hg)) = (
            fleetd_infra::routeread::common_gitdir(&r),
            fleetd_infra::routeread::common_gitdir(&h),
        ) {
            if rg == hg {
                return true;
            }
        }
    }
    false
}

impl Tasks {
    /// Active build dispatches addressed to `seat` (matching `cwd` when the row carries a `repo_root`) that bind a
    /// plan cases file (`plan_cases`), sorted deterministically by `(plan_part, dispatch_id)`.
    ///
    /// Fails closed (`Err`) if the dispatch ledger cannot be read OR if an active build dispatch for this seat/repo
    /// declares `plan_cases` as empty/non-string or sets `plan_part`/`plan_rev` without a readable `plan_cases` path.
    pub fn active_plan_assignments(&self, seat: &str, cwd: Option<&str>) -> Result<Vec<PlanAssignment>, String> {
        let seat = seat.trim();
        if seat.is_empty() {
            return Ok(Vec::new());
        }
        let cwd = cwd.map(str::trim).filter(|s| !s.is_empty());
        self.with_dispatch_rows(|rows| -> Result<Vec<PlanAssignment>, String> {
            let mut out = Vec::new();
            for row in rows.values() {
                if row["kind"].as_str() != Some("build") {
                    continue;
                }
                if !matches!(row["status"].as_str(), Some("open" | "held")) {
                    continue;
                }
                if fleetd_infra::json::truthy(&row["superseded_by"])
                    || fleetd_infra::json::truthy(&row["retracted"])
                    || fleetd_infra::json::truthy(&row["cancelled_after_read"])
                    || fleetd_infra::json::truthy(&row["close_reason"])
                {
                    continue;
                }
                let recipient = text(row, "recipient");
                if !recipient_matches(seat, recipient) {
                    continue;
                }
                let repo_root = row["repo_root"].as_str().map(str::trim).filter(|s| !s.is_empty());
                if let (Some(rr), Some(here)) = (repo_root, cwd) {
                    if !same_repo(rr, here) {
                        continue;
                    }
                }
                let plan_rev = row["plan_rev"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let plan_part = row["plan_part"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let id = text(row, "id");
                let plan_cases = match row.get("plan_cases") {
                    None | Some(Value::Null) => {
                        if plan_part.is_some() || plan_rev.is_some() {
                            return Err(format!(
                                "build dispatch {} sets plan_part/plan_rev without plan_cases",
                                short(id)
                            ));
                        }
                        continue;
                    }
                    Some(Value::String(s)) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            return Err(format!(
                                "build dispatch {} has an empty plan_cases path",
                                short(id)
                            ));
                        }
                        trimmed
                    }
                    Some(_) => {
                        return Err(format!(
                            "build dispatch {} has a non-string plan_cases field",
                            short(id)
                        ));
                    }
                };
                out.push(PlanAssignment {
                    dispatch_id: id.to_owned(),
                    recipient: recipient.to_owned(),
                    lane: text(row, "lane").to_owned(),
                    task: row["task"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
                    repo_root: repo_root.map(str::to_owned),
                    plan_cases: plan_cases.to_owned(),
                    plan_rev: plan_rev.map(str::to_owned),
                    plan_part: plan_part.map(str::to_owned),
                });
            }
            out.sort_by(|a, b| a.plan_part.cmp(&b.plan_part).then_with(|| a.dispatch_id.cmp(&b.dispatch_id)));
            Ok(out)
        })?
    }

    /// Like [`Self::active_plan_assignments`], for callers without a bound resident `Tasks` instance (e.g., standalone
    /// `HooksDuty`): returns `Ok(Vec::new())` when the dispatch ledger is absent, fails closed (`Err`) when the ledger
    /// path is unreadable, a symlink, or not a regular file, and otherwise reads active build plan assignments.
    pub fn active_plan_assignments_if_present(
        &self,
        seat: &str,
        cwd: Option<&str>,
    ) -> Result<Vec<PlanAssignment>, String> {
        let ledger = fabhome::for_global(self.root()).join("_global").join(LEDGER);
        match std::fs::symlink_metadata(&ledger) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("dispatch ledger {} unreadable: {e}", ledger.display())),
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                return Err(format!("dispatch ledger {} is not a regular file", ledger.display()));
            }
            Ok(_) => {}
        }
        self.active_plan_assignments(seat, cwd)
    }

    /// Project an owned answer from the resident dispatch book. Keep the callback
    /// pure: the book is borrowed and other duties must run outside its lock.
    pub fn with_dispatch_rows<T>(&self, read: impl FnOnce(&Rows) -> T) -> Result<T, String> {
        self.with_dispatch_book(|rows, _| read(rows))
    }

    fn with_dispatch_book<T>(&self, read: impl FnOnce(&Rows, &Settings) -> T) -> Result<T, String> {
        let settings = Settings::load(self.root())?;
        let path = fabhome::for_global(self.root()).join("_global").join(LEDGER);
        let mut slot = self.dispatches.lock().unwrap_or_else(|e| e.into_inner());
        let book = Book::refresh(&mut slot, &path, settings.ledger)?;
        Ok(read(&book.rows, &settings))
    }
}

/// Return an owned snapshot so a preread never holds a dispatch lock across a provider call.
/// Consumers must resolve again at publication and reject changed provenance.
pub(super) fn lookup(t: &Tasks, prefix: &str) -> Result<Value, String> {
    t.with_dispatch_rows(|rows| resolve(rows, prefix).cloned())?
}

pub(super) fn read(t: &Tasks, call: &Call<'_>, args: &[String]) -> Result<Say, Refusal> {
    let denied = || Refusal::with("AUTH_DENIED", "a dispatch read needs a current enrolled seat");
    let seat = call.seat().ok_or_else(denied)?;
    let caller = call.caller.ok_or_else(denied)?;
    if !call.roster.current_seat(caller) { return Err(denied()); }
    // Usage errors require a current seat but never need the ledger.
    match args.first().map(String::as_str) {
        Some("list" | "show" | "triage" | "weekly" | "melds") => {}
        Some(op) => return Ok(unknown_command(op, args)),
        None => return Ok(Say::default().fail(2, USAGE)),
    }
    let answer = t.with_dispatch_book(|rows, settings| super::dispatchread::read(rows, seat, "fab dispatch", args, settings.melds_window_h))
        .unwrap_or_else(|_| Say::default().fail(1, "fab dispatch: ledger unavailable; review rows UNKNOWN"));
    if !call.roster.current_seat(caller) { return Err(denied()); }
    Ok(answer)
}

fn cancel(seat: &str, row: &Value, words: &[String]) -> Result<Value, Say> {
    let fail = |why: &str| Say::default().fail(1, &format!("fab dispatch cancel: {why}"));
    let id = text(row, "id");
    let subject = format!("row {}", short(id));
    let sender = text(row, "sender");
    let recipient = text(row, "recipient");
    if !recipient_matches(seat, sender) && !recipient_matches(seat, recipient) {
        return Err(fail(&format!("{subject} is {sender}'s to {recipient}; you are {seat}")));
    }
    if row["status"] == "closed" {
        return Err(fail(&format!("{subject} is already closed")));
    }
    if row["status"] == "cancelled" || row["cancelled_after_read"] == true {
        return Err(super::say_line(&crate::verbs::said(&subject, "cancelled")));
    }
    let seq = row["seq"].as_u64().and_then(|n| n.checked_add(1)).ok_or_else(|| fail("invalid row sequence"))?;
    // Only the separator immediately after the prefix is punctuation. Even --help is reason text.
    let words = match words { [first, rest @ ..] if first == "--" => rest, _ => words };
    let mut reason = crate::text::collapse(&words.join(" "));
    if reason.is_empty() { reason = format!("cancelled by {seat}"); }
    Ok(serde_json::json!({"v":3, "event":"cancel", "seq":seq, "id":id, "ts":super::now_ts(), "reason":reason}))
}

type WriteChildren<'a> = dyn FnMut() -> Result<(), String> + 'a;

// Every dispatch event rechecks authority immediately before writing, under the chain lock. The roster's hold stops every
// identity read, so only the event's one write runs inside it and no sync does. Children have several syncs of their own:
// they are written first, after a recheck of their own. A caller refused between the two leaves its children open tasks,
// which a later verdict with the same findings takes up by key, as after any append that failed.
fn append_authorized(
    call: &Call<'_>, ledger: &mut Ledger, line: &[u8], write_children: Option<&mut WriteChildren<'_>>,
) -> Result<Result<(), String>, Refusal> {
    let caller = call.caller.ok_or_else(|| Refusal::with("AUTH_DENIED", "a dispatch needs an enrolled seat"))?;
    if let Some(write_children) = write_children {
        call.roster.authorize(caller, "events.append")?;
        if let Err(why) = write_children() { return Ok(Err(why)); }
    }
    let wrote = ledger.append_line_under(line, |write| call.roster.with_authorized(caller, "events.append", write))?;
    Ok(wrote.map_err(unavailable))
}

/// The other open review rows of the ask `row` belongs to (one chain, one tip): the row it was carried on from, or to.
fn carried_twins(rows: &Rows, row: &Value) -> Vec<Value> {
    fn root(r: &Value) -> &str {
        Some(text(r, "chain_root")).filter(|c| !c.is_empty()).unwrap_or(text(r, "id"))
    }
    rows.values().filter(|r| r["id"] != row["id"] && root(r) == root(row) && r["tip"] == row["tip"] && r["kind"] == "review" && r["status"] == "open")
        .cloned().collect()
}

pub(super) fn record(t: &Tasks, call: &Call<'_>, verb: &str, args: &[String]) -> Result<Say, Refusal> {
    enum Request<'a> {
        Cancel(&'a str, &'a [String]),
        Verify(&'a str, &'a str, &'a [String]),
        Verdict(verdict::Request),
    }
    let request = match (verb, args) {
        ("fab dispatch", [op, rest @ ..]) if op == "cancel" => {
            let [prefix, words @ ..] = rest else {
                return Ok(Say::default().fail(2, "usage: fab dispatch cancel <row-id-prefix> [<reason...>]"));
            };
            Request::Cancel(prefix, words)
        }
        ("fab dispatch", [op, rest @ ..]) if op == "verify" => {
            let [prefix, patch, words @ ..] = rest else {
                return Ok(Say::default().fail(2, "usage: fab dispatch verify ROW FULL_PATCH_SHA EVIDENCE..."));
            };
            Request::Verify(prefix, patch, words)
        }
        _ => match verdict::parse(verb, args) {
            Ok(request) => Request::Verdict(request),
            Err(say) => return Ok(say),
        },
    };
    let (prefix, verb, action) = match &request {
        Request::Cancel(prefix, _) => (*prefix, "fab dispatch cancel", "cancel"),
        Request::Verify(prefix, ..) => (*prefix, "fab dispatch verify", "verification"),
        Request::Verdict(req) => (req.prefix.as_str(), verb, "verdict"),
    };
    let (Some(caller), Some(seat)) = (call.caller, call.seat()) else {
        return Err(Refusal::with("AUTH_DENIED", "a review needs an enrolled seat"));
    };
    call.roster.authorize(caller, "events.append")?;
    let fail = |why: String| Say::default().fail(1, &format!("{verb}: {why}"));
    let pinned = if verb == "fab review" {
        match lookup(t, prefix) {
            Ok(row) => Some(row),
            Err(why) => return Ok(fail(why)),
        }
    } else { None };
    let bounds = Settings::load(t.root()).map_err(|why| Refusal::with("owner_unavailable", why))?.ledger;
    let path = fabhome::for_global(t.root()).join("_global").join(LEDGER);
    let (row, event, twins) = {
        let _lock = match chain::lock_said(&path, Instant::now() + bounds.lock_wait, bounds.lock_poll, "another writer holds its lock") {
            Ok(held) => held,
            Err(why) => return Ok(fail(format!("dispatch ledger unwritable — {action} NOT recorded: {why}"))),
        };
        let mut slot = t.dispatches.lock().unwrap_or_else(|e| e.into_inner());
        let book = match Book::refresh(&mut slot, &path, bounds) {
            Ok(book) => book,
            Err(why) => return Ok(fail(why)),
        };
        let row = match resolve(&book.rows, prefix) {
            Ok(row) => row,
            Err(why) => return Ok(fail(why)),
        };
        if let Some(prior) = pinned {
            if prior["id"] != row["id"] || prior["tip"] != row["tip"] || prior["recipient"] != row["recipient"] {
                return Ok(fail("review target changed; nothing was recorded".into()));
            }
        }
        let prepared = match request {
            Request::Cancel(_, words) => cancel(seat, row, words),
            Request::Verify(_, patch, words) => verdict::verify(seat, row, patch, words),
            Request::Verdict(req) => req.prepare(seat, row),
        };
        let mut event = match prepared {
            Ok(event) => event,
            Err(say) => return Ok(say),
        };
        let mut denied = None;
        let mut publish = |ready: &Value, write_children: Option<&mut WriteChildren<'_>>| {
            // Check the entire event, including any assigned task ids, before any child is visible.
            let line = book.ledger.line(ready.as_object().expect("prepared dispatch event")).map_err(unavailable)?;
            append_authorized(call, &mut book.ledger, &line, write_children).unwrap_or_else(|e| {
                denied = Some(e);
                Err("publication refused".to_owned())
            })
        };
        // The fold ignores terminal or held verdicts. Do not file children or
        // acknowledge evidence that the next reader would silently discard.
        let key = text(row, "id");
        let mut check = Rows::from([(key.to_owned(), row.clone())]);
        apply_event(&mut check, &event);
        let projected = &check[key];
        let accepted = match text(&event, "event") {
            // A late, ordinary cancel marks the verdict without consuming a fold sequence.
            "cancel" => projected["status"] == "cancelled" || projected["cancelled_after_read"] == true,
            "verdict" => projected["status"] == "verdict" && projected["seq"] == event["seq"],
            "author-verification" => projected["seq"] == event["seq"] && projected["author_verification"]["patch_tip"] == event["patch_tip"],
            "unbound-verdict" => projected["unbound_verdicts"] != row["unbound_verdicts"],
            _ => false,
        };
        if !accepted {
            return Ok(fail(format!("row {} is {}: nothing was recorded", short(key), text(row, "status"))));
        }
        let mut published = false;
        if event["event"] == "verdict" && event["findings"].as_array().is_some_and(|v| !v.is_empty()) {
            let sender = text(row, "sender");
            if !sender.is_empty() && call.roster.known(sender) != Some(true) {
                return Ok(fail("cannot confirm the finding owner; verdict NOT recorded".into()));
            }
            if let Err(why) = findings::file(t, row, &mut event, seat, &mut |ready, children| {
                publish(ready, Some(children))?;
                published = true;
                Ok(())
            }) {
                return denied.map_or_else(|| Ok(fail(why)), Err);
            }
        }
        // No new children (including retries after a partial write): append just the event.
        if !published {
            if let Err(why) = publish(&event, None) {
                return denied.map_or_else(|| Ok(fail(format!("{why} — {action} NOT recorded"))), Err);
            }
        }
        let row = row.clone();
        book.absorb_tail();
        if event["event"] == "cancel" {
            return Ok(super::say_line(&format!("dispatch {} cancelled", text(&row, "id"))));
        }
        let twins = if event["event"] == "verdict" { carried_twins(&book.rows, &row) } else { Vec::new() };
        let twins: Vec<(Value, Result<(), String>)> = twins.into_iter().map(|twin| {
            let close = serde_json::json!({"v": 3, "event": "withdraw", "seq": twin["seq"].as_u64().unwrap_or(0) + 1, "id": twin["id"], "ts": super::now_ts(),
                "reason": format!("answered on row {} by {seat}", short(text(&row, "id")))});
            let wrote = book.ledger.line(close.as_object().expect("a close event")).map_err(unavailable)
                .and_then(|line| append_authorized(call, &mut book.ledger, &line, None).unwrap_or_else(|e| Err(e.reason.to_owned())));
            (twin, wrote)
        }).collect();
        if !twins.is_empty() {
            book.absorb_tail();
        }
        (row, event, twins)
    };
    let id = short(text(&row, "id"));
    if event["event"] == "author-verification" {
        return Ok(super::say_line(&format!("dispatch {id}: author verified patch {}", text(&event, "patch_tip"))));
    }
    if event["event"] == "unbound-verdict" {
        return Ok(fail(format!("{}. Review recorded on dispatch {id} as an UNBOUND verdict, which authorizes nothing", text(&event, "refused"))));
    }
    let lane = text(&row, "lane");
    let polarity = text(&event, "polarity");
    let sender = text(&row, "sender");
    let tasks = event["finding_tasks"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
    let (filed, note) = if !tasks.is_empty() {
        (format!(" — filed {tasks}"), format!(" [filed {tasks}]"))
    } else if event["findings"].as_array().is_some_and(|v| !v.is_empty()) {
        (" (findings kept on this row: no task to file them on, and a finding is never a new row)".into(),
         " [findings kept on this row: no task to file them on]".into())
    } else { (String::new(), String::new()) };
    let mut say = Say::default();
    if !sender.is_empty() && !recipient_matches(seat, sender) {
        let message = format!("[dispatch {id}] {seat}: {} on {lane} at {}: {}{note}",
            polarity.to_uppercase(), short(text(&event, "reviewed_tip")), text(&event, "verdict_ref"));
        let key = format!("verdict/{}/{}", text(&row, "id"), event["seq"]);
        if t.chat.dispatch_notice(sender, &message, &key).is_err() {
            say.err("The verdict is recorded but its notification was not confirmed.");
        }
    }
    // The verdict is the answer to the row's own [ACT]; left open it is nagged and rerouted as if nobody had read it.
    let ask = text(&row, "delivery_ref");
    if !ask.is_empty() {
        let tip = text(&event, "reviewed_tip");
        if let Err(why) = t.chat.close_ask(seat, ask, tip) {
            say.err(&format!("The verdict is recorded but its chat ask is still open ({why}): fleet chat ack {ask} done --sha {}", short(tip)));
        }
    }
    for (twin, wrote) in &twins {
        let (other, holder) = (short(text(twin, "id")), text(twin, "recipient"));
        if let Err(why) = wrote {
            say.err(&format!("The verdict is recorded but row {other}, the same ask to {holder}, is still open ({why}): its sender can end it with fab dispatch cancel {other}"));
            continue;
        }
        if !recipient_matches(seat, holder) {
            let message = format!("[dispatch {other}] {seat}: {} on {lane} at {}, recorded on row {id}, answers this review: it is closed and asks nothing more of you.",
                polarity.to_uppercase(), short(text(&event, "reviewed_tip")));
            if t.chat.dispatch_notice(holder, &message, &format!("closed/{}", text(twin, "id"))).is_err() {
                say.err(&format!("Row {other} is closed but {holder} was not confirmed told."));
            }
        }
        say.out(&format!("row {other}, the same ask to {holder}, is closed by it"));
    }
    say.out(&format!("verdict {polarity} recorded on {id} ({lane}){filed}"));
    Ok(say)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::duty::Roster;
    use serde_json::json;
    use std::{fs, time::Duration};

    // Admission at proof time must not stand in for the publication recheck.
    struct Moved;
    impl Roster for Moved {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn authorize(&self, _: &Value, capability: &str) -> Result<(), Refusal> {
            assert_eq!(capability, "events.append");
            Ok(())
        }
        fn with_authorized(&self, _: &Value, capability: &str, _: &mut dyn FnMut()) -> Result<(), Refusal> {
            assert_eq!(capability, "events.append");
            Err(Refusal::with("AUTH_DENIED", "changed before publication"))
        }
    }

    #[test]
    fn failed_recheck_never_publishes_a_verdict() {
        let root = std::env::temp_dir().join(format!("review-scope-{}", super::super::new_id().unwrap()));
        let fab = root.join(".fab");
        assert_eq!(fabhome::for_global(&root), fab);
        let path = fab.join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let ev = json!({"event":"dispatch","id":"abcdef","tip":"a".repeat(40),"recipient":"seat-x","sender":"seat-y"});
        let seed = format!("{ev}\n");
        fs::write(&path, &seed).unwrap();
        let request = json!({"seat":"seat-y"});
        let caller = json!({"name":"seat-x","seat_id":"id-x"});
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &Moved, deadline: Instant::now() + Duration::from_secs(10) };
        let tasks = Tasks::open(&root);
        for (verb, words) in [("fab review", &["done", "abc", "clean", "verified"][..]), ("fab dispatch", &["cancel", "abc"])] {
            let args = words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
            let err = record(&tasks, &call, verb, &args).err().expect("must recheck");
            assert_eq!(err.reason, "AUTH_DENIED");
            assert_eq!(err.detail.as_deref(), Some("changed before publication"));
        }
        let args = ["send", "seat-y", "lane", "read", "--kind", "review", "--new-work", "--ref", &"b".repeat(40)].map(String::from);
        let err = send::run(&tasks, &call, &args, None).err().expect("send must recheck");
        assert_eq!(err.detail.as_deref(), Some("changed before publication"));
        assert_eq!(fs::read_to_string(path).unwrap(), seed);
        fs::remove_dir_all(root).unwrap();
    }

    /// Every file under `dir` with its length.
    fn sizes(dir: &Path, out: &mut std::collections::BTreeMap<std::path::PathBuf, u64>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let meta = entry.metadata().unwrap();
            if meta.is_dir() { sizes(&entry.path(), out); } else { out.insert(entry.path(), meta.len()); }
        }
    }

    /// The roster's hold stops every identity read, so what happens inside it is on record here: the files that moved.
    struct Watched { root: std::path::PathBuf, moved: std::sync::Mutex<Vec<Vec<String>>> }
    impl Roster for Watched {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn with_authorized(&self, _: &Value, _: &str, publish: &mut dyn FnMut()) -> Result<(), Refusal> {
            let (mut before, mut after) = (Default::default(), Default::default());
            sizes(&self.root, &mut before);
            publish();
            sizes(&self.root, &mut after);
            let moved: Vec<String> = after.iter().filter(|(p, n)| before.get(*p) != Some(n))
                .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
            if !moved.is_empty() { self.moved.lock().unwrap().push(moved); }
            Ok(())
        }
    }

    #[test]
    fn only_authenticated_author_verifies_exact_standing_patch_once() {
        let root = std::env::temp_dir().join(format!("verify-{}", super::super::new_id().unwrap()));
        let path = fabhome::for_global(&root).join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (tip, patch) = ("a".repeat(40), "b".repeat(40));
        let ask = json!({"event":"dispatch","id":"abcdef","kind":"review","sender":"@AUTHOR","recipient":"reader",
            "tip":tip,"land_ticket":"T","author_family":"a","reviewer_family":"b"});
        let fix = json!({"event":"verdict","id":"abcdef","sender":"reader","reviewed_tip":tip,"patch_tip":patch,"polarity":"fix"});
        fs::write(&path, format!("{ask}\n{fix}\n")).unwrap();
        let tasks = Tasks::open(&root);
        let roster = Watched { root: root.clone(), moved: Default::default() };
        let run = |seat: &str, sha: &str, proof: &str, roster: &dyn Roster| {
            let request = json!({"seat":"author"});
            let caller = json!({"name":seat,"seat_id":"id"});
            let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
                roster, deadline: Instant::now() + Duration::from_secs(10) };
            record(&tasks, &call, "fab dispatch", &["verify", "abc", sha, proof].map(String::from))
        };
        for (seat, sha, proof) in [("reader", patch.as_str(), "proof"), ("author", "bbb", "proof"),
            ("author", tip.as_str(), "proof"), ("author", patch.as_str(), " ")] {
            assert_eq!(run(seat, sha, proof, &roster).unwrap().code, 1);
        }
        assert_eq!(run("author", &patch, "proof", &Moved).err().unwrap().reason, "AUTH_DENIED");
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        for _ in 0..2 {
            assert_eq!(run("author", &patch, "tested patch", &roster).unwrap().code, 0);
        }
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);
        let row = lookup(&tasks, "abc").unwrap();
        assert_eq!(lookup(&Tasks::open(&root), "abc").unwrap(), row);
        let verified = &row["author_verification"];
        assert_eq!(verified, &json!({"patch_tip":patch,"sender":"author","ts":verified["ts"],"evidence":"tested patch"}));
        assert_eq!(row["seq"], 2);
        fs::remove_dir_all(root).unwrap();
    }

    /// TOOTH: the children's tasks and the ledger's sync and seal ran inside the hold, so one slow disk stopped every
    /// identity read of the front.
    #[test]
    fn the_identity_hold_covers_one_write_and_no_sync() {
        let root = std::env::temp_dir().join(format!("review-hold-{}", super::super::new_id().unwrap()));
        let fab = root.join(".fab");
        let path = fab.join("_global/dispatches.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(root.join("settings.json"), json!({"tasks.fab_home": fab}).to_string()).unwrap();
        fs::write(fab.join("_global/tasks.jsonl"), "{\"id\":\"task/8\",\"status\":\"open\"}\n").unwrap();
        let ev = json!({"event":"dispatch","id":"abcdef","tip":"a".repeat(40),"recipient":"seat-x","sender":"seat-y","task":"task/1"});
        fs::write(&path, format!("{ev}\n")).unwrap();
        let tasks = Tasks::open(&root);
        tasks.with_record(|r| r.locked(|r| {
            let parent = json!({"id":"task/1", "kind":"task", "state":"open", "rev":1, "priority":"P1", "scope":"node-a"});
            r.publish(parent.as_object().unwrap().clone(), crate::record::Expect::Absent)
        })).unwrap();
        let roster = Watched { root: root.clone(), moved: Default::default() };
        let (request, caller) = (json!({"seat":"seat-y"}), json!({"name":"seat-x","seat_id":"id-x"}));
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &roster, deadline: Instant::now() + Duration::from_secs(10) };
        let args = ["done", "abc", "fix", "--finding", "check counters", "read whole"].map(String::from);
        assert!(record(&tasks, &call, "fab review", &args).is_ok());
        let last: Value = serde_json::from_str(fs::read_to_string(&path).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!((last["event"].as_str(), &last["finding_tasks"]), (Some("verdict"), &json!(["task/9"])), "{last}");
        assert_eq!(*roster.moved.lock().unwrap(), [["dispatches.jsonl"]], "the event's own write and nothing else");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn census_skips_busy_dispatches_and_owed_locks() {
        use fleetd_infra::duty::Duty;
        let root = std::env::temp_dir().join(format!("dispatch-census-busy-{}", super::super::new_id().unwrap()));
        fs::create_dir_all(&root).unwrap();
        let tasks = std::sync::Arc::new(Tasks::open(&root));
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let tasks = std::sync::Arc::clone(&tasks);
            std::thread::spawn(move || {
                let _disp = tasks.dispatches.lock().unwrap();
                let _owed = tasks.owed.lock_for_test();
                locked_tx.send(()).unwrap();
                // A census that waits for these locks is let go in the end, and then reads no "skipped: busy".
                let _ = release_rx.recv_timeout(Duration::from_secs(120));
            })
        };
        locked_rx.recv().unwrap();
        let readings = tasks.census();
        let disp = readings
            .iter()
            .find(|r| r.owner == "tasks.dispatches")
            .expect("tasks.dispatches reading");
        let owed = readings
            .iter()
            .find(|r| r.owner == "tasks.owed")
            .expect("tasks.owed reading");
        assert_eq!(disp.skipped.as_deref(), Some("skipped: busy"), "{disp:?}");
        assert_eq!(disp.bytes, None, "{disp:?}");
        assert_eq!(owed.skipped.as_deref(), Some("skipped: busy"), "{owed:?}");
        assert_eq!(owed.bytes, None, "{owed:?}");
        assert_eq!(owed.bound, Some(super::super::dispatchread::OWED_CENSUS_BOUND), "{owed:?}");
        release_tx.send(()).unwrap();
        holder.join().unwrap();

        let free = tasks.census();
        let disp_free = free
            .iter()
            .find(|r| r.owner == "tasks.dispatches")
            .expect("tasks.dispatches reading");
        let owed_free = free
            .iter()
            .find(|r| r.owner == "tasks.owed")
            .expect("tasks.owed reading");
        assert_eq!((disp_free.skipped.as_deref(), disp_free.bytes), (None, Some(0)), "{disp_free:?}");
        assert_eq!((owed_free.skipped.as_deref(), owed_free.bytes), (None, Some(0)), "{owed_free:?}");
        let _ = fs::remove_dir_all(&root);
    }
}
