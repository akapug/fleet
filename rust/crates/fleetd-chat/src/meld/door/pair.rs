
use super::*;
use crate::meld::standing::{self, Standing, StandingRow, CARRY_SUFFIX, PREFIX};

/// `_open_text`: the row that opens a pair's room.
fn open_text(seat: &str, peer: &str, topic: Option<&str>) -> String {
    let tail = topic.map(|t| format!(" | {}", t.replace('@', "").split_whitespace().collect::<Vec<_>>().join(" "))).unwrap_or_default();
    format!("@{} [STANDING-OPEN] pair={seat},{peer} by={seat} | {}{tail}", safe(peer), standing::DISCIPLINE)
}

/// `_standing_row`: a member's row, @-naming the others.
fn standing_row(others: &[String], text: &str) -> String {
    let at = others.iter().map(|n| format!("@{}", safe(n))).collect::<Vec<_>>().join(" ");
    [at.as_str(), "[STANDING]", text].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" ")
}

pub(super) fn standing_rows(rows: &[Row]) -> Vec<StandingRow> {
    let opt = |m: &Row, k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
    rows.iter()
        .map(|m| StandingRow { id: opt(m, "id"), ts: opt(m, "ts"), from: rows_text(m, "from"), text: rows_text(m, "text"), react: crate::render::truthy(m.get("react")) })
        .collect()
}

fn has_any(got: &Standing, seat: &str, guests: bool) -> bool {
    has(&got.members, seat) || (guests && has(&got.guests, seat))
}

fn other_pair(got: &Standing, seat: &str, peer: &str) -> bool {
    if got.pair.is_empty() { return false; }
    let (mut a, mut b) = (got.pair.iter().map(|p| cf(p)).collect::<Vec<_>>(), vec![cf(seat), cf(peer)]);
    a.sort();
    b.sort();
    a != b
}

impl Door<'_> {
    /// `_fold`: (rows, fold) of a standing room, `pending` read as if already in it.
    pub(super) fn fold_room(&self, room: &str, pending: &[Row]) -> R<(Vec<Row>, Standing)> {
        let mut rows = Room::read(self.store, room)?.rows;
        rows.extend(pending.iter().cloned());
        let carry = read_json_value(&self.store.chat_dir.join(format!("{}{CARRY_SUFFIX}", slug(room))));
        let parsed = standing_rows(&rows);
        let head = parsed.first().map(|r| standing::tkey(r.id.as_deref(), r.ts.as_deref(), &r.from, &r.text));
        let got = standing::fold(&parsed, carry.as_ref().and_then(Value::as_array).map(Vec::as_slice), head.as_deref(), &crate::roster::renamed_here(self.store));
        Ok((rows, got))
    }

    fn need_standing(&self, room: &str) -> R<()> {
        if standing::is_standing_room(room) { Ok(()) } else { Err(self.refuse("not_standing", &[kv("room", room), kv("prefix", PREFIX)])) }
    }

    /// `_member`: (rows, fold) of a standing room this seat is in, or the refusal.
    fn member(&self, room: &str, guest_ok: bool, folded: Option<(Vec<Row>, Standing)>) -> R<(Vec<Row>, Standing)> {
        self.need_standing(room)?;
        let (rows, got) = match folded { Some(f) => f, None => self.fold_room(room, &[])? };
        if !has_any(&got, &self.seat, guest_ok) {
            let members = if got.members.is_empty() { t("no_members", &[kv("via", &self.via)]) } else { names(&got.members, ", ") };
            let guests = if got.guests.is_empty() { String::new() } else { format!("; guests: {}", names(&got.guests, ", ")) };
            return Err(self.refuse("not_member", &[kv("seat", safe(&self.seat)), kv("how", if guest_ok { "in" } else { "a member of" }), kv("room", room), kv("members", members), kv("guests", guests)]));
        }
        Ok((rows, got))
    }

    /// `_open`: the pair's room, opened if it is not.
    fn open(&self, peer: &str, topic: Option<&str>) -> R<Answer> {
        let peer = self.invitee(peer, "standing")?;
        if cf(&peer) == cf(&self.seat) { return Err(self.refuse("open_self", &[])); }
        if matches!(self.poster.membership(&peer).as_str(), "ABSENT" | "REGISTERED" | "UNKNOWN") {
            return Err(self.refuse("open_unknown", &[kv("peer", crate::render::py_repr(&json!(peer)))]));
        }
        let room = standing::room_for(&self.seat, &peer);
        let folded = self.fold_room(&room, &[])?;
        let c = [kv("via", &self.via), kv("room", &room), kv("seat", safe(&self.seat)), kv("peer", safe(&peer))];
        let got = &folded.1;
        if got.pair.iter().any(|p| has(&got.members, p)) || (!got.members.is_empty() && got.pair.is_empty()) {
            let members = names(&got.members, ",");
            self.member(&room, false, Some(folded.clone()))?;
            let mut lines = vec![t("exists", &[c.as_slice(), &[kv("members", members)]].concat())];
            lines.extend(tl("next", &c));
            return Ok(said_lines(lines));
        }
        if other_pair(got, &self.seat, &peer) {
            return Err(self.refuse("not_pair", &[c.as_slice(), &[kv("pair", names(&got.pair, ","))]].concat()));
        }
        let post = self.seal(&room, &open_text(&self.seat, &peer, topic), None)?;
        let mut lines = tl("opened", &c);
        lines.extend(tl("next", &c));
        Ok(Answer { lines, posts: vec![post], ..Answer::default() })
    }

    /// `_standing`: `standing <peer> [topic...] [--say TEXT]`.
    pub(super) fn standing(&self, args: &[String], body: Option<&str>) -> R<Answer> {
        let cut = super::ahead(args).iter().position(|a| a == "--say").unwrap_or(args.len());
        let (peer, topic) = (args[0].clone(), super::text_of(&args[1..cut]));
        let said = if cut < args.len() {
            let said = crate::postop::one_body(args[cut + 1..].join(" "), body, &format!("{} standing", self.via), None, false)?;
            if said.trim_matches(py_space).is_empty() {
                return Err(self.refuse("standing_say_empty", &[kv("via", &self.via), kv("peer", safe(&peer))]));
            }
            Some(said)
        } else { None };
        let peer = self.invitee(&peer, "standing")?;
        let mut opened = self.open(&peer, (!topic.is_empty()).then_some(topic.as_str()))?;
        let room = standing::room_for(&self.seat, &peer);
        if !topic.is_empty() && opened.posts.is_empty() {
            return Err(self.refuse("standing_topic_dropped", &[kv("via", &self.via), kv("room", &room), kv("peer", safe(&peer)), kv("words", crate::render::py_repr(&json!(topic)))]));
        }
        let Some(said) = said else { return Ok(opened) };
        let pending: Vec<Row> = opened.posts.iter().filter_map(|p| p.get("row").and_then(Value::as_object).cloned()).collect();
        let folded = if pending.is_empty() { None } else { Some(self.fold_room(&room, &pending)?) };
        let mut got = self.standing_say(&room, &said, "YIELD", folded, None)?;
        if !pending.is_empty() { got.read = None; }
        opened.posts.extend(got.posts);
        opened.lines.extend(got.lines);
        Ok(Answer { posts: opened.posts, lines: opened.lines, ..got })
    }

    /// `_add`: `invite <seat> --into <standing room>` adds a member.
    pub(super) fn add(&self, room: &str, who: &str) -> R<Answer> {
        let who = who.trim_start_matches('@');
        self.invitee(who, "invite")?;
        let got = self.member(room, false, None)?.1;
        let c = [kv("via", &self.via), kv("room", room), kv("who", safe(who))];
        if has_any(&got, who, true) { return Ok(said_lines(vec![t("already_member", &c)])); }
        let row = format!("@{} [STANDING-ADD] seat={who} by={} | join: fleet chat {} join {room}", safe(who), self.seat, self.via);
        Ok(Answer { posts: vec![self.seal(room, &row, None)?], lines: tl("added", &c), ..Answer::default() })
    }

    /// `_pull`: a third seat for one exchange.
    pub(super) fn pull(&self, room: &str, guest: &str, question: &str) -> R<Answer> {
        self.need_standing(room)?;
        let guest = self.invitee(guest, "pull")?;
        let question = question.split_whitespace().collect::<Vec<_>>().join(" ");
        if question.is_empty() { return Err(self.refuse("pull_no_question", &[])); }
        let got = self.member(room, false, None)?.1;
        if has_any(&got, &guest, true) {
            return Err(self.refuse("pull_in", &[kv("who", safe(&guest)), kv("room", room)]));
        }
        let text = format!("@{} [STANDING-GUEST] seat={guest} by={} | for ONE exchange: {question} | answer with: fleet chat {} say {room} \"...\"", safe(&guest), self.seat, self.via);
        Ok(Answer { posts: vec![self.seal(room, &text, None)?], lines: vec![t("pulled", &[kv("room", room), kv("who", safe(&guest))])], ..Answer::default() })
    }

    pub(super) fn standing_join(&self, room: &str) -> R<Answer> {
        let (rows, got) = self.member(room, true, None)?;
        let guest = if has(&got.guests, &self.seat) { t("as_guest", &[]) } else { String::new() };
        let post = self.seal(room, &format!("[STANDING-JOINED] seat={}", self.seat), None)?;
        Ok(Answer { posts: vec![post], lines: tl("standing_joined", &[kv("via", &self.via), kv("room", room), kv("seat", safe(&self.seat)), kv("n", rows.len()), kv("guest", guest)]), ..Answer::default() })
    }

    /// `_standing_recv`: every member's row since this seat's last read, at once.
    pub(super) fn standing_recv(&self, room: &str) -> R<Answer> {
        let (rows, got) = self.member(room, true, None)?;
        let since = got.admitted.get(&cf(&self.seat)).copied().unwrap_or(0);
        let path = self.path(room, "standing");
        // Read under a former name, it is read: without that place the first look after a rename shows the whole room again.
        // Only names proven still retired by the roster count as former names here; a reused roster name is a distinct seat.
        let former = crate::roster::former_names_here(self.store, &self.seat);
        let keep = |raw: Option<Row>| raw.filter(|r| int_of(r.get("idx")).is_some() && int_of(r.get("since")) == Some(since));
        let kept = keep(read_json(&path)).or_else(|| {
            former.iter()
                .filter_map(|name| keep(read_json(&self.path_of(room, "standing", name))))
                .max_by_key(|r| int_of(r.get("idx")).unwrap_or(0))
        });
        let mine: BTreeSet<String> = std::iter::once(cf(&self.seat)).chain(former.iter().map(|name| cf(name))).collect();
        let start = kept.as_ref().and_then(|r| int_of(r.get("idx"))).unwrap_or(since);
        let floor = kept.as_ref().and_then(|r| int_of(r.get("floor"))).map_or(start, |f| f.min(start));
        let (base, from) = (got.base, self.cursor_index(room, &rows) as i64);
        let accepted: BTreeSet<i64> = got.accepted.iter().copied().collect();
        let (mut out, mut seen): (Vec<String>, Seen) = (Vec::new(), Vec::new());
        for (i, m) in rows.iter().enumerate() {
            let i64i = i as i64;
            if i64i < (since - base).max((start - base).min(from)) || mine.contains(&cf(&rows_text(m, "from"))) || !accepted.contains(&(base + i64i)) {
                continue;
            }
            if i64i >= start - base {
                out.push(format!("[standing {room}] {}: {}", safe(&rows_text(m, "from")), rows_text(m, "text")));
                seen.push((i, out.last().cloned()));
            } else if i64i < floor - base {
                seen.push((i, None));
            }
        }
        let state = json!({"room": room, "self": self.seat, "idx": base + rows.len() as i64, "since": since, "floor": floor});
        let _ = crate::store::atomic_write(&path, serde_json::to_string(&state).unwrap_or_default().as_bytes());
        let lines = if out.is_empty() { vec![t("standing_nothing", &[kv("room", room)])] } else { out };
        let len = rows.len();
        Ok(Answer { lines, read: Some((room.to_string(), rows, len, seen)), ..Answer::default() })
    }

    /// `_standing_say`: one row to the room's others; a guest leaves after its one exchange.
    pub(super) fn standing_say(&self, room: &str, text: &str, marker: &str, folded: Option<(Vec<Row>, Standing)>, hold_why: Option<String>) -> R<Answer> {
        let (text, marker) = (text.trim_matches(py_space), marker.to_uppercase());
        if text.is_empty() { return Err(self.refuse("standing_empty", &[])); }
        if !marker.is_empty() && !MARKERS.contains(&marker.as_str()) { return Err(self.refuse("marker", &[])); }
        broadcast_refusal(text)?;
        let (rows, got) = self.member(room, true, folded)?;
        let others: Vec<String> = got.members.iter().chain(&got.guests).filter(|x| cf(x) != cf(&self.seat)).cloned().collect();
        let body = if marker.is_empty() { text.to_string() } else { format!("{text} [{marker}]") };
        let mut posts = vec![self.seal_hold_why(room, &standing_row(&others, &body), (!marker.is_empty()).then_some(marker.as_str()), hold_why)?];
        let woke = if others.is_empty() { t("nobody", &[]) } else { names(&others, ", ") };
        let mut lines = vec![t("standing_said", &[kv("room", room), kv("seat", safe(&self.seat)), kv("woke", woke)])];
        if has(&got.guests, &self.seat) {
            posts.push(self.seal(room, &format!("[STANDING-LEFT] seat={} | one exchange, done", self.seat), None)?);
            lines.push(t("guest_left", &[kv("room", room)]));
        }
        let len = rows.len();
        Ok(Answer { posts, lines, read: Some((room.to_string(), rows, len, Vec::new())), ..Answer::default() })
    }

    pub(super) fn leave(&self, room: &str) -> R<Answer> {
        self.member(room, true, None)?;
        Ok(Answer { posts: vec![self.seal(room, &format!("[STANDING-LEFT] seat={}", self.seat), None)?], lines: vec![t("left", &[kv("room", room)])], ..Answer::default() })
    }
}

impl Poster<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn asked_seat(
        &self,
        seat: &str,
        text: &str,
        to: Option<&str>,
        chosen_room: bool,
        rows: &Map<String, Value>,
        failed: bool,
        now: f64,
    ) -> Option<String> {
        let told = crate::address::declared_fyi(text) || self.report_lead(text).is_some();
        if !self.is_party()
            || (told && (to.is_some() || !crate::deliverable::PAIR_ROOM_ADDRESSED))
        {
            return None;
        }
        let people = self.owner_names();
        if crate::store::is_machine(seat) || people.contains(&cf(seat)) {
            return None;
        }
        let target: String = match to {
            Some(t) => t.trim_start_matches('@').to_owned(),
            None => {
                if chosen_room
                    || crate::address::broadcast(text, self.settings.flag("wake.broadcast_lead_only"), false)
                {
                    return None;
                }
                let caps = Poster::addressee_caps(self.store, text, &[], rows, failed);
                if caps.len() != 1 {
                    return None;
                }
                let cap = &caps[0];
                if !cap.get("error").is_none_or(Value::is_null)
                    || !cap.get("subaddress").is_none_or(Value::is_null)
                    || cap.get("membership").and_then(Value::as_str) != Some("JOINED")
                {
                    return None;
                }
                cap.get("canonical").and_then(Value::as_str)?.to_owned()
            }
        };
        if failed {
            return None;
        }
        let keys = crate::roster::canonical_keys(&target, rows);
        if keys.len() != 1 {
            return None;
        }
        let peer = &keys[0];
        if crate::names::recipient_matches(peer, seat)
            || crate::store::is_machine(peer)
            || people.contains(&cf(peer))
        {
            return None;
        }
        if self.held_line(peer, now).is_some() {
            return None;
        }
        // An automatic room needs a live waiter now (COVERED); re-arming/busy/deaf/pane seats keep a plain row.
        self.peer_covered(peer, now).then(|| peer.clone())
    }

    pub(crate) fn move_into_room(
        &self,
        seat: &str,
        peer: &str,
        text: &str,
        client: Option<&Value>,
        rows: &Map<String, Value>,
        failed: bool,
    ) -> Option<(String, String, Vec<Value>, String)> {
        let told = crate::address::declared_fyi(text) || self.report_lead(text).is_some();
        let room = standing::room_for(seat, peer);
        let room_obj = Room::read(self.store, &room).ok()?;
        let carry = read_json_value(&self.store.chat_dir.join(format!("{}{CARRY_SUFFIX}", slug(&room))));
        let parsed = standing_rows(&room_obj.rows);
        let head = parsed.first().map(|r| standing::tkey(r.id.as_deref(), r.ts.as_deref(), &r.from, &r.text));
        let got = standing::fold(&parsed, carry.as_ref().and_then(Value::as_array).map(Vec::as_slice), head.as_deref(), &crate::roster::renamed_here(self.store));
        let pair = !got.pair.is_empty() && got.pair.iter().any(|p| has(&got.members, p));
        let people: Vec<String> = got.members.iter().chain(&got.guests).cloned().collect();
        if (!pair && (!got.members.is_empty() || other_pair(&got, seat, peer)))
            || (pair && !(has(&people, seat) && has(&people, peer)))
        {
            return None;
        }
        if told && !pair {
            return None;
        }
        let others: Vec<String> = if pair {
            people.into_iter().filter(|x| cf(x) != cf(seat)).collect()
        } else {
            vec![peer.to_owned()]
        };
        let mut before: Vec<Value> = Vec::new();
        if !pair {
            let opened = self.seal(&room, &open_text(seat, peer, None), client, None).ok()?;
            before.push(Value::Object(opened));
        }
        if !told && !self.peer_grounded(peer, &room, rows, failed) {
            before.push(self.standing_pointer(peer, &room, client).ok()?);
        }
        let key = if told {
            "moved_told"
        } else if crate::address::declared_act(text) {
            "moved_act"
        } else {
            "moved"
        };
        let said = t(key, &[kv("peer", safe(peer)), kv("room", &room)]);
        let unmentioned: Vec<String> = others
            .into_iter()
            .filter(|n| !crate::address::mentions(text, n))
            .collect();
        Some((room, standing_row(&unmentioned, text), before, said))
    }

    fn peer_grounded(&self, peer: &str, room: &str, rows: &Map<String, Value>, failed: bool) -> bool {
        if failed {
            return false;
        }
        let session = rows
            .iter()
            .find(|(k, _)| cf(k) == cf(peer))
            .and_then(|(_, v)| v.get("session"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let (cur, fault) = crate::cursor::checked(self.store, room, peer, session, false);
        if fault.is_some() {
            return false;
        }
        if cur.is_some() {
            return true;
        }
        session.is_some() && crate::wake::carried_position(self.store, room, peer, session).is_some()
    }

    fn standing_pointer(&self, peer: &str, room: &str, client: Option<&Value>) -> R<Value> {
        let dm = crate::store::dm_room(peer);
        let text = t("pointer", &[kv("peer", safe(peer)), kv("room", room)]);
        let mut sealed = self.seal(&dm, &text, client, None)?;
        let Some(row) = sealed.get_mut("row").and_then(Value::as_object_mut) else {
            return Err(Refused { text: "fleet chat: pointer row malformed".into(), rc: 2 });
        };
        row.insert("dm".into(), json!(peer));
        row.insert("dm_display".into(), json!(peer));
        row.remove("addressees");
        let sign = crate::store::canonical_row_bytes(&Value::Object(row.clone()))
            .map_err(|e| Refused { text: format!("chat.post: {e}"), rc: 2 })?;
        let mut out = Map::new();
        out.insert("row".into(), Value::Object(row.clone()));
        out.insert("room".into(), json!(dm));
        out.insert("sign_hex".into(), json!(fleetd_infra::crypto::hex_encode(&sign)));
        Ok(Value::Object(out))
    }
}
