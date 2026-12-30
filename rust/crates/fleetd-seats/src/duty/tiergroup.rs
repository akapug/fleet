//! A seat's tab stands in the group of its tier, inside its own project's workspace.
//!
//! A group's tier is told from the seats that stand in it, never from an id: a group goes with its last tab. With no group of
//! its tier there, the tab opens one beside the nearest tier, so the order stays left to right; seats of one tier alone need
//! none.
//!
//! What a hand moved stays. The record remembers the tier fleet last placed the seat by and the seats beside it
//! ([`crate::record::TAB_GROUP`]). A tab that stands elsewhere at the seat's next start was moved, so it is left, and where
//! it stands is remembered as its place. Back in the group of its tier, it is fleet's to place again.
//!
//! No start fails for any of this: the pane runs before its tab is looked at.

use super::*;
use crate::host::{tab_of, GroupMove, HadPane, HostError, PaneHost, TabGroup, TabGroups};

/// The tier words, left to right; empty places no tab.
const TIER_GROUPS_KEY: &str = "seats.orca_tier_groups";

/// Where the seat's tab was last left ([`crate::record::TAB_GROUP`]).
#[derive(Clone, PartialEq)]
struct Place {
    /// The tier fleet placed it by.
    tier: String,
    by_hand: bool,
    /// The seats whose tabs stood in the same group.
    mates: Vec<String>,
}

impl Place {
    fn read(record: &Map<String, Value>) -> Option<Self> {
        let kept = record.get(record::TAB_GROUP)?;
        let mates = kept.get("mates")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        Some(Place { tier: kept.get("tier")?.as_str()?.to_owned(), by_hand: kept.get("by_hand")?.as_bool()?, mates })
    }

    fn write(&self) -> Value {
        json!({"tier": self.tier, "by_hand": self.by_hand, "mates": self.mates})
    }
}

/// Another seat, by the pane its record names.
struct Peer {
    seat: String,
    started: f64,
    /// Its tier's place in the order; None for a tier the setting does not name, and for a tab a hand put where it is, which
    /// says nothing of the group it stands in.
    rank: Option<usize>,
}

/// What a start knows of the seats around its tab.
struct Around {
    order: Vec<String>,
    /// This seat's place in the order.
    own: usize,
    peers: BTreeMap<String, Peer>,
}

impl Around {
    /// None: the setting is empty, or the seat has no tier it names.
    fn read(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Option<Self> {
        let order = setting_words_of(&DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root }, TIER_GROUPS_KEY);
        if order.is_empty() { return None; }
        let table = crate::tiers::load_tier_table(&duty.global_dir);
        let rank = |seat: &str, record: &Map<String, Value>| {
            let tier = crate::tiers::seat_tier(&table, seat, record)?;
            order.iter().position(|word| word.trim().eq_ignore_ascii_case(tier))
        };
        let own = rank(seat, record)?;
        let (register, mut peers) = (duty.register(), BTreeMap::<String, Peer>::new());
        for name in register.names().unwrap_or_default().into_iter().filter(|n| n != seat) {
            let Ok(Some(theirs)) = register.get_map(&name) else { continue };
            let Some(key) = theirs.get(record::PANE_KEY).and_then(Value::as_str).filter(|k| !k.is_empty()) else { continue };
            let started = theirs.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
            // Two records can name one pane: the later start owns it.
            if peers.get(key).is_some_and(|p| p.started > started) { continue; }
            let rank = if Place::read(&theirs).is_some_and(|p| p.by_hand) { None } else { rank(&name, &theirs) };
            peers.insert(key.to_owned(), Peer { seat: name, started, rank });
        }
        Some(Around { order, own, peers })
    }

    /// The seats in `group` besides the tab of `key`.
    fn mates<'a>(&'a self, group: &'a TabGroup, key: &'a str) -> impl Iterator<Item = &'a Peer> + 'a {
        group.panes.iter().filter(move |p| tab_of(p) != tab_of(key)).filter_map(|p| self.peers.get(p))
    }

    /// How many seats of tier `rank` stand in `group` besides the tab of `key`.
    fn count(&self, group: &TabGroup, key: &str, rank: usize) -> usize {
        self.mates(group, key).filter(|p| p.rank == Some(rank)).count()
    }

    /// The tier most of the other seats in `group` have, the leftmost of equals.
    fn tier_of(&self, group: &TabGroup, key: &str) -> Option<usize> {
        (0..self.order.len()).rev().filter(|r| self.count(group, key, *r) > 0).max_by_key(|r| self.count(group, key, *r))
    }

    fn holds(&self, group: &TabGroup, key: &str, mates: &[String]) -> bool {
        self.mates(group, key).any(|p| mates.contains(&p.seat))
    }

    /// Whether a hand took the tab of `key` from where `last` says fleet left it: it stands with none of the seats it stood
    /// with, and in another tier's group or, where nothing tells a tier, apart from those seats.
    fn moved(&self, seen: &TabGroups, key: &str, last: &Place) -> bool {
        let Some(here) = seen.of(key).filter(|g| !self.holds(g, key, &last.mates)) else { return false };
        match self.tier_of(here, key) {
            Some(tier) => tier != self.own && !self.order[tier].eq_ignore_ascii_case(&last.tier),
            None => seen.groups.iter().any(|g| self.holds(g, key, &last.mates)),
        }
    }

    /// Where the tab of `key` belongs, given where it was `last` left and whether the seat came `back` in the tab it had.
    fn plan(&self, now: &TabGroups, here: &TabGroup, key: &str, last: Option<&Place>, back: bool) -> Plan {
        let into = |group: &TabGroup| (group.id != here.id).then(|| GroupMove::Into(group.id.clone()));
        let by_tier = |to: Option<GroupMove>| Plan { to, by_hand: false };
        let tier_here = self.tier_of(here, key);
        if let Some(last) = last.filter(|p| p.by_hand) {
            // Only the same tab back among its tier shows a hand returned it. A new tab opens wherever Orca is active.
            if back { return Plan { to: None, by_hand: tier_here != Some(self.own) }; }
            // Its old tab is gone: the new one goes to the seats the hand had put it with, while they stand.
            if let Some(group) = now.groups.iter().find(|g| self.holds(g, key, &last.mates)) { return Plan { to: into(group), by_hand: true }; }
        } else if back && last.is_some_and(|p| self.order[self.own].eq_ignore_ascii_case(&p.tier)) {
            return by_tier(None);
        }
        if tier_here == Some(self.own) { return by_tier(None); }
        let told: Vec<(usize, &TabGroup, usize)> = now.groups.iter().enumerate().filter_map(|(at, g)| Some((at, g, self.tier_of(g, key)?))).collect();
        let own = told.iter().rev().filter(|(_, _, tier)| *tier == self.own).max_by_key(|(_, g, _)| self.count(g, key, self.own));
        // Its group tells no other tier and stands in its tier's place in the order: it is its tier's group already.
        let at = now.groups.iter().position(|g| g.id == here.id).unwrap_or_default();
        let in_order = tier_here.is_none() && told.iter().all(|(i, _, tier)| if *i < at { *tier <= self.own } else { *tier >= self.own });
        if in_order && (back || own.is_none()) { return by_tier(None); }
        if let Some((_, group, _)) = own { return by_tier(into(group)); }
        // No group of its tier: right of the nearest tier before it, else left of the nearest after it.
        let before = told.iter().filter(|(_, _, tier)| *tier < self.own).max_by_key(|(_, _, tier)| *tier).map(|(_, g, _)| (g, false));
        match before.or_else(|| told.iter().min_by_key(|(_, _, tier)| *tier).map(|(_, g, _)| (g, true))) {
            Some((group, left)) => by_tier(Some(GroupMove::Beside { group: group.id.clone(), left })),
            None => by_tier(None),
        }
    }
}

/// What becomes of a started seat's tab.
struct Plan {
    /// None: it stays.
    to: Option<GroupMove>,
    /// Its place is the one a hand gave it.
    by_hand: bool,
}

/// Put the tab of `seat`, started and recorded, in the group of its tier. `record` is the seat's record from before the start,
/// `had` the pane it had, `key` the pane it runs in now. What the start's answer says of it; None when there is nothing to say.
pub(super) fn into_tier_group(duty: &SeatsDuty, host: &dyn PaneHost, seat: &str, record: &Map<String, Value>, had: Option<&HadPane>, key: Option<&str>) -> Option<String> {
    let key = key.filter(|k| !tab_of(k).is_empty())?;
    let around = Around::read(duty, seat, record)?;
    let kept = Place::read(record);
    let (place, said) = placed_tab(&around, host, kept.clone(), had, key);
    if place != kept {
        let written = place.map(|p| p.write());
        let _ = duty.register().update_map(seat, |now| {
            written.map(|value| now.insert(record::TAB_GROUP.into(), value));
            true
        });
    }
    said.unwrap_or_else(|err| {
        let line = format!("its tab stays where it is, not put in the group of its tier ({err})");
        eprintln!("fleet: tab group: {seat}: {line}");
        Some(line)
    })
}

/// The place to remember, and the words for the start's answer.
fn placed_tab(around: &Around, host: &dyn PaneHost, mut last: Option<Place>, had: Option<&HadPane>, key: &str) -> (Option<Place>, Result<Option<String>, HostError>) {
    let now = match host.tab_groups(key) {
        Ok(Some(now)) => now,
        // A host with no groups, or one that shows this pane in none.
        Ok(None) => return (last, Ok(None)),
        Err(err) => return (last, Err(err)),
    };
    let Some(here) = now.of(key) else { return (last, Ok(None)) };
    // A tab split into several panes holds more than this seat.
    if here.panes.iter().filter(|p| tab_of(p) == tab_of(key)).count() > 1 { return (last, Ok(None)); }
    let tier = &around.order[around.own];
    let mates = |group: &TabGroup, key: &str| around.mates(group, key).map(|p| p.seat.clone()).collect::<Vec<_>>();
    // The tab the seat had, as it stands now, else as it stood before the start.
    if let (Some(place), Some(had)) = (last.as_mut().filter(|p| !p.by_hand), had) {
        let seen = Some(&now).filter(|g| g.of(&had.key).is_some()).or(had.stood.as_ref());
        if let Some(at) = seen.filter(|g| around.moved(g, &had.key, place)).and_then(|g| g.of(&had.key)) {
            (place.by_hand, place.mates) = (true, mates(at, &had.key));
        }
    }
    let back = had.is_some_and(|h| tab_of(&h.key) == tab_of(key));
    let plan = around.plan(&now, here, key, last.as_ref(), back);
    let (said, after) = match &plan.to {
        None => (plan.by_hand.then(|| "its tab stays in the group a hand put it in".to_owned()), None),
        Some(to) => match host.move_tab(key, &now, to) {
            Err(err) => return (last, Err(err)),
            Ok(after) => {
                let base_msg = match to {
                    _ if plan.by_hand => "its tab went into the group a hand had put it in".to_owned(),
                    GroupMove::Into(_) => format!("its tab went into the group of its tier, {tier}"),
                    GroupMove::Beside { .. } => format!("its tab opened a group for its tier, {tier}"),
                };
                let mate_count = after.of(key).map(|at| mates(at, key).len()).unwrap_or(0);
                let said = if mate_count == 0 {
                    format!("{base_msg}. In the sidebar under: {tier}")
                } else {
                    base_msg
                };
                (Some(said), Some(after))
            },
        },
    };
    let mates = after.as_ref().unwrap_or(&now).of(key).map(|at| mates(at, key)).unwrap_or_default();
    (Some(Place { tier: tier.clone(), by_hand: plan.by_hand, mates }), Ok(said))
}
