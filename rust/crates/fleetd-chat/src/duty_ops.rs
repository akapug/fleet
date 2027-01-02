
use crate::agreement::{self, BlockSubmission};
use crate::duty::{
    map_err, opt_bool, opt_str, opt_u64, opt_usize, req_str, resolve_seat, ChatDuty,
};
use crate::meld;
use crate::nativejoin::{WaitAuthority, WaitFence};
use crate::read::list_rooms;
use crate::store::{slug, DM_PREFIX};
use crate::wait::{self, WaitRequest};
use fleetd_infra::duty::{Call, Refusal};
use serde_json::{json, Map, Value};

pub(crate) fn caller_has_capability(call: &Call<'_>, cap: &str) -> bool {
    call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| matches!(v.as_str(), Some(s) if s == cap || s == "*")))
}

/// Whether the caller's key carries the mark of one that only reads.
pub(crate) fn caller_only_reads(call: &Call<'_>) -> bool {
    let held = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array);
    held.is_some_and(|held| fleetd_seats::identity::only_reads(&held.iter().filter_map(Value::as_str).collect::<Vec<_>>()))
}

/// The writer refused a row this front had already taken: the sender gets one row in its own lane.
pub(crate) fn tell_not_delivered(store: &crate::store::ChatStore, wake: &crate::wait::WakePlane, seat: &str, row: &Value, why: &str) {
    let word = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
    let to = [word("dm_display"), word("dm"), word("room")].into_iter().find(|s| !s.is_empty()).unwrap_or("its room");
    let why = why.strip_prefix("fleet chat: ").unwrap_or(why).split("\n").next().unwrap_or("");
    let first: String = word("text").lines().next().unwrap_or("").chars().take(200).collect();
    let note = json!({"ts": crate::readop::epoch_ts(crate::readop::now_epoch()), "from": "fleetd", "id": format!("nd-{}", word("id")),
        "dm": seat, "text": format!("not delivered: {to}, {why}\n  your words: {first}")});
    let wrote = serde_json::from_value(note).map_err(|e| e.to_string())
        .and_then(|r| store.append_row(&crate::store::dm_room(seat), &r).map_err(|e| e.to_string()));
    match wrote {
        Ok(_) => wake.notify_seat(crate::roster::aliases_for(store, seat)),
        Err(e) => eprintln!("room-outbox: {seat} was not told its row {} is refused: {e}", word("id")),
    }
}

/// The command a `chat.wait` request is, as its client words it: what a newer run of the same words takes over.
fn wait_command(seat: &str, request: &Map<String, Value>) -> wait::WaitCommand {
    let text = |key: &str| request.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let on = |key: &str| crate::render::truthy(request.get(key));
    (seat.to_lowercase(), text("session"), on("follow"), text("room"), on("ambient"))
}

fn opt_str_vec(map: &Map<String, Value>, key: &str) -> Result<Vec<String>, Refusal> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => arr.iter().map(|v| v.as_str().map(str::to_owned)
            .ok_or_else(|| Refusal::with("invalid_request", format!("'{key}' entries must be strings")))).collect(),
        Some(_) => Err(Refusal::with("invalid_request", format!("field '{key}' must be an array"))),
    }
}

/// What a `chat.wait`'s arm wrote: the registry row of its proved process, or the seat's unproven record.
#[derive(Clone, Copy)]
enum Armed {
    Proven(u64),
    Unproven,
}

fn is_valid_release_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// What the sender of a row is told of a recipient that is down. A row that quotes the owner comes from a seat that
/// passes his words on; it reads out what stands here, and it once tried to start the other seat itself, so it is
/// told the one thing it can say to him.
fn down_line(seat: &str, state: &str, when: &str, verb: &str, relays: bool) -> String {
    let then = if relays { "they read it when they are awake".into() } else { format!("relaunch: fleet seat {verb} {seat}") };
    format!("RECIPIENT DOWN: {seat} {state} since {when}; {then}")
}

impl ChatDuty {
    pub const WAIT_SHARE_MS: u64 = 27_000;

    /// Cap `requested_ms` to Python's `0.9` share of the remaining handler deadline and at most [`Self::WAIT_SHARE_MS`].
    pub fn clamp_wait_hold_ms(requested_ms: u64, remaining: std::time::Duration) -> u64 {
        let share_ms = (remaining.as_millis().min(u64::MAX as u128) as u64)
            .saturating_mul(9)
            / 10;
        requested_ms.min(Self::WAIT_SHARE_MS).min(share_ms)
    }

    fn poster<'a>(&'a self, call: &Call<'_>, settings: &'a crate::settings::Settings) -> Result<crate::postop::Poster<'a>, Refusal> {
        let name = resolve_seat(call)?;
        let public_key_hex = call.caller_text("public_key_hex").map(str::to_string)
            .ok_or_else(|| Refusal::with("signing_error", "chat.post: the caller proved no key"))?;
        let me = crate::postop::Caller {
            name, public_key_hex,
            principal_id: call.caller_text("principal_id").map(str::to_string),
            project_id: call.caller_text("project_id").map(str::to_string),
        };
        let party = call
            .caller
            .and_then(|c| c.get("seat_id"))
            .is_none_or(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
        let helper = call
            .request
            .get("env")
            .and_then(|e| {
                e.get(crate::delivery::HELPER_CALL)
                    .or_else(|| e.get(crate::delivery::HELPER_AGENT_ENV))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| crate::delivery::valid_helper_id(s))
            .map(str::to_owned);
        Ok(crate::postop::Poster::new(&self.store, settings, &self.wake, me)
            .with_party(party)
            .with_helper(helper)
            .with_seats(self.census.as_ref().map(|c| &**c.seats()))
            .with_pane(self.census.as_ref().zip(self.pane.as_deref()))
            .with_rows(self.rows.as_deref())
            .with_shared(self.shared.as_deref())
            .with_questions(self.questions.get())
            .with_elsewhere(self.elsewhere.get())
            .with_read_any_lane(caller_has_capability(call, "chat.read_any_lane")))
    }

    pub(crate) fn op_post_prepare(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let req = call.request;
        let verb = match req.get("verb") { None | Some(Value::Null) => "post", Some(v) => v.as_str().unwrap_or("") };
        let key = req.get("key");
        if let Some(k) = key {
            let ok = k.as_str().is_some_and(|k| {
                let b = k.as_bytes();
                (1..=256).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(c))
            });
            if !ok { return Err(Refusal::with("invalid_request", "chat.post_prepare key must be 1..256 ASCII operation-key characters")); }
        }
        let args = opt_str_vec(req, "args")?;
        let body = match req.get("body") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err(Refusal::with("invalid_request", "chat.post_prepare needs a verb, its args and the client's row id")),
        };
        let room = opt_str(req, "room")?.filter(|r| !r.is_empty());
        let row_id = opt_str(req, "id")?.unwrap_or("");
        if !matches!(verb, "post" | "reply" | "dm") || !crate::postop::valid_row_id(row_id) {
            return Err(Refusal::with("invalid_request", "chat.post_prepare needs a verb, its args and the client's row id"));
        }
        let settings = self.settings.snapshot();
        let mut poster = self.poster(call, &settings)?;
        let client = req.get("client");
        let home = match room {
            Some(r) => r.to_string(),
            None => crate::readop::home_room(&self.reader(call, &poster.me.name), client)
                .map_err(|why| Refusal::with("internal_error", format!("chat.post_prepare: the caller's checkout does not read ({why})")))?,
        };
        let got = match key.and_then(Value::as_str) {
            Some(k) => poster.prepare_keyed(verb, &args, body, (&home, room.is_some()), k, client),
            None => poster.prepare_in(verb, &args, body, (&home, room.is_some()), row_id, client),
        };
        match got {
            Ok(ready) => Ok(Value::Object(ready)),
            Err(r) => Ok(Value::Object(crate::readop::answer(Vec::new(), vec![r.text], r.rc))),
        }
    }

    pub(crate) fn op_post(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let req = call.request;
        let room = opt_str(req, "room")?.filter(|r| !r.is_empty())
            .ok_or_else(|| Refusal::with("invalid_request", "chat.post needs the row, its room and its signature"))?;
        let row = req.get("row").cloned().unwrap_or(Value::Null);
        let sig = req.get("sig").and_then(Value::as_str);
        let meld = req.get("meld").is_some_and(|m| crate::render::truthy(Some(m)));
        let typed = req.get("typed").is_some_and(|m| crate::render::truthy(Some(m)));
        let to = req.get("to").and_then(Value::as_str);
        let settings = self.settings.snapshot();
        let poster = self.poster(call, &settings)?;
        // A sealed [DONE] closes a side by whichever call posts it, so its block is heard first here too.
        let closes = row.get("meld_marker").and_then(Value::as_str) == Some("DONE");
        if meld || closes {
            if let Some(why) = meld::heard_first_in(&self.store, poster.me.project_id.as_deref(), &poster.me.name, &row, room) {
                return Ok(Value::Object(crate::readop::answer(Vec::new(), vec![why], 2)));
            }
        }
        let far = row.get("dm").and_then(Value::as_str).filter(|to| !meld && crate::outbox::has_writer(&self.root) && poster.unknown_here(to));
        let mut asked = None;
        let committed = poster.commit_after(&row, room, sig, meld, &mut || {
            if far.is_none() {
                return Ok(());
            }
            let key_of = crate::outbox::keys_in(self.store.settings_root().to_path_buf(), self.settings.foreign("seats.key_dir"));
            let post = json!({"op": "chat.post", "row": row, "room": room, "sig": sig});
            let within = call.deadline.saturating_duration_since(std::time::Instant::now()) / 2;
            let tell = |seat: &str, row: &Value, why: &str| tell_not_delivered(&self.store, &self.wake, seat, row, why);
            let said = crate::outbox::ask(&self.root, &key_of, &poster.me.name, &post, within, &tell)
                .map_err(|e| crate::postop::Refused { text: format!("fleet chat: {e}; nothing was sent"), rc: 2 })?;
            if let crate::outbox::Asked::Refused(notes, rc) = &said {
                return Err(crate::postop::Refused { text: notes.join("\n"), rc: *rc });
            }
            asked = Some(said);
            Ok(())
        });
        match committed {
            Err(r) => Ok(Value::Object(crate::readop::answer(Vec::new(), vec![r.text], r.rc))),
            Ok((stored, target, wrote)) => {
                let (lines, mut notes) = poster.echo(&stored, &target, typed, to, wrote);
                let kept = match &asked {
                    Some(crate::outbox::Asked::Wrote(_)) => Ok(None),
                    _ => crate::outbox::hold(&self.root, &poster.me.name, &row, room, sig.unwrap_or("")),
                };
                let failed = kept.is_err();
                if let (Err(e), false) = (kept, meld) {
                    notes.push(format!("NOT KEPT for the rooms' writer: {}; this row is on this box only", e.to_string().chars().take(160).collect::<String>()));
                }
                let mut lines = if meld { Vec::new() } else { lines };
                let down = match asked {
                    // The writer knows the recipient and this front does not: its echo is the answer.
                    Some(crate::outbox::Asked::Wrote(said)) => {
                        let words = |k: &str| said.get(k).and_then(Value::as_array).into_iter().flatten().map(crate::render::py_str).collect::<Vec<_>>();
                        lines = words("lines");
                        notes = words("notes");
                        Vec::new()
                    }
                    Some(_) if !failed => {
                        let to = far.unwrap_or("");
                        lines = vec![format!("fleet chat: NOT DELIVERED YET to @{to}: the rooms' writer was not reached. The message waits on this computer and goes by itself; do not send it again. If the writer refuses it, a row in your own lane says so.")];
                        notes.clear();
                        Vec::new()
                    }
                    _ => self.recipient_down_notes(&poster, &stored, &target),
                };
                let rc = i64::from(!down.is_empty());
                notes.extend(down);
                let mut out = crate::readop::answer(lines, notes, rc);
                out.insert("room".into(), json!(target));
                out.insert("wrote".into(), json!(wrote));
                out.insert("block".into(), meld::block_of(&self.store, &stored, &target, &[]).unwrap_or(Value::Null));
                out.insert("row".into(), Value::Object(stored));
                if wrote {
                    crate::rotate::queue(&self.store, &target);
                }
                Ok(Value::Object(out))
            }
        }
    }

    fn recipient_down_notes(&self, poster: &crate::postop::Poster<'_>, stored: &Map<String, Value>, room: &str) -> Vec<String> {
        if !poster.reads_seats() { return Vec::new() }
        let mut seats: Vec<String> = Vec::new();
        if let Some(dm) = stored.get("dm").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            seats.push(dm.to_owned());
        } else if let Some(arr) = stored.get("addressees").and_then(Value::as_array) {
            for c in arr.iter().filter_map(|v| v.get("canonical").and_then(Value::as_str)).filter(|s| !s.is_empty()) {
                if !seats.iter().any(|s| s == c) { seats.push(c.to_owned()); }
            }
        }
        if seats.is_empty() { return Vec::new(); }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let roster_rows = crate::roster::load_roster_shared(&self.store);
        let mut out = Vec::new();
        for seat in seats {
            let Some((state, saved, rec)) = poster.down_claim(&seat, Some(room), now) else { continue };
            let rrow = crate::roster::seat_row(&seat, &roster_rows);
            let heard = rrow.and_then(|r| r.get("attendance"))
                .and_then(|a| crate::beacons::listens(&self.store, &seat, Some(a), now))
                .filter(|l| !l.listens());
            let when = match heard.and_then(|l| l.since) {
                Some(f) => crate::readop::epoch_ts(f as i64),
                None => match rec.get("ts") {
                    Some(v) if v.is_number() => v.as_f64().map_or_else(|| "an unrecorded time".into(), |f| crate::readop::epoch_ts(f as i64)),
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => "an unrecorded time".into(),
                },
            };
            let verb = if saved == Some(false) { "spawn" } else { "resume" };
            out.push(down_line(&seat, &state, &when, verb, stored.contains_key(crate::ownerproof::FIELD)));
        }
        out
    }

    /// `chat.pending`: what the seat owes, its sent rows as one line (`outbound` lists them), or a withdraw of some of those.
    pub(crate) fn op_pending(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let me = resolve_seat(call)?;
        let req = call.request;
        let seat = match req.get("seat") {
            None | Some(Value::Null) => me.clone(),
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::String(_)) => me.clone(),
            Some(_) => {
                return Err(Refusal::with(
                    "invalid_request",
                    "chat.pending seat must be a string",
                ))
            }
        };
        let text = |k: &str, what: &'static str| match req.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(Refusal::with("invalid_request", what)),
        };
        let withdraw = text("withdraw", "chat.pending withdraw must be a string")?;
        let expire = text("expire_older", "chat.pending expire_older must be a string")?;
        let session = req.get("session").and_then(Value::as_str);
        let store = self.store_for(call);
        let view = crate::pending::Pending {
            store: &store,
            settings: &self.settings,
        };
        let answer = |(lines, notes, rc): (Vec<String>, Vec<String>, i64)| {
            Ok(Value::Object(crate::readop::answer(lines, notes, rc)))
        };
        if withdraw.is_some() && expire.is_some() {
            return answer((
                Vec::new(),
                vec!["fleet chat: use either --withdraw ID or --expire-older DUR, not both".into()],
                2,
            ));
        }
        if withdraw.is_some() || expire.is_some() {
            if let Some(other) = req.get("seat").and_then(Value::as_str) {
                let aliases = crate::roster::aliases_for(&self.store, &me);
                if !aliases.iter().any(|a| crate::names::recipient_matches(other, a)) {
                    return answer((Vec::new(), vec![format!("fleet chat: only the sender ({me}) can withdraw their own outbound rows, not --seat {other}")], 1));
                }
            }
            return answer(match (withdraw, expire) {
                (Some(id), _) => view.render_withdraw(&id, &me, session),
                (None, Some(spec)) => view.render_expire_older(&spec, &me, session),
                (None, None) => unreachable!("one of them is set"),
            });
        }
        let auth = crate::duty::pending_seat_owed(self, &me, &seat, call)?;
        let outbound = req.get("outbound").and_then(Value::as_bool).unwrap_or(false);
        let mut lines = view.render_authorized(&auth, outbound, &me);
        // `fit` leaves off the front: the owed rows stand there unless the sent list was asked for, so then cut the end.
        if !outbound { lines.reverse(); }
        let (mut lines, omitted) = crate::readop::fit(
            lines,
            (16usize << 20).saturating_sub(4096),
        );
        if !outbound { lines.reverse(); }
        let mut out = crate::readop::answer(lines, Vec::new(), 0);
        out.insert("omitted".into(), json!(omitted));
        // The clocks of the asks this seat sent (crate::reach): each review ask's wait and each row not yet seen past chat.reach_s.
        let now = req.get("now").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or_else(crate::readop::now_epoch_f64);
        let clocks = crate::reach::read(&self.store, &self.settings, Some(&me), now);
        out.insert("review_waits".into(), Value::Array(clocks.review_waits));
        out.insert("reach_overdue".into(), Value::Array(clocks.reach_overdue));
        Ok(Value::Object(out))
    }

    pub(crate) fn op_ack(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let req = call.request;
        let args = opt_str_vec(req, "args")?;
        let text = |k: &str| match req.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(Refusal::with("invalid_request", "chat.ack needs its args")),
        };
        let note = text("note")?;
        let session = text("session")?;
        let store = self.store_for(call);
        let acker = crate::ackop::Acker { store: &store, settings: &self.settings };
        let (lines, notes, rc) = acker.render_rows(&args, &seat, note, session, Some(&self.wake), self.rows.as_deref());
        if rc == 0 {
            self.wake.notify_seat(crate::roster::aliases_for(&self.store, &seat));
        }
        Ok(Value::Object(crate::readop::answer(lines, notes, rc)))
    }

    /// `chat.react`: toggle a reaction on a row across rooms or DM lanes, and optionally settle addressed rows.
    pub(crate) fn op_react(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let req = call.request;
        if let Some(other) = opt_str(req, "seat")?.filter(|s| !s.is_empty()) {
            let aliases = crate::roster::aliases_for(&self.store, &seat);
            if !aliases.iter().any(|a| crate::names::recipient_matches(other, a)) {
                return Err(Refusal::with(
                    "join_refused",
                    format!("cannot react as '{other}' (caller is '{seat}')"),
                ));
            }
        }
        let id = req_str(req, "id")?.trim();
        let emoji = req_str(req, "emoji")?.trim();
        if id.is_empty() || emoji.is_empty() {
            return Err(Refusal::with("invalid_request", "chat.react needs non-empty id and emoji"));
        }
        let room_filter = opt_str(req, "room")?.map(str::trim).filter(|r| !r.is_empty());
        let no_ack = opt_bool(req, "no_ack")?.unwrap_or(false);
        let session = opt_str(req, "session")?.filter(|s| !s.is_empty());
        let mut evidence: Vec<(String, String)> = Vec::new();
        for (field, lower) in [("reply", false), ("sha", true), ("task", false)] {
            if let Some(raw) = opt_str(req, field)?.map(str::trim).filter(|s| !s.is_empty()) {
                let val = if lower { raw.to_lowercase() } else { raw.to_owned() };
                evidence.push((field.to_owned(), val));
            }
        }
        let err_reply = |msg: String| Ok(Value::Object(crate::readop::answer(Vec::new(), vec![msg], 1)));
        let store = self.store_for(call);
        let acker = crate::ackop::Acker { store: &store, settings: &self.settings };
        if !evidence.is_empty() {
            if let Err(why) = acker.validate_evidence(&evidence, &seat) {
                return err_reply(format!("fleet chat: {why}"));
            }
        }
        let expanded = match crate::post::expand_emoji(emoji) {
            Ok(e) => e,
            Err(why) => return err_reply(format!("fleet chat: {why}")),
        };
        let (rid, room) = match room_filter {
            Some(r) => {
                if slug(r) != r {
                    return err_reply(format!("fleet chat: invalid room name '{r}'"));
                }
                match crate::shared_rooms::room_status(&self.settings, r) {
                    crate::shared_rooms::RoomStatus::Bad(why) => return err_reply(why),
                    crate::shared_rooms::RoomStatus::Shared(_) => {
                        return err_reply(format!("fleet chat: #{r} is a shared room; reactions are not allowed in shared rooms."));
                    }
                    crate::shared_rooms::RoomStatus::Ordinary => {}
                }
                let dm = r.starts_with(DM_PREFIX);
                let live = crate::readop::rooms(&self.store, dm).unwrap_or_default();
                if !live.iter().any(|x| x == r) {
                    return err_reply(format!("fleet chat: no room named {r}"));
                }
                match crate::span_index::resolve_id_or_prefix_path(&self.store.room_path(r), id) {
                    Ok(crate::span_index::IdResolve::Found(found)) => (found, r.to_owned()),
                    Ok(crate::span_index::IdResolve::Ambiguous) => {
                        return err_reply(format!("fleet chat: id '{id}' is ambiguous in #{r} — use more of it"));
                    }
                    Ok(crate::span_index::IdResolve::NotFound) => {
                        return err_reply(format!("fleet chat: no message matches id '{id}' in #{r} (fleet chat read)"));
                    }
                    Err(_) => {
                        let checked = crate::rows::read_checked_render(&self.store, r);
                        if checked.fault.as_deref() == Some("unreadable") {
                            return err_reply(format!("fleet chat: room {r} is unreadable"));
                        }
                        let mut exact = None;
                        let mut prefix_hits: Vec<String> = Vec::new();
                        for row in &checked.rows {
                            let Some(cand) = row.get("id").and_then(Value::as_str) else { continue };
                            if cand == id {
                                exact = Some(cand.to_owned());
                                break;
                            }
                            if id.len() >= 4 && cand.starts_with(id) && !prefix_hits.iter().any(|p| p == cand) {
                                prefix_hits.push(cand.to_owned());
                            }
                        }
                        match exact {
                            Some(found) => (found, r.to_owned()),
                            None if prefix_hits.len() == 1 => (prefix_hits.remove(0), r.to_owned()),
                            None if prefix_hits.len() > 1 => {
                                return err_reply(format!("fleet chat: id '{id}' is ambiguous in #{r} — use more of it"));
                            }
                            None => return err_reply(format!("fleet chat: no message matches id '{id}' in #{r} (fleet chat read)")),
                        }
                    }
                }
            }
            None => match crate::locate::locate_rows_for_seat(&self.store, &[id.to_owned()], "react", &seat).into_iter().next() {
                Some(Ok(found)) => found,
                Some(Err(why)) => return err_reply(format!("fleet chat: {why}")),
                None => return err_reply("fleet chat: react needs a message id".into()),
            },
        };
        let Some(target) = crate::span_index::find_first_obj_by_id_fast(&self.store, &room, &rid)
            .ok()
            .flatten()
        else {
            return err_reply(format!("fleet chat: no message matches id '{rid}' (fleet chat read)"));
        };
        if room.starts_with(DM_PREFIX) {
            let aliases = crate::roster::aliases_for(&self.store, &seat);
            let my_lanes: std::collections::BTreeSet<String> =
                aliases.iter().map(|n| crate::store::dm_room(n)).collect();
            if !crate::readop::dm_lane_allowed_for(&self.store, &my_lanes, &room)
                && !crate::readop::is_dm_sender(&aliases, &target)
                && !crate::readop::is_dm_recipient(&aliases, &target)
            {
                let short: String = rid.chars().take(8).collect();
                return err_reply(format!(
                    "fleet chat: {short} is a DM in a private lane, not yours ({})",
                    crate::names::seat_label(&seat)
                ));
            }
        }
        let row = match crate::post::owner_react(&self.store, &room, &rid, &expanded, &seat) {
            Ok(row) => row,
            Err(why) => return err_reply(format!("fleet chat: {why}")),
        };
        let un = crate::render::truthy(row.get("un"));
        let sym = row.get("react").and_then(Value::as_str).unwrap_or(&expanded);
        let mut notes = Vec::new();
        let (acked, ack_note) = if !un && !no_ack {
            match acker.ack_on_react(&room, &target, sym, &seat, session, &evidence, Some(&self.wake), self.rows.as_deref()) {
                Ok(res) => {
                    if let Some(w) = res.warn { notes.push(w); }
                    (res.acked, res.note)
                }
                Err(why) => (false, Some(why)),
            }
        } else {
            (false, None)
        };
        self.wake.notify_room(&room);
        if acked {
            self.wake.notify_seat(crate::roster::aliases_for(&self.store, &seat));
        }
        let short: String = rid.chars().take(8).collect();
        let suffix = if un {
            " (removed)".to_owned()
        } else if acked {
            " (acked)".to_owned()
        } else if let Some(ref why) = ack_note {
            format!(" (not acked: {why})")
        } else if no_ack {
            " (no-ack)".to_owned()
        } else {
            String::new()
        };
        let line = format!("fleet chat [#{}] reacted {sym} on {short}{suffix}", crate::roomname::shown(&self.settings, &room));
        let mut out = crate::readop::answer(vec![line], notes, 0);
        out.insert("room".into(), json!(room));
        out.insert("id".into(), json!(rid));
        out.insert("emoji".into(), json!(sym));
        out.insert("un".into(), json!(un));
        out.insert("acked".into(), json!(acked));
        out.insert("ack_note".into(), ack_note.map(Value::String).unwrap_or(Value::Null));
        Ok(Value::Object(out))
    }

    /// `chat.caught_up`: move caller's delivery & wake cursors to end of room(s).
    pub(crate) fn op_caught_up(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let room = opt_str(call.request, "room")?;
        if room.is_some_and(|r| r.trim().is_empty()) {
            return Err(Refusal::with("invalid_request", "chat.caught_up room must be a non-empty string"));
        }
        let session = opt_str(call.request, "session")?;
        let report = wait::caught_up(&self.store, &seat, session, room).map_err(map_err)?;
        self.wake.notify_seat(crate::roster::aliases_for(&self.store, &seat));
        Ok(Value::Object(crate::readop::answer(report.lines, report.notes, report.rc)))
    }

    /// `chat.delivered`: record client-confirmed delivery receipt.
    pub(crate) fn op_delivered(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let room = req_str(call.request, "room")?;
        let receipt = call.request.get("receipt").and_then(Value::as_object)
            .ok_or_else(|| Refusal::with("invalid_request", "chat.delivered requires a receipt object with rows"))?;
        let rows = receipt.get("rows").and_then(Value::as_array)
            .ok_or_else(|| Refusal::with("invalid_request", "chat.delivered receipt.rows must be an array"))?;
        if !rows.iter().all(|r| r.get("i").is_some_and(Value::is_i64)) {
            return Err(Refusal::with("invalid_request", "each receipt.rows entry must have integer 'i'"));
        }
        let session = opt_str(call.request, "session")?;
        let cut = match call.request.get("cut") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_str().ok_or_else(|| Refusal::with("invalid_request", "chat.delivered cut must be a string"))?),
        };
        let whole_ids: Vec<String> = call.request.get("whole_ids").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let report = wait::delivered(&self.store_for(call), room, &seat, session, receipt, cut, &whole_ids).map_err(map_err)?;
        Ok(Value::Object(crate::readop::answer(Vec::new(), report.notes, 0)))
    }

    pub(crate) fn op_redact(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let (lines, notes, rc, extra) = crate::redact::Redactor { store: &self.store }
            .answer_gated(call.request, &seat, &self.settings, &self.root)?;
        if extra.contains_key("redacted") && !extra.contains_key("unchanged") {
            match extra.get("room").and_then(Value::as_str) {
                Some(room) => self.wake.notify_room(room),
                None => self.wake.notify(),
            }
        }
        let mut out = crate::readop::answer(lines, notes, rc);
        out.extend(extra);
        Ok(Value::Object(out))
    }

    /// `chat.wait`: event-driven wait on `WakePlane` + `RoomWatch` bounded by `hold_ms` and `call.deadline` (never polls).
    pub(crate) fn op_wait(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        self.wait_with_authority(call, None)
    }

    /// The resident's signed wait, with its proved binding and live identity reader from the front.
    pub fn wait_with_authority(&self, call: &Call<'_>, authority: Option<WaitAuthority<'_>>) -> Result<Value, Refusal> {
        // The front's session seam calls this beside `call`: a wait on a room's other name is a wait on the room.
        let led = crate::roomname::led(&self.settings, call.op, call.request);
        let call = &Call { request: led.as_ref().unwrap_or(call.request), ..*call };
        let seat = resolve_seat(call)?;
        let bad = || Refusal::with("invalid_request", "chat.wait: session, token and room are strings, hold_ms a count and follow a boolean");
        let session = opt_str(call.request, "session").map_err(|_| bad())?.map(str::to_owned);
        let command = wait_command(&seat, call.request);
        let token = opt_str(call.request, "token").map_err(|_| bad())?.map(str::to_owned);
        let room = opt_str(call.request, "room").map_err(|_| bad())?.filter(|r| !r.is_empty()).map(str::to_owned);
        let ambient = crate::render::truthy(call.request.get("ambient"));
        let requested_hold_ms = opt_u64(call.request, "hold_ms").map_err(|_| bad())?
            .unwrap_or(25_000);
        let hold_ms = Self::clamp_wait_hold_ms(
            requested_hold_ms,
            call.deadline.saturating_duration_since(std::time::Instant::now()),
        );
        if let Some(target) = opt_str(call.request, "idle").map_err(|_| bad())? {
            let target = target.trim();
            if target.is_empty() || target.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(Refusal::with("invalid_request", "chat.wait: idle must name a seat"));
            }
            let now = crate::readop::now_epoch_f64() as i64;
            let canon = crate::roster::resolve_live_seat(&self.store, target, now).unwrap_or_else(|| target.to_owned());
            if self.seat_side().is_some_and(|s| {
                let rec = s.record(&canon);
                !rec.is_empty() && s.hookless(&rec)
            }) {
                return Err(Refusal::with(
                    "not_supported",
                    format!("chat.wait --idle: {canon} has no turn-end hook; Fleet does not hear when its turn ends"),
                ));
            }
            let out = self.wake.wait_idle(&self.store, &canon, hold_ms, call.deadline)?;
            return serde_json::to_value(&out).map_err(|e| Refusal::with("internal_error", e.to_string()));
        }
        let follow = opt_bool(call.request, "follow").map_err(|_| bad())?.unwrap_or(false);
        let client = call.request.get("client");
        let release = client.and_then(|c| c.get("release")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let replace = client.and_then(|c| c.get("replace")).is_some_and(|v| crate::render::truthy(Some(v)));
        let pid = opt_u64(call.request, "pid").map_err(|_| bad())?.filter(|&p| p >= 1);
        let proc_root = self
            .census
            .as_ref()
            .map_or(std::path::Path::new("/proc"), |c| c.proc_root.as_path());
        let start = match pid {
            None => None,
            Some(p) => opt_u64(call.request, "start").map_err(|_| bad())?.or_else(|| crate::beacons::starttime(p, proc_root)),
        };
        // `--bundle`: a client fact, so a front that does not know it holds nothing back. A follower's Monitor ends it
        // `LEASE_S` after its start: what is held goes out a minute before. One that lives past that has no such end.
        let fact = |key: &str| client.and_then(|c| c.get(key)).is_some_and(|v| crate::render::truthy(Some(v)));
        let (hook, inbox) = (fact("hook"), fact("hook") && fact("inbox") && session.is_some());
        let bundle = client.and_then(|c| c.get("bundle")).and_then(Value::as_f64).filter(|every| *every > 0.0).map(|every| {
            let hz = fleetd_infra::proc::clock_ticks().filter(|hz| cfg!(target_os = "linux") && *hz > 0);
            let ends = start.filter(|_| follow).zip(hz).zip(fleetd_infra::proc::host_boot_epoch())
                .map(|((ticks, hz), boot)| boot + ticks as f64 / hz as f64 + fleetd_seats::wake::waiters::LEASE_S as f64)
                .filter(|ends| crate::look::epoch_now() < *ends);
            crate::look::Bundle { every, flush: ends.map(|ends| ends - 60.0), hook, inbox }
        });
        // A wait whose home checkout does not read still arms: refusing it makes the seat deaf, so it falls
        // back to main (the rows addressed to the seat are scanned regardless) and says why in the answer's
        // notes. Read, post and verify keep refusing — their caller sees the reason at once.
        let (primary, home_note) = match room.clone() {
            Some(r) => (r, None),
            None => match crate::readop::home_room(&self.reader(call, &seat), client) {
                Ok(home) => (home, None),
                Err(why) => (
                    "main".to_string(),
                    Some(format!("fleet chat wait: the caller's checkout does not read ({why}); this wait covers main and the rows addressed to the seat")),
                ),
            },
        };
        let kind = Some(if follow { "follow" } else { "once" }.to_string());
        let fence = authority.filter(|_| !follow).map(|a| WaitFence::for_caller(&self.store, a)).transpose()?.flatten();
        let session = fence.as_ref().map(|f| f.session.clone()).or(session);
        if let Some(doc) = session.as_deref().and_then(|s| fleetd_seats::foldswitch::keeper_of(&self.store.global_dir, &seat, s)) {
            return Err(Refusal::with("keeper_session", fleetd_seats::foldswitch::keeper_brief_of(&seat, &doc)));
        }
        let req = WaitRequest {
            seat, session, primary, ambient, follow, kind, token, release, hold_ms,
            pid, start, rings_max: crate::settings::WAIT_RINGS_MAX,
        };
        if hook {
            if let Some(why) = self.hook_wait_refusal(&req.seat, req.session.as_deref(), pid) {
                return Err(Refusal::with("hook_wait_off", why));
            }
            // It stands for a day, so without this a cure in it would reach an agent a day late: it goes over to this front's release.
            if let Some(own) = fleetd_infra::proc::own_release().filter(|own| fact("carries") && req.release.as_ref().is_some_and(|r| r != own)) {
                let mut over = self.wake.superseded_answer();
                (over.superseded, over.moved) = (false, Some(own));
                return serde_json::to_value(&over).map_err(|e| Refusal::with("internal_error", e.to_string()));
            }
        }
        if let Some(why) = crate::look::rest_refusal(&self.store, &req.seat, crate::readop::now_epoch_f64()) {
            return Err(Refusal::with("resting", why));
        }
        // The client saw that nothing reads its own stdout (a dead pipe fleetd cannot see from /proc): the refusal is rendered
        // here, where the seat's recipe is read, so the client names the seat's own arm and never a Claude-shaped one.
        if let Some(why) = client.and_then(|c| c.get("no_reader")).and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty()) {
            let why: String = why.chars().take(200).collect();
            let (code, msg) = crate::wait::no_reader_refusal(&req.seat, &why, &self.own_arm(&req.seat).call);
            return Err(Refusal::with(code, msg));
        }
        if let Some(why) = req.follow.then(|| self.follow_refusal(&req.seat)).flatten() {
            return Err(Refusal::with("follow_not_this_seats_beacon", why));
        }
        if let (Some(pid), Some(start)) = (req.pid, req.start) {
            // Asked before the duplicate check: an older wait is over, not a second arm to refuse.
            if self.wake.outrun(&command, pid, start, proc_root) {
                crate::beacons::end_wait(&self.store.global_dir, &req.seat, pid, "superseded", crate::readop::now_epoch_f64()).map_err(map_err)?;
                return serde_json::to_value(self.wake.superseded_answer()).map_err(|e| Refusal::with("internal_error", e.to_string()));
            }
        }
        if req.pid.is_some() {
            self.reap_former_waits(&req.seat, req.session.as_deref(), proc_root);
        }
        let readings = crate::beacons::Readings { prove: Some(crate::beaconcensus::arm_proof), ..Default::default() };
        self.wake.check_arm(&req, replace, proc_root, &readings, &|| self.own_arm(&req.seat).call)
            .map_err(|(code, msg)| Refusal::with(code, msg))?;
        let armed = self.register_wait(&req)?;
        if let (Some(pid), Some(start)) = (req.pid, req.start) {
            self.wake.note_arm(command, pid, start);
        }
        let mut outcome = self.wake.wait_with_fence(&self.store, &req, call.deadline, Some(self.room_watch()), fence.as_ref(), bundle)?;
        if !inbox || outcome.superseded { self.end_wait(&req, armed, &outcome)?; }
        if let Some(note) = home_note {
            outcome.notes.push(note);
        }
        serde_json::to_value(&outcome).map_err(|e| Refusal::with("internal_error", e.to_string()))
    }

    /// The wait places this `chat.wait` needs the front to hold: enough for the agents heard from, and no bound at all for
    /// a wait that a newer one took over, which is answered at once and so must not be refused a place to hear it in.
    pub(crate) fn wait_places(&self, call: &Call<'_>) -> usize {
        let led = crate::roomname::led(&self.settings, call.op, call.request);
        let call = &Call { request: led.as_ref().unwrap_or(call.request), ..*call };
        let Ok(seat) = resolve_seat(call) else { return 0 };
        let proc_root = self.census.as_ref().map_or(std::path::Path::new("/proc"), |c| c.proc_root.as_path());
        let number = |key: &str| opt_u64(call.request, key).ok().flatten();
        if let (Some(pid), Some(start)) = (number("pid"), number("start")) {
            if self.wake.outrun(&wait_command(&seat, call.request), pid, start, proc_root) {
                return usize::MAX;
            }
        }
        self.wake.places(&seat, crate::readop::now_epoch_f64())
    }

    /// The seat's own beacon arm (`beaconcensus::own_arm` over its census record), the arm every refusal this door says names.
    pub(crate) fn own_arm(&self, seat: &str) -> fleetd_seats::wake::waiters::Arm {
        let record = self.census.as_ref().map(|c| c.seats().record(seat)).unwrap_or_default();
        crate::beaconcensus::own_arm(&self.settings, &record, seat)
    }

    /// Why the wait of fleet's own hook is none of `seat`'s, asked at each call, so a name taken out of `chat.hook_wait` ends
    /// it: the setting leaves the seat out, its program is not Claude Code or has no window, or a run of Claude Code that the
    /// seat started inside its own session asks, whose wait would end the seat's.
    fn hook_wait_refusal(&self, seat: &str, session: Option<&str>, pid: Option<u64>) -> Option<String> {
        let record = self.census.as_ref().map(|c| c.seats().record(seat)).unwrap_or_default();
        let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
        if !crate::beaconcensus::own_arm(&self.settings, &record, seat).by_hook || fleetd_seats::recipe::fleet_wakes(harness, Some(&record)) {
            return Some(format!("fleet chat wait --hook for {seat}: {} leaves it out, or its program is not Claude Code in a window", fleetd_seats::wake::waiters::HOOK_WAIT_KEY));
        }
        fleetd_seats::nested::nested_run(&record, session.unwrap_or(""), pid.and_then(|p| u32::try_from(p).ok()))
            .then(|| format!("fleet chat wait --hook for {seat}: this run is not the seat's own session"))
    }

    /// A `--follow` wait for a seat whose program does not stream its rows: only Claude Code holds a follower through its Monitor, so a seat of any other named program is refused, the refusal naming the seat's own one-shot arm; None when the seat's program is Claude Code's, no census is bound, or its record names no family or harness.
    pub fn follow_refusal(&self, seat: &str) -> Option<String> {
        let record = self.census.as_ref()?.seats().record(seat);
        let names = fleetd_seats::recipe::arm_names(&record);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        if names.is_empty() || fleetd_seats::wake::waiters::claude_program(&names) {
            return None;
        }
        let arm = crate::beaconcensus::own_arm(&self.settings, &record, seat);
        Some(format!(
            "fleet chat wait --follow for {seat}: {}. Arm `{}` as a background task instead (it exits to wake you, so arm it again after each wake); a follower already running stops with `fleet chat wait --down --seat {seat}`.",
            crate::beaconcensus::follow_not_this_seats_beacon(seat, &arm.command), arm.command
        ))
    }

    fn reap_former_waits(&self, seat: &str, session: Option<&str>, proc_root: &std::path::Path) {
        let Some(session) = session.filter(|s| !s.is_empty()) else { return };
        let (rows, failed) = crate::roster::roster_checked_shared(&self.store);
        if failed {
            return;
        }
        let Some(row) = crate::roster::seat_row(seat, &rows) else { return };
        let Some(bound) = row.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
        if bound != session {
            return;
        }
        let former = crate::beaconpass::former_sessions(row, bound);
        if !former.is_empty() {
            self.wake.reap_stale(seat, &former, proc_root);
        }
    }

    fn register_wait(&self, req: &WaitRequest) -> Result<Armed, Refusal> {
        let (Some(pid), Some(starttime)) = (req.pid, req.start) else {
            let why = match req.pid {
                None => "the front named no kernel peer pid for this wait".to_string(),
                Some(pid) => format!("pid {pid}'s start time did not read"),
            };
            crate::beacons::register_unproven(
                &self.store.global_dir, &req.seat, req.pid, req.session.as_deref(), req.follow, Some(&req.primary), &why,
                crate::readop::now_epoch_f64(),
            ).map_err(map_err)?;
            return Ok(Armed::Unproven);
        };
        let carried = self.wake.carries_token(req.token.as_deref(), &req.seat);
        let record = json!({
            "examined": true, "ambient": req.ambient, "room": req.primary, "carried_token": carried,
            "resumes_from": if carried { req.token.as_deref() } else { None }, "resumed_inherited": false,
        });
        let arm = crate::beacons::WaitArm {
            seat: &req.seat, pid, starttime, session: req.session.as_deref(), follow: req.follow,
            room: Some(&req.primary), arm: record.as_object().cloned(),
        };
        crate::beacons::register_wait(&self.store.global_dir, &arm, crate::readop::now_epoch_f64()).map_err(map_err)?;
        crate::beacons::clear_stopped(&self.store.global_dir, &req.seat);
        Ok(Armed::Proven(pid))
    }

    fn end_wait(&self, req: &WaitRequest, armed: Armed, outcome: &wait::WaitOutcome) -> Result<(), Refusal> {
        let how = if outcome.superseded { "superseded" } else if outcome.ring.is_some() && !req.follow { "once" } else { return Ok(()) };
        let now = crate::readop::now_epoch_f64();
        let Armed::Proven(pid) = armed else {
            return crate::beacons::end_unproven(&self.store.global_dir, &req.seat, how, now).map_err(map_err);
        };
        crate::beacons::end_wait(&self.store.global_dir, &req.seat, pid, how, now).map_err(map_err)?;
        if how == "superseded" {
            let why = Some("a newer wait of this seat took over");
            // A superseded wait proves nothing about the seat's program: no `gone_at` stamp.
            crate::beacons::record_stopped(&self.store.global_dir, &req.seat, pid, how, why, None, &[], now, None).map_err(map_err)?;
        }
        Ok(())
    }

    /// `chat.rung`: confirm a ring returned by `chat.wait` and advance wake cursors.
    pub(crate) fn op_rung(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let ring = req_str(call.request, "ring")?;
        let agy = self.seat_side().is_some_and(|s| fleetd_seats::recipe::arm_names(&s.record(&seat)).iter().any(|n| n == "agy"));
        let (store, wake) = (self.store_for(call), &self.wake);
        // The waiting process wrote the ring into its session's inbox, and the prompt that shows it has not come yet.
        if crate::render::truthy(call.request.get("sent")) {
            let session = req_str(call.request, "session")?;
            crate::boundary::takes_off(&store, &seat, session);
            let turn_runs = crate::look::inbox_waits(&store, session, crate::look::epoch_now());
            wake.on_its_way(&seat, ring, turn_runs);
            return Ok(json!({ "turn_runs": turn_runs }));
        }
        let moved = if agy { wake.rung_handed(&store, &seat, ring, true) } else { wake.rung(&store, &seat, ring) }.map_err(map_err)?;
        Ok(json!({ "moved": moved, "ring": ring }))
    }

    /// `chat.wait_down`: retire parked waiter(s) for caller (or another seat with `seats.manage`).
    pub(crate) fn op_wait_down(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let own = resolve_seat(call)?;
        let target = match call.request.get("seat") {
            None | Some(Value::Null) => own.as_str(),
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim(),
            Some(_) => return Err(Refusal::with("invalid_request", "chat.wait_down: seat names a seat")),
        };
        let mine = crate::duty::names_me(&self.store, &own, target);
        if !mine && !caller_has_capability(call, "seats.manage") {
            return Err(Refusal::with("capability_not_held", format!("chat.wait_down for {target} requires seats.manage")));
        }
        let waiter = match call.request.get("waiter") {
            None | Some(Value::Null) => None,
            Some(Value::Object(obj)) if obj.len() == 2 => {
                let pid = obj.get("pid").and_then(Value::as_u64).filter(|&p| p >= 1)
                    .ok_or_else(|| Refusal::with("invalid_request", "waiter.pid must be a positive integer"))?;
                let start = obj.get("start").and_then(Value::as_u64)
                    .ok_or_else(|| Refusal::with("invalid_request", "waiter.start must be a non-negative integer"))?;
                Some((pid, start))
            }
            Some(_) => return Err(Refusal::with("invalid_request", "waiter must be {\"pid\": PID, \"start\": START}")),
        };
        // The caller's own wait may be parked under a name it had when it armed it.
        let names = if mine { std::iter::once(own.clone()).chain(crate::roster::former_names_here(&self.store, &own)).collect() } else { vec![target.to_owned()] };
        let retired: usize = names.iter().map(|name| self.wake.wait_down(name, waiter)).sum();
        let said = match waiter {
            Some((pid, start)) if retired > 0 => format!("retired waiter {pid} (its start time {start})"),
            Some((pid, start)) => format!("nothing attributable to stop: no wait of pid {pid} with the start time {start} is parked here, so another incarnation wears that pid or another waiter holds the seat; the seat-wide stop was not taken"),
            None if retired > 0 => "retired the wait this fleetd held".into(),
            None => "nothing attributable to stop".into(),
        };
        let asked = if mine { String::new() } else { format!(" (asked by {own})") };
        let line = format!("[fleet chat] beacon {target} down{asked}: {said}; a waiter of the old release runs to its own bound");
        Ok(json!({ "lines": [line], "notes": [], "rc": 0, "seat": target, "retired": retired }))
    }

    /// `chat.wait_carry`: mark caller's parked waiters to carry over onto `release`.
    pub(crate) fn op_wait_carry(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let release = opt_str(call.request, "release")?;
        if release.is_some_and(|rel| !is_valid_release_name(rel)) {
            return Err(Refusal::with("invalid_request", "chat.wait_carry release must be a valid release directory name"));
        }
        let waits = self.wake.wait_carry(&seat, release);
        Ok(json!({ "seat": seat, "release": release, "waits": waits }))
    }

    /// `chat.rows`: raw room-row feed past an anchor ID with DM-lane isolation and byte budget.
    pub(crate) fn op_rows(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let rooms_obj = call
            .request
            .get("rooms")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "chat.rows requires rooms: {room: after_id_or_null}",
                )
            })?;
        let rooms_max = crate::settings::ROWS_ROOMS_MAX;
        if rooms_obj.len() > rooms_max {
            return Err(Refusal::with(
                "invalid_request",
                format!("chat.rows accepts at most {rooms_max} rooms"),
            ));
        }
        let page_bytes = opt_usize(call.request, "page_bytes")?
            .unwrap_or(crate::settings::ROWS_PAGE_BYTES)
            .max(crate::settings::ROWS_PAGE_FLOOR_BYTES);
        let marks = call.request.get("redacted").and_then(Value::as_object);
        let (own_lanes, reader) = (crate::readop::own_dm_lanes(&self.store, &seat), self.reader(call, &seat));

        let mut out_rooms = Map::new();
        let mut refused = Map::new();
        let mut spent = 0usize;

        for (room, after_val) in rooms_obj {
            if room.is_empty() || slug(room) != *room {
                refused.insert(room.clone(), json!("not a room name"));
                continue;
            }
            let auth = match crate::readop::resolve_room_auth(&self.store, &own_lanes, room) {
                Ok(a) if a.own_lane && !reader.his_room(&a.target, &a.path) => a,
                Ok(_) => {
                    refused.insert(room.clone(), json!("another seat's lane"));
                    continue;
                }
                Err(_) if room.starts_with(DM_PREFIX) => {
                    refused.insert(room.clone(), json!("another seat's lane"));
                    continue;
                }
                Err(e) => return Err(map_err(e)),
            };
            let after_id = match after_val {
                Value::Null => None,
                Value::String(s) => Some(s.as_str()),
                _ => {
                    return Err(Refusal::with(
                        "invalid_request",
                        format!("anchor for room {room} must be a string or null"),
                    ));
                }
            };
            let page = crate::span_index::read_rows_page_path(
                &auth.path,
                after_id,
                page_bytes,
                &mut spent,
            )
            .map_err(map_err)?;
            let mut room_entry = json!({
                "rows": page.rows,
                "total": page.total,
                "reset": page.reset,
                "more": page.more,
            });
            if let Some(marks) = marks {
                room_entry["redactions"] = json!(crate::redact::ledger(
                    &self.store,
                    &auth.target,
                    marks.get(room).and_then(Value::as_i64)
                ));
            }
            out_rooms.insert(room.clone(), room_entry);
        }

        Ok(json!({
            "rooms": out_rooms,
            "refused": refused,
            "addressed": [],
            "seat": seat,
        }))
    }

    /// `chat.index`: report room index readiness.
    pub(crate) fn op_index(&self) -> Result<Value, Refusal> {
        let rooms = list_rooms(&self.store, true).map_err(map_err)?;
        Ok(json!({
            "done": true,
            "failures": 0,
            "running": true,
            "rooms": rooms.len(),
        }))
    }

    pub(crate) fn op_transport(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let structured = match call.request.get("census") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(Refusal::with("invalid_request", "chat.transport census must be boolean")),
        };
        let mut window_s = 3600.0f64;
        for field in ["now", "window_s"] {
            if let Some(v) = call.request.get(field).filter(|v| !v.is_null()) {
                let Some(n) = v.as_f64().filter(|x| x.is_finite() && *x > 0.0).filter(|_| structured) else {
                    return Err(Refusal::with("invalid_request", format!("chat.transport census {field} must be a finite positive number")));
                };
                if field == "window_s" { window_s = n; }
            }
        }
        let rooms = list_rooms(&self.store, true).map_err(map_err)?;
        let total_rows: usize = rooms.iter().map(|r| r.rows).sum();
        let mut out = json!({
            "provider": "fleetd-chat-jsonl",
            "availability": "observed",
            "rooms": rooms.len(),
            "total_rows": total_rows,
            "window_s": window_s as u64,
        });
        if let Some(why) = self.room_watch().watch_why() {
            out["watch_why"] = json!(why);
        }
        Ok(out)
    }

    pub(crate) fn op_meld(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let via = opt_str(call.request, "via")?.unwrap_or("meld");
        if !matches!(via, "meld" | "standing") {
            return Err(Refusal::with("invalid_request", "chat.meld needs a spelling and its args"));
        }
        let args = opt_str_vec(call.request, "args")?;
        let body = opt_str(call.request, "body")?;
        let session = opt_str(call.request, "session")?.map(str::to_string);
        let client = call.request.get("client").filter(|c| c.is_object()).cloned().unwrap_or_else(|| json!({}));
        let settings = self.settings.snapshot();
        let poster = self.poster(call, &settings)?;
        let req = meld::Request { via, args, body, client, session };
        let bench = meld::review::Bench { store: &self.store, settings: poster.settings, asker: poster.me.name.clone(), project_id: poster.me.project_id.clone() };
        let reply = meld::answer(&self.store, &poster, req, &|tip: &str, peers: &[String]| bench.answer(tip, peers));
        Ok(fleetd_infra::duty::raw_data(fleetd_infra::pyjson::dumps(&reply)))
    }

    /// `meld.block`: record a seat's `MELD OUTCOME:` block and compute room agreement state.
    pub(crate) fn op_meld_block(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if !caller_has_capability(call, "meld.block") { return Err(Refusal::with("unauthorized", "meld.block requires the meld.block capability")); }
        let seat = resolve_seat(call)?;
        let room = call.request.get("room").and_then(Value::as_str).filter(|r| agreement::is_valid_room(r))
            .ok_or_else(|| Refusal::with("invalid_room", "room must be a plain name"))?.to_string();
        if call.caller_text("seat_id").is_none_or(|s| s.trim().is_empty()) {
            return Err(Refusal::with("not_a_seat", format!("{seat} holds no seat, and only a seat's block counts toward an agreement")));
        }
        let author = call.request.get("author").and_then(Value::as_bool)
            .ok_or_else(|| Refusal::with("invalid_author", "author: true when this seat wrote any of the tip, false when it did not"))?;
        let text = call.request.get("block").and_then(Value::as_str).unwrap_or("").to_string();
        let tree = call.request.get("tree").and_then(Value::as_str).unwrap_or("").to_string();
        let opt_target = |k: &str| match call.request.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if agreement::is_valid_project(s) => Ok(Some(s.clone())),
            _ => Err(Refusal::with("invalid_target", "project and repo are the names fabd has for them")),
        };
        let (project, repo) = (opt_target("project")?, opt_target("repo")?);
        let agreement_v = match call.request.get("agreement_v") {
            None => 1u8,
            Some(Value::Number(n)) if n.as_u64() == Some(1) => 1u8,
            Some(Value::Number(n)) if n.as_u64() == Some(2) => 2u8,
            _ => return Err(Refusal::with("invalid_agreement_scope", "agreement_v must be 1 or 2")),
        };
        if agreement_v == 1 && call.request.contains_key("patch") {
            return Err(Refusal::with("invalid_agreement_scope", "patch requires explicit agreement_v: 2"));
        }
        let patch = call.request.get("patch").filter(|v| !v.is_null()).cloned();
        let key = opt_str(call.request, "key")?.map(str::to_owned);
        let ctx = agreement::TargetContext {
            domain_id: call.caller_text("domain_id").unwrap_or("local"),
            project_id: call.caller_text("project_id"),
            repo_id: call.caller_text("repo_id"),
        };
        let sub = BlockSubmission { room, seat, author, tree, text, key, project, repo, agreement_v, patch };
        agreement::validate_block_submission_coded(&ctx, &sub).map_err(|(c, m)| Refusal::with(c, m))?;
        let reply = agreement::submit_block_with(&self.store, &self.root, &ctx, &sub).map_err(map_err)?;
        if let Some(key) = &sub.key {
            let mut fields = Map::new();
            for (k, v) in [("room", json!(sub.room)), ("author", json!(sub.author)), ("tree", json!(sub.tree)), ("block", json!(sub.text)), ("key", json!(key))] {
                fields.insert(k.into(), v);
            }
            for (k, v) in [("project", sub.project.as_ref().map(|p| json!(p))), ("repo", sub.repo.as_ref().map(|r| json!(r))), ("patch", sub.patch.clone())] {
                if let Some(v) = v { fields.insert(k.into(), v); }
            }
            if sub.agreement_v == 2 { fields.insert("agreement_v".into(), json!(2)); }
            if let Err(e) = crate::outbox::hold_block(&self.root, &sub.seat, &fields) {
                eprintln!("fleetd: meld.block: the block of {} in #{} was not kept for the rooms' writer: {e}", sub.seat, sub.room);
            }
        }
        self.wake.notify_room(&sub.room);
        serde_json::to_value(&reply).map_err(|e| Refusal::with("internal_error", e.to_string()))
    }

    /// `meld.agreement`: compute, force-retry publish, and sign the current agreement records for `room`.
    pub(crate) fn op_meld_agreement(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if !caller_has_capability(call, "meld.block") { return Err(Refusal::with("unauthorized", "meld.agreement requires the meld.block capability")); }
        let room = call.request.get("room").and_then(Value::as_str).filter(|r| agreement::is_valid_room(r))
            .ok_or_else(|| Refusal::with("invalid_room", "room must be a plain name"))?;
        let ctx = agreement::TargetContext {
            domain_id: call.caller_text("domain_id").unwrap_or("local"),
            project_id: call.caller_text("project_id"),
            repo_id: call.caller_text("repo_id"),
        };
        let reply = agreement::room_agreement_with(&self.store, &self.root, &ctx, room).map_err(map_err)?;
        serde_json::to_value(&reply).map_err(|e| Refusal::with("internal_error", e.to_string()))
    }

    pub(crate) fn op_meld_signer(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let mut out = crate::machinekey::describe(&self.store.global_dir).map_err(map_err)?;
        out["domain"] = serde_json::json!(call.caller_text("domain_id").unwrap_or("local"));
        Ok(out)
    }

    /// `machine.key.rotate`: rotate (or revoke+rotate) the resident's Ed25519 machine key.
    pub(crate) fn op_machine_key_rotate(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let revoke = match call.request.get("revoke") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                return Err(Refusal::with(
                    "invalid_revoke",
                    "revoke: true when the old key may be in other hands, false for a routine rotation",
                ));
            }
        };
        if !caller_has_capability(call, "identity.revoke") {
            return Err(Refusal::with(
                "unauthorized",
                "machine.key.rotate requires the identity.revoke capability",
            ));
        }
        let op_id = uuid_v4()?;
        let mut out = crate::machinekey::rotate(&self.store.global_dir, revoke).map_err(map_err)?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("op_id".into(), Value::String(op_id));
        }
        Ok(out)
    }
}

fn uuid_v4() -> Result<String, Refusal> {
    let mut b = fleetd_infra::crypto::random_bytes::<16>()
        .map_err(|e| Refusal::with("io_error", format!("could not mint op_id: {e}")))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

