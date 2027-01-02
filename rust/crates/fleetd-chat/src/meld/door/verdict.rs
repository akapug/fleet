//! `status ROOM --json`: one room's newest meeting judged for a program that acts on it (scripts/public-release reads a
//! team's approval here), on one line of JSON. The agreement record is the judge (`agreement::room_record_with`); this adds
//! what the room itself holds against it: a seat asked that has not closed, a dissent the record does not hear (RESEARCH, a
//! plain SPLIT), a meeting that ended by a stop, and a closing row that is not signed by the seat it names. `agreed` is true
//! only when `why` is empty; everything unread is a line of `why`, a damaged line of the room's log among them. One room
//! judges one meeting: a second problem statement could leave out the seat that spoke against the first. `seats` holds only
//! those the record heard, each with the model, family and source stamped into its signed row when it was posted
//! (crate::modelstamp); a row without that stamp agrees nothing. A query only: nothing is written or published.

use super::*;

/// A seat's last outcome in the meeting: the row, its marker, and what it says.
type LastWord<'a> = (&'a str, &'a Row, Option<&'static str>, meldblock::Outcome);

impl Door<'_> {
    pub(super) fn verdict(&self, reference: &str) -> R<Answer> {
        let (room_name, at) = room_ref(reference, &self.via)?;
        if at.is_some() || !agreement::is_valid_room(&room_name) {
            return Err(refused(format!("fleet chat {}: status --json judges a whole room, named without an epoch: {reference:?}", self.via)));
        }
        let got = read_checked_render(self.store, &room_name);
        let room = Room::of(got.rows.clone());
        let mut why: Vec<String> = Vec::new();
        if let Some(fault) = &got.fault {
            why.push(format!("the room's log does not read whole ({fault}), so a word against it may be lost"));
        }
        let record = self.record(&room_name);
        match &record {
            None => why.push("the agreement record of this room does not read".into()),
            Some(r) if r.outcome != "AGREED" => why.push(format!("the agreement record says {}: {}", r.outcome, r.why)),
            Some(r) if !r.blocking_holds.is_empty() => why.push("a hold stands in this room".into()),
            Some(_) => {}
        }
        let record = record.unwrap_or_default();
        let (epoch, convener, seed) = room.seed(None, false);
        let mut last: BTreeMap<String, LastWord<'_>> = BTreeMap::new();
        let heard: BTreeSet<String> = record.seats.iter().map(|s| cf(s)).collect();
        let verifier = crate::render::Verifier::new(self.store);
        let mut owed: BTreeMap<String, String> = record.seats.iter().map(|s| (cf(s), s.clone())).collect();
        if let Some(epoch) = epoch {
            let life = self.life(&room_name, &room, &self.state(&room, epoch, room.rows.len()));
            if life.state != "agreed" {
                why.push(format!("the meeting reads {}{}", life.state, if life.why.is_empty() { String::new() } else { format!(" ({})", life.why) }));
            } else if !life.why.is_empty() {
                why.push(format!("the meeting ended as {}, which is no agreement", life.why));
            }
            owed.extend(convener.into_iter().chain(invited(seed.as_deref().unwrap_or(""))).map(|s| (cf(&s), s)));
            let statements: Vec<&Row> = room.rows.iter().zip(&room.said).filter(|(_, s)| s.as_ref().is_some_and(|s| seed_stamp(&s.text).is_some())).map(|(m, _)| m).collect();
            if statements.len() != 1 {
                why.push(format!("this room holds {} problem statements, and one approval stands on one: open a new room", statements.len()));
            }
            for m in statements {
                let (signature, detail) = verifier.verify(m);
                if signature != crate::store::STATE_VERIFIED {
                    why.push(format!("the problem statement reads {signature}{}", detail.map(|d| format!(": {}", safe(&d))).unwrap_or_default()));
                }
            }
            for (m, s) in room.rows.iter().zip(&room.said) {
                let Some(s) = s else {
                    let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                    if m.get("foreign").is_some_and(|f| !f.is_null()) && meldblock::reported_outcome(text).is_some() {
                        why.push(format!("a foreign row says an outcome under the name {}: no seat of this fleet wrote it", safe(&rows_text(m, "from"))));
                    }
                    continue;
                };
                if seed_stamp(&s.text).is_some() {
                    continue;
                }
                if s.marker == Some("ABORT") && owed.contains_key(&cf(&s.from)) {
                    why.push(format!("{} ended the meeting by an ABORT", safe(&s.from)));
                }
                let Some(block) = meldblock::reported_outcome(&s.text) else { continue };
                // A row outside the meeting closes no side, and still speaks against one.
                let dissent = matches!(block.get("outcome").map(String::as_str), Some("SPLIT" | "RESEARCH"));
                if s.epoch == Some(epoch) || dissent {
                    last.insert(cf(&s.from), (s.from.as_str(), m, s.marker, block));
                }
            }
        } else {
            why.push("no meeting was opened in this room".into());
        }
        let mut seats = Vec::new();
        for (key, (seat, m, marker, block)) in &last {
            let said = |k: &str| block.get(k).cloned().unwrap_or_default();
            let (signature, detail) = verifier.verify(m);
            let name = safe(seat);
            if said("outcome") != "AGREED" {
                why.push(format!("{name} says {}", said("outcome")));
            } else if Some(said("tip")) != record.tip {
                why.push(format!("{name} agreed on {}", said("tip")));
            } else if *marker != Some("DONE") {
                why.push(format!("{name} has not closed: its last word carries no sealed [DONE]"));
            }
            if signature != crate::store::STATE_VERIFIED {
                why.push(format!("the last word of {name} reads {signature}{}", detail.map(|d| format!(": {}", safe(&d))).unwrap_or_default()));
            }
            let ran = crate::modelstamp::of(m);
            if ran.is_none() {
                why.push(format!("the last word of {name} does not say which model gave it (a row from before that was stamped): open a new room"));
            }
            if !heard.contains(key) {
                why.push(format!("{name} closed with an outcome the agreement record did not hear"));
                continue;
            }
            seats.push(json!({"seat": seat, "outcome": said("outcome"), "tip": said("tip"), "signature": signature, "id": m.get("id"),
                "model": ran.map(|r| &r["model"]), "family": ran.map(|r| &r["family"]), "source": ran.map(|r| &r["source"])}));
        }
        for (key, seat) in owed.iter().filter(|(key, _)| !last.contains_key(*key)) {
            why.push(format!("{} has not closed", safe(if seat.is_empty() { key } else { seat })));
        }
        let doc = json!({"v": 1, "room": room_name, "epoch": epoch, "agreed": why.is_empty(), "why": why, "tip": record.tip, "seats": seats});
        Ok(said_lines(vec![doc.to_string()]))
    }
}
