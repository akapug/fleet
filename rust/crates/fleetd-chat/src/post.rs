//! Posting operations: `post`, `reply`, `dm` and `machine_row`.

use crate::error::{ChatError, Result};
use crate::store::{
    dm_room, is_machine, is_verify_sender, now_ts, payload_for, sign_row, ChatStore,
};
use crate::types::ChatRow;
use fleetd_infra::crypto;
use fleetd_infra::ownerwords::Sender;
use std::collections::BTreeSet;
use std::fs::OpenOptions;

/// Options for posting a row to a room.
#[derive(Debug, Clone, Default)]
pub struct PostOptions {
    pub sign_seed: Option<[u8; 32]>,
    pub origin: Option<String>,
    pub idem_key: Option<String>,
    pub ts_override: Option<String>,
    pub row_key: Option<String>,
    pub next: Option<String>,
    pub tagged: Option<serde_json::Value>,
    pub ambient: bool,
    /// What a dispatch row asks (`build` or `review`), carried as the row's top-level `kind` field: reach clocks only a review.
    pub kind: Option<String>,
    /// He types it in his signed-in console, or says it by phone: kept in the record of his words before the row is written, so whoever is woken by
    /// the row finds it proven (`ownerproof::typed_record`).
    pub typed: Option<Typed>,
    /// Where another system's words come from; what it does to a row stands in `foreign_row`.
    pub foreign: Option<serde_json::Value>,
    /// Where he wrote it, on his row from a shared room of this Fleet ([`his_row`]): told to the reader (`render::shared_note`), and no proof of anything.
    pub shared: Option<serde_json::Value>,
}

/// Where a message he types in his console goes and comes from, as `ownerproof::keep_typed` keeps it.
#[derive(Debug, Clone)]
pub struct Typed {
    /// The seat of a private message; None in a room.
    pub to: Option<String>,
    pub from: Sender,
}

/// Extract `@mentions` from message text outside code spans (lowercased, deduplicated, preserving order).
/// Reuses `address::addressee_tokens` so leading-punctuation prose fragments (`@-notification`, `@-address`)
/// and email addresses (`x@y`) never mint recipients.
pub fn extract_mentions(text: &str) -> Vec<String> {
    let clean = crate::address::strip_code_spans(text);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for token in crate::address::addressee_tokens(&clean) {
        let tok = token.trim_end_matches('.');
        if crate::names::is_seat_token(tok) {
            let norm = tok.to_lowercase();
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }
    out
}

/// Generate a deterministic-length 12-hex row ID.
pub fn make_row_id(room: &str, ts: &str, from: &str, text: &str) -> String {
    let nonce = crypto::random_bytes::<8>()
        .map(|b| crypto::hex_encode(&b))
        .unwrap_or_else(|_| "0000000000000000".into());
    let material = format!("{room}|{ts}|{from}|{text}|{nonce}");
    crypto::hex_encode(&crypto::blake3_hash(material.as_bytes()))[..12].to_string()
}

pub fn keyed_id(who: &str, key: &str) -> String {
    crypto::sha256_hex(format!("machine_row\0{who}\0{key}").as_bytes())[..12].to_string()
}

pub fn keyed_id_for_room(room: &str, who: &str, key: &str) -> String {
    if room.starts_with(crate::store::DM_PREFIX) {
        crypto::sha256_hex(format!("machine_row\0{who}\0{room}\0{key}").as_bytes())[..12]
            .to_string()
    } else {
        keyed_id(who, key)
    }
}

fn keyed_rows_match(prior: &ChatRow, candidate: &ChatRow) -> bool {
    prior.from == candidate.from
        && prior.text == candidate.text
        && prior.reply_to == candidate.reply_to
        && prior.rts == candidate.rts
        && prior.rfrom == candidate.rfrom
        && prior.rtext == candidate.rtext
        && prior.react == candidate.react
        && prior.un == candidate.un
        && prior.tts == candidate.tts
        && prior.tfrom == candidate.tfrom
        && prior.vlane == candidate.vlane
        && prior.vtip == candidate.vtip
        && prior.vrid == candidate.vrid
        && prior.vref == candidate.vref
        && prior.origin == candidate.origin
        && prior.foreign == candidate.foreign
        && prior.extra.get("meld_marker") == candidate.extra.get("meld_marker")
        && prior.extra.get(crate::tags::FIELD) == candidate.extra.get(crate::tags::FIELD)
        && payload_for(prior) == payload_for(candidate)
}

fn sync_room_data(path: &std::path::Path) -> Result<()> {
    let mut open = OpenOptions::new();
    open.write(true);
    let file = fleetd_infra::fs::open_no_follow(path, &mut open, true)?;
    if !file.metadata()?.is_file() {
        return Err(ChatError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        )));
    }
    file.sync_data()?;
    Ok(())
}

/// Route (`restroute::stamp`: a row addressed to a resting seat gains its lead, or a DM lane's row is stamped for its
/// lead's copy), sign (outside lock), then under exclusive OS room lock: check idempotency (`KeyReused` on mismatch,
/// fsync + return existing row on match), stamp `ksig.at`, append durably, and write the lead's copy of a routed DM.
pub(crate) fn commit_row(
    store: &ChatStore,
    resolved: &str,
    mut row: ChatRow,
    opts: &PostOptions,
) -> Result<ChatRow> {
    store.may_write()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    crate::restroute::stamp(store, resolved, &mut row, now);
    if let Some(ref seed) = opts.sign_seed {
        sign_row(&mut row, seed)?;
    }
    let Some(typed) = &opts.typed else { return write_row(store, resolved, row, opts) };
    let (settings, id, text) = (store.settings(), row.id.clone().unwrap_or_default(), row.text.clone().unwrap_or_default());
    // A record that does not write holds no message back: the console asks again after the post, and says so.
    let kept = crate::ownerproof::keep_typed(store, &settings, &row, resolved, &text, typed) == Ok(true);
    let out = write_row(store, resolved, row, opts);
    if kept && !out.as_ref().is_ok_and(|row| row.id.as_deref() == Some(id.as_str())) {
        if let Err(why) = crate::ownerproof::withdraw_typed(store, &settings, &id) {
            eprintln!("chat: the message {id} was not written, and the record of the owner's words still holds it: {why}");
        }
    }
    out
}

/// The operation key of the chat row that his message in a room this Fleet keeps itself becomes, by the `fresh` of its id there.
fn home_key(fresh: &str) -> String { format!("shared-room/{fresh}") }
/// The `fresh` that ends the id of a row this home made, `e12-FRESH`.
fn fresh_of(event: &str) -> Option<&str> {
    let (n, fresh) = event.strip_prefix('e')?.split_once('-')?;
    (!n.is_empty() && !fresh.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(fresh)
}
/// The id that his message `event` of a shared room has as a chat row here; the record of his words names it by that.
pub fn home_row_id(owner: &str, event: &str) -> Option<String> { Some(keyed_id(&owner.to_lowercase(), &home_key(fresh_of(event)?))) }

/// He types `text` into `room`, which this Fleet keeps itself. `say` asks the room for a row under `fresh`, and says with its
/// answer whether that row stands, or may. The record holds his words before the room does, as in [`commit_row`], for a line
/// may bring them to an agent at once; it is taken back when the row does not stand. After a kill in between it stands alone
/// and proves no row: `fresh` is gone with the program, and the record does not tell it.
pub fn typed_at_home<T>(store: &ChatStore, owner: &str, room: &str, text: &str, typed: &Typed, fresh: &str, say: impl FnOnce() -> (T, bool)) -> T {
    let (settings, id) = (store.settings(), keyed_id(&owner.to_lowercase(), &home_key(fresh)));
    let row = ChatRow { id: Some(id.clone()), ..ChatRow::new(now_ts(), owner, text) };
    let kept = crate::ownerproof::keep_typed(store, &settings, &row, room, text, typed) == Ok(true);
    let (said, stands) = say();
    if kept && !stands {
        if let Err(why) = crate::ownerproof::withdraw_typed(store, &settings, &id) {
            eprintln!("chat: the message {id} was not written, and the record of the owner's words still holds it: {why}");
        }
    }
    said
}

/// The owner's name, and the key of his row here, when the record on this disk holds that he typed these very `words` in `room`
/// on a signed-in device of his, as the row `event` of the home this Fleet keeps. Ask it only for what came over the line to
/// ourselves: another home can give a row any id.
pub fn his_words(store: &ChatStore, room: &str, event: &str, words: &str) -> Option<(String, String)> {
    let (settings, key) = (store.settings(), home_key(fresh_of(event)?));
    let mut owners = crate::needs_act::owner_names(&settings).into_iter();
    owners.find(|owner| crate::ownerproof::typed_at(&settings, &keyed_id(owner, &key), words, Some(room)).is_some()).map(|owner| (owner, key))
}

/// The row an agent here gets for [`his_words`], in `place`: the one that an ordinary room would hold, once, whomever of ours
/// he called with it. Its id is the one the record names, so every reader proves it as it proves what he types there.
/// `shared`: the room and project he wrote in, and what he answered (`render::shared_note`).
pub fn his_row(store: &ChatStore, place: &str, (owner, key): (String, String), words: &str, shared: serde_json::Value) -> Result<ChatRow> {
    post(store, place, &owner, words, &PostOptions { origin: Some("web".into()), row_key: Some(key), shared: Some(shared), ..PostOptions::default() })
}

/// Whether `row` asks an agent here something from a room elsewhere: what fleetd-line writes, by [`foreign_row`] or [`his_row`].
pub(crate) fn from_a_room_elsewhere(row: &crate::render::Row) -> bool {
    let relayed = row.get("from").and_then(serde_json::Value::as_str) == Some(RELAY) && row.get("foreign").is_some_and(|f| f["service"] == "room");
    relayed || row.contains_key("shared")
}

/// The locked half of [`commit_row`].
fn write_row(store: &ChatStore, resolved: &str, mut row: ChatRow, opts: &PostOptions) -> Result<ChatRow> {
    let lock = store.room_lock(resolved)?;
    let room_path = store.room_path(resolved);

    if opts.row_key.is_some() || opts.idem_key.is_some() {
        let wanted_id = opts.row_key.is_some().then_some(row.id.as_deref()).flatten();
        let mut prior = crate::span_index::find_prior_for_commit_path(
            &room_path,
            wanted_id,
            opts.idem_key.as_deref(),
        )?;
        if matches!(prior, crate::span_index::CommitPrior::None)
            && resolved.starts_with(crate::store::DM_PREFIX)
        {
            if let Some(key) = opts.row_key.as_deref() {
                let legacy = keyed_id(&row.from, key);
                if Some(legacy.as_str()) != wanted_id {
                    prior = crate::span_index::find_prior_for_commit_path(
                        &room_path,
                        Some(&legacy),
                        None,
                    )?;
                }
            }
        }
        match prior {
            crate::span_index::CommitPrior::ByRowKey(prior) => {
                if !keyed_rows_match(&prior, &row) {
                    return Err(ChatError::KeyReused(format!(
                        "chat.post: operation key for row {} was already used with other words; nothing was written",
                        row.id.unwrap_or_default()
                    )));
                }
                sync_room_data(&room_path)?;
                return Ok(*prior);
            }
            crate::span_index::CommitPrior::ByIdemKey(prior) => {
                if !keyed_rows_match(&prior, &row) {
                    let key = opts.idem_key.as_deref().unwrap_or_default();
                    return Err(ChatError::KeyReused(format!(
                        "operation key {key:?} in {resolved} was already used with other words; nothing was written"
                    )));
                }
                sync_room_data(&room_path)?;
                return Ok(*prior);
            }
            crate::span_index::CommitPrior::None => {}
        }
    }

    store.append_row_locked(resolved, &mut row, opts.idem_key.is_some() || opts.row_key.is_some())?;
    drop(lock);
    if let Ok(serde_json::Value::Object(stored)) = serde_json::to_value(&row) {
        if let Some(Err(e)) = crate::restroute::deliver(store, resolved, &stored) {
            eprintln!("chat: the copy of row {} for its resting addressee's lead was not written: {e}", row.id.as_deref().unwrap_or("?"));
        }
    }
    Ok(row)
}

/// Post a plain message to `room` (checking idempotency under room lock if `idem_key` is set).
pub fn post(
    store: &ChatStore,
    room: &str,
    from: &str,
    text: &str,
    opts: &PostOptions,
) -> Result<ChatRow> {
    post_with_meld_marker(store, room, from, text, opts, None)
}

fn post_with_meld_marker(
    store: &ChatStore,
    room: &str,
    from: &str,
    text: &str,
    opts: &PostOptions,
    meld_marker: Option<&str>,
) -> Result<ChatRow> {
    let from = from.trim();
    if from.is_empty() {
        return Err(ChatError::InvalidInput("sender `from` cannot be empty".into()));
    }
    if text.trim().is_empty() {
        return Err(ChatError::InvalidInput("message `text` cannot be empty".into()));
    }
    let resolved = store.resolve_dm_target(room)?;
    match crate::shared_rooms::room_status(&store.settings(), &resolved) {
        crate::shared_rooms::RoomStatus::Bad(why) => return Err(ChatError::InvalidInput(why)),
        crate::shared_rooms::RoomStatus::Shared(_) => {
            if meld_marker.is_some() {
                return Err(ChatError::InvalidInput(format!(
                    "fleet chat: #{resolved} is a shared room; meld rows are not allowed in shared rooms."
                )));
            }
            if is_machine(from) {
                return Err(ChatError::InvalidInput(format!(
                    "fleet chat: #{resolved} is a shared room; machine rows are not allowed in shared rooms."
                )));
            }
            return Err(ChatError::InvalidInput(format!(
                "fleet chat: #{resolved} is a shared room; posts must go through the shared-room gate."
            )));
        }
        crate::shared_rooms::RoomStatus::Ordinary => {}
    }
    let ts = opts.ts_override.clone().unwrap_or_else(now_ts);
    let mut row = ChatRow::new(&ts, from, text);
    row.id = Some(match &opts.row_key {
        Some(key) => keyed_id_for_room(&resolved, from, key),
        None => make_row_id(&resolved, &ts, from, text),
    });
    let mentions = extract_mentions(text);
    if !mentions.is_empty() {
        row.to = Some(mentions);
    }
    row.origin = opts.origin.clone();
    row.foreign = opts.foreign.clone();
    row.idem_key = opts.idem_key.clone();
    if let Some(next) = &opts.next {
        row.extra
            .insert("next".into(), serde_json::Value::String(next.clone()));
    }
    if let Some(tagged) = &opts.tagged {
        row.extra.insert(crate::tags::FIELD.into(), tagged.clone());
    }
    if let Some(shared) = &opts.shared {
        row.extra.insert("shared".into(), shared.clone());
    }
    if opts.ambient {
        row.extra.insert("ambient".into(), serde_json::Value::Bool(true));
    }
    if let Some(kind) = &opts.kind {
        row.extra.insert("kind".into(), serde_json::Value::String(kind.clone()));
    }
    if let Some(marker) = meld_marker {
        row.extra
            .insert("meld_marker".into(), serde_json::Value::String(marker.to_owned()));
    }
    commit_row(store, &resolved, row, opts)
}

/// The row `reference` names in room `resolved`, also when a rotation has cut it from the room's file.
fn standing_row(store: &ChatStore, resolved: &str, reference: &str) -> Result<Option<ChatRow>> {
    let held = crate::span_index::find_reply_target_path(&store.room_path(resolved), reference)?;
    Ok(held.or_else(|| crate::rotate::find_rotated_reply_target(store, resolved, reference)))
}

/// Who writes the rows of a room that lives on another computer (fleetd-line).
pub const RELAY: &str = "room-relay";

/// The row that `who` wrote in `room` under its operation key `key`, if it stands.
pub fn keyed_row(store: &ChatStore, room: &str, who: &str, key: &str) -> Result<Option<ChatRow>> {
    let resolved = store.resolve_dm_target(room)?;
    standing_row(store, &resolved, &keyed_id_for_room(&resolved, who, key))
}

/// A person's words from a room of another computer, written by [`RELAY`] and signed by this machine. `foreign` says where
/// they come from, as `fleet chat post --foreign-*` does: every reader takes them for a quotation, never for an agent's or
/// the owner's own.
pub fn foreign_row(store: &ChatStore, room: &str, text: &str, machine_seed: &[u8; 32], key: &str, foreign: serde_json::Value) -> Result<ChatRow> {
    let opts = PostOptions { foreign: Some(foreign), ..machine_options(RELAY, Some(machine_seed), Some(key), None)? };
    post(store, room, RELAY, text, &opts)
}

/// Reply to an existing row (by row ID or timestamp) in `room`.
pub fn reply(
    store: &ChatStore,
    room: &str,
    from: &str,
    reply_to_id: &str,
    text: &str,
    opts: &PostOptions,
) -> Result<ChatRow> {
    let from = from.trim();
    if from.is_empty() {
        return Err(ChatError::InvalidInput("sender `from` cannot be empty".into()));
    }
    if text.trim().is_empty() {
        return Err(ChatError::InvalidInput("message `text` cannot be empty".into()));
    }
    let resolved = store.resolve_dm_target(room)?;
    match crate::shared_rooms::room_status(&store.settings(), &resolved) {
        crate::shared_rooms::RoomStatus::Bad(why) => return Err(ChatError::InvalidInput(why)),
        crate::shared_rooms::RoomStatus::Shared(_) => {
            return Err(ChatError::InvalidInput(format!(
                "fleet chat: #{resolved} is a shared room; replies must go through the shared-room gate."
            )));
        }
        crate::shared_rooms::RoomStatus::Ordinary => {}
    }
    let target = standing_row(store, &resolved, reply_to_id)?
        .ok_or_else(|| ChatError::NotFound(format!("reply target {reply_to_id} not found in {resolved}")))?;

    let ts = opts.ts_override.clone().unwrap_or_else(now_ts);
    let mut row = ChatRow::new(&ts, from, text);
    row.id = Some(make_row_id(&resolved, &ts, from, text));
    row.reply_to = target
        .id
        .clone()
        .or_else(|| (!target.ts.is_empty()).then(|| target.ts.clone()));
    if !target.ts.is_empty() {
        row.rts = Some(target.ts.clone());
    }
    if !target.from.is_empty() {
        row.rfrom = Some(target.from.clone());
    }
    row.rtext = target.text.clone();
    let mut mentions = extract_mentions(text);
    let parent_from = target.from.trim().to_lowercase();
    if !parent_from.is_empty() && !mentions.contains(&parent_from) {
        mentions.push(parent_from);
    }
    if !mentions.is_empty() {
        row.to = Some(mentions);
    }
    row.origin = opts.origin.clone();
    row.idem_key = opts.idem_key.clone();

    commit_row(store, &resolved, row, opts)
}

/// Send a DM to `recipient` (automatically resolves `.dm-redirect` chains).
pub fn dm(
    store: &ChatStore,
    recipient: &str,
    from: &str,
    text: &str,
    opts: &PostOptions,
) -> Result<(String, ChatRow)> {
    let from = from.trim();
    if from.is_empty() {
        return Err(ChatError::InvalidInput("sender `from` cannot be empty".into()));
    }
    if text.trim().is_empty() {
        return Err(ChatError::InvalidInput("message `text` cannot be empty".into()));
    }
    if recipient.trim().is_empty() {
        return Err(ChatError::InvalidInput("DM `recipient` cannot be empty".into()));
    }
    let lane = dm_room(recipient);
    let resolved = store.resolve_dm_target(&lane)?;
    let ts = opts.ts_override.clone().unwrap_or_else(now_ts);
    let mut row = ChatRow::new(&ts, from, text);
    row.id = Some(match &opts.row_key {
        Some(key) => keyed_id_for_room(&resolved, from, key),
        None => make_row_id(&resolved, &ts, from, text),
    });
    let mut mentions = extract_mentions(text);
    let recip_norm = recipient.trim().to_lowercase();
    if !recip_norm.is_empty() && !mentions.contains(&recip_norm) {
        mentions.insert(0, recip_norm);
    }
    row.to = Some(mentions);
    row.origin = opts.origin.clone();
    row.idem_key = opts.idem_key.clone();
    // A lane row says whose it is, as `fleet chat dm` stamps it: without the field only words that name the agent reach its turn.
    row.extra.insert("dm".into(), recipient.trim().into());

    let row = commit_row(store, &resolved, row, opts)?;
    Ok((resolved, row))
}

pub fn machine_row(
    store: &ChatStore,
    room: &str,
    subsystem: &str,
    text: &str,
    machine_seed: Option<&[u8; 32]>,
    key: Option<&str>,
) -> Result<ChatRow> {
    machine_row_next(store, room, subsystem, text, machine_seed, key, None)
}

#[allow(clippy::too_many_arguments)]
pub fn machine_row_sealed(
    store: &ChatStore,
    room: &str,
    subsystem: &str,
    text: &str,
    machine_seed: Option<&[u8; 32]>,
    key: Option<&str>,
    tagged: Option<serde_json::Value>,
    ambient: bool,
) -> Result<ChatRow> {
    if let Some(field) = &tagged {
        if crate::tags::sealed_of(text).as_ref() != Some(field) {
            return Err(ChatError::InvalidInput(
                "machine_row: a sealed form is the one its text opens with".into(),
            ));
        }
    }
    let mut opts = machine_options(subsystem, machine_seed, key, None)?;
    opts.tagged = tagged;
    opts.ambient = ambient;
    post(store, room, subsystem, text, &opts)
}

#[allow(clippy::too_many_arguments)]
pub fn machine_row_meld(
    store: &ChatStore,
    room: &str,
    subsystem: &str,
    text: &str,
    machine_seed: Option<&[u8; 32]>,
    key: Option<&str>,
    meld_marker: Option<&str>,
    tagged: Option<serde_json::Value>,
) -> Result<ChatRow> {
    if let Some(marker) = meld_marker {
        if crate::postop::sealed_marker(text).as_deref() != Some(marker) {
            return Err(ChatError::InvalidInput(
                "machine_row: a meld marker is the one its row's text ends with".into(),
            ));
        }
    }
    if let Some(field) = &tagged {
        if crate::tags::sealed_of(text).as_ref() != Some(field) {
            return Err(ChatError::InvalidInput(
                "machine_row: a sealed form is the one its text opens with".into(),
            ));
        }
    }
    let mut opts = machine_options(subsystem, machine_seed, key, None)?;
    opts.tagged = tagged;
    post_with_meld_marker(store, room, subsystem, text, &opts, meld_marker)
}

pub fn machine_row_next(
    store: &ChatStore,
    room: &str,
    subsystem: &str,
    text: &str,
    machine_seed: Option<&[u8; 32]>,
    key: Option<&str>,
    next: Option<&str>,
) -> Result<ChatRow> {
    let opts = machine_options(subsystem, machine_seed, key, next)?;
    post(store, room, subsystem, text, &opts)
}

/// A page must both wake the recipient and stay in their inbox until acknowledged. A plain
/// machine row in a DM room has neither the private routing field nor the sealed obligation.
pub fn machine_page(store: &ChatStore, subsystem: &str, recipient: &str, text: &str, key: &str, machine_seed: Option<&[u8; 32]>) -> Result<ChatRow> {
    let opts = machine_options(subsystem, machine_seed, Some(key), None)?;
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    let seat = crate::postop::Poster::require_joined(store, recipient, &rows, failed).map_err(ChatError::InvalidInput)?;
    let room = dm_room(&seat);
    if seat == subsystem || store.resolve_dm_target(&room)? != room {
        return Err(ChatError::InvalidInput("page recipient is the sender or its DM lane was redirected".into()));
    }
    // Seal only this exact ask, never other markup from a remembered page or a build log.
    let field = serde_json::json!([{"tag":"ask", "attrs":{
        "id":key, "of":recipient, "wants":format!("{}{key}", crate::tags::PAGE_WANTS)
    }}]);
    if key.is_empty() || crate::tags::sealed_of(text).as_ref() != Some(&field) {
        return Err(ChatError::InvalidInput("page must be one obligation for this recipient and key".into()));
    }
    let mut row = ChatRow::new(now_ts(), subsystem, text);
    row.id = Some(keyed_id_for_room(&room, subsystem, key));
    row.origin = opts.origin.clone();
    row.extra.insert("dm".into(), seat.clone().into());
    row.extra.insert(crate::tags::FIELD.into(), field.clone());
    let stored = commit_row(store, &room, row, &opts)?;
    if stored.extra.get("dm").and_then(|v| v.as_str()) != Some(seat.as_str()) || stored.extra.get(crate::tags::FIELD) != Some(&field) {
        return Err(ChatError::KeyReused("prior row is not the requested page".into()));
    }
    Ok(stored)
}

pub(crate) fn machine_options(subsystem: &str, machine_seed: Option<&[u8; 32]>, key: Option<&str>, next: Option<&str>) -> Result<PostOptions> {
    if !is_machine(subsystem) {
        return Err(ChatError::InvalidInput(format!(
            "{subsystem:?} is not a registered machine subsystem"
        )));
    }
    if is_verify_sender(subsystem) && machine_seed.is_none() {
        return Err(ChatError::SigningRequired(format!(
            "VERIFY subsystem {subsystem:?} cannot post unsigned"
        )));
    }
    Ok(PostOptions {
        sign_seed: machine_seed.copied(),
        origin: Some("fleetd".into()),
        row_key: key.map(str::to_owned),
        next: next.map(str::to_owned),
        ..Default::default()
    })
}


/// Expand an emoji literal or `:shortcode:` into its canonical Unicode emoji string.
pub fn expand_emoji(code: &str) -> std::result::Result<String, String> {
    let raw = code.trim();
    let e = if !raw.chars().any(|c| (c as u32) > 127) {
        let wrapped = if raw.starts_with(':') { raw.to_string() } else { format!(":{}:", raw.trim_matches(':')) };
        crate::emoji::expand(&wrapped)
    } else {
        raw.to_string()
    };
    if e.is_empty() || e.chars().count() > 8 || e.chars().any(|c| (c as u32) < 128) {
        return Err(format!("unknown emoji '{code}'"));
    }
    Ok(e)
}

pub fn owner_react(
    store: &ChatStore,
    room: &str,
    row_id: &str,
    code: &str,
    who: &str,
) -> std::result::Result<serde_json::Value, String> {
    match crate::shared_rooms::room_status(&store.settings(), room) {
        crate::shared_rooms::RoomStatus::Bad(why) => return Err(why),
        crate::shared_rooms::RoomStatus::Shared(_) => {
            return Err(format!("fleet chat: #{} is a shared room; reactions are not allowed in shared rooms.", crate::store::slug(room)));
        }
        crate::shared_rooms::RoomStatus::Ordinary => {}
    }
    let e = expand_emoji(code)?;
    let guard = store.room_lock(room).map_err(|err| format!("room lock: {err}"))?;
    let (target, on) = match crate::span_index::owner_react_target_and_state_path(
        &store.room_path(room),
        row_id,
        &e,
        who,
    ) {
        Ok(Some(Some(pair))) => pair,
        Ok(Some(None)) => return Err(format!("no row {row_id} in {room}")),
        Ok(None) | Err(_) => {
            let checked = crate::rows::read_checked(store, room);
            if checked.fault.as_deref() == Some("unreadable") {
                return Err(format!("the room index can't answer for {room} yet; nothing was written"));
            }
            let target = checked.rows.iter().rev().find(|r| {
                r.get("id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| id == row_id || id.starts_with(row_id))
            });
            let Some(target) = target.cloned() else {
                return Err(format!("no row {row_id} in {room}"));
            };
            let tts = target.get("ts").cloned().unwrap_or(serde_json::Value::Null);
            let tfrom = target.get("from").cloned().unwrap_or(serde_json::Value::Null);
            let mut on = false;
            for r in &checked.rows {
                if r.get("react").and_then(serde_json::Value::as_str) == Some(e.as_str())
                    && r.get("from").and_then(serde_json::Value::as_str) == Some(who)
                    && r.get("tts") == Some(&tts)
                    && r.get("tfrom") == Some(&tfrom)
                {
                    on = !crate::render::truthy(r.get("un"));
                }
            }
            (target, on)
        }
    };
    if target.get("react").is_some_and(|v| !v.is_null() && v != &serde_json::Value::Bool(false)) {
        return Err(format!("row {row_id} is not a message"));
    }
    let tts = target.get("ts").cloned().unwrap_or(serde_json::Value::Null);
    let tfrom = target.get("from").cloned().unwrap_or(serde_json::Value::Null);
    let mut row = serde_json::json!({"ts": now_ts(), "from": who, "react": e, "tts": tts, "tfrom": tfrom});
    if on {
        row["un"] = serde_json::Value::Bool(true);
    }
    let mut chat_row: ChatRow = serde_json::from_value(row.clone())
        .map_err(|err| format!("reaction row: {err}"))?;
    store
        .append_row_locked(room, &mut chat_row, false)
        .map_err(|err| format!("append reaction: {err}"))?;
    drop(guard);
    Ok(row)
}

#[cfg(test)]
mod failopen_hardening_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let suffix = crypto::hex_encode(&crypto::random_bytes::<6>().unwrap_or([0x41; 6]));
            let dir = std::env::temp_dir().join(format!("fleet-failopen-post-{tag}-{suffix}"));
            fs::create_dir_all(dir.join("chat")).unwrap();
            fs::create_dir_all(dir.join("global")).unwrap();
            Self(dir)
        }

        fn store(&self) -> ChatStore {
            let store = ChatStore::new(self.0.join("chat"), self.0.join("global"));
            store.ensure_dirs().unwrap();
            store
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn row_key_retry_fails_closed_when_room_unwritable() {
        let scratch = Scratch::new("row-key");
        let store = scratch.store();
        let opts = PostOptions {
            row_key: Some("op-rk-1".into()),
            ts_override: Some("2026-12-10T08:00:00Z".into()),
            ..Default::default()
        };
        let first = post(&store, "ops", "alice", "hello", &opts).unwrap();
        let room_file = store.room_path("ops");
        fs::set_permissions(&room_file, fs::Permissions::from_mode(0o444)).unwrap();
        let retry = post(&store, "ops", "alice", "hello", &opts);
        let _ = fs::set_permissions(&room_file, fs::Permissions::from_mode(0o600));
        assert!(
            matches!(retry, Err(ChatError::Io(_))),
            "row_key retry must fail closed on EACCES instead of swallowing sync open error (first={first:?}, retry={retry:?})"
        );
    }

    #[test]
    fn idem_key_retry_fails_closed_when_room_unwritable() {
        let scratch = Scratch::new("idem-key");
        let store = scratch.store();
        let opts = PostOptions {
            idem_key: Some("op-idem-1".into()),
            ts_override: Some("2026-12-10T08:00:00Z".into()),
            ..Default::default()
        };
        let first = post(&store, "ops", "alice", "hello", &opts).unwrap();
        let room_file = store.room_path("ops");
        fs::set_permissions(&room_file, fs::Permissions::from_mode(0o444)).unwrap();
        let retry = post(&store, "ops", "alice", "hello", &opts);
        let _ = fs::set_permissions(&room_file, fs::Permissions::from_mode(0o600));
        assert!(
            matches!(retry, Err(ChatError::Io(_))),
            "idem_key retry must fail closed on EACCES instead of swallowing sync open error (first={first:?}, retry={retry:?})"
        );
    }

    #[test]
    fn sync_room_data_rejects_symlink_and_non_regular() {
        let scratch = Scratch::new("sync-room");
        let real = scratch.0.join("real.jsonl");
        fs::write(&real, b"{}\n").unwrap();
        let link = scratch.0.join("link.jsonl");
        symlink(&real, &link).unwrap();
        let dir = scratch.0.join("subdir");
        fs::create_dir_all(&dir).unwrap();

        assert!(matches!(sync_room_data(&link), Err(ChatError::Io(_))));
        assert!(matches!(
            sync_room_data(Path::new("/dev/null")),
            Err(ChatError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert!(matches!(sync_room_data(&dir), Err(ChatError::Io(_))));
        assert!(sync_room_data(&real).is_ok());
    }

    #[test]
    fn machine_row_meld_lands_valid_marker_and_refuses_mismatch() {
        let scratch = Scratch::new("meld-marker");
        let store = scratch.store();
        let seed = crate::machinekey::ensure(&store.global_dir).unwrap();
        let text = "[MELD e:1795441961] PROBLEM: task/22881 AUTO_TASK task/22881 [HOLD]";
        let row = machine_row_meld(
            &store,
            "meld-12908",
            "auto-meld",
            text,
            Some(&seed),
            Some("auto-meld/meld-12908/invite/1/0"),
            Some("HOLD"),
            None,
        )
        .unwrap();
        assert_eq!(row.extra.get("meld_marker").and_then(|v| v.as_str()), Some("HOLD"));
        assert_eq!(row.from, "auto-meld");
        assert!(matches!(
            machine_row_meld(
                &store,
                "meld-12908b",
                "auto-meld",
                "[MELD e:1] no marker here",
                Some(&seed),
                Some("k1"),
                Some("HOLD"),
                None,
            ),
            Err(ChatError::InvalidInput(_))
        ));
        assert!(matches!(
            machine_row_meld(
                &store,
                "meld-12908c",
                "auto-meld",
                "[MELD e:1] ends [HOLD]",
                Some(&seed),
                Some("k2"),
                Some("YIELD"),
                None,
            ),
            Err(ChatError::InvalidInput(_))
        ));
    }

    #[test]
    fn extract_mentions_rejects_hyphen_prose_fragments_and_code_spans() {
        let prose = "owner @-notification LIVE on main; check @-address and `@inline` and\n```\n@fenced\n```\nfor @worker-a.";
        assert_eq!(extract_mentions(prose), vec!["worker-a".to_string()]);
        assert_eq!(
            extract_mentions("(@Alice), [@Bob]! email x@y @-no @.dot @_under"),
            vec!["alice".to_string(), "bob".to_string()]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owner_react_uses_span_index_instead_of_rereading_oversized_room() {
        let scratch = Scratch::new("react-span");
        let store = scratch.store();
        // Cap chat.rows_hold_bytes below the room's parsed heap so rows::read_checked cannot hold it.
        fs::write(store.global_dir.join("settings.json"), r#"{"chat.rows_hold_bytes": 262144}"#).unwrap();
        let room_path = store.room_path("oversized");
        let pad = "p".repeat(1600);
        let mut body = String::with_capacity(2_200_000);
        for i in 0..1200 {
            body.push_str(&format!(
                "{}\n",
                serde_json::json!({"ts": "2026-12-26T01:00:00Z", "from": "seat-a", "id": format!("r{i:011}"), "text": pad})
            ));
        }
        body.push_str(&format!(
            "{}\n",
            serde_json::json!({"ts": "2026-12-26T01:01:00Z", "from": "seat-a", "id": "deadbeef1234", "text": "target row"})
        ));
        fs::write(&room_path, &body).unwrap();

        // First toggle warms span_index (or cold-reads once) and turns 👍 on.
        let r1 = owner_react(&store, "oversized", "deadbeef1234", "thumbsup", "owner").unwrap();
        assert_eq!(r1.get("react").and_then(|v| v.as_str()), Some("👍"));
        assert!(r1.get("un").is_none());

        // Second toggle must reuse span_index O(delta) + react_ords instead of re-reading >2 MiB cold.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let r2 = owner_react(&store, "oversized", "deadbeef1234", "thumbsup", "owner").unwrap();
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(r2.get("un"), Some(&serde_json::Value::Bool(true)), "second toggle must set un=true");
        assert!(
            delta < 256 * 1024,
            "warm owner_react on oversized {}-byte room read {delta} B (expected < 256 KiB via span_index)",
            body.len()
        );
    }
}

