
use crate::address;
use crate::names::{canonical, clip, names_match, recipient_matches, seat_label};
use crate::pending::{commit_key, epoch, fault_lines, fmt_age, is_ask, recipients, roster_keys, ConsumeMemo, Pending};
use crate::render::{display_note, foreign_note, launder, truthy, Line, Row, Verifier};
use crate::roster;
use crate::store::{dm_room, is_machine};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const INVITE_TAG: &str = "[MELD-INVITE e:";
const CLASSES: [&str; 5] = ["owner", "act", "service_act", "seat", "service"];
const TEXT: usize = 100;

struct Item {
    id: String,
    r#where: String,
    room: String,
    from: String,
    state: &'static str,
    ts: Option<Value>,
    text: String,
    next: String,
    row: Row,
    cls: &'static str,
    folded: Option<&'static str>,
}

fn recipient_for(
    m: &Row,
    is_dm: bool,
    me: &str,
    names: &[String],
    keys: &BTreeMap<String, String>,
) -> Option<String> {
    if is_dm {
        if let Some(dm) = m.get("dm").filter(|v| truthy(Some(v))) {
            let dm_s = crate::render::py_str(dm);
            canonical(&dm_s)
                .filter(|c| names_match(c, names))
                .map(|_| {
                    let shown = m
                        .get("dm_display")
                        .filter(|v| truthy(Some(v)))
                        .map(crate::render::py_str)
                        .unwrap_or_else(|| dm_s.clone());
                    let trimmed = shown.trim().trim_start_matches('@');
                    if crate::names::is_seat_token(trimmed) {
                        trimmed.to_string()
                    } else {
                        dm_s.trim().trim_start_matches('@').to_string()
                    }
                })
        } else if !(truthy(m.get("ack")) || truthy(m.get("react")) || truthy(m.get("ambient"))) {
            Some(me.to_string())
        } else {
            None
        }
    } else {
        recipients(m, keys, false)
            .into_iter()
            .find(|(c, _)| names_match(c, names))
            .map(|(_, shown)| shown)
    }
}

fn get<'a>(row: &'a Row, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).unwrap_or("")
}

fn mention_in(lead: &str, names: &[String]) -> bool {
    let t: Vec<char> = lead.chars().collect();
    names.iter().filter(|n| !n.is_empty()).any(|n| {
        let n: Vec<char> = n.to_lowercase().chars().collect();
        (0..t.len()).any(|i| {
            if t[i] != '@' || (i > 0 && (t[i - 1].is_ascii_alphanumeric() || "._\u{60}-".contains(t[i - 1]))) || i + 1 + n.len() > t.len() {
                return false;
            }
            let word: String = t[i + 1..i + 1 + n.len()].iter().collect::<String>().to_lowercase();
            if word.chars().collect::<Vec<_>>() != n {
                return false;
            }
            let after = &t[i + 1 + n.len()..];
            match after.first() {
                None => true,
                Some('/') => after.get(1).is_some_and(|c| c.is_ascii_alphanumeric()),
                Some('.') => !after.get(1).is_some_and(|c| c.is_ascii_alphanumeric() || "_\u{60}-".contains(*c)),
                Some(&c) => !(c.is_ascii_alphanumeric() || "_/\u{60}-".contains(c)),
            }
        })
    })
}

/// pendingview.is_invite.
pub(crate) fn is_invite(row: &Row, names: &[String]) -> bool {
    if truthy(row.get("react")) || truthy(row.get("ack")) {
        return false;
    }
    let text = get(row, "text");
    if !text.contains(INVITE_TAG) || names_match(get(row, "from"), names) {
        return false;
    }
    if truthy(row.get("dm")) && !names_match(get(row, "dm"), names) {
        return false;
    }
    let lead = address::lead_tokens(text);
    lead.contains(INVITE_TAG) && mention_in(&lead, names)
}

impl Pending<'_> {
    fn owner_names(&self) -> Vec<String> {
        let names: Vec<String> = self.settings.words("chat.owner_names").iter().map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).collect();
        if !names.is_empty() {
            return names;
        }
        for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
            if let Some(v) = std::env::var(var).ok().filter(|v| !v.is_empty()) {
                return vec![v.to_lowercase()];
            }
        }
        vec!["owner".into()]
    }

    /// inbox._next: the one step that clears a row from the list.
    fn next_step(&self, m: &Row, room: &str, own: &str, names: &[String], v: &Verifier) -> String {
        let rid = get(m, "id");
        if let Some(own_next) = m.get("next").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if is_machine(get(m, "from")) && v.verify(m).0 == "VERIFIED" {
                return launder(own_next);
            }
        }
        if room.starts_with("meld-") && !room.starts_with("meld-0-standing-") {
            return format!("fleet chat meld recv {room}");
        }
        if is_ask(m, names) {
            if room == own || room.starts_with(crate::store::DM_PREFIX) || room.starts_with("meld-0-standing-") {
                return format!("answer it: fleet chat dm {} 'your answer'", seat_label(get(m, "from")));
            }
            return format!("answer it: fleet chat post --room {room} --reply-to {rid} 'your answer'");
        }
        format!("fleet chat ack {rid} done")
    }

    /// inbox._class.
    fn class_of(&self, m: &Row, names: &[String], seats: Option<&BTreeSet<String>>, owners: &[String], v: &Verifier) -> &'static str {
        let frm = get(m, "from").trim();
        if owners.contains(&frm.to_lowercase()) {
            return "owner";
        }
        let service = seats.is_some_and(|s| is_machine(frm) || !s.contains(&canonical(frm).unwrap_or_default()));
        let act = address::declared_act(get(m, "text")) || is_ask(m, names) || is_invite(m, names)
            || (service && crate::store::is_verify_sender(frm) && v.verify(m).0 == "VERIFIED");
        match (service, act) {
            (true, true) => "service_act",
            (true, false) => "service",
            (false, true) => "act",
            (false, false) => "seat",
        }
    }

    fn owed_items(&self, seat: &str, lane_shown: &BTreeMap<String, Line>) -> (Vec<Item>, Vec<crate::pending::Fault>, i64) {
        let (rows, failed) = roster::roster_checked(self.store);
        let now = crate::readop::now_epoch();
        let mut names = vec![seat.to_string()];
        for a in roster::aliases_for(self.store, seat).into_iter().chain(roster::alias_names(seat, &rows, now)) {
            if !names.iter().any(|n| recipient_matches(n, &a)) {
                names.push(a);
            }
        }
        let me = canonical(seat).unwrap_or_else(|| seat.to_string());
        let own = dm_room(seat);
        let my_lanes: BTreeSet<String> = names.iter().map(|n| dm_room(n)).collect();
        let mut faults = Vec::new();
        if failed {
            faults.push(crate::pending::Fault { kind: "roster".into(), r#where: "the seat roster".into(), reason: "unreadable".into() });
        }
        let mut query_names: BTreeSet<String> = names.iter().filter_map(|n| canonical(n)).collect();
        for lane in &my_lanes {
            if crate::readop::dm_lane_allowed_for(self.store, &my_lanes, lane) {
                query_names.insert(format!("room:{lane}"));
            }
        }
        let owes: Vec<_> = crate::owedindex::query_batch(
            self.store,
            &[crate::owedindex::Query::To { names: query_names, only_from_fold: None }],
            &mut faults,
        )
        .pop()
        .unwrap_or_default()
        .into_iter()
        .filter(|o| crate::readop::dm_row_party_allowed(self.store, &my_lanes, None, &o.room, &o.row, false))
        .collect();
        let touched_rooms: BTreeSet<String> = owes.iter().map(|o| crate::store::slug(&o.room)).collect();
        crate::readop::filter_dm_faults(self.store, &mut faults, &my_lanes, &touched_rooms, false);
        let keys = roster_keys(&rows);
        let mut memo = ConsumeMemo::new(&rows);
        let seats: Option<BTreeSet<String>> = (!failed).then(|| keys.keys().cloned().collect());
        let owners = self.owner_names();
        let v = Verifier::new(self.store);
        let mut items: Vec<Item> = Vec::new();
        let mut acks_by_room: BTreeMap<String, BTreeMap<(String, String), String>> = BTreeMap::new();
        for owe in &owes {
            let m = &owe.row;
            let room = owe.room.clone();
            let is_dm = crate::store::slug(&room).starts_with(crate::store::DM_PREFIX);
            if names_match(get(m, "from"), &names) {
                continue;
            }
            let Some(rc) = recipient_for(m, is_dm, &me, &names, &keys) else { continue };
            let acks = acks_by_room.entry(room.clone()).or_insert_with(|| {
                let (acts, _f) = crate::pending::ack_acts(self.store, &room);
                let mut map = BTreeMap::new();
                for x in acts {
                    let sender = canonical(get(&x, "from")).unwrap_or_default();
                    let state = x.get("ackstate").and_then(Value::as_str).unwrap_or("done").to_string();
                    for a in crate::render::ack_ids(&x) {
                        map.insert((a, sender.clone()), state.clone());
                    }
                }
                map
            });
            let mut row_faults = Vec::new();
            let st = self.consume_state(m, owe, &rc, acks, &mut memo, failed, &mut row_faults);
            faults.extend(row_faults);
            let text = get(m, "text");
            if st == "acted" || (st == "seen" && address::declared_fyi(text) && !address::declared_act(text)) {
                continue;
            }
            let id = get(m, "id").to_string();
            let shown = if is_dm { lane_shown.get(&id) } else { None };
            let body = match shown {
                Some(line) => {
                    let whole = launder(text);
                    if line.partial {
                        let chars = self.settings.usize("chat.read_row_chars");
                        let (kept, dropped, unit) = crate::render::clip(&whole, Some(chars), None);
                        format!("{kept} … [+{dropped} {unit} cut; {} prints it whole]", crate::render::whole_command(&id))
                    } else {
                        whole
                    }
                }
                None => {
                    let whole = launder(text);
                    let shown = clip(&whole, TEXT);
                    if shown != whole {
                        format!("{shown} [\u{60}{}\u{60} prints it whole]", crate::render::whole_command(&id))
                    } else {
                        shown
                    }
                }
            };
            let state = match st.as_str() {
                "seen" => "read",
                "unknown" => "unknown",
                _ => "unread",
            };
            items.push(Item {
                id: id.clone(),
                r#where: if is_dm { "dm".into() } else { format!("#{room}") },
                from: format!("← {}", seat_label(get(m, "from"))),
                state,
                ts: m.get("ts").cloned(),
                text: body,
                next: self.next_step(m, &room, &own, &names, &v),
                room,
                cls: self.class_of(m, &names, seats.as_ref(), &owners, &v),
                row: m.clone(),
                folded: None,
            });
        }
        (items, faults, now)
    }

    /// Count owed inbox rows per seat in one batch pass over `owedindex::query_batch`, matching
    /// [`Self::owed_items`]'s recipient, DM-privacy, ack, and seen-FYI rules. Returns `None` for any
    /// seat whose roster, owed index, ack file, or cursor read hit a fault (fail-closed: never `Some(0)`).
    pub fn owed_counts(&self, seats: &[String]) -> BTreeMap<String, Option<i64>> {
        if seats.is_empty() {
            return BTreeMap::new();
        }
        let (rows, failed) = roster::roster_checked_shared(self.store);
        if failed {
            return seats.iter().map(|s| (s.clone(), None)).collect();
        }
        let now = crate::readop::now_epoch();
        let mut seat_meta: Vec<(String, Vec<String>, BTreeSet<String>)> = Vec::with_capacity(seats.len());
        let mut queries: Vec<crate::owedindex::Query<'_>> = Vec::with_capacity(seats.len());
        for seat in seats {
            let mut names = vec![seat.clone()];
            for a in roster::aliases_for(self.store, seat).into_iter().chain(roster::alias_names(seat, &rows, now)) {
                if !names.iter().any(|n| recipient_matches(n, &a)) {
                    names.push(a);
                }
            }
            let my_lanes: BTreeSet<String> = names.iter().map(|n| dm_room(n)).collect();
            let mut query_names: BTreeSet<String> = names.iter().filter_map(|n| canonical(n)).collect();
            for lane in &my_lanes {
                if crate::readop::dm_lane_allowed_for(self.store, &my_lanes, lane) {
                    query_names.insert(format!("room:{lane}"));
                }
            }
            queries.push(crate::owedindex::Query::To { names: query_names, only_from_fold: None });
            seat_meta.push((seat.clone(), names, my_lanes));
        }
        let mut batch_faults = Vec::new();
        let owed_batches = crate::owedindex::query_batch(self.store, &queries, &mut batch_faults);
        let keys = roster_keys(&rows);
        let mut memo = ConsumeMemo::new(&rows);
        type AckStates = BTreeMap<(String, String), String>;
        let mut acks_by_room: BTreeMap<String, (AckStates, Option<String>)> = BTreeMap::new();
        let mut out = BTreeMap::new();
        for ((seat, names, my_lanes), raw_owes) in seat_meta.into_iter().zip(owed_batches) {
            let owes: Vec<_> = raw_owes
                .into_iter()
                .filter(|o| crate::readop::dm_row_party_allowed(self.store, &my_lanes, None, &o.room, &o.row, false))
                .collect();
            let touched_rooms: BTreeSet<String> = owes.iter().map(|o| crate::store::slug(&o.room)).collect();
            let mut seat_faults = batch_faults.clone();
            crate::readop::filter_dm_faults(self.store, &mut seat_faults, &my_lanes, &touched_rooms, false);
            let me = canonical(&seat).unwrap_or_else(|| seat.clone());
            let mut count = 0i64;
            for owe in &owes {
                let m = &owe.row;
                let room = &owe.room;
                let is_dm = crate::store::slug(room).starts_with(crate::store::DM_PREFIX);
                if names_match(get(m, "from"), &names) {
                    continue;
                }
                let Some(rc) = recipient_for(m, is_dm, &me, &names, &keys) else { continue };
                let (acks, ack_fault) = acks_by_room.entry(room.clone()).or_insert_with(|| {
                    let (acts, fault) = crate::pending::ack_acts_shared(self.store, room);
                    let mut map = BTreeMap::new();
                    for x in acts.iter() {
                        let sender = canonical(get(x, "from")).unwrap_or_default();
                        let state = x.get("ackstate").and_then(Value::as_str).unwrap_or("done").to_string();
                        for a in crate::render::ack_ids(x) {
                            map.insert((a, sender.clone()), state.clone());
                        }
                    }
                    (map, fault)
                });
                if let Some(why) = ack_fault {
                    seat_faults.push(crate::pending::Fault { kind: "acks".into(), r#where: room.clone(), reason: why.clone() });
                }
                let mut row_faults = Vec::new();
                let st = self.consume_state(m, owe, &rc, acks, &mut memo, false, &mut row_faults);
                seat_faults.extend(row_faults);
                let text = get(m, "text");
                if st == "acted" || (st == "seen" && address::declared_fyi(text) && !address::declared_act(text)) {
                    continue;
                }
                count += 1;
            }
            out.insert(seat, seat_faults.is_empty().then_some(count));
        }
        out
    }

    /// The newest row the inbox lists UNREAD for `seat`, with its room (None for its DM lane) and its stamp: what the beacon
    /// pass types a pane seat's read for (beaconpass `rearm_pass`), so the pane wake and `fleet chat read --dm` name one set.
    pub(crate) fn newest_unread(&self, seat: &str) -> Option<(Row, Option<String>, f64)> {
        let (items, _faults, _now) = self.owed_items(seat, &BTreeMap::new());
        let it = items.into_iter().filter(|it| it.state == "unread").max_by_key(|it| commit_key(&it.row).unwrap_or(0))?;
        let room = it.r#where.strip_prefix('#').map(str::to_owned);
        let at = epoch(it.ts.as_ref()).map_or(0.0, |s| s as f64);
        Some((it.row, room, at))
    }

    /// The inbox replaces the raw DM page. Only bodies surviving its own fold, cap
    /// and preview budget were actually shown. Keep the room for each receipt.
    pub(crate) fn inbox_shown(&self, seat: &str, lane_shown: &BTreeMap<String, Line>, unfold: bool, limit: Option<i64>, spell: &str)
        -> (Vec<String>, BTreeMap<String, Vec<String>>) {
        let mut whole = BTreeMap::<String, Vec<String>>::new();
        let mut listed: Vec<(String, String, usize)> = Vec::new();
        let (mut items, faults, now) = self.owed_items(seat, lane_shown);
        let v = Verifier::new(self.store);
        let named: Vec<String> = self.settings.words("chat.inbox_order").into_iter().filter(|c| CLASSES.contains(&c.as_str())).collect();
        let mut order: Vec<String> = Vec::new();
        for c in named.into_iter().chain(CLASSES.iter().map(|c| c.to_string())) {
            if !order.contains(&c) {
                order.push(c);
            }
        }
        let rank = |c: &str| order.iter().position(|o| o == c).unwrap_or(CLASSES.len());
        items.sort_by_key(|x| (rank(x.cls), -(commit_key(&x.row).unwrap_or(0))));
        let (items, folded) = if unfold { (items, Vec::new()) } else { self.fold(items, now) };
        if items.is_empty() && faults.is_empty() && folded.is_empty() {
            return (vec![format!("fleet chat inbox (as {}): nothing waits for you: no row addressed to you in your DM lane or a room is unacked and unanswered, and no ask, decision or task of yours waits; what you sent is \u{60}fleet chat pending\u{60}", seat_label(seat))], whole);
        }
        let cap = limit.filter(|l| *l > 0).map(|l| l as usize).unwrap_or_else(|| self.settings.usize("chat.inbox_rows"));
        let total = items.len() + folded.len();
        let more = if items.len() > cap { format!(" — showing {cap}; {} more not listed (\u{60}{spell} --last {total}\u{60} lists them)", items.len() - cap) } else { String::new() };
        let folded_note = if folded.is_empty() { String::new() } else { format!("; {} folded below", folded.len()) };
        let mut out = vec![format!("fleet chat inbox (as {}): {total} waiting{more}{folded_note}", seat_label(seat))];
        if !items.is_empty() {
            let mut count: BTreeMap<&str, usize> = BTreeMap::new();
            for it in &items {
                *count.entry(it.state).or_default() += 1;
            }
            let words = [("unread", "UNREAD"), ("read", "READ, not answered"), ("unknown", "UNKNOWN"), ("waiting", "WAITING on someone else")];
            let counted = words.iter().filter_map(|(k, w)| count.get(k).map(|n| format!("{n} {w}"))).collect::<Vec<_>>().join(", ");
            out.push(format!("sent to you, in your DM lane and rooms: {counted}"));
            for it in items.iter().take(cap) {
                if !it.id.is_empty() && it.text == launder(get(&it.row, "text")) {
                    // The item's last line is its `next:` line, pushed just below.
                    listed.push((it.room.clone(), it.id.clone(), out.len() + 1));
                }
                let age = epoch(it.ts.as_ref()).map(|s| fmt_age(now - s)).unwrap_or_else(|| "?".into());
                let tags = format!("{}{}{}", display_note(&it.row), foreign_note(&it.row), v.tag(&it.row));
                let word = it.state.to_uppercase();
                let id8: String = it.id.chars().take(8).collect();
                out.push(format!("  {word:<8} {id8:<8} {:<16} {:<30} {age:>4}  {}{tags}", it.from, it.r#where, it.text));
                out.push(format!("           next: {}", it.next));
            }
        }
        out.extend(self.folds(&folded, now, spell, total));
        out.extend(fault_lines(&faults));
        out.push("  what you sent and whether it was read or answered: fleet chat pending".into());
        // A harness shows a long answer only from its head (render::whole), as a page read's receipt counts it.
        let seen = crate::render::whole(&out.iter().map(|l| Some(l.as_str())).collect::<Vec<_>>());
        for (room, id, last) in listed {
            if last < seen {
                whole.entry(room).or_default().push(id);
            }
        }
        (out, whole)
    }

    /// inbox._fold.
    fn fold(&self, items: Vec<Item>, now: i64) -> (Vec<Item>, Vec<Item>) {
        let after = self.settings.int("chat.inbox_fold_after_s");
        let keep = self.settings.int("chat.inbox_fold_keep");
        let (mut listed, mut folded) = (Vec::new(), Vec::new());
        let mut seen: BTreeMap<(String, String), i64> = BTreeMap::new();
        for mut it in items {
            if it.cls != "service" || it.r#where == "dm" {
                listed.push(it);
                continue;
            }
            let place = (get(&it.row, "from").to_string(), it.r#where.clone());
            let n = seen.entry(place).or_default();
            *n += 1;
            let stamp = epoch(it.ts.as_ref());
            let why = if keep > 0 && *n > keep {
                Some("superseded")
            } else if after > 0 && stamp.is_some_and(|s| now - s > after) {
                Some("old")
            } else {
                None
            };
            match why {
                Some(w) => {
                    it.folded = Some(w);
                    folded.push(it);
                }
                None => listed.push(it),
            }
        }
        (listed, folded)
    }

    /// inbox._folds.
    fn folds(&self, folded: &[Item], now: i64, spell: &str, total: usize) -> Vec<String> {
        if folded.is_empty() {
            return Vec::new();
        }
        struct Who {
            n: usize,
            r#where: BTreeMap<String, usize>,
            why: BTreeMap<&'static str, usize>,
            ages: Vec<i64>,
        }
        let mut per: BTreeMap<String, Who> = BTreeMap::new();
        for it in folded {
            let who = per.entry(seat_label(get(&it.row, "from"))).or_insert(Who { n: 0, r#where: BTreeMap::new(), why: BTreeMap::new(), ages: Vec::new() });
            who.n += 1;
            *who.r#where.entry(it.r#where.clone()).or_default() += 1;
            *who.why.entry(it.folded.unwrap_or("old")).or_default() += 1;
            if let Some(s) = epoch(it.ts.as_ref()) {
                who.ages.push(now - s);
            }
        }
        let after = self.settings.int("chat.inbox_fold_after_s");
        let age_word = if after > 0 { fmt_age(after) } else { "?".into() };
        let bound = if after > 0 { fmt_age(after) } else { "no age bound".into() };
        let mut out = vec![format!(
            "folded, not listed: {} service rows from {} sender{} (a service row superseded by a newer one from its sender in its room, or older than {bound}; an ACT, an owner row or a row in your DM lane never folds); every row unfolded: {spell} --full --last {total}",
            folded.len(),
            per.len(),
            if per.len() != 1 { "s" } else { "" }
        )];
        let mut senders: Vec<(&String, &Who)> = per.iter().collect();
        senders.sort_by(|a, b| b.1.n.cmp(&a.1.n).then(a.0.cmp(b.0)));
        for (frm, who) in senders {
            let mut rooms: Vec<(&String, &usize)> = who.r#where.iter().collect();
            rooms.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            let rooms = rooms.iter().map(|(w, n)| format!("{w} {n}")).collect::<Vec<_>>().join(", ");
            let why = who
                .why
                .iter()
                .map(|(k, n)| format!("{n} {}", if *k == "superseded" { "superseded by a newer row from the same sender".to_string() } else { format!("older than {age_word}") }))
                .collect::<Vec<_>>()
                .join(", ");
            let span = match (who.ages.iter().min(), who.ages.iter().max()) {
                (Some(lo), Some(hi)) => format!("; newest {}, oldest {}", fmt_age(*lo), fmt_age(*hi)),
                _ => String::new(),
            };
            out.push(format!("  FOLDED   {frm:<24} {} ({rooms}): {why}{span}", who.n));
        }
        out
    }
}
