use super::{
    append_authorized, resolve, short, text, unavailable, Book, Rows, Say, Settings, Tasks, LEDGER, USAGE,
};
use crate::owner::{now_ts, say_line};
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
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, time::Instant};

fn refused(code: i32, why: &str) -> Say {
    Say::default().fail(code, &format!("fab dispatch send: REFUSED — {why}"))
}

struct Ask<'a> {
    recipient: &'a str,
    slot: Option<String>,
    lane: &'a str,
    tip: &'a str,
    kind: &'a str,
    message: String,
    repo: Option<&'a str>,
    task: Option<&'a str>,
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
            "--kind" | "--ref" | "--deadline-s" | "--repo" | "--task" | "--supersedes" | "--unit"
            | "--land-ticket" | "--land-author" => rest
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
        .filter(|s| crate::owner::preread::full_tip(s))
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
}

fn world(root: &Path, product: &Product, repo: &str) -> Option<String> {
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
    let (setting, _) = product.lookup(dispatchaudience::AUDIENCE_KEY, Some(name))?;
    val::to_serde(&setting).as_str().map(str::to_owned)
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
    prepare: impl FnOnce(&Rows, &Ledger) -> Result<Vec<u8>, Say>,
) -> Result<Result<(), Say>, Refusal> {
    let path = fabhome::for_global(t.root()).join("_global").join(LEDGER);
    if let Err(e) = fleetd_infra::fs::create_private_dirs(path.parent().expect("dispatch ledger directory")) {
        return Ok(Err(refused(1, &format!("ledger directory unavailable: {e}"))));
    }
    let Ok(_lock) = chain::lock(
        &path,
        call.deadline.min(Instant::now() + bounds.lock_wait),
        bounds.lock_poll,
    ) else {
        return Ok(Err(refused(1, "ledger unwritable — row NOT recorded")));
    };
    let mut slot = t.dispatches.lock().unwrap_or_else(|e| e.into_inner());
    let book = match Book::refresh(&mut slot, &path, bounds) {
        Ok(b) => b,
        Err(e) => return Ok(Err(refused(1, &e))),
    };
    let bytes = match prepare(&book.rows, &book.ledger) {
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

/// A review ask names its project's authored lead, and the setting has not turned the redirect off.
fn redirects(t: &Tasks, product: &Product, sender: &str, recipient: &str) -> bool {
    let on = product.lookup("dispatch.review_lead_redirect", None)
        .and_then(|(v, _)| val::to_serde(&v).as_bool()).unwrap_or(true);
    on && seat_record(t, sender)
        .and_then(|r| r.get("project").and_then(Value::as_str).map(str::to_owned))
        .and_then(|project| fleetd_seats::duty::project_lead(t.root(), &project).ok().flatten())
        .is_some_and(|lead| lead == recipient)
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

/// The one reader pick: a free reader of the paired family first, never the author's family, ties by tip.
fn pick_reader<'b>(t: &Tasks, call: &Call<'_>, product: &Product, a: &mut Ask<'b>,
                   bench: &'b fleetd_chat::meld::review::LandBench, preferred: Option<String>,
                   skip: &[&str]) -> Option<(&'b str, &'b str)> {
    let mut readers: Vec<_> = bench.readers.iter().collect();
    readers.sort_by_cached_key(|(name, family, busy)| (*busy, Some(family) != preferred.as_ref(),
        sha256_hex(format!("{}:{name}", a.tip).as_bytes())));
    for (name, family, _) in readers {
        if skip.contains(&name.as_str()) || family == &bench.author_family
            || call.roster.known(name) != Some(true) { continue; }
        if audience(t, name, product, a.repo).is_ok() {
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
    let (Some(caller), Some(sender)) = (call.caller, call.seat()) else {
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
    let lead_ask = a.land.is_none() && !a.auto && a.kind == "review" && !a.to_named && a.slot.is_none()
        && redirects(t, &product, sender, a.recipient);
    if a.land.is_some() || a.auto || lead_ask {
        // A land or auto ask must find a reader; a redirect falls back to the lead it was given.
        let must = !lead_ask;
        if must && (call.caller_text("project_id").is_none_or(|p| p.trim().is_empty())
            || a.land.is_some_and(|(_, author)| sender != author)) {
            return Ok(refused(1, "land author or signed project UNKNOWN"));
        }
        // Never hold the dispatch lock over the seat census or an audience check.
        let got = match &t.land_bench {
            Some(read) => t.with_review_rows(|_, held| held).and_then(|held| read(sender, a.tip, &held)),
            None => Err("review bench unavailable".to_owned()),
        };
        match got {
            Ok(b) => {
                let b = &*bench.insert(b);
                let preferred = preferred_family(&product, &b.author_family);
                if must || !lead_is_reader(t, a.recipient, &b.author_family, preferred.as_deref()) {
                    let was = a.recipient;
                    families = pick_reader(t, call, &product, &mut a, b, preferred, &[sender, if must { "" } else { was }]);
                    if !must && families.is_some() { moved = Some(was); }
                }
            }
            Err(why) if must => return Ok(refused(1, &why)),
            Err(_) => {}
        }
        if must && families.is_none() { return Ok(refused(1, "no eligible cross-family reader")); }
    }
    let deadline_key = if a.land.is_some() {
        "land.read.deadline_s"
    } else if a.kind == "build" {
        "dispatches.build_deadline_s"
    } else {
        "dispatches.default_deadline_s"
    };
    let Some(deadline) = a
        .deadline
        .or_else(|| {
            product
                .lookup(deadline_key, None)
                .and_then(|(v, _)| val::to_serde(&v).as_u64())
        })
        .filter(|n| *n > 0)
    else {
        return Ok(refused(1, "dispatch deadline unavailable"));
    };
    let bounds = Settings::load(t.root())
        .map_err(|why| Refusal::with("owner_unavailable", why))?
        .ledger;
    let prior = match a.parent.map(|p| super::lookup(t, p)).transpose() {
        Ok(p) => p,
        Err(why) => return Ok(refused(1, &why)),
    };
    let parent = prior.as_ref();
    for (key, supplied) in [("repo_root", a.repo), ("task", a.task)] {
        if let (Some(p), Some(v)) = (parent, supplied) {
            if p[key] != v {
                return Ok(refused(1, &format!("a continuation keeps its chain's {key}")));
            }
        }
    }
    let repo = parent.map_or(a.repo, |p| p["repo_root"].as_str());
    let repo_id = parent.map_or(a.repo, |p| p["repo_id"].as_str());
    let task = parent.map_or(a.task, |p| p["task"].as_str());
    if let Err(why) = audience(t, a.recipient, &product, repo) {
        return Ok(refused(1, &why));
    }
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
    let result = publish(t, call, bounds, |rows, ledger| {
        if let Some(prefix) = a.parent {
            if resolve(rows, prefix).ok() != parent {
                return Err(refused(1, "dispatch parent changed; nothing recorded"));
            }
        }
        // A delivery acknowledgement can race a second send, and the first reader may
        // already have answered. Neither is permission to redispatch the same ticket.
        if let Some((ticket, _)) = a.land {
            if let Some(row) = rows.get(&id) {
                if row["sender"] != sender || row["tip"] != a.tip || row["land_ticket"] != ticket || row["repo_id"].as_str() != repo_id {
                    return Err(refused(1, "land ticket already bound to another dispatch"));
                }
                return Err(say_line(&format!("land ticket {ticket} already recorded as dispatch {}", text(row, "id"))));
            }
        } else if let Some(existing) = rows.values().find(|r| {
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
    if let Some(lead) = moved {
        say.out(&format!("the lead is not the default reader; sent to {} (land.read.pairs); --to-named keeps {lead}", a.recipient));
    }
    match t.chat.dispatch_ask(&room, &note, &format!("send:{id}")) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_chat::meld::review::LandBench;
    use fleetd_infra::duty::Roster;
    use serde_json::json;
    use std::{fs, sync::Arc, time::Duration};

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
    fn land_ticket_is_idempotent_even_before_delivery_but_retries_have_their_own_read() {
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
        assert_ne!(send("1-2-3", "seat-a", &"b".repeat(40)).code, 0);
        for ticket in ["1-2-3", "1-2-3", "4-5-6"] {
            let result = send(ticket, "seat-a", &tip);
            assert_eq!(result.code, 0, "{}", result.stderr());
        }
        assert_ne!(send("1-2-3", "seat-a", &"c".repeat(40)).code, 0);
        let rows = Tasks::open(&root).with_dispatch_rows(Clone::clone).unwrap();
        assert_eq!(rows.len(), 2);
        for r in rows.values() {
            assert_eq!(r["tip"], tip);
            assert_eq!(r["recipient"], "seat-b");
            assert_eq!(r["author_family"], "one");
            assert_eq!(r["reviewer_family"], "two");
        }
        fs::remove_dir_all(root).unwrap();
    }

    // A hub with a project whose authored lead shares the author's family; the paired family has one reader.
    fn hub(tag: &str) -> (std::path::PathBuf, Tasks) {
        let base = std::env::temp_dir().join(format!("{tag}-{}", crate::owner::new_id().unwrap()));
        let (root, repo) = (base.join(".fleet/_global"), base.join("repos/alpha"));
        for d in [&root.join("seats"), &repo, &base.join(".fab/_global")] { fs::create_dir_all(d).unwrap(); }
        let repo_s = repo.to_string_lossy().into_owned();
        fs::write(root.join("registry.json"), json!({"version":1,"projects":{"alpha":{"name":"alpha","path":repo_s}}}).to_string()).unwrap();
        fs::write(base.join(".fab/_global/registry-authored.json"), json!({"version":1,"projects":{}}).to_string()).unwrap();
        for (name, family) in [("seat-a", "claude"), ("seat-lead", "claude"), ("seat-b", "codex")] {
            fs::write(root.join(format!("seats/{name}.json")),
                json!({"family":family,"model":"fixture","project":"alpha"}).to_string()).unwrap();
        }
        let members = [json!({"seat":"seat-lead","family":"claude","role":"lead"})];
        let policy = fleetd_seats::team::home_policy(&root).unwrap();
        fleetd_seats::team::write_team(&root, &fleetd_seats::team::TeamWrite { key: "alpha", expect: 0, members: &members,
            by: "owner", reason: "fixture", no_lead: false, apply: true, lock_wait: Duration::ZERO }, &policy)
            .unwrap_or_else(|e| panic!("fixture team: {e:?}"));
        let tasks = Tasks::open(&root).with_land_bench(Arc::new(|_, _, _| Ok(LandBench {
            author_family: "claude".into(),
            readers: vec![("seat-lead".into(), "claude".into(), false), ("seat-b".into(), "codex".into(), false)],
        })));
        (base, tasks)
    }

    fn ask(tasks: &Tasks, words: &[&str]) -> (Say, Vec<Value>) {
        let caller = json!({"name":"seat-a","seat_id":"a","project_id":"p"});
        let request = json!({});
        let call = Call { op: "owner.run", request: request.as_object().unwrap(), caller: Some(&caller),
            roster: &Enrolled, deadline: Instant::now() + Duration::from_secs(10) };
        let tip = "d".repeat(40);
        let args: Vec<String> = ["send", words[0], "lane/a", "read", "--kind", "review", "--new-work", "--ref", &tip, "--repo", "/repo"]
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
}
