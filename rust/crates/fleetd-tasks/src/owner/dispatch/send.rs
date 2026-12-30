use super::{
    append_authorized, fnv1a_64, parse_sha1_hex, short, text, unavailable, Book, Say, Settings, Tasks, LEDGER, USAGE,
};
use crate::git::{Git, How};
use crate::owner::{now_ts, say_line};
use crate::vcs::SELECTION_ENV;
use fleetd_chat::{deafwake::{Passed, Rations}, meld::review::read_first};
use fleetd_infra::{
    crypto::{hex_encode, random_bytes, sha256_hex},
    duty::{Call, Refusal},
    fabhome,
    fs::chain,
    json::truthy,
    ledger::{Bounds, Ledger},
};
use fleetd_store::{
    dispatchaudience::{self, SeatRegister, SeatRoute},
    settings::{catalog::Catalog, products::Product, val},
};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, path::Path, time::Instant};

fn refused(code: i32, why: &str) -> Say {
    Say::default().fail(code, &format!("fab dispatch send: REFUSED — {why}"))
}

/// How long a build row may run before the clock calls it overdue: four hours, the lease a build lane itself carries.
pub(crate) const BUILD_DEADLINE_S: u64 = 14_400;
/// The same for a row of any other kind: 45 minutes is a read or an answer.
const DEADLINE_S: u64 = 2_700;

struct Ask<'a> {
    recipient: &'a str,
    slot: Option<String>,
    lane: &'a str,
    tip: &'a str,
    kind: &'a str,
    message: String,
    repo: Option<&'a str>,
    task: Option<&'a str>,
    plan_cases: Option<&'a str>,
    plan_rev: Option<&'a str>,
    plan_part: Option<&'a str>,
    parent: Option<&'a str>,
    deadline: Option<u64>,
    land: Option<(&'a str, &'a str)>, // ticket id, author named by the tip
    auto: bool,     // the bench names the reader
    to_named: bool, // the sender means the recipient it named
}

fn parse<'a>(tasks: &Tasks, args: &'a [String], body: Option<&str>) -> Result<Ask<'a>, Say> {
    let mut opts = BTreeMap::new();
    let mut words = Vec::new();
    let mut rest = args[1..].iter().map(String::as_str);
    while let Some(word) = rest.next() {
        if word == "--" {
            words.extend(rest);
            break;
        }
        let value = match word {
            "--new-work" | "--to-named" => "yes",
            "--kind" | "--ref" | "--deadline-s" | "--repo" | "--task" | "--plan-cases" | "--plan-rev"
            | "--part" | "--supersedes" | "--unit" | "--land-ticket" | "--land-author" => rest
                .next()
                .filter(|v| !v.starts_with("--") && !v.is_empty())
                .ok_or_else(|| refused(2, &format!("{word} needs a value")))?,
            _ if word.starts_with("--") => {
                return Err(refused(
                    2,
                    &format!("{word} is not a flag send takes; words after `--` are the message"),
                ))
            }
            _ => {
                words.push(word);
                continue;
            }
        };
        if opts.insert(word, value).is_some() {
            return Err(refused(2, &format!("{word} repeated")));
        }
    }
    let get = |flag: &str| opts.get(flag).copied();
    let deadline = get("--deadline-s")
        .map(|s| {
            s.parse::<u64>()
                .ok()
                .filter(|v| *v > 0 && s.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| refused(2, "--deadline-s needs a positive number of seconds"))
        })
        .transpose()?;
    let [address, lane, message @ ..] = words.as_slice() else {
        return Err(Say::default().fail(2, USAGE));
    };
    let display = address.trim_start_matches('@');
    let (recipient, suffix) = display.split_once('/').map_or((display, None), |(s, n)| (s, Some(n)));
    if !fleetd_chat::names::is_seat_token(recipient) || matches!(recipient, "." | "..") || lane.trim().is_empty() {
        return Err(refused(1, "send names a recipient and a lane"));
    }
    let slot = match suffix {
        None => None,
        Some("self") => Some(display.to_owned()),
        Some(digits) => {
            let n = digits
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0 && digits.len() <= 4 && digits.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| refused(1, &format!("send: {display} is no slot of {recipient}")))?;
            let budget = tasks.slot_budget(recipient).map_err(|why| refused(1, &why))?;
            if n > budget {
                return Err(refused(
                    1,
                    &format!("send: {recipient} has {budget} lane slots; {display} is none"),
                ));
            }
            Some(format!("{recipient}/{n}"))
        }
    };
    let kind = get("--kind")
        .filter(|k| matches!(*k, "review" | "build"))
        .ok_or_else(|| refused(1, "--kind is build or review"))?;
    let tip = get("--ref")
        .filter(|s| crate::owner::reviewrows::full_tip(s))
        .ok_or_else(|| refused(1, "--ref is the tip's full commit id, so the read names exact bytes"))?;
    let parent = get("--supersedes");
    if parent.is_some() == get("--new-work").is_some() {
        return Err(refused(
            1,
            "name the chain: --new-work for a new chain, or --supersedes ID for the row this carries on",
        ));
    }
    let mut message = message.join(" ");
    if message.is_empty() {
        message = body.unwrap_or_default().to_owned();
    }
    if message.trim().is_empty() {
        return Err(refused(1, "a row carries its ask: a message, or the body on stdin"));
    }
    if let Some(unit) = get("--unit") {
        let valid = unit
            .strip_prefix("task/")
            .and_then(|s| s.split_once(':'))
            .is_some_and(|(id, op)| {
                !id.is_empty()
                    && !id.starts_with('0')
                    && id.bytes().all(|b| b.is_ascii_digit())
                    && op.len() <= 128
                    && op.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && op.bytes().all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(&c))
            });
        if !valid {
            return Err(refused(
                2,
                "--unit takes task/<parent>:<op> with an exact operation key",
            ));
        }
        if args[0] != "send"
            || kind != "build"
            || parent.is_some()
            || get("--task").is_some()
            || deadline.is_some()
            || !get("--repo").is_some_and(|p| Path::new(p).is_absolute() && !p.contains('\0'))
        {
            return Err(refused(2, "--unit requires send --kind build --new-work --repo ABSOLUTE_PATH, without --task, --supersedes or --deadline-s"));
        }
        return Err(refused(1, "unit authority is not bound; nothing recorded"));
    }
    let land = match (get("--land-ticket"), get("--land-author")) {
        (None, None) => None,
        (Some(ticket), Some(author)) if args[0] == "send" && display == "auto" && kind == "review"
            && parent.is_none() && deadline.is_none() && get("--task").is_none()
            && get("--repo").is_some_and(|p| Path::new(p).is_absolute() && p.len() <= 1000)
            && ticket.split('-').count() == 3 && ticket.split('-').all(|s| !s.is_empty()
                && s.bytes().all(|c| c.is_ascii_digit()) && s.parse::<u64>().is_ok()) => Some((ticket, author)),
        _ => return Err(refused(2, "land preflight requires send auto --kind review --new-work --repo PATH --land-ticket ID --land-author SEAT")),
    };
    let auto = args[0] == "send" && display == "auto";
    if auto && land.is_none() && (kind != "review" || parent.is_some()
        || !get("--repo").is_some_and(|p| Path::new(p).is_absolute() && p.len() <= 1000)) {
        return Err(refused(2, "send auto requires --kind review --new-work --repo ABSOLUTE_PATH"));
    }
    let plan_cases = get("--plan-cases");
    if let Some(p) = plan_cases {
        if !Path::new(p).is_absolute() || p.contains('\0') || p.len() > 1000 {
            return Err(refused(2, "--plan-cases must be an absolute path"));
        }
    }
    let plan_rev = get("--plan-rev");
    if let Some(r) = plan_rev {
        if r.trim().is_empty() || r.len() > 200 || r.contains(['\n', '\r', '\0']) {
            return Err(refused(2, "--plan-rev must be a single non-empty line"));
        }
    }
    let plan_part = get("--part");
    if let Some(p) = plan_part {
        if p.trim().is_empty() || p.len() > 128 || p.contains(['\n', '\r', '\0']) {
            return Err(refused(2, "--part must be a single non-empty part name"));
        }
    }
    if parent.is_none() && plan_cases.is_none() && (plan_part.is_some() || plan_rev.is_some()) {
        return Err(refused(2, "--part and --plan-rev require --plan-cases ABSOLUTE_PATH"));
    }
    Ok(Ask {
        auto,
        to_named: get("--to-named").is_some(),
        land,
        recipient,
        slot,
        lane,
        tip,
        kind,
        message,
        repo: get("--repo"),
        task: get("--task"),
        plan_cases,
        plan_rev,
        plan_part,
        parent,
        deadline,
    })
}

#[derive(Serialize)]
struct Dispatch<'a> {
    v: u8,
    event: &'static str,
    seq: u64,
    id: &'a str,
    ts: &'a str,
    recipient: &'a str,
    recipient_display: &'a str,
    lane: &'a str,
    slot: Option<&'a str>,
    tip: &'a str,
    r#ref: &'a str,
    ref_branch: (),
    note: (),
    deadline_s: u64,
    kind: &'a str,
    source: (),
    sender: &'a str,
    repo_id: Option<&'a str>,
    repo_root: Option<&'a str>,
    operation_key: String,
    message_hash: &'a str,
    status: &'static str,
    message_body: &'a str,
    supersedes: Option<&'a str>,
    chain_root: &'a str,
    task: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    land_ticket: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author_family: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer_family: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_cases: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_rev: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_part: Option<&'a str>,
}

fn world(root: &Path, product: &Product, repo: &str) -> Option<String> {
    let name = project_of(root, repo, false)?;
    let (setting, _) = product.lookup(dispatchaudience::AUDIENCE_KEY, Some(&name))?;
    val::to_serde(&setting).as_str().map(str::to_owned)
}

/// A build follows the registered checkout even from a sibling worktree. Audience checks still require
/// the registered path prefix. Neither accepts a different checkout merely because it shares a remote.
fn project_of(root: &Path, repo: &str, build: bool) -> Option<String> {
    use fleetd_infra::routeread::common_gitdir;
    let repo = Path::new(repo);
    if !repo.is_absolute() {
        return None;
    }
    let path = repo.canonicalize().ok()?;
    let mine = common_gitdir(&path)?;
    let registry = fleetd_store::registry_read::Registry::new(
        &root.join("registry.json"),
        &fabhome::for_global(root).join("_global/registry-authored.json"),
    )
    .ok()?;
    let fold = registry.fold().ok()?;
    if build {
        let found = fleetd_infra::routeread::project_record_of_projects(&path, &val::to_serde(&fold.projects), false)?;
        let checkout = Path::new(found.record.get("path")?.as_str()?);
        return (common_gitdir(checkout)? == mine).then_some(found.key);
    }
    let projects = val::as_map(&fold.projects)?;
    let (name, checkout) = projects
        .iter()
        .filter_map(|(name, row)| {
            let dir = Path::new(row.get("path")?.as_str()?).canonicalize().ok()?;
            path.starts_with(&dir).then_some((name, dir))
        })
        .max_by_key(|(_, dir)| dir.components().count())?;
    if mine != common_gitdir(&checkout)? {
        return None;
    }
    Some(name.to_owned())
}

fn audience(t: &Tasks, recipient: &str, product: &Product, repo: Option<&str>) -> Result<(), String> {
    let (setting, _) = product
        .lookup(dispatchaudience::ROUTES_KEY, None)
        .ok_or("dispatch routes unavailable")?;
    let routes: Vec<String> =
        serde_json::from_value(val::to_serde(&setting)).map_err(|_| "invalid dispatch routes")?;
    // A split front keeps the seat register in its state root, not beside fleet settings.
    let domain = t.custody_domain();
    let state = domain.as_ref().map_or(t.root(), |d| d.state_root.as_path());
    let record = fleetd_seats::record::record_read(state, recipient);
    let register = match &record {
        Ok(Some(r)) => SeatRegister::Read(SeatRoute {
            family: r.get("family").and_then(Value::as_str),
            model: r.get("model").and_then(Value::as_str),
            upstream_model: r.get("upstream_model").and_then(Value::as_str),
        }),
        Ok(None) => SeatRegister::Blank,
        Err(_) => SeatRegister::Unread("seat register unavailable"),
    };
    if dispatchaudience::check(recipient, &routes, register, None, None, None).is_ok() {
        return Ok(());
    }
    let project = repo.and_then(|r| world(t.root(), product, r));
    // No advertised-public proof is bound here: an unverified tip stays private.
    dispatchaudience::check(recipient, &routes, register, project.as_deref(), repo, None)
}

// The same chain lock, verified fold and publication-time authority as cancellation. The callback never does chat I/O.
fn publish(
    t: &Tasks,
    call: &Call<'_>,
    bounds: Bounds,
    prepare: impl FnOnce(&Book, &Ledger) -> Result<Vec<u8>, Say>,
) -> Result<Result<(), Say>, Refusal> {
    let path = fabhome::for_global(t.root()).join("_global").join(LEDGER);
    if let Err(e) = fleetd_infra::fs::create_private_dirs(path.parent().expect("dispatch ledger directory")) {
        return Ok(Err(refused(1, &format!("ledger directory unavailable: {e}"))));
    }
    let _lock = match chain::lock_said(
        &path,
        call.deadline.min(Instant::now() + bounds.lock_wait),
        bounds.lock_poll,
        "another writer holds its lock",
    ) {
        Ok(held) => held,
        Err(why) => return Ok(Err(refused(1, &format!("ledger unwritable — row NOT recorded: {why}")))),
    };
    let mut slot = t.dispatches.lock().unwrap_or_else(|e| e.into_inner());
    let book = match Book::refresh(&mut slot, &path, bounds) {
        Ok(b) => b,
        Err(e) => return Ok(Err(refused(1, &e))),
    };
    let bytes = match prepare(book, &book.ledger) {
        Ok(b) => b,
        Err(e) => return Ok(Err(e)),
    };
    match append_authorized(call, &mut book.ledger, &bytes, None)? {
        Ok(()) => {
            book.absorb_tail();
            Ok(Ok(()))
        }
        Err(why) => Ok(Err(refused(1, &why))),
    }
}

#[derive(Serialize)]
struct Superseded<'a> {
    v: u8,
    event: &'static str,
    seq: u64,
    id: &'a str,
    ts: &'a str,
    successor: &'a str,
}

#[derive(Serialize)]
struct Delivered<'a> {
    v: u8,
    event: &'static str,
    seq: u64,
    id: &'a str,
    ts: String,
    delivery_ref: String,
}

fn line(ledger: &Ledger, row: &impl Serialize) -> Result<Vec<u8>, Say> {
    ledger.line(row).map_err(|e| refused(1, &unavailable(e)))
}

/// What a tip's own commit proves of its author.
enum TipAuthor {
    /// The seat the tip's commit stamps in its `Fleet-Seat` trailer.
    Verified(String),
    /// The commit reads and names no seat: why.
    Unproved(String),
    /// The commit does not read here (no repo named, no exact tip, or git cannot resolve it there): why.
    Unread(String),
}

/// The seat a tip's own commit stamps as its author: the `Fleet-Seat` trailer of the tip itself in `repo`.
/// Several trailers read as the land's conflict author does (fleetd-gates conflict.rs author_of): the last.
/// The read is bounded by the call's own deadline, never past it (at most 60 s).
fn tip_author(repo: Option<&str>, tip: &str, deadline: Instant) -> TipAuthor {
    let Some(repo) = repo.filter(|r| !r.is_empty()) else {
        return TipAuthor::Unread("the row names no repo_root to read its tip in".into());
    };
    if !crate::owner::reviewrows::full_tip(tip) {
        return TipAuthor::Unread(format!("{tip:?} is not an exact commit id"));
    }
    let left = deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(60));
    let git = Git { timeout: left };
    let ran = git.call(Path::new(repo), &["log", "-1", "--format=%(trailers:key=Fleet-Seat,valueonly)", tip],
        How { unset: &SELECTION_ENV, ..How::default() });
    if !ran.ok() {
        return TipAuthor::Unread(format!("git cannot resolve the tip {tip} in {repo}"));
    }
    let seat = ran.out.lines().last().map(str::trim).unwrap_or("");
    if !fleetd_chat::names::is_seat_token(seat) {
        return TipAuthor::Unproved(format!(
            "the tip {tip} names no provable author: no Fleet-Seat seat trailer on its commit, so the bench cannot be asked for the author"
        ));
    }
    TipAuthor::Verified(seat.to_owned())
}

/// The seats the tip's unlanded commits stamp (`Fleet-Seat`, merges aside), newest first: none where `repo` has no
/// `origin/main` to read them against. `Err` when the trunk is there and the commits do not read.
fn unlanded_seats(repo: &str, tip: &str, deadline: Instant) -> Result<Vec<String>, String> {
    const TRUNK: &str = "refs/remotes/origin/main";
    let git = Git { timeout: deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(60)) };
    let run = |args: &[&str]| git.call(Path::new(repo), args, How { unset: &SELECTION_ENV, ..How::default() });
    if !run(&["rev-parse", "--verify", "--quiet", TRUNK]).ok() {
        return Ok(Vec::new());
    }
    let ran = run(&["log", "--no-merges", "--format=%(trailers:key=Fleet-Seat,valueonly)", tip, "--not", TRUNK]);
    if !ran.ok() {
        return Err(format!("the tip's author is unknown: git cannot read the unlanded commits of {tip} in {repo}"));
    }
    Ok(ran.out.lines().map(str::trim).filter(|s| fleetd_chat::names::is_seat_token(s)).map(str::to_owned).collect())
}

/// The reader family a pair names for an author family, if any (`land.read.pairs`).
fn preferred_family(product: &Product, author_family: &str) -> Option<String> {
    let pairs: Vec<String> = product.lookup("land.read.pairs", None)
        .and_then(|(v, _)| serde_json::from_value(val::to_serde(&v)).ok()).unwrap_or_default();
    pairs.iter().filter_map(|s| s.split_once('='))
        .find_map(|(from, to)| (from == author_family).then(|| to.to_owned()))
}

/// The seat register's row for a seat, read where the audience check reads it.
fn seat_record(t: &Tasks, seat: &str) -> Option<serde_json::Map<String, Value>> {
    let domain = t.custody_domain();
    let state = domain.as_ref().map_or(t.root(), |d| d.state_root.as_path());
    fleetd_seats::record::record_read(state, seat).ok().flatten()
}

/// The seat's `--cwd` writes `worktree`. Its independently set `directory` is not proof of a checkout.
fn same_repo(record: &Map<String, Value>, repo: &Path) -> bool {
    let Some(dir) = record.get("worktree").and_then(Value::as_str) else {
        return false;
    };
    let cwd = Path::new(dir);
    if !cwd.is_absolute() {
        return false;
    }
    let (Some(mine), Some(theirs)) = (
        fleetd_infra::routeread::common_gitdir(cwd),
        fleetd_infra::routeread::common_gitdir(repo),
    ) else {
        return false;
    };
    mine == theirs
}
/// Unknown projects pass with a notice.
fn serves_project(t: &Tasks, sender: &str, recipient: &str, repo: Option<&str>, settings: &Settings) -> Option<Result<(), String>> {
    let repo_path = Path::new(repo?);
    let repo_project = project_of(t.root(), repo?, true)?;
    let record = seat_record(t, recipient)?;
    let home = record.get("project")?.as_str()?.trim();
    if home.is_empty() {
        return None;
    }
    if same_repo(&record, repo_path) {
        return Some(Ok(()));
    }
    let row = json!({"project": repo_project});
    let seat = json!({"name": recipient, "project": home});
    if crate::actuator::serves_of(&seat, &row, &settings.custody_any_project_seats)
        || seat_record(t, sender).is_some_and(|r| r.get("project").and_then(Value::as_str) == Some(home))
    {
        return Some(Ok(()));
    }
    let next = seat_with_room(t, &repo_project, repo_path).map_or_else(
        || "nobody has room now".to_owned(),
        |seat| format!("send it to {seat} of {repo_project}, who has room"),
    );
    Some(Err(format!("{recipient} is a seat of {home}, not of the repository's project {repo_project}; {next}")))
}

/// A fresh slots memo's `free` already excludes running helpers.
fn seat_with_room(t: &Tasks, project: &str, repo: &Path) -> Option<String> {
    let domain = t.custody_domain();
    let state = domain.as_ref().map_or(t.root(), |d| d.state_root.as_path());
    let memo_s = settings_doc(t.root())
        .get("stopguard.slots_memo_s")
        .and_then(Value::as_f64)
        .unwrap_or(300.0);
    let now = crate::clock::now();
    let listing = std::fs::read_dir(state.join("seats")).ok()?;
    for entry in listing.flatten() {
        let seat = entry.file_name().to_string_lossy().to_string();
        let Some(seat) = seat.strip_suffix(".json") else { continue };
        let Some(record) = seat_record(t, seat) else { continue };
        if record.get("project").and_then(Value::as_str) != Some(project) && !same_repo(&record, repo) {
            continue;
        }
        let (memo, _why, _state) = crate::custodyserve::slots_memo(t.root(), seat, now, memo_s);
        if memo.as_ref().and_then(|m| m["free"].as_i64()).unwrap_or(0) > 0 {
            return Some(seat.to_owned());
        }
    }
    None
}

/// The state root's `settings.json` as a document: an absent file is the empty document, a file that does not read is
/// the empty document (the door's question, never the settings' fault).
fn settings_doc(root: &Path) -> Map<String, Value> {
    fleetd_infra::fs::read_no_follow(&root.join("settings.json"), 16 << 20, false)
        .ok()
        .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// The authored lead of a seat's project, as the seat register and the project's team name it.
fn project_lead(t: &Tasks, seat: &str) -> Option<String> {
    seat_record(t, seat)
        .and_then(|r| r.get("project").and_then(Value::as_str).map(str::to_owned))
        .and_then(|project| fleetd_seats::duty::project_lead(t.root(), &project).ok().flatten())
}

/// A review ask names its project's authored lead, who is busy leading: it goes to the paired family's reader instead.
fn redirects(t: &Tasks, sender: &str, recipient: &str) -> bool {
    project_lead(t, sender).is_some_and(|lead| lead == recipient)
}

/// Whether the named lead already is the reader the pairs choose; a lead of unknown family stays the reader.
fn lead_is_reader(t: &Tasks, lead: &str, author_family: &str, preferred: Option<&str>) -> bool {
    let Some(family) = seat_record(t, lead).and_then(|r| fleetd_seats::seatwords::registered_family(lead, &r).map(str::to_owned))
    else { return true };
    match preferred {
        Some(p) => family == p,
        None => family != author_family,
    }
}

/// The mode that rations each of `seats` as duty 10's board reads it, or nothing where the ask is a READ FIRST.
fn rations(t: &Tasks, routine: bool, bench: &fleetd_chat::meld::review::LandBench, named: &str) -> Rations {
    if !routine {
        return Rations::new();
    }
    let names: Vec<String> = bench.readers.iter().map(|r| r.0.clone()).chain((!named.is_empty()).then(|| named.to_owned())).collect();
    t.seat_rations(&names)
}

/// The one reader pick: a free reader of the paired family first, never the author's family, the sender's project lead only when no other eligible reader exists, ties by tip.
#[allow(clippy::too_many_arguments)]
fn pick_reader<'b>(t: &Tasks, call: &Call<'_>, product: &Product, a: &mut Ask<'b>,
                   bench: &'b fleetd_chat::meld::review::LandBench, preferred: Option<String>,
                   lead: Option<&str>, skip: &[&str], rations: &Rations, passed: &mut Passed) -> Option<(&'b str, &'b str)> {
    let mut readers: Vec<_> = bench.readers.iter().collect();
    readers.sort_by_cached_key(|(name, family, busy)| (*busy, Some(family) != preferred.as_ref(),
        Some(name.as_str()) == lead, sha256_hex(format!("{}:{name}", a.tip).as_bytes())));
    for (name, family, _) in readers {
        if skip.contains(&name.as_str()) || family == &bench.author_family
            || call.roster.known(name) != Some(true) { continue; }
        if audience(t, name, product, a.repo).is_ok() && !passed.over(rations, name) {
            a.recipient = name;
            return Some((bench.author_family.as_str(), family.as_str()));
        }
    }
    None
}

pub(in crate::owner) fn run(
    t: &Tasks,
    call: &Call<'_>,
    args: &[String],
    body: Option<&str>,
) -> Result<Say, Refusal> {
    let Some(sender) = call.seat() else {
        return Err(Refusal::with("AUTH_DENIED", "a dispatch needs an enrolled seat"));
    };
    send_as(t, call, sender, args, body, &mut None)
}

impl Tasks {
    /// The review reroute's superseding send (fleetd-chat reach.rs `sweep`, bound by the front's beacon pass): the
    /// open review row `row` (an id or its prefix, as an [ACT] ask names it) addressed to `stalled` is carried on to
    /// `reviewer` for the same lane and tip, exactly as `fab dispatch send REVIEWER LANE --ref TIP --kind review
    /// --supersedes ROW --to-named`, with the row's own sender kept as the sender. The new row is then the replacement's,
    /// so its `fab dispatch verdict NEW TIP` passes the recipient gate (verdict.rs `prepare`, reviewrows.rs
    /// `check_land_read`), which stays exactly as it is; the old row is marked superseded by it. `call` is the resident's
    /// machine caller (the administrator key), which must hold events.append. A row already superseded to `reviewer`
    /// answers that successor, so a retry never writes twice; any other state is refused with why.
    pub fn reroute_review(&self, call: &Call<'_>, row: &str, stalled: &str, reviewer: &str, why: &str) -> Result<String, String> {
        let parent = super::lookup(self, row)?;
        let id = text(&parent, "id");
        let successor = text(&parent, "superseded_by");
        if !successor.is_empty() {
            let next = super::lookup(self, successor)?;
            return if fleetd_chat::names::recipient_matches(reviewer, text(&next, "recipient")) {
                Ok(successor.to_owned())
            } else {
                Err(format!("row {} is already superseded by {} to {}", short(id), short(successor), text(&next, "recipient")))
            };
        }
        if parent["kind"] != "review" || parent["status"] != "open" {
            return Err(format!("row {} is a {} row, {}: only an open review row is carried on", short(id),
                text(&parent, "kind"), text(&parent, "status")));
        }
        if !fleetd_chat::names::recipient_matches(stalled, text(&parent, "recipient")) {
            return Err(format!("row {} is addressed to {}, not {stalled}", short(id), text(&parent, "recipient")));
        }
        let sender = text(&parent, "sender");
        if sender.is_empty() {
            return Err(format!("row {} names no sender", short(id)));
        }
        let authors = self.review_authors(id)
            .map_err(|why| format!("the reroute of row {} is held and the row stays with {stalled}: {why}", short(id)))?;
        if let Some(author) = authors.into_iter().find(|a| fleetd_chat::names::recipient_matches(reviewer, a)) {
            return Err(format!("{reviewer} authored row {} ({author}); a review needs a non-author reader", short(id)));
        }
        let args = ["send", reviewer, text(&parent, "lane"), "--kind", "review", "--ref", text(&parent, "tip"), "--supersedes", id, "--to-named"]
            .map(String::from);
        // The new row's words are the reroute's own: a READ FIRST stays one on it, so a later carry reads it as one.
        let why = if parent["read_first"] == true { format!("READ FIRST: {why}") } else { why.to_owned() };
        let mut recorded = None;
        let said = send_as(self, call, sender, &args, Some(&why), &mut recorded)
            .map_err(|r| format!("{}{}", r.reason, r.detail.map(|d| format!(" ({d})")).unwrap_or_default()))?;
        recorded.ok_or_else(|| {
            let words = if said.stderr().trim().is_empty() { said.stdout() } else { said.stderr() };
            format!("nothing recorded: {}", words.trim())
        })
    }
}

impl Tasks {
    pub fn review_authors(&self, row: &str) -> Result<Vec<String>, String> {
        let found = super::lookup(self, row)?;
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let seat = match tip_author(found["repo_root"].as_str(), text(&found, "tip"), deadline) {
            TipAuthor::Verified(seat) => seat,
            TipAuthor::Unproved(why) | TipAuthor::Unread(why) => return Err(format!("the tip's author is unknown: {why}")),
        };
        let mut out: Vec<String> = Vec::new();
        let sender = Some(text(&found, "sender")).filter(|s| !s.is_empty()).map(str::to_owned);
        for name in sender.into_iter().chain([seat]).chain(unlanded_seats(text(&found, "repo_root"), text(&found, "tip"), deadline)?) {
            if !out.iter().any(|a| fleetd_chat::names::recipient_matches(a, &name)) {
                out.push(name);
            }
        }
        Ok(out)
    }
}

impl Tasks {
    /// Where review dispatch row `row` (an id or its prefix) stands for the review reroute (fleetd-chat reach.rs, through `Seams::review_standing`).
    pub fn review_standing(&self, row: &str, busy_s: f64, now: f64) -> Result<fleetd_chat::deafwake::ReviewStanding, String> {
        self.with_dispatch_book(|book, _| standing_book(book, row, busy_s, now))?
    }
}

/// [`Tasks::review_standing`] over the bounded dispatch book.
fn standing_book(book: &Book, row: &str, busy_s: f64, now: f64) -> Result<fleetd_chat::deafwake::ReviewStanding, String> {
    use fleetd_infra::time::strict_ts_epoch;
    let ask = book.resolve_owned(row)?;
    let id = text(&ask, "id");
    let root = Some(text(&ask, "chain_root")).filter(|r| !r.is_empty()).unwrap_or(id);
    let (lane, tip, reader) = (text(&ask, "lane"), text(&ask, "tip"), text(&ask, "recipient"));
    let sent = strict_ts_epoch(text(&ask, "ts"));
    let in_chain = |r: &Value| Some(text(r, "chain_root")).filter(|c| !c.is_empty()).unwrap_or(text(r, "id")) == root;
    let same_tip = |r: &Value| {
        tip.is_empty() || (r["tip"] == tip && (text(r, "reviewed_tip").is_empty() || r["reviewed_tip"] == tip))
    };
    let root_hash = fnv1a_64(root);
    let tip_sha1 = parse_sha1_hex(tip);
    let tip_non_sha1 = !tip.is_empty() && tip_sha1.is_none();
    let cold_kin = book.rehydrate_matching(|e| {
        e.chain_root_hash == root_hash
            || (e.is_review
                && !lane.is_empty()
                && !tip.is_empty()
                && (e.tip_sha1 == tip_sha1 && tip_sha1.is_some() || (tip_non_sha1 && e.tip_non_sha1)))
    })?;
    let mut kin: Vec<&Value> = book
        .rows
        .values()
        .chain(cold_kin.iter())
        .filter(|r| {
            in_chain(r) || (r["kind"] == "review" && !lane.is_empty() && !tip.is_empty() && r["lane"] == lane && r["tip"] == tip)
        })
        .collect();
    kin.sort_unstable_by(|a, b| {
        match (strict_ts_epoch(text(a, "ts")), strict_ts_epoch(text(b, "ts"))) {
            (Some(ta), Some(tb)) => ta.total_cmp(&tb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| text(a, "id").cmp(text(b, "id")))
    });
    let verdict = kin.iter().find(|r| {
        r["status"] == "verdict"
            && !truthy(&r["retracted"])
            && !truthy(&r["cancelled_after_read"])
            && same_tip(r)
    }).map(|r| {
        format!("row {} holds VERDICT {} by {}", short(text(r, "id")),
            Some(text(r, "polarity")).filter(|p| !p.is_empty()).unwrap_or("?"), text(r, "recipient"))
    });
    let readers: Vec<&str> = std::iter::once(reader)
        .chain(kin.iter().filter(|r| in_chain(r) && same_tip(r)).map(|r| text(r, "recipient")))
        .filter(|r| !r.is_empty())
        .collect();
    // Clock busy_s from each reader's earliest delivered open ask of this tip (including inside this chain) so later
    // duplicate asks or carried chains never reset or extend the window past the reader's first ask.
    let busy = if busy_s > 0.0 && !tip.is_empty() {
        kin.iter().find_map(|r| {
            let other_reader = text(r, "recipient");
            let earlier_other = !in_chain(r)
                && r["kind"] == "review"
                && r["status"] == "open"
                && truthy(&r["delivery_ref"])
                && r["tip"] == tip
                && readers.iter().any(|who| fleetd_chat::names::recipient_matches(who, other_reader))
                && strict_ts_epoch(text(r, "ts")).is_some_and(|at| sent.is_some_and(|s| at < s));
            if !earlier_other {
                return None;
            }
            let first = kin.iter()
                .filter(|k| {
                    k["kind"] == "review"
                        && k["status"] == "open"
                        && truthy(&k["delivery_ref"])
                        && k["tip"] == tip
                        && fleetd_chat::names::recipient_matches(other_reader, text(k, "recipient"))
                })
                .filter_map(|k| strict_ts_epoch(text(k, "ts")).map(|at| (at, k)))
                .min_by(|(a, _), (b, _)| a.total_cmp(b))?;
            (now - first.0 < busy_s).then(|| {
                format!("{} holds the review of tip {} on row {}, delivered since {}", other_reader, short(tip), short(text(r, "id")), text(first.1, "ts"))
            })
        })
    } else {
        None
    };
    let settled = if !text(&ask, "superseded_by").is_empty() {
        let next = book.get_owned(text(&ask, "superseded_by"))?;
        Some(format!("row {} was carried on to {} as row {}", short(id), next.as_ref().map_or("?", |r| text(r, "recipient")), short(text(&ask, "superseded_by"))))
    } else {
        (!matches!(text(&ask, "status"), "open" | "held")).then(|| {
            format!("row {} is {} ({})", short(id), text(&ask, "status"), Some(text(&ask, "close_reason")).filter(|w| !w.is_empty()).unwrap_or("no reason given"))
        })
    };
    // The repository under review (the reroute picks inside it): the git common directory of the row's repo_root, so
    // every checkout and worktree of one repository reads as one; a root that does not resolve reads as none.
    let repo = Some(text(&ask, "repo_root")).filter(|r| !r.trim().is_empty())
        .and_then(|r| fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(r.trim())))
        .map(|(_, common)| common.display().to_string());
    Ok(fleetd_chat::deafwake::ReviewStanding { verdict, busy, settled, read_first: ask["read_first"] == true, repo })
}

/// One send whose row names `sender` as its asker: the caller's own seat for `fab dispatch send`, the row's sender for
/// the review reroute's superseding send. `recorded` gets the new row's id once the row is published.
fn send_as(
    t: &Tasks,
    call: &Call<'_>,
    sender: &str,
    args: &[String],
    body: Option<&str>,
    recorded: &mut Option<String>,
) -> Result<Say, Refusal> {
    let Some(caller) = call.caller else {
        return Err(Refusal::with("AUTH_DENIED", "a dispatch needs an enrolled seat"));
    };
    call.roster.authorize(caller, "events.append")?;
    let mut a = match parse(t, args, body) {
        Ok(a) => a,
        Err(reply) => return Ok(reply),
    };
    let product = Product::fab(&fabhome::for_global(t.root()), Some(t.root()), Catalog::shipped_fab());
    let mut bench = None;
    let mut families = None;
    let mut moved = None;
    let mut passed = Passed::default();
    let mut stays = None;
    let lead_ask = a.land.is_none() && !a.auto && a.kind == "review" && !a.to_named && a.slot.is_none()
        && redirects(t, sender, a.recipient);
    if a.land.is_some() || a.auto || lead_ask {
        // A land or auto ask must find a reader; a redirect falls back to the lead it was given.
        let must = !lead_ask;
        if must && (call.caller_text("project_id").is_none_or(|p| p.trim().is_empty())
            || a.land.is_some_and(|(_, author)| sender != author)) {
            return Ok(refused(1, "land author or signed project UNKNOWN"));
        }
        let bench_author = if a.land.is_none() {
            match tip_author(a.repo, a.tip, call.deadline) {
                TipAuthor::Verified(seat) => seat,
                TipAuthor::Unproved(why) if a.auto => return Ok(refused(1, &why)),
                TipAuthor::Unproved(_) | TipAuthor::Unread(_) => sender.to_owned(),
            }
        } else {
            sender.to_owned()
        };
        // Never hold the dispatch lock over the seat census or an audience check.
        let got = match &t.land_bench {
            Some(read) => t.with_review_rows(|_, held| held).and_then(|held| read(&bench_author, a.tip, &held)),
            None => Err("review bench unavailable".to_owned()),
        };
        match got {
            Ok(b) => {
                let b = &*bench.insert(b);
                let preferred = preferred_family(&product, &b.author_family);
                // The land's own ask and any other routine read keep off a family the board rations (SIP); a READ FIRST does not.
                let was = a.recipient;
                let rations = rations(t, !read_first(&a.message), b, if must { "" } else { was });
                let lead_rationed = !must && passed.over(&rations, was);
                if must || lead_rationed || !lead_is_reader(t, was, &b.author_family, preferred.as_deref()) {
                    let lead = project_lead(t, sender);
                    families = pick_reader(t, call, &product, &mut a, b, preferred, lead.as_deref(),
                        &[sender, if must { "" } else { was }], &rations, &mut passed);
                    if !must && families.is_some() { moved = Some(was); }
                    if lead_rationed && families.is_none() {
                        stays = passed.skipped.get(was).map(|mode| format!("{was} is in {mode} and no other reader is free: the ask stays with it only because you named it"));
                    }
                }
            }
            Err(why) if must => return Ok(refused(1, &why)),
            Err(_) => {}
        }
        if must && families.is_none() {
            let said = passed.said();
            let Some((ticket, _)) = a.land else {
                return Ok(refused(1, &match said {
                    Some(said) => format!("no eligible cross-family reader: {said}; a READ FIRST may still go to a rationed seat, and you may name one yourself"),
                    None => "no eligible cross-family reader".to_owned(),
                }));
            };
            // A land never waits for a read, so a ticket with no reader is an answer, not a fault.
            let mut none = format!("ticket {ticket}: no reader free: no seat of another family in this project takes a review of {} now", short(a.tip));
            if let Some(said) = said {
                none += &format!(" ({said}; a READ FIRST may still go to a rationed seat, and you may name one yourself)");
                // The land's ask is sent from its own script, whose answer only its log keeps: the author is told in chat.
                let _ = t.chat.dispatch_notice(sender, &format!("[dispatch] {} {none}", a.lane), &format!("no-reader/{ticket}"));
            }
            return Ok(say_line(&format!("{none}; nothing sent, and the land does not wait for one")));
        }
    }
    /// Preflight/land review dispatch deadline in seconds; formerly `land.read.deadline_s`.
    const LAND_READ_DEADLINE_S: u64 = 86_400;
    let Some(deadline) = a
        .deadline
        .or_else(|| match (a.land.is_some(), a.kind) {
            (true, _) => Some(LAND_READ_DEADLINE_S),
            (_, "build") => Some(BUILD_DEADLINE_S),
            _ => Some(DEADLINE_S),
        })
        .filter(|n| *n > 0)
    else {
        return Ok(refused(1, "dispatch deadline unavailable"));
    };
    let settings = Settings::load(t.root()).map_err(|why| Refusal::with("owner_unavailable", why))?;
    let bounds = settings.ledger;
    let prior = match a.parent.map(|p| super::lookup(t, p)).transpose() {
        Ok(p) => p,
        Err(why) => return Ok(refused(1, &why)),
    };
    let parent = prior.as_ref();
    for (key, supplied) in [
        ("repo_root", a.repo),
        ("task", a.task),
        ("plan_cases", a.plan_cases),
        ("plan_rev", a.plan_rev),
        ("plan_part", a.plan_part),
    ] {
        if let (Some(p), Some(v)) = (parent, supplied) {
            if p[key] != v {
                return Ok(refused(1, &format!("a continuation keeps its chain's {key}")));
            }
        }
    }
    let repo = parent.map_or(a.repo, |p| p["repo_root"].as_str());
    let repo_id = parent.map_or(a.repo, |p| p["repo_id"].as_str());
    let task = parent.map_or(a.task, |p| p["task"].as_str());
    let plan_cases = parent.map_or(a.plan_cases, |p| p["plan_cases"].as_str().or(a.plan_cases));
    let plan_rev = parent.map_or(a.plan_rev, |p| p["plan_rev"].as_str().or(a.plan_rev));
    let plan_part = parent.map_or(a.plan_part, |p| p["plan_part"].as_str().or(a.plan_part));
    if let Some(cases_file) = plan_cases {
        let cases_path = Path::new(cases_file);
        let summary = match fleetd_chat::meld::cases::owner_list(cases_path) {
            Ok(s) => s,
            Err(why) => return Ok(refused(2, &format!("--plan-cases unreadable or invalid: {why}"))),
        };
        if let Err(why) = fleetd_chat::meld::cases::check_not_superseded(cases_path, &summary) {
            return Ok(refused(2, &format!("--plan-cases superseded: {why}")));
        }
        if let Some(part) = plan_part {
            if let Err(why) = summary.open_for_part(part) {
                return Ok(refused(2, &format!("--part invalid: {why}")));
            }
        }
        if let Some(rev) = plan_rev {
            if let Err(why) = summary.check_revision(rev) {
                return Ok(refused(2, &format!("--plan-rev mismatch: {why}")));
            }
        }
    }
    if let Err(why) = audience(t, a.recipient, &product, repo) {
        return Ok(refused(1, &why));
    }
    let project_unknown = if a.kind == "build" {
        match serves_project(t, sender, a.recipient, repo, &settings) {
            Some(Err(why)) => return Ok(refused(1, &why)),
            Some(Ok(())) => false,
            None => true,
        }
    } else {
        false
    };
    // A ticket has one stable row even if retargeting later clears its review
    // provenance. Keep the ordinary dispatch id width and indexed lookup.
    let id = match (a.land, repo_id) {
        (Some((ticket, _)), Some(root)) => sha256_hex(format!("land-read:{ticket}:{root}").as_bytes())[..32].to_owned(),
        _ => hex_encode(&random_bytes::<16>().map_err(|e| Refusal::with("owner_unavailable", e.to_string()))?),
    };
    let hash = &sha256_hex(a.message.as_bytes())[..32];
    let parent_id = parent.map(|p| text(p, "id"));
    let chain_root = parent
        .and_then(|p| p["chain_root"].as_str())
        .filter(|s| !s.is_empty())
        .or(parent_id)
        .unwrap_or(&id);
    let result = publish(t, call, bounds, |book, ledger| {
        if let Some(prefix) = a.parent {
            if book.resolve_owned(prefix).ok().as_ref() != parent {
                return Err(refused(1, "dispatch parent changed; nothing recorded"));
            }
        }
        // A delivery acknowledgement can race a second send, and the first reader may
        // already have answered. Neither is permission to redispatch the same ticket.
        if let Some((ticket, _)) = a.land {
            if let Some(row) = book.get_owned(&id).map_err(|e| refused(1, &e))? {
                if row["sender"] != sender || row["tip"] != a.tip || row["land_ticket"] != ticket || row["repo_id"].as_str() != repo_id {
                    return Err(refused(1, "land ticket already bound to another dispatch"));
                }
                return Err(say_line(&format!("land ticket {ticket} already recorded as dispatch {}", text(&row, "id"))));
            }
            // One read per exact tip: a queue retry mints a new ticket for the same commit, and its reader's
            // attention is spent once. Reuse the standing ask, open or answered (standing_land_read); any other
            // ask is asked anew. A new tip has no such row and asks anew.
            let tip_sha1 = parse_sha1_hex(a.tip);
            let tip_non_sha1 = !a.tip.is_empty() && tip_sha1.is_none();
            let cold_tip = book
                .rehydrate_matching(|e| {
                    e.is_review && ((tip_sha1.is_some() && e.tip_sha1 == tip_sha1) || (tip_non_sha1 && e.tip_non_sha1))
                })
                .map_err(|e| refused(1, &e))?;
            if let Some(row) = book.rows.values().chain(cold_tip.iter()).find(|r| standing_land_read(r, sender, a.tip, repo_id)) {
                return Err(say_line(&format!("land ticket {ticket} reuses the read already asked of {} at {} (row {}, {})",
                    text(row, "recipient"), short(a.tip), short(text(row, "id")), text(row, "status"))));
            }
        } else if let Some(existing) = book.rows.values().find(|r| {
            r["land_ticket"].is_null() && r["status"] == "open"
                && !truthy(&r["superseded_by"])
                && truthy(&r["delivery_ref"])
                && !text(r, "operation_key").starts_with("unit:")
                && r["message_hash"] == hash
                && r["sender"] == sender
                && r["recipient"] == a.recipient
                && r["lane"] == a.lane
                && r["tip"] == a.tip
                && r["kind"] == a.kind
                && r["repo_id"].as_str() == repo_id
                && r["task"].as_str() == task
                && r["plan_cases"].as_str() == plan_cases
                && r["plan_rev"].as_str() == plan_rev
                && r["plan_part"].as_str() == plan_part
                && r["supersedes"].as_str() == parent_id
        }) {
            return Err(say_line(&crate::verbs::said(
                &format!("fab dispatch send {}", a.lane),
                &format!(
                    "asked of {} at {} (row {}, open)",
                    a.recipient,
                    short(a.tip),
                    text(existing, "id")
                ),
            )));
        }
        let ts = now_ts();
        let row = Dispatch {
            v: 3,
            event: "dispatch",
            seq: 0,
            id: &id,
            ts: &ts,
            recipient: a.recipient,
            recipient_display: a.slot.as_deref().unwrap_or(a.recipient),
            lane: a.lane,
            slot: a.slot.as_deref(),
            tip: a.tip,
            r#ref: a.tip,
            ref_branch: (),
            note: (),
            deadline_s: deadline,
            kind: a.kind,
            source: (),
            sender,
            repo_id,
            repo_root: repo,
            operation_key: format!("send:{id}"),
            message_hash: hash,
            status: "open",
            message_body: &a.message,
            supersedes: parent_id,
            chain_root,
            task,
            land_ticket: a.land.map(|(ticket, _)| ticket),
            author_family: families.map(|pair| pair.0),
            reviewer_family: families.map(|pair| pair.1),
            plan_cases,
            plan_rev,
            plan_part,
        };
        let mut bytes = line(ledger, &row)?;
        if let Some(parent) = parent {
            let seq = parent["seq"]
                .as_u64()
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| refused(1, "invalid parent sequence"))?;
            bytes.extend(line(
                ledger,
                &Superseded {
                    v: 3,
                    event: "superseded",
                    seq,
                    id: text(parent, "id"),
                    ts: &ts,
                    successor: &id,
                },
            )?);
        }
        Ok(bytes)
    })?;
    if let Err(say) = result {
        return Ok(say);
    }
    *recorded = Some(id.clone());
    let room = fleetd_chat::meld::standing::room_for(sender, a.recipient);
    let note = format!(
        "[ACT] @{} {sender} asks a {} of {} at {} (row {}): {}",
        a.recipient,
        a.kind,
        a.lane,
        short(a.tip),
        short(&id),
        a.message.trim()
    );
    let mut say = say_line(&format!(
        "dispatch {id} -> {} lane {} (tip {}); asked in {room}",
        a.recipient,
        a.lane,
        short(a.tip)
    ));
    if project_unknown {
        say.out("build project unknown: could not match the repository and recipient to registered projects; sent without a project check");
    }
    if let Some(said) = stays.or_else(|| passed.said()) {
        say.out(&said);
    }
    if let Some(lead) = moved {
        say.out(&format!("the lead is not the default reader; sent to {} (land.read.pairs); --to-named keeps {lead}", a.recipient));
    }
    match t.chat.dispatch_ask(&room, a.kind, &note, &format!("send:{id}")) {
        Ok(receipt) if !receipt.is_empty() => {
            let ack = publish(t, call, bounds, |_, ledger| {
                line(
                    ledger,
                    &Delivered {
                        v: 3,
                        event: "delivered",
                        seq: 1,
                        id: &id,
                        ts: now_ts(),
                        delivery_ref: receipt,
                    },
                )
            });
            if !matches!(ack, Ok(Ok(()))) {
                say.err("fab dispatch send: row recorded, delivery acknowledgement UNKNOWN");
            }
        }
        _ => say.err(&format!(
            "fab dispatch send: row recorded, but the ask did not reach {room}; ask there by hand"
        )),
    }
    Ok(say)
}


/// A land ask of `sender`'s exact `tip` in `repo_id` that a retry ticket reuses instead of asking anew: an open or held ask, or
/// a read the land meter counts (fleetd-gates meter/reviews.rs `Read::observe`, same standing rules). A withdrawn,
/// stranded, abandoned or retired close, a superseded, cancelled or retracted row, a read of another tip or one recorded
/// by anyone but the recipient is a dead ask, and the retry asks anew. One row the meter leaves out still stands here: a
/// superseded row its own reader answered after all, since that verdict closed the row that carried it on.
fn standing_land_read(r: &Value, sender: &str, tip: &str, repo_id: Option<&str>) -> bool {
    let answered = matches!(text(r, "status"), "verdict" | "closed");
    truthy(&r["land_ticket"]) && r["kind"] == "review"
        && !sender.is_empty() && r["sender"] == sender
        && r["tip"] == tip
        && r["repo_id"].as_str() == repo_id
        && Path::new(text(r, "repo_root")).is_absolute()
        && (answered || matches!(text(r, "status"), "open" | "held"))
        && !matches!(text(r, "close_reason"), "withdrawn" | "stranded" | "abandon" | "retire")
        && (answered || !truthy(&r["superseded_by"]))
        && !truthy(&r["retracted"])
        && r["cancelled_after_read"] != true
        && (!answered || (r["reviewed_tip"].as_str().is_none_or(|t| t.is_empty() || t == tip)
            && truthy(&r["verdict_sender"]) && r["verdict_sender"] == r["recipient"]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owner::reviewrows::Rows;
    use fleetd_chat::meld::review::LandBench;
    use fleetd_infra::duty::Roster;
    use serde_json::json;
    use std::{fs, sync::Arc, time::Duration};

    fn standing(rows: &Rows, row: &str, busy_s: f64, now: f64) -> Result<fleetd_chat::deafwake::ReviewStanding, String> {
        standing_book(&Book::from_rows_for_test(rows.clone()), row, busy_s, now)
    }

    struct Enrolled;
    impl Roster for Enrolled {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn with_authorized(&self, _: &Value, cap: &str, publish: &mut dyn FnMut()) -> Result<(), Refusal> {
            assert_eq!(cap, "events.append");
            publish();
            Ok(())
        }
    }

    #[test]
    fn a_land_ask_is_one_row_per_exact_tip_and_a_retry_ticket_reuses_it() {
        let root = std::env::temp_dir().join(format!("read-ticket-{}", crate::owner::new_id().unwrap()));
        fs::create_dir_all(root.join("seats")).unwrap();
        for (name, family) in [("seat-a", "one"), ("seat-b", "two")] {
            fs::write(root.join(format!("seats/{name}.json")), json!({"family":family,"model":"fixture"}).to_string()).unwrap();
        }
        let tasks = Tasks::open(&root).with_land_bench(Arc::new(|_, tip, _| Ok(LandBench {
            author_family: "one".into(),
            readers: if tip.starts_with('b') { vec![] } else { vec![("seat-b".into(), "two".into(), false)] },
        })));
        let caller = json!({"name":"seat-a","seat_id":"a","project_id":"p"});
        let request = json!({});
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let send = |ticket: &str, author: &str, tip: &str| {
            let args = ["send", "auto", "lane/a", "read", "--kind", "review", "--new-work", "--ref", tip,
                "--repo", "/repo", "--land-ticket", ticket, "--land-author", author].map(String::from);
            run(&tasks, &call, &args, None).unwrap()
        };
        let tip = "a".repeat(40);
        assert_ne!(send("1-2-3", "seat-b", &tip).code, 0);
        let none = send("1-2-3", "seat-a", &"b".repeat(40));
        assert!(none.code == 0 && none.stdout().contains("no reader free"), "{}", none.stderr());
        // A queue retry mints a new ticket for the same commit (scripts/land land_read_ask): the reader's attention is
        // spent once per tip, so the retry names the row already asked, open or answered, and records nothing.
        for ticket in ["1-2-3", "1-2-3", "4-5-6"] {
            let result = send(ticket, "seat-a", &tip);
            assert_eq!(result.code, 0, "{}", result.stderr());
        }
        let first = Tasks::open(&root).with_dispatch_rows(Clone::clone).unwrap();
        assert_eq!(first.len(), 1, "a retry ticket of the same tip opened another review row: {first:?}");
        let id = first.keys().next().unwrap().clone();
        let retry = send("7-7-7", "seat-a", &tip);
        assert_eq!(retry.code, 0, "{}", retry.stderr());
        assert!(retry.stdout().contains(&id[..12]), "the retry names the row it reuses: {}", retry.stdout());
        assert_ne!(send("1-2-3", "seat-a", &"c".repeat(40)).code, 0);
        // A new tip still asks anew, under its own ticket.
        let next = "d".repeat(40);
        assert_eq!(send("4-5-6", "seat-a", &next).code, 0);
        let rows = Tasks::open(&root).with_dispatch_rows(Clone::clone).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[&id]["land_ticket"], "1-2-3");
        let mut tips: Vec<_> = rows.values().map(|r| text(r, "tip").to_owned()).collect();
        tips.sort();
        assert_eq!(tips, [tip.clone(), next.clone()]);
        for r in rows.values() {
            assert_eq!(r["recipient"], "seat-b");
            assert_eq!(r["author_family"], "one");
            assert_eq!(r["reviewer_family"], "two");
        }
        fs::remove_dir_all(root).unwrap();
    }

    // A retry reuses only an ask the land meter would count (fleetd-gates meter/reviews.rs Read::observe): a withdrawn,
    // stranded, abandoned or retired close, a superseded or cancelled row, a read of another tip or one recorded by
    // anyone but the recipient is a dead ask, and the retry asks anew.
    #[test]
    fn a_retry_reuses_only_a_standing_land_read() {
        let tip = "a".repeat(40);
        let base = json!({"kind":"review", "land_ticket":"1-2-3", "sender":"seat-a", "recipient":"seat-b", "tip":tip,
            "repo_id":"/repo", "repo_root":"/repo", "status":"open"});
        let with = |pairs: &[(&str, Value)]| {
            let mut r = base.clone();
            for (k, v) in pairs { r[*k] = v.clone(); }
            r
        };
        let answered = [("status", json!("verdict")), ("polarity", json!("fix")), ("reviewed_tip", json!(tip)),
            ("verdict_sender", json!("seat-b"))];
        let reuse = |r: &Value| standing_land_read(r, "seat-a", &tip, Some("/repo"));
        assert!(reuse(&base), "an open ask stands");
        assert!(reuse(&with(&answered)), "a recipient's read of the exact tip stands");
        assert!(reuse(&with(&[("status", json!("closed")), ("close_reason", json!("landed")), ("polarity", json!("concur")),
            ("reviewed_tip", json!(tip)), ("verdict_sender", json!("seat-b"))])), "a read closed by its land stands");
        for reason in ["withdrawn", "stranded", "abandon", "retire"] {
            assert!(!reuse(&with(&[("status", json!("closed")), ("close_reason", json!(reason))])), "a {reason} close is a dead ask");
        }
        let mut other = answered.to_vec();
        other[2] = ("reviewed_tip", json!("b".repeat(40)));
        assert!(!reuse(&with(&other)), "a read of another tip is no read of this one");
        let mut proxy = answered.to_vec();
        proxy[3] = ("verdict_sender", json!("seat-c"));
        assert!(!reuse(&with(&proxy)), "a read recorded by anyone but the recipient is no land read");
        for dead in [("status", json!("cancelled")), ("retracted", json!(true)), ("cancelled_after_read", json!(true)),
            ("superseded_by", json!("f".repeat(32))), ("repo_root", json!("repo"))] {
            assert!(!reuse(&with(std::slice::from_ref(&dead))), "{dead:?} is a dead ask");
        }
        assert!(!reuse(&with(&[("sender", json!("seat-c"))])) && !reuse(&with(&[("tip", json!("c".repeat(40)))])));
    }

    // The bench is the real one, over seats that listen; only the setting tells the two asks apart.
    #[test]
    fn a_bench_whose_one_reader_takes_no_reviews_now_gets_no_row() {
        use fleetd_seats::state;
        let land = |skip: Value| {
            let root = std::env::temp_dir().join(format!("read-posture-{}", crate::owner::new_id().unwrap()));
            fs::create_dir_all(root.join("seats")).unwrap();
            for (name, family) in [("seat-a", "one"), ("seat-b", "two")] {
                fs::write(root.join(format!("seats/{name}.json")), json!({"family":family,"model":"fixture"}).to_string()).unwrap();
            }
            fs::write(root.join("settings.json"), json!({"chat.review_reroute_skip": skip}).to_string()).unwrap();
            let at = root.clone();
            let tasks = Tasks::open(&root).with_land_bench(Arc::new(move |author, tip, held| {
                let seat = |name: &str, family: &str| fleetd_seats::duty::SeatReading { seat: name.into(), read: Ok((
                    json!({"project":"p","family":family}).as_object().unwrap().clone(),
                    state::Verdict { state: state::LISTENING, reason: String::new(), unresolved: None, seen: vec![] },
                    state::Facts::default())) };
                fleetd_chat::meld::review::land_bench(&fleetd_chat::settings::Settings::new(&at),
                    &[seat("seat-a", "one"), seat("seat-b", "two")], author, tip, held)
            }));
            let said = ask(&tasks, &["auto", "--land-ticket", "1-2-3", "--land-author", "seat-a"]);
            fs::remove_dir_all(root).unwrap();
            said
        };
        let (said, rows) = land(json!([]));
        assert_eq!((said.code, rows.len()), (0, 1), "{}", said.stderr());
        assert_eq!(rows[0]["recipient"], "seat-b");
        let (said, rows) = land(json!(["Seat-B"]));
        assert!(rows.is_empty(), "a seat that takes no reviews now was asked: {rows:?}");
        assert_eq!(said.code, 0, "a land never waits for a read: {}", said.stderr());
        assert!(said.stdout().contains("ticket 1-2-3: no reader free"), "{}", said.stdout());
    }

    // A hub with a project whose authored lead shares the author's family; the paired family has one reader.
    fn hub(tag: &str) -> (std::path::PathBuf, Tasks) {
        hub_with(tag, "claude", vec![("seat-lead".into(), "claude".into(), false), ("seat-b".into(), "codex".into(), false)])
    }

    // The same hub with the lead of `lead_family` and the bench offering `readers` for a claude author.
    fn hub_with(tag: &str, lead_family: &str, readers: Vec<(String, String, bool)>) -> (std::path::PathBuf, Tasks) {
        let base = std::env::temp_dir().join(format!("{tag}-{}", crate::owner::new_id().unwrap()));
        let (root, repo) = (base.join(".fleet/_global"), base.join("repos/alpha"));
        for d in [&root.join("seats"), &repo, &base.join(".fab/_global")] { fs::create_dir_all(d).unwrap(); }
        let repo_s = repo.to_string_lossy().into_owned();
        fs::write(root.join("registry.json"), json!({"version":1,"projects":{"alpha":{"name":"alpha","path":repo_s}}}).to_string()).unwrap();
        fs::write(base.join(".fab/_global/registry-authored.json"), json!({"version":1,"projects":{}}).to_string()).unwrap();
        for (name, family) in [("seat-a", "claude"), ("seat-lead", lead_family), ("seat-b", "codex")] {
            fs::write(root.join(format!("seats/{name}.json")),
                json!({"family":family,"model":"fixture","project":"alpha"}).to_string()).unwrap();
        }
        let members = [json!({"seat":"seat-lead","family":lead_family,"role":"lead"})];
        let policy = fleetd_seats::team::home_policy(&root).unwrap();
        fleetd_seats::team::write_team(&root, &fleetd_seats::team::TeamWrite { key: "alpha", expect: 0, members: &members,
            by: "owner", reason: "fixture", no_lead: false, wish: None, apply: true, lock_wait: Duration::ZERO }, &policy)
            .unwrap_or_else(|e| panic!("fixture team: {e:?}"));
        let tasks = Tasks::open(&root).with_land_bench(Arc::new(move |_, _, _| Ok(LandBench {
            author_family: "claude".into(),
            readers: readers.clone(),
        })));
        (base, tasks)
    }

    fn ask(tasks: &Tasks, words: &[&str]) -> (Say, Vec<Value>) {
        ask_at(tasks, &"d".repeat(40), "/repo", words)
    }

    fn ask_at(tasks: &Tasks, tip: &str, repo: &str, words: &[&str]) -> (Say, Vec<Value>) {
        dispatch_at(tasks, tip, repo, words, "review")
    }

    fn dispatch_at(tasks: &Tasks, tip: &str, repo: &str, words: &[&str], kind: &str) -> (Say, Vec<Value>) {
        let caller = json!({"name":"seat-a","seat_id":"a","project_id":"p"});
        let request = json!({});
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let args: Vec<String> = ["send", words[0], "lane/a", "read", "--kind", kind, "--new-work", "--ref", tip, "--repo", repo]
            .iter().chain(&words[1..]).map(|s| s.to_string()).collect();
        let said = run(tasks, &call, &args, None).unwrap();
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap().into_values().collect();
        (said, rows)
    }

    #[test]
    fn a_review_naming_the_lead_goes_to_the_paired_reader_unless_the_sender_means_the_lead() {
        let (base, tasks) = hub("lead-redirect");
        let (said, rows) = ask(&tasks, &["seat-lead"]);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["recipient"], "seat-b");
        assert_eq!(rows[0]["reviewer_family"], "codex");
        assert!(said.stdout().contains("the lead is not the default reader; sent to seat-b (land.read.pairs)"), "{}", said.stdout());
        fs::remove_dir_all(base).unwrap();

        let (base, tasks) = hub("lead-named");
        let (said, rows) = ask(&tasks, &["seat-lead", "--to-named"]);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows[0]["recipient"], "seat-lead", "--to-named keeps the recipient");
        assert!(rows[0].get("reviewer_family").is_none_or(Value::is_null));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_rejected_reader_keeps_the_named_lead_but_auto_still_refuses() {
        let (base, tasks) = hub("lead-fallback");
        fs::write(tasks.root().join("seats/seat-b.json"),
            json!({"family":"codex","model":"openrouter/free","project":"alpha"}).to_string()).unwrap();
        let (auto, rows) = ask(&tasks, &["auto"]);
        assert!(auto.stderr().contains("no eligible cross-family reader"), "{}", auto.stderr());
        assert!(rows.is_empty());

        let (said, rows) = ask(&tasks, &["seat-lead"]);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["recipient"], "seat-lead");
        assert!(rows[0].get("reviewer_family").is_none_or(Value::is_null));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn send_auto_ranks_the_project_lead_last_among_eligible_readers() {
        // The tip "a"*40 hashes seat-lead ahead of seat-b, so only the lead rank keeps the lead off.
        let tip = "a".repeat(40);
        assert!(sha256_hex(format!("{tip}:seat-lead").as_bytes()) < sha256_hex(format!("{tip}:seat-b").as_bytes()));
        let (base, tasks) = hub_with("auto-lead-last", "codex",
            vec![("seat-lead".into(), "codex".into(), false), ("seat-b".into(), "codex".into(), false)]);
        let (said, rows) = ask_at(&tasks, &tip, "/repo", &["auto"]);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["recipient"], "seat-b", "auto picked the project lead while another reader was free");
        fs::remove_dir_all(base).unwrap();

        let (base, tasks) = hub_with("auto-lead-only", "codex",
            vec![("seat-lead".into(), "codex".into(), false), ("seat-a".into(), "claude".into(), false)]);
        let (said, rows) = ask_at(&tasks, &tip, "/repo", &["auto"]);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows[0]["recipient"], "seat-lead", "the lead reads when it is the only eligible reader");
        fs::remove_dir_all(base).unwrap();
    }

    // A review naming the lead for another seat's tip asks the bench for the tip's author, as auto does:
    // the codex author's tip keeps the claude lead, where the sender's family would move it to the author.
    #[test]
    fn a_lead_redirect_reads_the_tip_author_not_the_sender() {
        let (base, hub_tasks) = hub("lead-tip-author");
        let repo = base.join("repos/alpha");
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "feat: seat-b's tip\n\nFleet-Seat: seat-b\n"]);
        let tip = git_in(&repo, &["rev-parse", "HEAD"]);
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let tasks = Tasks::open(hub_tasks.root()).with_land_bench(Arc::new(move |author: &str, _: &str, _: &_| {
            seen.lock().unwrap().push(author.to_owned());
            Ok(LandBench {
                author_family: if author == "seat-b" { "codex" } else { "claude" }.into(),
                readers: vec![("seat-lead".into(), "claude".into(), false), ("seat-b".into(), "codex".into(), false)],
            })
        }));
        let (said, rows) = ask_at(&tasks, &tip, &repo.to_string_lossy(), &["seat-lead"]);
        assert_eq!(*asked.lock().unwrap(), ["seat-b"], "the redirect asked the bench for the sender");
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows[0]["recipient"], "seat-lead", "the redirect sent the review to the tip's own author");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn send_auto_without_a_land_ticket_records_the_paired_reader() {
        let (base, tasks) = hub("auto-open");
        let (said, rows) = ask(&tasks, &["auto"]);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["recipient"], "seat-b");
        assert_eq!(rows[0]["author_family"], "claude");
        assert_eq!(rows[0]["reviewer_family"], "codex");
        assert!(rows[0].get("land_ticket").is_none_or(Value::is_null));
        fs::remove_dir_all(base).unwrap();
    }

    fn git_in(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(repo)
            .args(["-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    // A repo whose one commit is the tip under review; `trailer` is its Fleet-Seat author, if any.
    // seat-a (claude) sends, seat-b (codex) and seat-c (claude) are the bench; the stub records the author it is asked for.
    fn authored(tag: &str, trailer: Option<&str>) -> (std::path::PathBuf, Tasks, Arc<std::sync::Mutex<Vec<String>>>, String, String) {
        let base = std::env::temp_dir().join(format!("{tag}-{}", crate::owner::new_id().unwrap()));
        let (root, repo) = (base.join("hub"), base.join("repo"));
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let family = |seat: &str| if seat == "seat-b" { "codex" } else { "claude" };
        for name in ["seat-a", "seat-b", "seat-c"] {
            fs::write(root.join(format!("seats/{name}.json")), json!({"family":family(name),"model":"fixture"}).to_string()).unwrap();
        }
        let git = |args: &[&str]| git_in(&repo, args);
        git(&["init", "-q"]);
        let message = match trailer {
            Some(seat) => format!("feat: the author's tip\n\nFleet-Seat: {seat}\n"),
            None => "feat: a tip with no seat trailer\n".to_owned(),
        };
        git(&["commit", "-q", "--allow-empty", "-m", &message]);
        let tip = git(&["rev-parse", "HEAD"]);
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let tasks = Tasks::open(&root).with_land_bench(Arc::new(move |author: &str, _: &str, _: &_| {
            seen.lock().unwrap().push(author.to_owned());
            Ok(LandBench {
                author_family: if author == "seat-b" { "codex" } else { "claude" }.into(),
                readers: vec![("seat-a".into(), "claude".into(), false), ("seat-b".into(), "codex".into(), false),
                              ("seat-c".into(), "claude".into(), false)],
            })
        }));
        (base, tasks, asked, repo.to_string_lossy().into_owned(), tip)
    }

    fn send_auto_as_seat_a(tasks: &Tasks, repo: &str, tip: &str) -> (Say, Vec<Value>) {
        let caller = json!({"name":"seat-a","seat_id":"a","project_id":"p"});
        let request = json!({});
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let args = ["send", "auto", "lane/b", "read", "--kind", "review", "--new-work", "--ref", tip, "--repo", repo].map(String::from);
        let said = run(tasks, &call, &args, None).unwrap();
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap().into_values().collect();
        (said, rows)
    }

    #[test]
    fn send_auto_for_another_seats_tip_reads_the_tip_author_not_the_sender() {
        let (base, tasks, asked, repo, tip) = authored("auto-author", Some("seat-b"));
        let (said, rows) = send_auto_as_seat_a(&tasks, &repo, &tip);
        assert_eq!(*asked.lock().unwrap(), ["seat-b"],
            "the reader bench must be asked for the tip's Fleet-Seat author seat-b, not the sender seat-a");
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 1);
        assert_ne!(rows[0]["recipient"], "seat-b", "the review went to the tip's own author");
        assert_eq!(rows[0]["recipient"], "seat-c");
        assert_eq!(rows[0]["author_family"], "codex");
        assert_eq!(rows[0]["reviewer_family"], "claude");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn send_auto_refuses_a_tip_whose_author_is_unknown() {
        let (base, tasks, _, repo, tip) = authored("auto-no-author", None);
        let (said, rows) = send_auto_as_seat_a(&tasks, &repo, &tip);
        assert_ne!(said.code, 0, "a tip with no Fleet-Seat trailer has no provable author; sent: {}", said.stdout());
        assert!(said.stderr().contains("author"), "{}", said.stderr());
        assert!(rows.is_empty(), "nothing recorded for an unknown author");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_rerouted_review_row_is_superseded_to_the_replacement_whose_verdict_the_recipient_gate_accepts() {
        let root = std::env::temp_dir().join(format!("reroute-supersede-{}", crate::owner::new_id().unwrap()));
        fs::create_dir_all(root.join("seats")).unwrap();
        for (name, family) in [("seat-a", "claude"), ("seat-b", "codex"), ("seat-c", "gemini")] {
            fs::write(root.join(format!("seats/{name}.json")), json!({"family":family,"model":"fixture"}).to_string()).unwrap();
        }
        let tasks = Tasks::open(&root);
        let request = json!({});
        let as_seat = |name: &str| json!({"name":name,"seat_id":name});
        let call = |caller: &'static Value| Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let leak = |v: Value| -> &'static Value { Box::leak(Box::new(v)) };
        let (seat_a, seat_b, seat_c) = (leak(as_seat("seat-a")), leak(as_seat("seat-b")), leak(as_seat("seat-c")));
        // The resident's machine caller: an identity with no seat (the administrator key).
        let resident = leak(json!({"name":"admin"}));
        // seat-a's own tip in a repo the row names, so the door verifies its author.
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "feat: seat-a's tip\n\nFleet-Seat: seat-a\n"]);
        let tip = git_in(&repo, &["rev-parse", "HEAD"]);
        let repo = repo.to_string_lossy().into_owned();
        let args = ["send", "seat-b", "lane/x", "read", "--kind", "review", "--new-work", "--ref", &tip, "--repo", &repo].map(String::from);
        let said = run(&tasks, &call(seat_a), &args, None).unwrap();
        assert_eq!(said.code, 0, "{}", said.stderr());
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap();
        let old = rows.keys().next().unwrap().clone();

        assert_eq!(tasks.review_authors(&old).unwrap(), ["seat-a"]);
        let to_author = tasks.reroute_review(&call(resident), &old[..12], "seat-b", "seat-a", "why").unwrap_err();
        assert!(to_author.contains("non-author"), "{to_author}");
        // A reroute naming another stalled seat than the row's recipient writes nothing.
        assert!(tasks.reroute_review(&call(resident), &old[..12], "seat-c", "seat-c", "why").is_err());
        let new = tasks.reroute_review(&call(resident), &old[..12], "seat-b", "seat-c", "rerouted: seat-b did not answer").unwrap();
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap();
        // (a) a row to the replacement for the same lane and tip, superseding the old one, its sender kept.
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[&new]["recipient"], "seat-c");
        assert_eq!(rows[&new]["supersedes"], old.as_str());
        assert_eq!(rows[&new]["sender"], "seat-a");
        assert_eq!(rows[&new]["lane"], "lane/x");
        assert_eq!(rows[&new]["tip"], tip.as_str());
        assert_eq!(rows[&old]["superseded_by"], new.as_str());
        // (d) the same reroute again answers the same successor and writes nothing more.
        assert_eq!(tasks.reroute_review(&call(resident), &old, "seat-b", "seat-c", "again").unwrap(), new);
        assert_eq!(tasks.with_dispatch_rows(|r| r.len()).unwrap(), 2);
        assert!(tasks.reroute_review(&call(resident), &old, "seat-b", "seat-a", "elsewhere").is_err(), "a superseded row is carried on once");

        let verdict = |caller: &'static Value, row: &str| {
            let args = ["verdict", row, &tip, "--concur", "read", "the", "tip"].map(String::from);
            super::super::record(&tasks, &call(caller), "fab dispatch", &args).unwrap()
        };
        // The gate is unchanged: the replacement's verdict on the OLD row is still not its to record.
        let refused = verdict(seat_c, &old);
        assert!(tasks.with_dispatch_rows(|r| r[&old]["status"] == "open").unwrap(), "{} {}", refused.stdout(), refused.stderr());
        // (b) the replacement's verdict on its own row is accepted by the recipient gate.
        let said = verdict(seat_c, &new);
        assert_eq!(said.code, 0, "{}", said.stderr());
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap();
        assert_eq!(rows[&new]["status"], "verdict");
        assert_eq!(rows[&new]["polarity"], "concur");
        // (c) the original recipient's late verdict on its superseded row is kept as today's supersede keeps it: on the
        // old row, which stays marked superseded, so the land's read meter never counts it (meter/reviews.rs).
        let late = verdict(seat_b, &old);
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap();
        assert_eq!(rows[&old]["superseded_by"], new.as_str(), "{} {}", late.stdout(), late.stderr());
        assert_eq!(rows[&new]["status"], "verdict", "the late read leaves the successor's verdict alone");
        // A closed or answered row is never carried on.
        assert!(tasks.reroute_review(&call(resident), &new, "seat-c", "seat-b", "after the verdict").is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_reviews_authors_are_every_seat_of_the_tips_unlanded_commits() {
        let (base, tasks, _, repo, landed) = authored("lane-authors", Some("seat-landed"));
        let at = Path::new(&repo);
        for seat in ["seat-c", "seat-b"] {
            git_in(at, &["commit", "-q", "--allow-empty", "-m", &format!("feat: work\n\nFleet-Seat: {seat}\n")]);
        }
        let tip = git_in(at, &["rev-parse", "HEAD"]);
        fs::write(tasks.root().join("seats/seat-d.json"), json!({"family":"gemini","model":"fixture"}).to_string()).unwrap();
        let (request, seat_a) = (json!({}), json!({"name":"seat-a","seat_id":"seat-a"}));
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&seat_a),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let args = ["send", "seat-d", "lane/x", "read", "--kind", "review", "--new-work", "--ref", &tip, "--repo", &repo].map(String::from);
        let said = run(&tasks, &call, &args, None).unwrap();
        assert_eq!(said.code, 0, "{}", said.stderr());
        let row = tasks.with_dispatch_rows(|r| r.keys().next().unwrap().clone()).unwrap();
        // With no trunk to read the unlanded commits against, the tip's own author stands beside the asker.
        assert_eq!(tasks.review_authors(&row).unwrap(), ["seat-a", "seat-b"]);
        git_in(at, &["update-ref", "refs/remotes/origin/main", &landed]);
        assert_eq!(tasks.review_authors(&row).unwrap(), ["seat-a", "seat-b", "seat-c"], "the landed commit's seat is no author of this review");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_reroute_of_a_row_whose_tip_author_is_unknown_is_held_with_its_named_reader() {
        let (base, tasks, _, repo, tip) = authored("reroute-unknown", Some("seat-c"));
        fs::write(tasks.root().join("seats/seat-d.json"), json!({"family":"gemini","model":"fixture"}).to_string()).unwrap();
        let request = json!({});
        let call = |caller: &'static Value| Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let seat_a: &'static Value = Box::leak(Box::new(json!({"name":"seat-a","seat_id":"seat-a"})));
        let resident: &'static Value = Box::leak(Box::new(json!({"name":"admin"})));
        let send = |extra: &[&str]| {
            let args: Vec<String> = ["send", "seat-b", "lane/x", "read", "--kind", "review", "--new-work", "--ref", &tip]
                .iter().chain(extra).map(|s| s.to_string()).collect();
            let said = run(&tasks, &call(seat_a), &args, None).unwrap();
            assert_eq!(said.code, 0, "{}", said.stderr());
        };
        // seat-a asks seat-b to read seat-c's tip and names no repo: the row has no repo_root.
        send(&[]);
        let old = tasks.with_dispatch_rows(|r| r.keys().next().unwrap().clone()).unwrap();
        let held = tasks.reroute_review(&call(resident), &old, "seat-b", "seat-c", "why");
        let why = held.expect_err("the reroute handed seat-c's tip to seat-c: its author was unknown, so it must hold");
        assert!(why.contains("author is unknown"), "{why}");
        assert!(tasks.reroute_review(&call(resident), &old, "seat-b", "seat-d", "why").is_err(), "no reader is safe while the author is unknown");
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap();
        assert_eq!(rows.len(), 1, "a held reroute writes nothing");
        assert_eq!(rows[&old]["recipient"], "seat-b", "the named reader keeps the row");
        assert!(!truthy(&rows[&old]["superseded_by"]));

        // The same tip asked with its repo: the author is verified, so it alone (and the asker) is excluded.
        send(&["--repo", &repo]);
        let new = tasks.with_dispatch_rows(|r| r.keys().find(|k| **k != old).unwrap().clone()).unwrap();
        let to_author = tasks.reroute_review(&call(resident), &new, "seat-b", "seat-c", "why").unwrap_err();
        assert!(to_author.contains("non-author"), "{to_author}");
        tasks.reroute_review(&call(resident), &new, "seat-b", "seat-d", "rerouted").unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_review_rows_standing_reads_a_verdict_on_its_chain_or_its_lane_and_tip_and_a_reader_at_work() {
        let tip = "dcf7abaf18a8af51330d33add0226bcfccd9e24b";
        let row = |id: &str, root: &str, to: &str, ts: &str, extra: Value| {
            let mut r = json!({"id": id, "chain_root": root, "kind": "review", "lane": "lane/x", "tip": tip, "recipient": to,
                "sender": "seat-a", "status": "open", "ts": ts, "delivery_ref": "receipt"});
            r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            (id.to_owned(), r)
        };
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-22T11:00:00Z").unwrap();
        // (a) a verdict on the chain's first row, recorded after the row was carried on: the carried row stands read.
        let rows: Rows = [
            row("5646f85cac09aa", "5646f85cac09aa", "seat-b", "2026-12-22T10:11:41Z",
                json!({"status": "verdict", "polarity": "fix", "superseded_by": "a64d98c648b5aa"})),
            row("a64d98c648b5aa", "5646f85cac09aa", "seat-c", "2026-12-22T10:30:07Z", json!({"supersedes": "5646f85cac09aa"})),
        ].into_iter().collect();
        let got = standing(&rows, "a64d98c648b5", 3600.0, now).unwrap();
        assert!(got.verdict.as_deref().is_some_and(|v| v.contains("5646f85cac09") && v.contains("VERDICT fix")), "{got:?}");
        // (a) a verdict on another review row of the same lane and tip, outside the chain, stands read too; another tip
        // of the lane does not.
        let mut rows: Rows = [
            row("b776b44bc05daa", "b776b44bc05daa", "seat-b", "2026-12-22T10:35:07Z", json!({})),
            row("c0ffee000000aa", "c0ffee000000aa", "seat-c", "2026-12-22T10:36:00Z", json!({"status": "verdict", "polarity": "concur"})),
        ].into_iter().collect();
        assert!(standing(&rows, "b776b44bc05d", 3600.0, now).unwrap().verdict.is_some());
        rows.get_mut("c0ffee000000aa").unwrap()["tip"] = json!("0123456789abcdef0123456789abcdef01234567");
        assert_eq!(standing(&rows, "b776b44bc05d", 3600.0, now).unwrap(), Default::default(), "another tip's verdict reads nothing");
        // (b) an earlier delivered, open ask of the same tip to the same reader, younger than busy_s: the reader is at
        // work; the first ask itself, an older one, another reader's, an undelivered one, or busy_s 0 read no busy.
        let rows: Rows = [
            row("d5c527a867f7aa", "d5c527a867f7aa", "seat-b", "2026-12-22T10:30:00Z", json!({"superseded_by": "17ef69bc481caa"})),
            row("17ef69bc481caa", "d5c527a867f7aa", "seat-d", "2026-12-22T10:31:00Z", json!({"supersedes": "d5c527a867f7aa"})),
            row("be1ce30a8236aa", "be1ce30a8236aa", "seat-b", "2026-12-22T10:45:00Z", json!({})),
        ].into_iter().collect();
        let busy = standing(&rows, "be1ce30a8236", 3600.0, now).unwrap();
        assert!(busy.verdict.is_none() && busy.busy.as_deref().is_some_and(|b| b.contains("d5c527a867f7")), "{busy:?}");
        assert!(standing(&rows, "d5c527a867f7", 3600.0, now).unwrap().busy.is_none(), "the first ask has no earlier one");
        assert!(standing(&rows, "be1ce30a8236", 600.0, now).unwrap().busy.is_none(), "an earlier ask older than busy_s");
        assert!(standing(&rows, "be1ce30a8236", 0.0, now).unwrap().busy.is_none(), "busy_s 0 turns the rule off");
        let mut other = rows.clone();
        other.get_mut("d5c527a867f7aa").unwrap()["recipient"] = json!("seat-c");
        assert!(standing(&other, "be1ce30a8236", 3600.0, now).unwrap().busy.is_none(), "another reader's ask");
        let mut undelivered = rows.clone();
        undelivered.get_mut("d5c527a867f7aa").unwrap()["delivery_ref"] = Value::Null;
        assert!(standing(&undelivered, "be1ce30a8236", 3600.0, now).unwrap().busy.is_none(), "an undelivered ask");
        let rows: Rows = [
            row("024f517cf16faa", "024f517cf16faa", "seat-b", "2026-12-22T10:46:49Z", json!({})),
            row("be1ce30a8236aa", "be1ce30a8236aa", "seat-b", "2026-12-22T10:20:18Z", json!({"superseded_by": "31a5ee90bbedaa"})),
            row("31a5ee90bbedaa", "be1ce30a8236aa", "seat-e", "2026-12-22T10:50:06Z", json!({"supersedes": "be1ce30a8236aa"})),
        ].into_iter().collect();
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-22T11:06:01Z").unwrap();
        let busy = standing(&rows, "31a5ee90bbed", 3600.0, now).unwrap();
        assert!(busy.busy.as_deref().is_some_and(|b| b.contains("seat-b") && b.contains("024f517cf16f")), "{busy:?}");
        assert!(standing(&rows, "024f517cf16f", 3600.0, now).unwrap().busy.as_deref().is_some_and(|b| b.contains("be1ce30a8236")));
    }

    #[test]
    fn a_review_standing_ignores_prior_tip_or_retracted_verdicts_and_clocks_busy_from_first_ask() {
        let tip1 = "dcf7abaf18a8af51330d33add0226bcfccd9e24b";
        let tip2 = "0123456789abcdef0123456789abcdef01234567";
        let row = |id: &str, root: &str, tip: &str, to: &str, ts: &str, extra: Value| {
            let mut r = json!({"id": id, "chain_root": root, "kind": "review", "lane": "lane/x", "tip": tip, "recipient": to,
                "sender": "seat-a", "status": "open", "ts": ts, "delivery_ref": "receipt"});
            r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            (id.to_owned(), r)
        };
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-22T11:00:00Z").unwrap();

        // 1. A cure/retip continuation (--supersedes) on a NEW tip shares chain_root with the old tip's VERDICT fix:
        // the old tip's verdict MUST NOT silence rerouting for the new tip.
        let rows: Rows = [
            row("111111111111aa", "111111111111aa", tip1, "seat-b", "2026-12-22T10:10:00Z",
                json!({"status": "verdict", "polarity": "fix", "reviewed_tip": tip1, "superseded_by": "222222222222aa"})),
            row("222222222222aa", "111111111111aa", tip2, "seat-b", "2026-12-22T10:30:00Z",
                json!({"supersedes": "111111111111aa"})),
        ].into_iter().collect();
        assert_eq!(standing(&rows, "222222222222", 3600.0, now).unwrap().verdict, None,
            "a verdict on an older tip in the same chain must not mark the new tip verdicted");

        // 2. A retracted or cancelled-after-read verdict still carries status == "verdict" in reviewrows; neither may
        // permanently suppress rerouting.
        for flag in ["retracted", "cancelled_after_read"] {
            let rows: Rows = [
                row("333333333333aa", "333333333333aa", tip1, "seat-b", "2026-12-22T10:10:00Z",
                    json!({"status": "verdict", "polarity": "concur", "reviewed_tip": tip1, flag: true})),
                row("444444444444aa", "444444444444aa", tip1, "seat-c", "2026-12-22T10:30:00Z", json!({})),
            ].into_iter().collect();
            assert_eq!(standing(&rows, "444444444444", 3600.0, now).unwrap().verdict, None,
                "a verdict marked {flag} must not end rerouting");
        }

        // 3a. Repeated duplicate asks to the same reader must not reset busy_s: seat-b received tip1 at 10:00, again at
        // 10:30, and again at 10:50. At 11:05 (65 min after 10:00 > 3600s), seat-b has stalled past busy_s; the 10:30
        // duplicate must not extend busy_s for the 10:50 ask until 11:30.
        let rows: Rows = [
            row("aaaa00000001aa", "aaaa00000001aa", tip1, "seat-b", "2026-12-22T10:00:00Z", json!({})),
            row("aaaa00000002aa", "aaaa00000002aa", tip1, "seat-b", "2026-12-22T10:30:00Z", json!({})),
            row("aaaa00000003aa", "aaaa00000003aa", tip1, "seat-b", "2026-12-22T10:50:00Z", json!({})),
        ].into_iter().collect();
        let after_hour = fleetd_infra::time::strict_ts_epoch("2026-12-22T11:05:00Z").unwrap();
        assert_eq!(standing(&rows, "aaaa00000003", 3600.0, after_hour).unwrap().busy, None,
            "a later duplicate ask must not reset busy_s past the reader's first delivered ask");

        let rows: Rows = [
            row("024f517cf16faa", "024f517cf16faa", tip1, "seat-b", "2026-12-22T10:46:49Z", json!({})),
            row("be1ce30a8236aa", "be1ce30a8236aa", tip1, "seat-b", "2026-12-22T10:20:18Z", json!({"superseded_by": "31a5ee90bbedaa"})),
            row("31a5ee90bbedaa", "be1ce30a8236aa", tip1, "seat-e", "2026-12-22T10:50:06Z", json!({"supersedes": "be1ce30a8236aa"})),
        ].into_iter().collect();
        let past_first = fleetd_infra::time::strict_ts_epoch("2026-12-22T11:25:00Z").unwrap();
        assert_eq!(standing(&rows, "31a5ee90bbed", 3600.0, past_first).unwrap().busy, None,
            "a carried chain must clock busy_s from seat-b's first ask (10:20:18), not the later 10:46:49 ask");
    }

    #[test]
    fn a_review_standing_names_the_repository_under_review_as_its_git_common_directory() {
        let base = std::env::temp_dir().join(format!("fleetd-tasks-standing-repo-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let (main, wt) = (base.join("fleet"), base.join("seats").join("seat-a"));
        std::fs::create_dir_all(main.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(main.join(".git").join("worktrees").join("seat-a")).unwrap();
        std::fs::write(main.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(main.join(".git").join("worktrees").join("seat-a").join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", main.join(".git").join("worktrees").join("seat-a").display())).unwrap();
        let ask = |root: &str| -> Rows {
            [("c0ffee000001aa".to_owned(), json!({"id": "c0ffee000001aa", "kind": "review", "lane": "lane/x", "tip": "dcf7abaf18a8",
                "recipient": "seat-b", "sender": "seat-a", "status": "open", "ts": "2026-12-22T15:38:00Z", "repo_root": root}))]
                .into_iter().collect()
        };
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-22T16:00:00Z").unwrap();
        let repo = standing(&ask(&main.display().to_string()), "c0ffee000001", 0.0, now).unwrap().repo;
        let seat = fleetd_infra::revlist_cache::gitdirs_no_spawn(&wt).map(|(_, common)| common.display().to_string());
        assert!(repo.is_some() && repo == seat, "the row's repository {repo:?} is not its worktree's {seat:?}");
        assert_eq!(standing(&ask(""), "c0ffee000001", 0.0, now).unwrap().repo, None, "no repo_root reads as no repository");
        assert_eq!(standing(&ask(&base.join("nowhere").display().to_string()), "c0ffee000001", 0.0, now).unwrap().repo, None);
        // A missing repo_root nested under an ancestor .git (e.g. a deleted checkout under /home/op/dev/org/.git)
        // must still read as no repository, never walking up into the ancestor repository.
        std::fs::create_dir_all(base.join(".git").join("objects")).unwrap();
        std::fs::write(base.join(".git").join("HEAD"), "ref: refs/heads/master\n").unwrap();
        assert_eq!(standing(&ask(&base.join("deleted-repo").display().to_string()), "c0ffee000001", 0.0, now).unwrap().repo, None,
            "a missing repo_root under an ancestor .git must read as no repository");
        let _ = std::fs::remove_dir_all(&base);
    }

    fn land_ask_over(tag: &str, author: (&str, &str), others: &[(&str, &str)], rations: fleetd_chat::deafwake::Rations,
                     tip: &str, message: &str) -> (std::path::PathBuf, Say, Vec<Value>) {
        let root = std::env::temp_dir().join(format!("{tag}-{}", crate::owner::new_id().unwrap()));
        fs::create_dir_all(root.join("seats")).unwrap();
        for (name, family) in others.iter().chain([&author]) {
            fs::write(root.join(format!("seats/{name}.json")), json!({"family":family,"model":"fixture"}).to_string()).unwrap();
        }
        let family = author.1.to_owned();
        let readers: Vec<(String, String, bool)> = others.iter().map(|(n, f)| ((*n).to_owned(), (*f).to_owned(), false)).collect();
        let tasks = Tasks::open(&root)
            .with_land_bench(Arc::new(move |_, _, _| Ok(LandBench { author_family: family.clone(), readers: readers.clone() })))
            .with_seat_rations(Arc::new(move |_| rations.clone()));
        let caller = json!({"name":author.0,"seat_id":author.0,"project_id":"p"});
        let request = json!({});
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let args = ["send", "auto", "lane/x", message, "--kind", "review", "--new-work", "--ref", tip,
            "--repo", "/repo", "--land-ticket", "1797991202698226582-3289949-10252", "--land-author", author.0].map(String::from);
        let said = run(&tasks, &call, &args, None).unwrap();
        let rows = tasks.with_dispatch_rows(Clone::clone).unwrap().into_values().collect();
        (root, said, rows)
    }

    #[test]
    fn a_routine_land_read_passes_over_a_seat_whose_family_is_in_sip_and_says_so() {
        let routine = |tip: &str| format!("Read {tip} alongside preflight. Record fab dispatch verdict ROW {tip} --concur or --fix with \
            evidence. Fix findings on a child (--patch-tip SHA); author verifies with fab dispatch verify ROW SHA EVIDENCE. \
            This does not replace READ FIRST.");
        let sip = || fleetd_chat::deafwake::Rations::from([("demo-codex-low".to_owned(), Ok(Some("SIP".to_owned())))]);
        let codex = ("demo-codex-low", "codex");
        for (row, author, tip) in [
            ("2948729e46dd", ("demo-qwen", "qwen4"), "031517802e6029899c6c4a5ecb4d0c131c3d1ab9"),
            ("5b295115d9c0", ("demo-devin", "devin"), "5a93d11f9d83d9b0dc07474ca9efd33db3f02e9a"),
        ] {
            // The live land's own order: demo-codex-low is ahead of demo-gemini for both tips.
            let neon = ("demo-gemini", "gemini-agy");
            let (root, said, rows) = land_ask_over("sip-land", author, &[codex, neon], sip(), tip, &routine(tip));
            assert_eq!(said.code, 0, "{row}: {}", said.stderr());
            assert_eq!(rows[0]["recipient"], "demo-gemini", "{row}: a routine read went to a seat in SIP");
            assert_eq!(rows[0]["reviewer_family"], "gemini-agy", "{row}");
            if row == "2948729e46dd" {
                assert!(said.stdout().contains("skipped demo-codex-low: SIP"), "{row}: {}", said.stdout());
            }
            fs::remove_dir_all(root).unwrap();

            // Nobody else is left: the author hears why by name, nothing is recorded, and the land goes on.
            let (root, said, rows) = land_ask_over("sip-only", author, &[codex], sip(), tip, &routine(tip));
            assert_eq!(said.code, 0, "{row}: {}", said.stderr());
            assert!(said.stdout().contains("no reader free") && said.stdout().contains("skipped demo-codex-low: SIP"),
                "{row}: {}", said.stdout());
            assert!(rows.is_empty(), "{row}: {rows:?}");
            fs::remove_dir_all(root).unwrap();

            // A READ FIRST (logins, release tools, deletes, money) may still go to a seat in SIP.
            let (root, said, rows) = land_ask_over("sip-read-first", author, &[codex], sip(), tip, "READ FIRST: it changes who may log in.");
            assert_eq!(said.code, 0, "{row}: {}", said.stderr());
            assert_eq!(rows[0]["recipient"], "demo-codex-low", "{row}");
            assert!(!said.stdout().contains("skipped"), "{row}: {}", said.stdout());
            fs::remove_dir_all(root).unwrap();

            // The mode does not read: nobody is passed over for it, and the answer says UNKNOWN.
            let unread = fleetd_chat::deafwake::Rations::from([("demo-codex-low".to_owned(), Err("the pools publication is stale".to_owned()))]);
            let (root, said, rows) = land_ask_over("sip-unread", author, &[codex], unread, tip, &routine(tip));
            assert_eq!(rows[0]["recipient"], "demo-codex-low", "{row}: {}", said.stderr());
            assert!(said.stdout().contains("capacity mode of demo-codex-low UNKNOWN (the pools publication is stale)"), "{row}: {}", said.stdout());
            fs::remove_dir_all(root).unwrap();
        }
    }

    // The lead a sender names without --to-named is a default like any other: in SIP it reads nothing routine, and where no
    // other reader exists the ask stays with it only out loud.
    #[test]
    fn a_routine_review_naming_a_lead_in_sip_goes_to_another_reader_or_says_it_stays() {
        let sip = |seat: &'static str| -> crate::SeatRations {
            Arc::new(move |_: &[String]| fleetd_chat::deafwake::Rations::from([(seat.to_owned(), Ok(Some("SIP".to_owned())))]))
        };
        let pairs = |base: &std::path::Path| fs::write(base.join(".fab/_global/settings.json"), json!({"land.read.pairs": ["claude=codex"]}).to_string()).unwrap();
        let (base, tasks) = hub_with("sip-lead", "codex", vec![("seat-lead".into(), "codex".into(), false), ("seat-b".into(), "codex".into(), false)]);
        pairs(&base);
        let (said, rows) = ask(&tasks.with_seat_rations(sip("seat-lead")), &["seat-lead"]);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows[0]["recipient"], "seat-b", "{}", said.stdout());
        fs::remove_dir_all(base).unwrap();

        let (base, tasks) = hub_with("sip-lead-only", "codex", vec![("seat-lead".into(), "codex".into(), false)]);
        pairs(&base);
        let (said, rows) = ask(&tasks.with_seat_rations(sip("seat-lead")), &["seat-lead"]);
        assert_eq!(rows[0]["recipient"], "seat-lead", "{}", said.stderr());
        assert!(said.stdout().contains("seat-lead is in SIP"), "{}", said.stdout());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_review_rows_standing_says_it_asks_nobody_and_a_carried_read_first_stays_one() {
        let (base, tasks, _, repo, tip) = authored("standing-settled", Some("seat-a"));
        let (request, seat_a, admin) = (json!({}), json!({"name":"seat-a","seat_id":"seat-a"}), json!({"name":"admin"}));
        let call = |caller| Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let send = |lane: &str, message: &str| {
            let args = ["send", "seat-b", lane, message, "--kind", "review", "--new-work", "--ref", &tip, "--repo", &repo].map(String::from);
            let mut id = None;
            let said = send_as(&tasks, &call(&seat_a), "seat-a", &args, None, &mut id).unwrap();
            id.unwrap_or_else(|| panic!("{}", said.stderr()))
        };
        let standing = |row: &str| tasks.review_standing(row, 0.0, 0.0).unwrap();
        let (cancelled, carried) = (send("lane/one", "read it. This does not replace READ FIRST."), send("lane/two", "READ FIRST: it deletes data"));
        assert_eq!((standing(&cancelled).settled, standing(&cancelled).read_first), (None, false), "an open row still asks");
        assert!(standing(&carried).read_first);
        let args = ["cancel", &cancelled, "moved"].map(String::from);
        super::super::record(&tasks, &call(&seat_a), "fab dispatch", &args).unwrap();
        assert!(standing(&cancelled).settled.is_some_and(|w| w.contains("cancelled")), "a cancelled row still asks");
        let next = tasks.reroute_review(&call(&admin), &carried, "seat-b", "seat-c", "rerouted: no answer").unwrap();
        assert!(standing(&carried).settled.is_some_and(|w| w.contains("seat-c")), "a carried row still asks its old reader");
        assert!(standing(&next).settled.is_none() && standing(&next).read_first, "the carried ask lost its READ FIRST");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_read_recorded_after_its_row_was_carried_on_still_answers_a_retry() {
        let tip = "a".repeat(40);
        let mut read = json!({"kind":"review", "land_ticket":"1-2-3", "sender":"seat-a", "recipient":"seat-b", "tip":tip,
            "repo_id":"/repo", "repo_root":"/repo", "status":"verdict", "polarity":"concur", "reviewed_tip":tip,
            "verdict_sender":"seat-b", "superseded_by":"f".repeat(32)});
        assert!(standing_land_read(&read, "seat-a", &tip, Some("/repo")));
        read["status"] = json!("open");
        assert!(!standing_land_read(&read, "seat-a", &tip, Some("/repo")), "an unanswered carried row is a dead ask");
    }

    #[test]
    fn a_build_to_a_seat_of_another_project_is_refused_before_anything_is_written() {
        let (base, tasks) = hub("build-another-project");
        let root = tasks.root();
        fs::create_dir_all(root.join(".state")).unwrap();
        fs::write(root.join(".state/stopguard-slots-seat-lead.json"),
            json!({"v":1,"at":crate::clock::now(),"seat":"seat-lead","free":1,"running":2}).to_string()).unwrap();
        let repo = base.join("repos/alpha");
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "feat: a build tip"]);
        let tip = git_in(&repo, &["rev-parse", "HEAD"]);
        let linked = base.join("repos/alpha-wt/work");
        git_in(&repo, &["worktree", "add", "-q", "--detach", linked.to_str().unwrap(), "HEAD"]);
        let build = |recipient: &str, checkout: &Path| {
            dispatch_at(&tasks, &tip, checkout.to_str().unwrap(), &[recipient], "build")
        };
        // Only the lead's worktree matches. The unrelated --directory setting cannot authorize a build.
        fs::write(root.join("seats/seat-lead.json"),
            json!({"family":"claude","model":"fixture","project":"gamma","worktree":linked}).to_string()).unwrap();
        fs::write(root.join("seats/seat-b.json"),
            json!({"family":"codex","model":"fixture","project":"beta","directory":linked}).to_string()).unwrap();
        let settings = root.join("settings.json");
        fs::write(&settings, json!({"runnext.lend_projects":["alpha=codex:1"]}).to_string()).unwrap();
        for checkout in [&repo, &linked] {
            let (said, rows) = build("seat-b", checkout);
            assert_ne!(said.code, 0, "{checkout:?}: {}", said.stdout());
            let why = said.stderr();
            for word in ["seat-b", "beta", "alpha", "seat-lead"] {
                assert!(why.contains(word), "{why}");
            }
            assert!(rows.is_empty(), "a refusal records nothing: {rows:?}");
        }
        let (said, rows) = build("seat-lead", &repo);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert!(!said.stdout().contains("project unknown"));
        assert_eq!(rows.len(), 1);
        let (said, rows) = build("seat-b", &base);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert!(said.stdout().contains("project unknown"), "{}", said.stdout());
        assert_eq!(rows.len(), 2);
        fs::write(&settings, json!({"custody.any_project_seats":["seat-b"]}).to_string()).unwrap();
        let (said, rows) = build("seat-b", &repo);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 3);
        fs::write(&settings, "{}").unwrap();
        fs::write(root.join("seats/seat-a.json"), json!({"family":"claude","project":"beta"}).to_string()).unwrap();
        let (said, rows) = build("seat-b", &linked);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 4, "the sender belongs to beta");
        fs::write(root.join("seats/seat-b.json"), json!({"family":"codex","model":"fixture","project":"alpha"}).to_string()).unwrap();
        let (said, rows) = build("seat-b", &repo);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert_eq!(rows.len(), 5, "an own-project seat needs no worktree");
        fs::remove_dir_all(base).unwrap();
    }
}
