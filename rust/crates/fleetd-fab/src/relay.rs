//! Multi-fleet relay (`room.*`), rising-fence state home leases (`state.*`),
//! and fork-refusing notary witness (`witness.*`).

use crate::store::{FabStore, RoomDelivery, RoomGrant, RoomOp, StateLease, WitnessHead, ZERO_HASH};
use crate::{now_ms, ErrorCode, FabConfig, FabError};
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use serde_json::{json, Value};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Rooms: share / unshare / post / pull / ack (gen3 `fabd/roomrelay.py`)
// ---------------------------------------------------------------------------
//
// One fleet (A) shares one room of one project with one principal of another fleet (B); B posts text under its own
// operation key; A's own daemon drains the outbox (`room.pull`), writes each post as its own row, and answers
// (`room.ack`). Nothing B sends is authority: a post's body is its text alone, and the sender is the fact fabd
// authenticated. Never-pulled posts are DROPPED on unshare; a pulled-but-unanswered outcome stays UNKNOWN until a
// persisted final-ack deadline, then EXPIRES — never read as dropped.
//
// Gen3 refusal codes map onto gen5's typed codes: DENIED -> FORBIDDEN, INVALID/KEY_REQUIRED -> BAD_REQUEST.

/// A room as its fleet names it on disk: one spelling per room, and a DM lane (`dm-`) is a seat's private lane, never
/// shareable.
pub fn room_name(value: Option<&str>) -> Result<&str, FabError> {
    let message = "room: a room's own name (lowercase letters, digits, - and _), never a dm- lane";
    let Some(name) = value else {
        return Err(FabError::bad_request(message));
    };
    let bytes = name.as_bytes();
    let shaped = (1..=60).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_');
    if !shaped || name.starts_with("dm-") {
        return Err(FabError::bad_request(message));
    }
    Ok(name)
}

fn req_key<'a>(params: &'a Value, policy: &crate::policy::PolicyEngine) -> Result<&'a str, FabError> {
    let key = params
        .get("key")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            FabError::bad_request("key: a key of 8..128 printable characters; retry with the same key")
        })?;
    policy.validate_idempotency_key(key)?;
    Ok(key)
}

/// The project a relay op names, refused when it is not one this fab knows (gen3 `_project` -> DENIED).
fn relay_project(store: &dyn FabStore, params: &Value) -> Result<String, FabError> {
    let name = params
        .get("project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| FabError::forbidden("project"))?;
    if !store.snapshot().projects.contains_key(name) {
        return Err(FabError::forbidden("project"));
    }
    Ok(name.to_owned())
}

fn fleet_of(store: &dyn FabStore, principal: &str) -> Option<String> {
    store
        .get_principal(principal)
        .map(|p| {
            p.extra
                .get("fleet")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&store.snapshot().domain_id)
                .to_owned()
        })
}

fn payload_digest(fields: Value) -> Result<String, FabError> {
    let bytes = crate::policy::canonical_json_bytes(&fields)?;
    Ok(sha256_hex(&bytes))
}

fn new_op_id() -> Result<String, FabError> {
    Ok(format!("op_{}", hex_encode(&random_bytes::<12>()?)))
}

fn new_grant_id() -> Result<String, FabError> {
    Ok(format!("rgnt_{}", hex_encode(&random_bytes::<12>()?)))
}

/// The keyed replay of a relay write: the same key with the same payload is the same operation (its op id), and the
/// same key with other words is `PAYLOAD_CONFLICT` (gen3 `_existing_op`).
fn replay_op(
    store: &dyn FabStore,
    project: &str,
    principal: &str,
    verb: &str,
    key: &str,
    payload_hash: &str,
) -> Result<Option<String>, FabError> {
    let Some(existing) = store.snapshot().room_ops.iter().find(|op| {
        op.project == project && op.principal == principal && op.verb == verb && op.key == key
    }) else {
        return Ok(None);
    };
    if existing.payload_hash != payload_hash {
        return Err(FabError::payload_conflict(format!(
            "this key was used for another operation (op {})",
            existing.op_id
        )));
    }
    Ok(Some(existing.op_id.clone()))
}

fn delivery_state(delivery: Option<&RoomDelivery>, room: &str) -> Value {
    match delivery {
        Some(d) => json!({
            "state": d.state,
            "row_id": d.row_id,
            "reason": d.reason,
            "room": d.room,
        }),
        None => json!({ "room": room }),
    }
}

pub fn room_share(
    store: &mut dyn FabStore,
    policy: &crate::policy::PolicyEngine,
    actor: &str,
    params: &Value,
) -> Result<Value, FabError> {
    let project = relay_project(&*store, params)?;
    let room = room_name(params.get("room").and_then(Value::as_str))?.to_owned();
    let grantee = params
        .get("principal")
        .and_then(Value::as_str)
        .filter(|g| !g.is_empty() && *g != actor)
        .ok_or_else(|| FabError::bad_request("principal: another principal's id"))?
        .to_owned();
    let key = req_key(params, policy)?.to_owned();
    // gen3 (`fabd/roomrelay.py:66` -> `_require` -> `_granted`) holds `room.share` only where an admin named it: its
    // admin shortcut covers `ADMIN_READ_CAPS` alone, which is `("job.read",)` (`fabd/server.py:98`), so a domain
    // admin with no explicit grant is DENIED. The general `authorize` shortcut would let any domain admin (the seeded
    // `root` included) expose any project's room to another fleet, so this one capability checks the grant itself.
    policy.ensure_credential_stands(&*store, actor)?;
    if !store.principal_has_grant(actor, "room.share", Some(&project), None) {
        return Err(FabError::forbidden(format!(
            "principal '{actor}' lacks capability 'room.share'"
        )));
    }

    let fleet = fleet_of(&*store, actor)
        .ok_or_else(|| FabError::forbidden("a room is shared by a principal of a fleet"))?;
    if !store.snapshot().principals.contains_key(&grantee) {
        return Err(FabError::bad_request("principal: no such principal"));
    }
    let consumer = params
        .get("consumer")
        .and_then(Value::as_str)
        .unwrap_or(actor)
        .to_owned();
    if consumer == grantee || fleet_of(&*store, &consumer).as_deref() != Some(fleet.as_str()) {
        return Err(FabError::forbidden(
            "the consumer is a principal of the sharing fleet, never the grantee",
        ));
    }

    let payload_hash = payload_digest(json!({
        "verb": "room.share",
        "project": project,
        "room": room,
        "principal": grantee,
        "consumer": consumer,
    }))?;
    if let Some(op_id) = replay_op(&*store, &project, actor, "room.share", &key, &payload_hash)? {
        let grant = store
            .snapshot()
            .room_grants
            .iter()
            .find(|g| g.op_id == op_id)
            .map(|g| g.grant_id.clone())
            .unwrap_or_default();
        return Ok(json!({ "grant": grant, "room": room, "replayed": true }));
    }
    let held = store.snapshot().room_grants.iter().any(|g| {
        g.dest_fleet == fleet
            && g.project == project
            && g.room == room
            && g.grantee == grantee
            && g.revoked_ms.is_none()
    });
    if held {
        return Ok(json!({
            "unchanged": format!(
                "room.share {room} to {grantee}: already held: nothing was written and nobody was told"
            )
        }));
    }

    let op_id = new_op_id()?;
    let grant_id = new_grant_id()?;
    let now = now_ms();
    let snapshot = store.snapshot_mut();
    snapshot.room_ops.push(RoomOp {
        project: project.clone(),
        principal: actor.to_owned(),
        verb: "room.share".to_owned(),
        key,
        payload_hash: payload_hash.clone(),
        op_id: op_id.clone(),
        created_ms: now,
        extra: BTreeMap::new(),
    });
    snapshot.room_grants.push(RoomGrant {
        grant_id: grant_id.clone(),
        dest_fleet: fleet,
        project: project.clone(),
        room: room.clone(),
        grantee: grantee.clone(),
        consumer: consumer.clone(),
        granted_by: actor.to_owned(),
        op_id,
        created_ms: now,
        revoked_ms: None,
        extra: BTreeMap::new(),
    });
    store.commit()?;
    Ok(json!({
        "grant": grant_id,
        "room": room,
        "principal": grantee,
        "consumer": consumer,
        "replayed": false,
    }))
}

pub fn room_unshare(
    store: &mut dyn FabStore,
    config: &FabConfig,
    actor: &str,
    params: &Value,
) -> Result<Value, FabError> {
    let project = relay_project(&*store, params)?;
    let room = room_name(params.get("room").and_then(Value::as_str))?.to_owned();
    let grantee = params
        .get("principal")
        .and_then(Value::as_str)
        .filter(|g| !g.is_empty())
        .ok_or_else(|| FabError::bad_request("principal"))?
        .to_owned();

    let grant_ids: Vec<String> = store
        .snapshot()
        .room_grants
        .iter()
        .filter(|g| {
            g.granted_by == actor
                && g.project == project
                && g.room == room
                && g.grantee == grantee
                && g.revoked_ms.is_none()
        })
        .map(|g| g.grant_id.clone())
        .collect();
    if grant_ids.is_empty() {
        return Ok(json!({
            "unchanged": format!(
                "room.unshare {room} from {grantee}: already not shared by you: nothing was written and nobody was told"
            )
        }));
    }

    let now = now_ms();
    let window_ms = now
        .saturating_add(config.room_final_ack_window_s.saturating_mul(1000));
    let mut dropped = 0u64;
    let mut unknown = 0u64;
    let snapshot = store.snapshot_mut();
    for grant in snapshot
        .room_grants
        .iter_mut()
        .filter(|g| grant_ids.contains(&g.grant_id))
    {
        grant.revoked_ms = Some(now);
    }
    for delivery in snapshot.room_deliveries.values_mut() {
        if !grant_ids.contains(&delivery.grant_id) || delivery.state != "PENDING" {
            continue;
        }
        delivery.settled_ms = Some(now);
        if delivery.pulled_ms.is_none() {
            delivery.state = "DROPPED".to_owned();
            delivery.reason = Some("unshared".to_owned());
            dropped += 1;
        } else {
            // A prior pull may already have fsynced its room row. Revocation cannot invent its outcome.
            delivery.state = "UNKNOWN".to_owned();
            delivery.reason = Some("unshared".to_owned());
            delivery.final_ack_deadline_ms = Some(window_ms);
            unknown += 1;
        }
    }
    store.commit()?;
    Ok(json!({ "revoked": grant_ids.len(), "dropped": dropped, "unknown": unknown }))
}

pub fn room_post(
    store: &mut dyn FabStore,
    policy: &crate::policy::PolicyEngine,
    config: &FabConfig,
    actor: &str,
    params: &Value,
) -> Result<Value, FabError> {
    let project = relay_project(&*store, params)?;
    let room = room_name(params.get("room").and_then(Value::as_str))?.to_owned();
    // gen3 validates the key at `server.py:803-807` (`_key`, called from `roomrelay.py:123`) before it looks at
    // anything else: 8..=128 printable characters or `KEY_REQUIRED`. Dispatch-level validation skips `room.post`
    // because it is not a keyed-idempotency op (`policy.rs` `op_uses_key_as_idempotency`), so the op validates here.
    let key = req_key(params, policy)?.to_owned();
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| FabError::bad_request("text: the post's words"))?
        .to_owned();
    let limit = config.room_post_max_bytes;
    if text.len() as u64 > limit {
        return Err(FabError::bad_request(format!(
            "text: at most {limit} bytes of UTF-8 (room.post_max_bytes)"
        )));
    }
    if text.chars().any(|c| {
        let n = c as u32;
        (n < 32 && c != '\n' && c != '\t') || (127..160).contains(&n)
    }) {
        return Err(FabError::bad_request(
            "text: no control characters but newline and tab",
        ));
    }

    let payload_hash = payload_digest(json!({
        "verb": "room.post",
        "project": project,
        "room": room,
        "text": text,
    }))?;
    if let Some(op_id) = replay_op(&*store, &project, actor, "room.post", &key, &payload_hash)? {
        let state = delivery_state(store.snapshot().room_deliveries.get(&op_id), &room);
        let mut out = json!({ "op": op_id, "replayed": true });
        if let (Some(dst), Some(src)) = (out.as_object_mut(), state.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        return Ok(out);
    }

    let grant = store
        .snapshot()
        .room_grants
        .iter()
        .find(|g| {
            g.project == project && g.room == room && g.grantee == actor && g.revoked_ms.is_none()
        })
        .map(|g| (g.grant_id.clone(), g.consumer.clone()));
    let Some((grant_id, consumer)) = grant else {
        return Err(FabError::forbidden("room.post needs a live grant for this room"));
    };

    let now = now_ms();
    let minute_ago = now.saturating_sub(60_000);
    let snapshot = store.snapshot();
    let sender_recent = snapshot
        .room_deliveries
        .iter()
        .filter(|(_, d)| d.sender == actor && d.created_ms > minute_ago)
        .count() as u64;
    if sender_recent >= config.room_sender_posts_per_min {
        return Err(FabError::with_details(
            ErrorCode::Backpressure,
            "room.sender_posts_per_min: this sender's posts in the last minute; retry later",
            json!({ "limit": "room.sender_posts_per_min" }),
        ));
    }
    let room_recent = snapshot
        .room_deliveries
        .iter()
        .filter(|(_, d)| d.project == project && d.room == room && d.created_ms > minute_ago)
        .count() as u64;
    if room_recent >= config.room_posts_per_min {
        return Err(FabError::with_details(
            ErrorCode::Backpressure,
            "room.room_posts_per_min: this room's posts in the last minute; retry later",
            json!({ "limit": "room.room_posts_per_min" }),
        ));
    }
    let pending = snapshot
        .room_deliveries
        .iter()
        .filter(|(_, d)| d.project == project && d.room == room && d.state == "PENDING")
        .count() as u64;
    if pending >= config.room_backlog_max {
        return Err(FabError::with_details(
            ErrorCode::Backpressure,
            "room.backlog_max: the room's fleet has not drained its posts; retry later",
            json!({ "limit": "room.backlog_max" }),
        ));
    }

    let op_id = new_op_id()?;
    let snapshot = store.snapshot_mut();
    snapshot.room_ops.push(RoomOp {
        project: project.clone(),
        principal: actor.to_owned(),
        verb: "room.post".to_owned(),
        key,
        payload_hash: payload_hash.clone(),
        op_id: op_id.clone(),
        created_ms: now,
        extra: BTreeMap::new(),
    });
    snapshot.room_deliveries.insert(
        op_id.clone(),
        RoomDelivery {
            project,
            op_id: op_id.clone(),
            grant_id,
            sender: actor.to_owned(),
            consumer,
            room: room.clone(),
            text,
            payload_hash: payload_hash.clone(),
            state: "PENDING".to_owned(),
            row_id: None,
            reason: None,
            created_ms: now,
            pulled_ms: None,
            final_ack_deadline_ms: None,
            settled_ms: None,
            extra: BTreeMap::new(),
        },
    );
    store.commit()?;
    Ok(json!({
        "op": op_id,
        "replayed": false,
        "state": "PENDING",
        "row_id": Value::Null,
        "reason": Value::Null,
        "room": room,
    }))
}

pub fn room_pull(
    store: &mut dyn FabStore,
    config: &FabConfig,
    actor: &str,
    params: &Value,
) -> Result<Value, FabError> {
    let project = relay_project(&*store, params)?;
    let now = now_ms();
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(config.room_pull_max, |n| n.min(config.room_pull_max))
        .max(1);
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let consumer_holds_grant = store
        .snapshot()
        .room_grants
        .iter()
        .any(|g| g.project == project && g.consumer == actor);
    if !consumer_holds_grant {
        return Err(FabError::forbidden("room.pull needs a grant's consumer"));
    }

    let active_grants: Vec<String> = store
        .snapshot()
        .room_grants
        .iter()
        .filter(|g| g.revoked_ms.is_none())
        .map(|g| g.grant_id.clone())
        .collect();
    let mut selected: Vec<(String, u64)> = store
        .snapshot()
        .room_deliveries
        .iter()
        .filter(|(_, d)| {
            d.project == project
                && d.consumer == actor
                && d.state == "PENDING"
                && active_grants.contains(&d.grant_id)
        })
        .map(|(op_id, d)| (op_id.clone(), d.created_ms))
        .collect();
    // Oldest first, as gen3 orders the outbox (fabd/roomrelay.py:178 `ORDER BY d.created_at, d.rowid`): the delivery's
    // created time, a same-millisecond tie broken by the order the posts were written, which is the order of their ops in
    // the append-only `room_ops` (gen3's rowid). 12-10: the tie fell to the op id, a random token, so three posts sent in
    // one millisecond were handed out as n0,n2 or n1,n0 (5 of 12 runs of the_pull_hands_out_only_active_grant_pending_
    // posts_oldest_first alone, job_791e340097817fb68fc47733).
    let written: std::collections::HashMap<&str, usize> = store
        .snapshot()
        .room_ops
        .iter()
        .enumerate()
        .filter(|(_, op)| op.verb == "room.post")
        .map(|(at, op)| (op.op_id.as_str(), at))
        .collect();
    let order = |op_id: &str| written.get(op_id).copied().unwrap_or(usize::MAX);
    selected.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| order(&a.0).cmp(&order(&b.0))).then_with(|| a.0.cmp(&b.0)));
    selected.truncate(limit);

    let domain_id = store.snapshot().domain_id.clone();
    // Resolve each sender's fleet and name before taking the mutable borrow that stamps `pulled_ms`.
    let senders: Vec<String> = selected
        .iter()
        .filter_map(|(op_id, _)| store.snapshot().room_deliveries.get(op_id).map(|d| d.sender.clone()))
        .collect();
    let mut sender_facts = Vec::with_capacity(senders.len());
    for sender in &senders {
        let fleet = fleet_of(store, sender);
        let name = store
            .get_principal(sender)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| sender.clone());
        sender_facts.push((sender.clone(), fleet, name));
    }
    let snapshot = store.snapshot_mut();
    let mut posts = Vec::with_capacity(selected.len());
    for ((op_id, _), (sender, sender_fleet, sender_name)) in selected.iter().zip(sender_facts) {
        if let Some(delivery) = snapshot.room_deliveries.get_mut(op_id) {
            if delivery.pulled_ms.is_none() {
                delivery.pulled_ms = Some(now);
            }
            posts.push(json!({
                "op": delivery.op_id,
                "room": delivery.room,
                "text": delivery.text,
                "at": delivery.created_ms / 1000,
                "grant": delivery.grant_id,
                "payload_hash": delivery.payload_hash,
                "sender": {
                    "principal": sender,
                    "fleet": sender_fleet,
                    "name": sender_name,
                },
            }));
        }
    }
    store.commit()?;
    let more = posts.len() == limit;
    Ok(json!({
        "domain_id": domain_id,
        "project": project,
        "consumer": actor,
        "posts": posts,
        "more": more,
    }))
}

fn valid_row_id(row_id: &str) -> bool {
    row_id.len() == 12
        && row_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_drop(drop: &str) -> bool {
    let bytes = drop.as_bytes();
    (1..=80).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b' ' || *b == b'-'
        })
}

pub fn room_ack(
    store: &mut dyn FabStore,
    actor: &str,
    params: &Value,
) -> Result<Value, FabError> {
    let project = relay_project(&*store, params)?;
    let op_id = params
        .get("post")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| FabError::bad_request("post"))?
        .to_owned();
    let row_id = params.get("row_id").and_then(Value::as_str);
    let drop = params.get("drop").and_then(Value::as_str);
    if row_id.is_some() == drop.is_some() {
        return Err(FabError::bad_request(
            "name row_id (written) or drop (a reason), one of them",
        ));
    }
    if let Some(row) = row_id {
        if !valid_row_id(row) {
            return Err(FabError::bad_request("row_id"));
        }
    }
    if let Some(reason) = drop {
        if !valid_drop(reason) {
            return Err(FabError::bad_request("drop: a short lowercase reason"));
        }
    }
    let payload_hash = params
        .get("payload_hash")
        .and_then(Value::as_str)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .ok_or_else(|| FabError::bad_request("payload_hash: the hash this consumer pulled"))?
        .to_owned();

    let held = store
        .snapshot()
        .room_deliveries
        .get(&op_id)
        .filter(|d| d.project == project && d.consumer == actor)
        .cloned()
        .filter(|d| d.pulled_ms.is_some());
    let Some(held) = held else {
        return Err(FabError::forbidden("this consumer pulled no such post"));
    };
    if held.payload_hash != payload_hash {
        return Err(FabError::payload_conflict(
            "not the payload this consumer pulled",
        ));
    }
    let now = now_ms();
    if held.state == "UNKNOWN" {
        if drop.is_some() {
            return Err(FabError::payload_conflict(
                "a pulled outcome remains UNKNOWN after unshare, never DROPPED",
            ));
        }
        if held
            .final_ack_deadline_ms
            .is_some_and(|deadline| now >= deadline)
        {
            return Err(FabError::with_details(
                ErrorCode::Expired,
                "room.final_ack_window_s ended; the pulled outcome remains UNKNOWN",
                json!({ "op": op_id, "state": "UNKNOWN" }),
            ));
        }
    }

    if let Some(row) = row_id {
        if held.state == "DELIVERED" {
            if held.row_id.as_deref() != Some(row) {
                return Err(FabError::payload_conflict(format!(
                    "delivered as row {}",
                    held.row_id.unwrap_or_default()
                )));
            }
            return Ok(json!({ "state": "DELIVERED", "row_id": row, "replayed": true }));
        }
        if held.state != "PENDING" && held.state != "UNKNOWN" {
            return Err(FabError::payload_conflict(format!("already {}", held.state)));
        }
        let delivery = store
            .snapshot_mut()
            .room_deliveries
            .get_mut(&op_id)
            .expect("delivery selected above");
        delivery.state = "DELIVERED".to_owned();
        delivery.row_id = Some(row.to_owned());
        delivery.reason = None;
        delivery.settled_ms = Some(now);
        store.commit()?;
        return Ok(json!({ "state": "DELIVERED", "row_id": row, "replayed": false }));
    }

    let reason = drop.expect("one of row_id/drop is present");
    if held.state != "PENDING" {
        if held.state == "DROPPED" && held.reason.as_deref() == Some(reason) {
            return Ok(json!({ "state": "DROPPED", "reason": reason, "replayed": true }));
        }
        return Err(FabError::payload_conflict(format!("already {}", held.state)));
    }
    let delivery = store
        .snapshot_mut()
        .room_deliveries
        .get_mut(&op_id)
        .expect("delivery selected above");
    delivery.state = "DROPPED".to_owned();
    delivery.reason = Some(reason.to_owned());
    delivery.settled_ms = Some(now);
    store.commit()?;
    Ok(json!({ "state": "DROPPED", "reason": reason, "replayed": false }))
}

// ---------------------------------------------------------------------------
// State leases: strictly rising fence_epoch
// ---------------------------------------------------------------------------

pub fn state_lease(
    store: &mut dyn FabStore,
    key: &str,
    owner: &str,
    ttl_secs: u64,
) -> Result<Value, FabError> {
    let ts = now_ms();
    let ttl_ms = ttl_secs.saturating_mul(1000);

    let next_fence = match store.snapshot().state_leases.get(key) {
        Some(existing)
            if existing.active && existing.expires_ms > ts && existing.owner != owner =>
        {
            return Err(FabError::with_details(
                ErrorCode::Conflict,
                format!(
                    "state lease '{key}' is currently held by '{}' at fence {}",
                    existing.owner, existing.fence_epoch
                ),
                json!({
                    "holder": existing.owner,
                    "fence_epoch": existing.fence_epoch,
                    "expires_ms": existing.expires_ms,
                }),
            ));
        }
        Some(existing) => existing.fence_epoch.saturating_add(1),
        None => 1,
    };

    let lease = StateLease {
        key: key.to_owned(),
        owner: owner.to_owned(),
        fence_epoch: next_fence,
        acquired_ms: ts,
        expires_ms: ts.saturating_add(ttl_ms),
        active: true,
        extra: BTreeMap::new(),
    };
    store
        .snapshot_mut()
        .state_leases
        .insert(key.to_owned(), lease.clone());
    store.commit()?;
    Ok(json!({ "lease": lease }))
}

pub fn state_renew(
    store: &mut dyn FabStore,
    key: &str,
    owner: &str,
    fence_epoch: u64,
    ttl_secs: u64,
) -> Result<Value, FabError> {
    let ts = now_ms();
    let ttl_ms = ttl_secs.saturating_mul(1000);
    let lease = store
        .snapshot_mut()
        .state_leases
        .get_mut(key)
        .ok_or_else(|| FabError::not_found(format!("state lease '{key}' not found")))?;

    if !lease.active || lease.expires_ms <= ts {
        return Err(FabError::new(
            ErrorCode::LeaseExpired,
            format!("state lease '{key}' is expired or released"),
        ));
    }
    if lease.owner != owner || lease.fence_epoch != fence_epoch {
        return Err(FabError::with_details(
            ErrorCode::Conflict,
            format!(
                "stale fence_epoch {fence_epoch} for state lease '{key}' (current: {} owned by '{}')",
                lease.fence_epoch, lease.owner
            ),
            json!({
                "expected_fence": lease.fence_epoch,
                "provided_fence": fence_epoch,
            }),
        ));
    }
    lease.expires_ms = ts.saturating_add(ttl_ms);
    let out = lease.clone();
    store.commit()?;
    Ok(json!({ "lease": out }))
}

pub fn state_release(
    store: &mut dyn FabStore,
    key: &str,
    owner: &str,
    fence_epoch: u64,
) -> Result<Value, FabError> {
    let lease = store
        .snapshot_mut()
        .state_leases
        .get_mut(key)
        .ok_or_else(|| FabError::not_found(format!("state lease '{key}' not found")))?;
    if lease.owner != owner || lease.fence_epoch != fence_epoch {
        return Err(FabError::with_details(
            ErrorCode::Conflict,
            format!(
                "cannot release state lease '{key}': fence/owner mismatch (current fence {})",
                lease.fence_epoch
            ),
            json!({
                "expected_fence": lease.fence_epoch,
                "provided_fence": fence_epoch,
            }),
        ));
    }
    lease.active = false;
    lease.expires_ms = now_ms();
    let out = lease.clone();
    store.commit()?;
    Ok(json!({ "released": true, "lease": out }))
}

// ---------------------------------------------------------------------------
// Notary witness: witness.put (with fork refusal) & witness.heads
// ---------------------------------------------------------------------------

pub fn witness_put(
    store: &mut dyn FabStore,
    stream: &str,
    seq: u64,
    prev_hash: &str,
    commit_hash: &str,
    signer: &str,
) -> Result<Value, FabError> {
    if seq == 0 {
        return Err(FabError::bad_request("witness seq must be >= 1"));
    }

    // Check existing history at this (stream, seq) for equivocation / fork.
    if let Some(history) = store.snapshot().witness_history.get(stream) {
        if let Some(existing) = history.iter().find(|h| h.seq == seq) {
            if existing.commit_hash == commit_hash && existing.prev_hash == prev_hash {
                return Ok(json!({
                    "head": existing,
                    "idempotent": true,
                }));
            }
            return Err(FabError::with_details(
                ErrorCode::ForkRefused,
                format!(
                    "witness fork refused on stream '{stream}' at seq {seq}: existing commit {} != {}",
                    existing.commit_hash, commit_hash
                ),
                json!({
                    "stream": stream,
                    "seq": seq,
                    "existing_commit": existing.commit_hash,
                    "attempted_commit": commit_hash,
                }),
            ));
        }
    }

    // Check continuity against current head.
    match store.snapshot().witness_heads.get(stream) {
        None => {
            if seq != 1 || prev_hash != ZERO_HASH {
                return Err(FabError::with_details(
                    ErrorCode::ForkRefused,
                    format!(
                        "initial witness entry on '{stream}' must have seq=1 and prev_hash=ZERO_HASH"
                    ),
                    json!({ "stream": stream, "seq": seq, "prev_hash": prev_hash }),
                ));
            }
        }
        Some(head) => {
            let expected_seq = head.seq.saturating_add(1);
            if seq != expected_seq || prev_hash != head.commit_hash {
                return Err(FabError::with_details(
                    ErrorCode::ForkRefused,
                    format!(
                        "witness fork refused on stream '{stream}': expected seq={expected_seq} prev_hash={}, got seq={seq} prev_hash={prev_hash}",
                        head.commit_hash
                    ),
                    json!({
                        "stream": stream,
                        "expected_seq": expected_seq,
                        "expected_prev_hash": head.commit_hash,
                        "got_seq": seq,
                        "got_prev_hash": prev_hash,
                    }),
                ));
            }
        }
    }

    let head = WitnessHead {
        stream: stream.to_owned(),
        seq,
        prev_hash: prev_hash.to_owned(),
        commit_hash: commit_hash.to_owned(),
        signer: signer.to_owned(),
        ts_ms: now_ms(),
        extra: BTreeMap::new(),
    };
    store
        .snapshot_mut()
        .witness_heads
        .insert(stream.to_owned(), head.clone());
    store
        .snapshot_mut()
        .witness_history
        .entry(stream.to_owned())
        .or_default()
        .push(head.clone());
    store.commit()?;
    Ok(json!({ "head": head, "idempotent": false }))
}

pub fn witness_heads(store: &dyn FabStore, stream: Option<&str>) -> Value {
    match stream {
        Some(s) => json!({ "head": store.snapshot().witness_heads.get(s) }),
        None => json!({ "heads": store.snapshot().witness_heads }),
    }
}
