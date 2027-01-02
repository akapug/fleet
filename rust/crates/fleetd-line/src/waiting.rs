//! A question that hangs on the word of its home, while it waits for its turn: that may be hours. What counts is what its writer
//! is when the turn opens, so until then the owner's yes is read at every look and the home is asked again. A yes that is a minute
//! old opens nothing: the question waits here, without a row, until the home says it anew. What the owner of this Fleet typed there
//! himself is asked for once more in the turn it opened ([`Line::ask_in_turn`]).

use super::{Line, Stands, MEMBERS_MAY_ASK};
use crate::state::Item;
use crate::wire::Home;
use crate::{Callers, Join, SELF};
use fleetd_chat::ownerproof::TypedThere;
use fleetd_infra::outside;

/// So long after a clear yes the home is asked again, and after no answer in half of that.
const AGAIN_S: i64 = 20;
/// A row whose yes is older than this is taken back when the home does not answer. The last yes is less than `AGAIN_S` old when a
/// call of the line begins to wait in vain, that is 30 s at most, no other one follows it (wire.rs `QUIET`), and this question takes
/// 5 s: what opens a turn is younger than 60 s.
const OLD_S: i64 = 35;

impl<H: Home> Line<'_, H> {
    /// A clear no ends the question, or where a list here names him makes his row a guest's. Once the turn has begun nothing is
    /// asked.
    pub(super) fn ask_again(&mut self, now: i64) -> Result<(), String> {
        let waiting = |i: &&Item| i.let_in.is_some() && i.row.is_some() && now >= i.not_before;
        // A home that is away is waited for once, not once for each question.
        let mut silent = false;
        // With a list here settings that do not read make him a guest, as before his Yes.
        let unread = self.yes.is_none() && self.join.callers == Callers::Home;
        for item in self.state.items.iter().filter(waiting).cloned().collect::<Vec<_>>() {
            let (global, row, age) = (self.store.fleet_global().to_path_buf(), item.row.clone().unwrap_or_default(), now - item.let_in.unwrap_or(0));
            let mut then = Item { let_in: None, not_before: 0, ..item.clone() };
            let opened = || outside::opened(&global, &item.seat, &row).unwrap_or(false);
            if !opened() {
                // This is a guest agent's question, not a member or owner claim. Recheck
                // its exact direction while it waits; a lost roster withdraws the unopened row.
                if item.inbound.is_some() {
                    if self.view.is_none() { self.look(now); }
                    match self.inbound_now(&item, now) {
                        Some(true) => continue,
                        _ if opened() => continue,
                        Some(false) => self.refuse_inbound(&item),
                        None => {
                            self.state.wait_again(&item.work);
                            if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work) {
                                held.not_before = now + AGAIN_S / 2;
                            }
                        }
                    }
                    self.save(now)?;
                    continue;
                }
                // Of our own rooms the owner's list says it here, and what was changed there came to us.
                let own = self.join.url == SELF;
                let yes = if own { self.on_his_list(&item).is_some() } else { self.said_yes(MEMBERS_MAY_ASK, &item.project) || self.his_word(&item).is_some() };
                // Our own view may not be there yet; another project behind the same key is a no.
                let no = !self.ours.project.is_empty() && self.ours.project != item.project || !unread && !yes;
                if !no && age < AGAIN_S { continue; }
                let stands = if no { Ok(None) } else if own { Ok(Some(Stands { member: true, his: false })) } else if silent || unread { Err(0) } else { self.stands_there(&item) };
                silent |= stands == Err(0);
                match stands {
                    Ok(Some(stands)) if stands.member || !item.voice.first => then.let_in = Some(now),
                    // It opened while the home was asked.
                    Err(_) if opened() => {}
                    Err(_) if age < OLD_S => then = Item { not_before: now + AGAIN_S / 2, ..item.clone() },
                    Err(_) => {
                        self.state.wait_again(&item.work);
                        self.tell_it_waits(&item);
                        self.save(now)?;
                        continue;
                    }
                    Ok(None) if self.join.callers == Callers::Home || !self.lets_ask(&item) => {
                        self.turn_out(&item.event);
                        self.save(now)?;
                        continue;
                    }
                    // The row first: a mark that is written from here on reads it.
                    Ok(_) => match fleetd_chat::members::no_more(&self.store, &item.place, &row, item.at).and_then(|()| outside::no_member(&global, &item.seat, &row)) {
                        Ok(()) => (then.let_in, then.typed_there) = ((self.join.callers == Callers::Home).then_some(now), false),
                        Err(why) => {
                            eprintln!("fleetd room line {}: row {row} still says that a member asks, who may not any more; it is tried again: {why}", self.join.name);
                            then = Item { not_before: now + AGAIN_S, ..item.clone() };
                        }
                    },
                }
            }
            if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work) { *held = then; }
            self.save(now)?;
        }
        Ok(())
    }

    /// What the owner typed there himself (`Stands::his`) opens its turn under the mark of who he is there, like any other question of
    /// his. Now that the turn runs the home is asked afresh, no yes of before counts, and only a clear yes with his own word beside it
    /// takes that mark from this turn, after the words stand in the record of his words with where he typed them. A home that says no
    /// ends the claim. One that says nothing is asked again as long as the turn runs, and until it answers nothing is loosened.
    pub(super) fn ask_in_turn(&mut self, now: i64) -> Result<(), String> {
        let claims = |i: &&Item| i.typed_there && i.row.is_some() && now >= i.not_before;
        if self.void { self.unbound(); }
        let mut silent = self.yes.is_none();
        for item in self.state.items.iter().filter(claims).cloned().collect::<Vec<_>>() {
            let (global, row) = (self.store.fleet_global().to_path_buf(), item.row.clone().unwrap_or_default());
            if !outside::unproved(&global, &item.seat, &row) {
                // Another key of ours, another account behind it or his No: what was said of his words before counts no more.
                if self.yes.is_some() && !self.ours.project.is_empty() && self.his_word(&item).is_none() { outside::disprove(&global, &item.seat, &row)?; }
                continue;
            }
            let mut stands = if silent { Err(0) } else { self.stands_there(&item) };
            // The home may have been slow: what he says here now counts, and settings that do not read say nothing.
            if matches!(stands, Ok(Some(stands)) if stands.his) {
                self.decided();
                if self.yes.is_none() { stands = Err(0); }
            }
            silent |= stands == Err(0);
            let done = match (stands, self.his_word(&item)) {
                // A turn that is over by now leaves no record: nothing was done on these words as his.
                (Ok(Some(stands)), Some(word)) if stands.his => outside::prove(&global, &item.seat, &row, &word)
                    .and_then(|runs| if !runs { Ok(()) } else { self.keep_his(&item, &row).or_else(|why| outside::disprove(&global, &item.seat, &row).and(Err(why))) }).map(|()| Some(true)),
                (Ok(_), _) => outside::disprove(&global, &item.seat, &row).and_then(|()| fleetd_chat::members::no_owner(&self.store, &item.place, &row, item.at)).map(|()| Some(false)),
                (Err(_), _) => Ok(None),
            };
            let then = match done {
                Ok(Some(typed_there)) => Item { typed_there, ..item.clone() },
                Ok(None) => Item { not_before: now + AGAIN_S / 2, ..item.clone() },
                Err(why) => {
                    eprintln!("fleetd room line {}: what the owner typed there in row {row} counts as another's in this turn, it is tried again: {why}", self.join.name);
                    Item { not_before: now + AGAIN_S / 2, ..item.clone() }
                }
            };
            if then == item { continue; }
            if let Some(held) = self.state.items.iter_mut().find(|i| i.work == item.work) { *held = then; }
            self.save(now)?;
        }
        Ok(())
    }

    /// The account or the key he bound by his press is another one now, or nobody asks that home any more: what it said of his words
    /// frees no turn and no helper, also where the question is answered long since.
    pub(super) fn unbound(&mut self) {
        let done = outside::disprove_all(self.store.fleet_global(), &self.join.pair(""));
        self.void = done.is_err();
        if let Err(why) = done { eprintln!("fleetd room line {}: what the owner typed there may still count as his in a turn that runs: {why}", self.join.name); }
    }

    /// His words, once, in the record of his words, with where he typed them.
    fn keep_his(&self, item: &Item, row: &str) -> Result<(), String> {
        fleetd_chat::ownerproof::keep_typed_there(&self.store, &TypedThere { home: self.join.host(), project: &item.project, account: &item.by, event: &item.event, way: &item.voice.via,
            since: item.since, room: &item.place, row, to: &item.seat, text: &item.asked }).map(drop)
    }

    /// Whether the word of this line still stands, so that it goes on where it is after a restart. Settings that do not read say
    /// neither: then nobody goes on asking either.
    pub(super) fn stands(&self) -> bool {
        self.join.url == SELF || self.store.settings().try_snapshot().is_ok_and(|said| {
            said.words("chat.join_rooms").iter().any(|word| Join::read(word).is_ok_and(|line| (&line.name, &line.url) == (&self.join.name, &self.join.url)))
        })
    }

    /// The line has ended, or cannot begin, so nobody asks its home any more: what waited for its turn on that home's yes opens
    /// none. It stays here and comes again with the line.
    pub(super) fn none_opens(&mut self, now: i64) {
        self.unbound();
        let global = self.store.fleet_global();
        let waits = |i: &&Item| i.let_in.is_some() && i.row.as_ref().is_some_and(|row| !outside::opened(global, &i.seat, row).unwrap_or(false));
        let waiting: Vec<String> = self.state.items.iter().filter(waits).map(|i| i.work.clone()).collect();
        for work in &waiting { self.state.wait_again(work); }
        if let Err(why) = self.save(now) { eprintln!("fleetd room line {}: {why}", self.join.name); }
        for _ in 0..5 {
            if self.state.gone.is_empty() { break; }
            self.unblanked.0 = 0;
            if let Err(why) = self.follow_changes(now) { eprintln!("fleetd room line {}: {why}", self.join.name); }
        }
    }
}
