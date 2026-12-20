//! "Who is this now": the one answer every router asks at the moment it routes work to a seat name it stored earlier.
//!
//! A name stored at one time (a handoff target, a task's holder, a lease's seat) goes stale: the seat is renamed, rests, is
//! walled or is retired, and work addressed to the old name lands on nobody. [`SeatsDuty::who_is_now`] is the read a router
//! makes in place of trusting the stored name. It follows the rename lineage and the chat roster's live rename hops
//! ([`crate::record::renamed_to`], [`crate::record::current_names`]) to the current name, reads the state the seat is in
//! from the same records the rest of the duty reads (a standing rest or desired-down mark, the wall door, an archive),
//! and names who takes its work while it is not live: `seats.rest_rows_to` `lead` then the paging order
//! ([`SeatsDuty::lead_candidates`]) then `stack.lead_seat`, as the room's rest routing does.
//!
//! [`Resolved::Unknown`] is a name nothing knows; it is never the same answer as a current name. A record that does not
//! read is an `Err`, never a guess.

use super::*;

/// How many rename hops are followed from the name asked (a seat renamed more often than this reads UNKNOWN by its oldest name).
const HOPS: usize = 8;

/// The state a seat is in, for routing: can it take work now, and if not why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatNow {
    /// No rest, wall or archive stands on it.
    Live,
    /// A rest stands (or does not read, which holds), or its record is marked desired-down.
    Resting,
    /// The wall door holds it until its window ends.
    Walled,
    /// Archived, or no roster row or record is left of it.
    Gone,
}

/// A name a record knows, as it stands now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Now {
    /// The name the router asked about.
    pub asked: String,
    /// The seat's name today, after the lineage and the roster's rename hops.
    pub current: String,
    pub state: SeatNow,
    /// Who takes the seat's work while it is not [`SeatNow::Live`]: None when it is live, when `seats.rest_rows_to` holds
    /// the work for its return, or when no one is named.
    pub cover: Option<String>,
}

impl Now {
    /// Whether the name asked is a former name of the seat.
    pub fn renamed(&self) -> bool { !self.asked.eq_ignore_ascii_case(&self.current) }
    /// The name work for the asked seat is routed to: its cover when it is not live and has one, else its current name.
    pub fn route_to(&self) -> &str {
        if self.state == SeatNow::Live { return &self.current; }
        self.cover.as_deref().unwrap_or(&self.current)
    }
}

/// The answer: a name no record knows, or the seat it names today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Unknown,
    Known(Now),
}

impl SeatsDuty {
    /// See the module words. `Err` when a record the answer stands on does not read.
    pub fn who_is_now(&self, name: &str) -> Result<Resolved, crate::Error> {
        let asked = name.trim();
        if asked.is_empty() { return Ok(Resolved::Unknown); }
        let now = record::now_epoch();
        let register = self.register();
        let roster = match self.chat_dir.as_deref() {
            Some(dir) => record::read_roster_view(dir, now as i64)?,
            None => record::RosterView::default(),
        };
        let lineage = record::current_names(&self.global_dir);
        let (mut seen, mut current) = (vec![asked.to_lowercase()], asked.to_owned());
        for _ in 0..HOPS {
            let mut next = record::renamed_to(&self.global_dir, &current, &roster)?;
            if next.is_none() {
                // The lineage names a successor only when no record of the name's own still stands.
                if let Some(new) = lineage.get(&current.to_lowercase()) {
                    if self.cached_seat_record(&register, &current)?.is_none() { next = Some(new.clone()); }
                }
            }
            match next {
                Some(new) if !seen.contains(&new.to_lowercase()) => { seen.push(new.to_lowercase()); current = new; }
                _ => break,
            }
        }
        let record = self.cached_seat_record(&register, &current)?;
        let live_row = roster.live.iter().any(|n| n.eq_ignore_ascii_case(&current));
        let archived = record::archive_read(&self.global_dir, &current)?.is_some_and(|rec| !record::archive_over(&rec));
        let hopped = !current.eq_ignore_ascii_case(asked);
        if !hopped && record.is_none() && !live_row && !archived { return Ok(Resolved::Unknown); }
        let map = record.as_deref().cloned().unwrap_or_default();
        let walled = crate::walldoor::Door::new(&self.global_dir).walled_until(&current, now).map_err(crate::Error::unreadable)?;
        let rest_stands = match crate::lifecycle::read_rest(&self.global_dir, &current) {
            crate::lifecycle::RestReading::Read(rec) => rec.is_some_and(|rec| !crate::wake::rest::over(&rec, now)),
            crate::lifecycle::RestReading::Unreadable(_) => true,
        };
        let state = if archived || (record.is_none() && !live_row) {
            SeatNow::Gone
        } else if walled {
            SeatNow::Walled
        } else if rest_stands || crate::wake::rest::down_of(&map).is_some() {
            SeatNow::Resting
        } else {
            SeatNow::Live
        };
        let cover = (state != SeatNow::Live).then(|| self.cover_of(&current, &map)).flatten();
        Ok(Resolved::Known(Now { asked: asked.to_owned(), current, state, cover }))
    }

    /// Whether two names are one seat today: equal, or each [`Self::who_is_now`] to the same current name. A name that does
    /// not resolve, or a record that does not read, is the string comparison and no more.
    pub fn same_seat(&self, a: &str, b: &str) -> bool {
        if a.trim().eq_ignore_ascii_case(b.trim()) { return !a.trim().is_empty(); }
        match (self.who_is_now(a), self.who_is_now(b)) {
            (Ok(Resolved::Known(x)), Ok(Resolved::Known(y))) => x.current.eq_ignore_ascii_case(&y.current),
            _ => false,
        }
    }

    /// Who takes a seat's work while it is not live: the room rest routing's order (`seats.rest_rows_to` `lead`, the
    /// paging order, then `stack.lead_seat`), never the seat itself.
    fn cover_of(&self, current: &str, record: &Map<String, Value>) -> Option<String> {
        let setting = |key: &str| settings::read_setting(&self.global_dir, key);
        let mode = setting(ROWS_TO_KEY).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| ROWS_TO_DEFAULT.to_owned());
        if mode.trim() != "lead" { return None; }
        let lead = setting("stack.lead_seat").and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty());
        self.lead_candidates(record, &setting).into_iter().chain(lead).find(|c| !c.eq_ignore_ascii_case(current))
    }
}
