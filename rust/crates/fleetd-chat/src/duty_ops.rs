//! Slice 2 `ChatDuty` op handlers: posting, acks, cursors, waits, raw row feed,
//! melds, agreements, and resident machine-key management.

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

impl ChatDuty {
    /// Longest one `chat.wait` holds: Python's share (`0.9`) of the default 30 s handler deadline
    /// (`fleetd/chatread/ops.py` `WAIT_SHARE` 0.9 of `Limits.handler_timeout` 30 s, gen3 `3672aec082ff`).
    pub const WAIT_SHARE_MS: u64 = 27_000;

    /// Cap `requested_ms` to Python's `0.9` share of the remaining handler deadline and at most [`Self::WAIT_SHARE_MS`].
    pub fn clamp_wait_hold_ms(requested_ms: u64, remaining: std::time::Duration) -> u64 {
        let share_ms = (remaining.as_millis().min(u64::MAX as u128) as u64)
            .saturating_mul(9)
            / 10;
        requested_ms.min(Self::WAIT_SHARE_MS).min(share_ms)
    }

    /// The post door for this caller (postop.rs, gen3 post.py).
    fn poster(&self, call: &Call<'_>) -> Result<crate::postop::Poster<'_>, Refusal> {
        let name = resolve_seat(call)?;
        let public_key_hex = call.caller_text("public_key_hex").map(str::to_string)
            .ok_or_else(|| Refusal::with("signing_error", "chat.post: the caller proved no key"))?;
        let me = crate::postop::Caller {
            name, public_key_hex,
            principal_id: call.caller_text("principal_id").map(str::to_string),
            project_id: call.caller_text("project_id").map(str::to_string),
        };
        Ok(crate::postop::Poster::new(&self.store, &self.settings, &self.wake, me)
            .with_seats(self.census.as_ref().map(|c| &**c.seats()))
            .with_pane(self.census.as_ref().zip(self.pane.as_deref())))
    }

    /// `chat.post_prepare` (gen3 ops.py prepare_op): the row a commit would write and the bytes its signature covers.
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
        let poster = self.poster(call)?;
        let client = req.get("client");
        let home = match room {
            Some(r) => r.to_string(),
            None => crate::readop::home_room(&self.reader(&poster.me.name), client)
                .map_err(|why| Refusal::with("internal_error", format!("chat.post_prepare: the caller's checkout does not read ({why})")))?,
        };
        let got = match key.and_then(Value::as_str) {
            Some(k) => poster.prepare_keyed(verb, &args, body, (&home, room.is_some()), k, client),
            None => poster.prepare(verb, &args, body, &home, row_id, client),
        };
        match got {
            Ok(ready) => Ok(Value::Object(ready)),
            Err(r) => Ok(Value::Object(crate::readop::answer(Vec::new(), vec![r.text], r.rc))),
        }
    }

    /// `chat.post` (gen3 ops.py post_op): verify and append the signed row, then echo it as gen3 does.
    pub(crate) fn op_post(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let req = call.request;
        let room = opt_str(req, "room")?.filter(|r| !r.is_empty())
            .ok_or_else(|| Refusal::with("invalid_request", "chat.post needs the row, its room and its signature"))?;
        let row = req.get("row").cloned().unwrap_or(Value::Null);
        let sig = req.get("sig").and_then(Value::as_str);
        let meld = req.get("meld").is_some_and(|m| crate::render::truthy(Some(m)));
        let typed = req.get("typed").is_some_and(|m| crate::render::truthy(Some(m)));
        let to = req.get("to").and_then(Value::as_str);
        let poster = self.poster(call)?;
        if meld {
            if let Some(why) = meld::heard_first_in(&self.store, poster.me.project_id.as_deref(), &poster.me.name, &row, room) {
                return Ok(Value::Object(crate::readop::answer(Vec::new(), vec![why], 2)));
            }
        }
        match poster.commit(&row, room, sig, meld) {
            Err(r) => Ok(Value::Object(crate::readop::answer(Vec::new(), vec![r.text], r.rc))),
            Ok((stored, target, wrote)) => {
                let (lines, mut notes) = poster.echo(&stored, &target, typed, to, wrote);
                // A node's commit, kept for its rooms' one writer as the seat signed it (gen3 ops.py `_held_for_writer`).
                // A meld say's answer is the door's own lines, so it carries no such note (gen3 post_op).
                let kept = crate::outbox::hold(&self.root, &poster.me.name, &row, room, sig.unwrap_or(""));
                if let (Err(e), false) = (kept, meld) {
                    notes.push(format!("NOT KEPT for the rooms' writer: {}; this row is on this box only", e.to_string().chars().take(160).collect::<String>()));
                }
                let lines = if meld { Vec::new() } else { lines };
                let down = self.recipient_down_notes(&poster, &stored, &target);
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

    /// `gen3 liveness.reader_for` + `post.recipient_down`: `RECIPIENT DOWN:` per addressed down seat.
    ///
    /// A DOWN line is a claim that the recipient's program is gone, and a sender acts on it (a helper skips the cross-family
    /// read and builds alone; a self-healing check spawns a second pane). So the verdict is refused by the recipient's own
    /// evidence of life, whatever its record says: a fresh presence beat (gen3 1a7b639d8a fleetd/chatread/liveness.py:70
    /// `beating`, `chat.roster_fresh_s`), a row it posted in the room this post went to inside
    /// `chat.recipient_posted_fresh_s` (12-09 ~12:00Z: `fleet chat meld say` refused "RECIPIENT DOWN: example-org-inc-codex Crashed
    /// since 2026-12-03" while example-org-inc-codex posted in that meld room 11:14Z-13:49Z), and a process under its name, which
    /// `down_verdict` confirms on a census walked now. All three are the poster's one claim (`Poster::down_claim`), the one
    /// its wake note reads.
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
        let roster_rows = crate::roster::load_roster_doc(&self.store);
        let mut out = Vec::new();
        for seat in seats {
            let Some((state, saved, rec)) = poster.down_claim(&seat, Some(room), now) else { continue };
            let rrow = crate::roster::seat_row(&seat, &roster_rows);
            let att = rrow.and_then(|r| r.get("attendance")?.as_object()).filter(|a| a.get("state").and_then(Value::as_str) == Some(state.as_str())).and_then(|a| a.get("since"));
            let when = match att.or_else(|| rec.get("ts")) {
                Some(v) if v.is_number() => v.as_f64().map_or_else(|| "an unrecorded time".into(), |f| crate::readop::epoch_ts(f as i64)),
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                _ => "an unrecorded time".into(),
            };
            let verb = if saved == Some(false) { "spawn" } else { "resume" };
            out.push(format!("RECIPIENT DOWN: {seat} {state} since {when}; relaunch: fleet seat {verb} {seat}"));
        }
        out
    }

    /// `chat.pending` (gen3 ops.py pending_op): the sender's view of its own outbound rows, or a withdraw of some of them.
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
        let view = crate::pending::Pending {
            store: &self.store,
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
        let lines = view.render_authorized(&auth);
        let (lines, omitted) = crate::readop::fit(
            lines,
            self.settings
                .usize("fleetd.max_response_bytes")
                .saturating_sub(4096),
        );
        let mut out = crate::readop::answer(lines, Vec::new(), 0);
        out.insert("omitted".into(), json!(omitted));
        // The clocks of the asks this seat sent (crate::reach): each review ask's wait and each row not yet seen past chat.reach_s.
        let now = req.get("now").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or_else(crate::readop::now_epoch_f64);
        let clocks = crate::reach::read(&self.store, &self.settings, Some(&me), now);
        out.insert("review_waits".into(), Value::Array(clocks.review_waits));
        out.insert("reach_overdue".into(), Value::Array(clocks.reach_overdue));
        Ok(Value::Object(out))
    }

    /// `chat.ack` (gen3 ops.py ack_op, ack.py render_ack).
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
        let (lines, notes, rc) = if args.iter().any(|a| a == crate::ackbreakglass::FLAG) {
            let clean: Vec<String> = args.into_iter().filter(|a| a != crate::ackbreakglass::FLAG).collect();
            let ctx = crate::ackbreakglass::CallerContext { name: seat.clone(), principal_id: call.caller_text("principal_id").map(str::to_string) };
            let hooks = crate::ackbreakglass::DefaultHooks { store: &self.store };
            crate::ackbreakglass::serve(&self.store, &self.settings, &ctx, &clean, note, session, &hooks)
        } else {
            let acker = crate::ackop::Acker { store: &self.store, settings: &self.settings };
            acker.render_with(&args, &seat, note, session, Some(&self.wake), None)
        };
        if rc == 0 { self.wake.notify(); }
        Ok(Value::Object(crate::readop::answer(lines, notes, rc)))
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
        self.wake.notify();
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
        let report = wait::delivered(&self.store, room, &seat, session, receipt, cut, &whole_ids).map_err(map_err)?;
        Ok(Value::Object(crate::readop::answer(Vec::new(), report.notes, 0)))
    }

    /// `chat.redact`: gen3's redact (redact.rs), enforcing DM party isolation under `identity_enforcement`.
    /// `chat.read_any_lane` is read-only and never grants rewrite authority.
    pub(crate) fn op_redact(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let (lines, notes, rc, extra) = crate::redact::Redactor { store: &self.store }
            .answer_gated(call.request, &seat, &self.settings, &self.root)?;
        if extra.contains_key("redacted") && !extra.contains_key("unchanged") {
            self.wake.notify();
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
        let seat = resolve_seat(call)?;
        let bad = || Refusal::with("invalid_request", "chat.wait: session, token and room are strings, hold_ms a count and follow a boolean");
        let session = opt_str(call.request, "session").map_err(|_| bad())?.map(str::to_owned);
        let token = opt_str(call.request, "token").map_err(|_| bad())?.map(str::to_owned);
        let room = opt_str(call.request, "room").map_err(|_| bad())?.filter(|r| !r.is_empty()).map(str::to_owned);
        let ambient = crate::render::truthy(call.request.get("ambient"));
        let requested_hold_ms = opt_u64(call.request, "hold_ms").map_err(|_| bad())?
            .unwrap_or_else(|| self.settings.int("chat.wait_hold_ms").max(0) as u64);
        let hold_ms = Self::clamp_wait_hold_ms(
            requested_hold_ms,
            call.deadline.saturating_duration_since(std::time::Instant::now()),
        );
        let follow = opt_bool(call.request, "follow").map_err(|_| bad())?.unwrap_or(false);
        let client = call.request.get("client");
        let release = client.and_then(|c| c.get("release")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let replace = client.and_then(|c| c.get("replace")).is_some_and(|v| crate::render::truthy(Some(v)));
        // The waiting process is the front's to name, never the client's: `pid` is the kernel's peer and `start` its start
        // time, both set by the front after the route's fields were checked (fleetd-front server.rs waiter_at_door), as gen3
        // read only its connection's peer (server.py CURRENT_PEER). A start comes only with the pid it belongs to, and a wait
        // with no proved pid and start is no registry row: its arm is the seat's unproven record (register_wait).
        let pid = opt_u64(call.request, "pid").map_err(|_| bad())?.filter(|&p| p >= 1);
        let proc_root = self
            .census
            .as_ref()
            .map_or(std::path::Path::new("/proc"), |c| c.proc_root.as_path());
        let start = match pid {
            None => None,
            Some(p) => opt_u64(call.request, "start").map_err(|_| bad())?.or_else(|| crate::beacons::starttime(p, proc_root)),
        };
        // A wait whose home checkout does not read still arms: refusing it makes the seat deaf, so it falls
        // back to main (the rows addressed to the seat are scanned regardless) and says why in the answer's
        // notes. Read, post and verify keep refusing — their caller sees the reason at once.
        let (primary, home_note) = match room.clone() {
            Some(r) => (r, None),
            None => match crate::readop::home_room(&self.reader(&seat), client) {
                Ok(home) => (home, None),
                Err(why) => (
                    "main".to_string(),
                    Some(format!("fleet chat wait: the caller's checkout does not read ({why}); this wait covers main and the rows addressed to the seat")),
                ),
            },
        };
        let kind = (self.settings.text("chat.wait_takeover") != "seat").then(|| if follow { "follow" } else { "once" }.to_string());
        let fence = authority.filter(|_| !follow).map(|a| WaitFence::for_caller(&self.store, a)).transpose()?.flatten();
        let session = fence.as_ref().map(|f| f.session.clone()).or(session);
        // gen3 chatread/ops.py:908 `_keeper_wait`: a seat has one waiter, its own session's. The old session of a seat moved
        // by `fleet seat fold --switch` (the keeper) arms none, and is told its role instead.
        if let Some(doc) = session.as_deref().and_then(|s| fleetd_seats::foldswitch::keeper_of(&self.store.global_dir, &seat, s)) {
            return Err(Refusal::with("keeper_session", fleetd_seats::foldswitch::keeper_brief_of(&seat, &doc)));
        }
        let req = WaitRequest {
            seat, session, primary, ambient, follow, kind, token, release, hold_ms,
            pid, start, rings_max: self.settings.usize("chat.wait_rings_max").max(1),
        };
        if let Some(why) = crate::look::rest_refusal(&self.store, &req.seat, crate::readop::now_epoch_f64(), req.hold_ms as f64 / 1000.0) {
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
        if req.pid.is_some() {
            self.reap_former_waits(&req.seat, req.session.as_deref(), proc_root);
        }
        self.wake.check_arm(&req, replace, proc_root, &crate::beacons::Readings::default(), &|| self.own_arm(&req.seat).call)
            .map_err(|(code, msg)| Refusal::with(code, msg))?;
        let armed = self.register_wait(&req)?;
        let mut outcome = self.wake.wait_with_fence(&self.store, &req, call.deadline, Some(self.room_watch()), fence.as_ref())?;
        self.end_wait(&req, armed, &outcome)?;
        if let Some(note) = home_note {
            outcome.notes.push(note);
        }
        serde_json::to_value(&outcome).map_err(|e| Refusal::with("internal_error", e.to_string()))
    }

    /// The seat's own beacon arm (`beaconcensus::own_arm` over its census record), the arm every refusal this door says names.
    fn own_arm(&self, seat: &str) -> fleetd_seats::wake::waiters::Arm {
        let record = self.census.as_ref().map(|c| c.seats().record(seat)).unwrap_or_default();
        crate::beaconcensus::own_arm(&self.settings, &record, seat)
    }

    /// A `--follow` wait for a seat whose own beacon (`beaconcensus::seat_arm`: `beacons.arm_recipes` by its family, then
    /// its harness) is a one-shot: the refusal, naming the seat's recipe; None when the seat's recipe follows (the Claude
    /// Code harnesses', or `seats_advice.beacon_mode` burst for that class), or no census is bound, or its record names no family or harness. A
    /// follower never exits, so a harness that takes a turn when its background task ends is never woken by one (12-15:
    /// an agy and a pi seat armed `--follow` from Claude-shaped words and took no turn on rows addressed to them). The
    /// client prints a refusal and exits 2. Gen3 accepted it (divergence follow-refused-for-a-one-shot-seat).
    pub fn follow_refusal(&self, seat: &str) -> Option<String> {
        let record = self.census.as_ref()?.seats().record(seat);
        let arm = crate::beaconcensus::seat_arm(&self.settings, &record, seat)?;
        (!arm.warm).then(|| format!(
            "fleet chat wait --follow for {seat}: {}. Arm `{}` as a background task instead (it exits to wake you, so arm it again after each wake); a follower already running stops with `fleet chat wait --down --seat {seat}`.",
            crate::beaconcensus::follow_not_this_seats_beacon(seat, &arm.command), arm.command
        ))
    }

    /// Gen3 `fleetd/chatread/ops.py:953-963` (`reap_former`): a new bound session's wait arm retires
    /// its seat's former-session parked waits before duplicate admission. An unreadable roster or a
    /// session that is not the seat's bound roster session reaps nothing.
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

    /// gen3 ops.py:973-978: a wait whose process incarnation is proved (its pid and start time) is a beacon registry row
    /// `<global>/.state/beacons/<seat>.<pid>.json` from its arm, carrying what it will look at (`_arm_record` ops.py:136),
    /// and its arm spends the seat's stopped record. The beacon census reads that row: a wait without one reads
    /// `unregistered` and its seat unproven. A wait with no proved incarnation is the seat's unproven record
    /// (`beacons::register_unproven`), never a row and never live, and spends nothing: gen3 wrote nothing for a wait with
    /// no peer pid, so its arm left no trace and the Stop's beacon latch, which moves on arms, could not hold a re-stop
    /// after it (divergence wait-arm-unproven-is-a-record).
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
        let carried = self.wake.carries_token(req.token.as_deref());
        // gen5 keeps no settled token: a wait that carries none resumes from no token, so nothing is inherited.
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

    /// gen3 ops.py:992-999: a one-shot wait that rang ends its row `once` (the wake), and a superseded one ends it
    /// `superseded` and records the seat's beacon stopped. A hold that expired leaves the row waiting: the client arms again.
    fn end_wait(&self, req: &WaitRequest, armed: Armed, outcome: &wait::WaitOutcome) -> Result<(), Refusal> {
        let how = if outcome.superseded { "superseded" } else if outcome.ring.is_some() && !req.follow { "once" } else { return Ok(()) };
        let now = crate::readop::now_epoch_f64();
        // An unproven arm's end only stamps its record: a stopped record names a pid, and gen3 kept none without one.
        let Armed::Proven(pid) = armed else {
            return crate::beacons::end_unproven(&self.store.global_dir, &req.seat, how, now).map_err(map_err);
        };
        crate::beacons::end_wait(&self.store.global_dir, &req.seat, pid, how, now).map_err(map_err)?;
        if how == "superseded" {
            let why = Some("a newer wait of this seat took over");
            crate::beacons::record_stopped(&self.store.global_dir, &req.seat, pid, how, why, None, &[], now).map_err(map_err)?;
        }
        Ok(())
    }

    /// `chat.rung`: confirm a ring returned by `chat.wait` and advance wake cursors.
    pub(crate) fn op_rung(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let ring = req_str(call.request, "ring")?;
        let moved = self.wake.rung(&self.store, &seat, ring).map_err(map_err)?;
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
        if !target.eq_ignore_ascii_case(&own) && !caller_has_capability(call, "seats.manage") {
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
        let retired = self.wake.wait_down(target, waiter);
        let said = match waiter {
            Some((pid, start)) if retired > 0 => format!("retired waiter {pid} (its start time {start})"),
            Some((pid, start)) => format!("nothing attributable to stop: no wait of pid {pid} with the start time {start} is parked here, so another incarnation wears that pid or another waiter holds the seat; the seat-wide stop was not taken"),
            None if retired > 0 => "retired the wait this fleetd held".into(),
            None => "nothing attributable to stop".into(),
        };
        let asked = if target.eq_ignore_ascii_case(&own) { String::new() } else { format!(" (asked by {own})") };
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

    /// `chat.rapid_wait` (gen3 parts/rapid.py `wait_op`): hold until a line from another party, the rapid meld's end, a row
    /// that would ring the caller outside it, or the hold. A long poll the front parks in its wait pool (routes ledger: waits).
    pub(crate) fn op_rapid_wait(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let seat = resolve_seat(call)?;
        let invalid = || Refusal::with("invalid_request", "chat.rapid_wait: a room, and hold_ms a count");
        let room = call.request.get("room").and_then(Value::as_str).filter(|r| !r.is_empty()).ok_or_else(invalid)?;
        let held = match call.request.get("hold_ms") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or_else(invalid)?),
        };
        let label = call.request.get("client").and_then(|c| c.get("label")).and_then(Value::as_str).filter(|l| !l.is_empty());
        let (lines, notes, rc) = meld::rapid_wait(&self.store, &self.settings, &self.wake, &seat, label, room, held, call.deadline);
        Ok(Value::Object(crate::readop::answer(lines, notes, rc)))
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
        let rooms_max = self.settings.usize("chat.rows_rooms_max");
        if rooms_obj.len() > rooms_max {
            return Err(Refusal::with(
                "invalid_request",
                format!("chat.rows accepts at most {rooms_max} rooms"),
            ));
        }
        let page_bytes = opt_usize(call.request, "page_bytes")?
            .unwrap_or(self.settings.usize("chat.rows_page_bytes"))
            .max(self.settings.usize("chat.rows_page_floor_bytes"));
        let marks = call.request.get("redacted").and_then(Value::as_object);
        let own_lanes = crate::readop::own_dm_lanes(&self.store, &seat);

        let mut out_rooms = Map::new();
        let mut refused = Map::new();
        let mut spent = 0usize;

        for (room, after_val) in rooms_obj {
            if room.is_empty() || slug(room) != *room {
                refused.insert(room.clone(), json!("not a room name"));
                continue;
            }
            let auth = match crate::readop::resolve_room_auth(&self.store, &own_lanes, room) {
                Ok(a) if a.own_lane => a,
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

    /// `chat.transport`: report transport availability and room/row census (gen3 ops.py transport_op).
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
        Ok(json!({ "provider": "fleetd-chat-jsonl", "availability": "observed", "rooms": rooms.len(), "total_rows": total_rows, "window_s": window_s as u64 }))
    }

    /// `chat.meld` (gen3 ops.py meld_op): the meld door's lines, and the rows the client signs, each with the block it owes.
    pub(crate) fn op_meld(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let via = opt_str(call.request, "via")?.unwrap_or("meld");
        if !matches!(via, "meld" | "standing") {
            return Err(Refusal::with("invalid_request", "chat.meld needs a spelling and its args"));
        }
        let args = opt_str_vec(call.request, "args")?;
        let body = opt_str(call.request, "body")?;
        let session = opt_str(call.request, "session")?.map(str::to_string);
        let client = call.request.get("client").filter(|c| c.is_object()).cloned().unwrap_or_else(|| json!({}));
        let poster = self.poster(call)?;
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
        let reply = agreement::submit_block_with(&self.store, &self.root, &ctx, &sub, Some(self.agreement_publisher())).map_err(map_err)?;
        // A node front keeps the block for its rooms' one writer, whose record is the one the land reads (gen3 agreementops).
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
        self.wake.notify();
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
        let reply = agreement::room_agreement_with(&self.store, &self.root, &ctx, room, Some(self.agreement_publisher())).map_err(map_err)?;
        serde_json::to_value(&reply).map_err(|e| Refusal::with("internal_error", e.to_string()))
    }

    /// `meld.signer` (gen3 agreementops.py:839-841): the resident's key, minted on first use, and the fleet's domain (the
    /// domain an agreement this resident signs names, as `meld.block` reads it above).
    pub(crate) fn op_meld_signer(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let mut out = crate::machinekey::describe(&self.store.global_dir).map_err(map_err)?;
        out["domain"] = serde_json::json!(call.caller_text("domain_id").unwrap_or("local"));
        Ok(out)
    }

    /// `machine.key.rotate`: rotate (or revoke+rotate) the resident's Ed25519 machine key.
    /// gen3 `fleetd/agreementops.py:846-858`: refuses non-bool `revoke` with `invalid_revoke`,
    /// demands `identity.revoke`, rotates the key, and returns `{old, new, op_id}` with a fresh UUID v4 `op_id`.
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
        // gen3 fleetd/agreementops.py:843-852: a routine rotation and a revoke both run as verb identity.revoke.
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

/// RFC 4122 lowercase UUID v4 string (`str(uuid.uuid4())` in gen3 `storage.py`).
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

