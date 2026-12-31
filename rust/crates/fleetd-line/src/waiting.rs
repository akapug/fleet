//! A question that hangs on the word of its home, while it waits for its turn: that may be hours. What counts is what its writer
//! is when the turn opens, so until then the owner's yes is read at every look and the home is asked again. A yes that is a minute
//! old opens nothing: the question waits here, without a row, until the home says it anew.

use super::{Line, MEMBERS_MAY_ASK};
use crate::state::Item;
use crate::wire::Home;
use crate::{Callers, Join, SELF};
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
            let mut then = Item { let_in: None, ..item.clone() };
            let opened = || outside::opened(&global, &item.seat, &row).unwrap_or(false);
            if !opened() {
                // Of our own rooms the owner's list says it here, and what was changed there came to us.
                let own = self.join.url == SELF;
                let yes = if own { self.on_his_list(&item).is_some() } else { self.said_yes(MEMBERS_MAY_ASK, &item.project) };
                // Our own view may not be there yet; another project behind the same key is a no.
                let no = !self.ours.project.is_empty() && self.ours.project != item.project || !unread && !yes;
                if !no && age < AGAIN_S { continue; }
                let stands = if no { Ok(None) } else if own { Ok(Some(true)) } else if silent || unread { Err(0) } else { self.stands_there(&item) };
                silent |= stands == Err(0);
                match stands {
                    Ok(Some(member)) if member || !item.voice.first => then.let_in = Some(now),
                    // It opened while the home was asked.
                    Err(_) if opened() => {}
                    Err(_) if age < OLD_S => then = Item { not_before: now + AGAIN_S / 2, ..item.clone() },
                    Err(_) => {
                        self.state.wait_again(&item.work);
                        self.tell_it_waits(&item);
                        self.save(now)?;
                        continue;
                    }
                    Ok(None) if self.join.callers == Callers::Home => {
                        self.turn_out(&item.event);
                        self.save(now)?;
                        continue;
                    }
                    // The row first: a mark that is written from here on reads it.
                    Ok(_) => match fleetd_chat::members::no_more(&self.store, &item.place, &row, item.at).and_then(|()| outside::no_member(&global, &item.seat, &row)) {
                        Ok(()) => then.let_in = (self.join.callers == Callers::Home).then_some(now),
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
