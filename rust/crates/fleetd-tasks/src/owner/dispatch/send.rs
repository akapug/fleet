//! Gen3 reviewrows._cmd_dispatch and Rows.send. Validate before opening the book;
//! post the ask only after publication and after releasing both writer locks.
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
            "--new-work" => "yes",
            "--kind" | "--ref" | "--deadline-s" | "--repo" | "--task" | "--supersedes" | "--unit" => rest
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
        // As in Gen3 the resident has no unit-binding authority. Never turn this into an ordinary send.
        return Err(refused(1, "unit authority is not bound; nothing recorded"));
    }
    Ok(Ask {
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

// Field order is part of the compact Gen3 line. Serializing a sorted JSON map would change those bytes.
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

fn audience(t: &Tasks, a: &Ask<'_>, product: &Product, repo: Option<&str>) -> Result<(), String> {
    let (setting, _) = product
        .lookup(dispatchaudience::ROUTES_KEY, None)
        .ok_or("dispatch routes unavailable")?;
    let routes: Vec<String> =
        serde_json::from_value(val::to_serde(&setting)).map_err(|_| "invalid dispatch routes")?;
    // A split front keeps the seat register in its state root, not beside fleet settings.
    let domain = t.custody_domain();
    let state = domain.as_ref().map_or(t.root(), |d| d.state_root.as_path());
    let record = fleetd_seats::record::record_read(state, a.recipient);
    let register = match &record {
        Ok(Some(r)) => SeatRegister::Read(SeatRoute {
            family: r.get("family").and_then(Value::as_str),
            model: r.get("model").and_then(Value::as_str),
            upstream_model: r.get("upstream_model").and_then(Value::as_str),
        }),
        Ok(None) => SeatRegister::Blank,
        Err(_) => SeatRegister::Unread("seat register unavailable"),
    };
    if dispatchaudience::check(a.recipient, &routes, register, None, None, None).is_ok() {
        return Ok(());
    }
    let project = repo.and_then(|r| world(t.root(), product, r));
    // No advertised-public proof is bound here: an unverified tip stays private.
    dispatchaudience::check(a.recipient, &routes, register, project.as_deref(), repo, None)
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
    let a = match parse(t, args, body) {
        Ok(a) => a,
        Err(reply) => return Ok(reply),
    };
    let product = Product::fab(&fabhome::for_global(t.root()), Some(t.root()), Catalog::shipped_fab());
    let deadline_key = if a.kind == "build" {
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
    if let Err(why) = audience(t, &a, &product, repo) {
        return Ok(refused(1, &why));
    }
    let id = hex_encode(&random_bytes::<16>().map_err(|e| Refusal::with("owner_unavailable", e.to_string()))?);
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
        if let Some(existing) = rows.values().find(|r| {
            r["status"] == "open"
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
