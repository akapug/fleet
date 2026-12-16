//! The standing room (gen3 parts/meld.py `_fold` … `_leave`): one open room per working pair, never sealed, where say never
//! blocks and recv returns at once. Its membership is the room's own control rows (standing.rs `fold`).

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
        let got = standing::fold(&parsed, carry.as_ref().and_then(Value::as_array).map(Vec::as_slice), head.as_deref());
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
        let cut = args.iter().position(|a| a == "--say").unwrap_or(args.len());
        let (peer, topic) = (args[0].clone(), args[1..cut].join(" "));
        let said = if cut < args.len() {
            let said = crate::postop::one_body(args[cut + 1..].join(" "), body, &format!("{} standing", self.via))?;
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
        let mut got = self.standing_say(&room, &said, "YIELD", folded)?;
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
        let raw = read_json(&path);
        let kept = raw.as_ref().filter(|r| int_of(r.get("idx")).is_some() && int_of(r.get("since")) == Some(since));
        let start = kept.and_then(|r| int_of(r.get("idx"))).unwrap_or(since);
        let floor = kept.and_then(|r| int_of(r.get("floor"))).map_or(start, |f| f.min(start));
        let (base, from) = (got.base, self.cursor_index(room, &rows) as i64);
        let accepted: BTreeSet<i64> = got.accepted.iter().copied().collect();
        let (mut out, mut seen): (Vec<String>, Seen) = (Vec::new(), Vec::new());
        for (i, m) in rows.iter().enumerate() {
            let i64i = i as i64;
            if i64i < (since - base).max((start - base).min(from)) || cf(&rows_text(m, "from")) == cf(&self.seat) || !accepted.contains(&(base + i64i)) {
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
    pub(super) fn standing_say(&self, room: &str, text: &str, marker: &str, folded: Option<(Vec<Row>, Standing)>) -> R<Answer> {
        let (text, marker) = (text.trim_matches(py_space), marker.to_uppercase());
        if text.is_empty() { return Err(self.refuse("standing_empty", &[])); }
        if !marker.is_empty() && !MARKERS.contains(&marker.as_str()) { return Err(self.refuse("marker", &[])); }
        broadcast_refusal(text)?;
        let (rows, got) = self.member(room, true, folded)?;
        let others: Vec<String> = got.members.iter().chain(&got.guests).filter(|x| cf(x) != cf(&self.seat)).cloned().collect();
        let body = if marker.is_empty() { text.to_string() } else { format!("{text} [{marker}]") };
        let mut posts = vec![self.seal(room, &standing_row(&others, &body), (!marker.is_empty()).then_some(marker.as_str()))?];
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
