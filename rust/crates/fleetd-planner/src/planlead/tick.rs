use super::planlead::*;

/// Loaded seat rooms, seat register, and (when no row moved) open task rows shared between `move_rows` and `compose`.
pub(super) type MoveReuse = (Vec<SeatRoom>, BTreeMap<String, crate::capacity::Seat>, Option<Vec<Value>>);

pub fn dry_moves(root: &Path, now: f64, fill: fleetd_tasks::resident::lanefill::Read) -> Result<Vec<String>, String> {
    let s = Settings::load(root).map_err(|why| format!("the settings did not read: {why}"))?;
    let facts = crate::usagefold::fresh_seat_facts(root, now);
    if facts.is_empty() {
        return Err("no seat facts inside their own age: nothing to judge".to_owned());
    }
    let free = |f: &Value| (f["lanes_cap"].as_i64().unwrap_or_default() - f["lanes_used"].as_i64().unwrap_or_default()).max(0);
    let mut takers: Vec<String> = facts.iter()
        .filter_map(|(name, f)| Some(format!("{name} {}", crate::rowmove::measured_free(f, &s, now)?)))
        .collect();
    takers.sort();
    let seats: Vec<Value> = facts.iter().map(|(name, f)| json!({
        "name": name, "project": f["project"], "role": f["role"], "family": f["family"], "room": free(f), "cap": f["lanes_cap"],
        "running": f["helpers"]["alive"], "parked": f["helpers"]["waiting"],
        "live": matches!(f["live"].as_str(), Some("Working" | "Listening")),
    })).collect();
    let doc = json!({"state": "ok", "seats": seats});
    let tasks = fleetd_tasks::Tasks::open(root);
    let rows = tasks.select(|pick| pick(&crate::board::open_status))?;
    let moves: Arc<Mutex<Vec<String>>> = Arc::default();
    let told = Arc::clone(&moves);
    let hand: crate::rowmove::Hand = Arc::new(move |row: &Value, to: &str, _: &str| {
        let from = owner(row).unwrap_or("nobody");
        told.lock().map_err(|_| "the list is poisoned")?.push(format!("{} {from} -> {to}: {}", row_id(row), row_title(row, "")));
        Ok(())
    });
    let tick = Tick::new(root, Reads { seats: Some(Arc::new(move |_| doc.clone())), ..Reads::default() });
    if let Some(why) = &tick.state_err {
        return Err(why.clone());
    }
    let (seats, register) = tick.rooms(&s, now)?;
    let mut kept = tick.kept.moved.clone();
    let doors = crate::rowmove::Doors { root, fill: &fill, hand: &hand, move_rows: crate::rowmove::MOVE_ROWS_DEFAULT };
    let look = crate::rowmove::look_at(&doors, &s, &seats, &rows, &mut kept, now, Some(&register), None, true);
    let mut out = vec![format!("worker or not, a free place by the measured value: {}", takers.join(", "))];
    out.extend(look.waited.iter().filter(|w| w.id.is_empty()).map(|w| format!("{}: {}", w.from, w.why)));
    let moved = moves.lock().map_err(|_| "the list is poisoned")?;
    out.push(format!("would move {} of {} open rows:", moved.len(), rows.len()));
    out.extend(moved.iter().cloned());
    Ok(out)
}

pub struct Tick {
    pub(super) root: PathBuf,
    pub(super) reads: Reads,
    pub(super) start: Option<f64>,
    /// Next unfiltered check, including startup minutes and quiet passes that have no saved send.
    pub(super) next_check: Option<f64>,
    pub(super) sent: bool,
    pub(super) kept: Kept,
    pub first_tick_s: f64,
    pub pair_repeat_s: f64,
    pub starved_after_s: f64,
    pub pair_empty_s: f64,
    pub move_rows: usize,
    /// Non-None when `.state/planlead.json` exists but could not be read or parsed (fail closed: send none, write none).
    pub(super) state_err: Option<String>,
    pub(super) skipped_unset_said: bool,
    pub(super) quiet: bool,
    pub(super) quiet_why: Option<String>,
    pub(super) move_unheard: Vec<String>,
    pub move_waited: Vec<crate::rowmove::Waited>,
    pub last_cases: (u64, u64),
    pub last: Option<(bool, String)>,
    pub(super) forgotten_noted: bool,
}

impl Tick {
    pub(super) const TICK_FIRST_S: f64 = 600.0;
    pub(super) const PAIR_REPEAT_S: f64 = 43_200.0;
    pub(super) const STARVED_AFTER_S: f64 = 3600.0;
    pub(super) const PAIR_EMPTY_S: f64 = 1800.0;

    pub fn new(root: &Path, reads: Reads) -> Tick {
        // The saved timestamp guards against duplicate sends in poll. It is not a fire on
        // this mount: keep the first-wait minute cadence until both waits have elapsed.
        let (kept, state_err) = match read_state(root) {
            Ok(kept) => (kept, None),
            Err(why) => (Kept::default(), Some(why)),
        };
        let move_waited = kept.move_waited.clone();
        Tick { root: root.to_path_buf(), reads, start: None, next_check: None, sent: false, kept, first_tick_s: Self::TICK_FIRST_S,
               pair_repeat_s: Self::PAIR_REPEAT_S, starved_after_s: Self::STARVED_AFTER_S,
               pair_empty_s: Self::PAIR_EMPTY_S, move_rows: crate::rowmove::MOVE_ROWS_DEFAULT, state_err, skipped_unset_said: false, quiet: false,
               quiet_why: None, move_unheard: Vec::new(), move_waited, last_cases: (0, 0), last: None, forgotten_noted: false }
    }

    pub(super) fn check_state(&mut self) -> Result<(), String> {
        if self.state_err.is_none() {
            return Ok(());
        }
        match read_state(&self.root) {
            Ok(kept) => {
                self.move_waited = kept.move_waited.clone();
                self.kept = kept;
                self.state_err = None;
                Ok(())
            }
            Err(why) => {
                self.state_err = Some(why.clone());
                Err(why)
            }
        }
    }

    // The saved send and the clock must agree on when the next full pass is eligible.
    pub(super) fn period_s(s: &Settings) -> f64 {
        let every = s.number("runnext.tick_s").unwrap_or(3600.0);
        if every.is_finite() { every.clamp(60.0, 86_400.0) } else { 3600.0 }
    }

    pub(super) fn cooldown(&self, s: &Settings, at: f64) -> Option<(f64, f64)> {
        let last = self.kept.last_sent?;
        let due = last + Self::period_s(s);
        (at < due).then_some((last, due))
    }

    pub fn every_s(&self, s: &Settings) -> f64 {
        if self.sent || self.skipped_unset_said || self.quiet {
            Self::period_s(s)
        } else {
            60.0
        }
    }

    pub fn poll(&mut self, s: &Settings, at: f64) -> Option<bool> {
        // The list's helper counts have a longer budget than the spawn door's, whose 0.7 s stands inside a 2 s hook: a
        // cold read of 800 transcripts took 2 s on a loaded hub and left that seat unread, so never offered.
        crate::census::with_count_budget(crate::census::HOURLY_COUNT_BUDGET_S, || {
            fleetd_tasks::resident::lanefill::with_pass_scope(|| self.fire(s, at))
        })
    }

    pub(super) fn fire(&mut self, s: &Settings, at: f64) -> Option<bool> {
        self.last_cases = (0, 0);
        self.forgotten_noted = false;
        let start = *self.start.get_or_insert(at);
        let project = s.text("runnext.plan_project");
        let tick_seat = s.text("runnext.tick_seat");
        let (due, last) = if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0 {
            (false, (false, "runnext.tick_s is 0: the tick is off".to_owned()))
        } else if project.trim().is_empty() && tick_seat.trim().is_empty() {
            let why = "runnext.plan_project and runnext.tick_seat are unset; skipping plan-lead tick".to_owned();
            if !self.skipped_unset_said {
                self.skipped_unset_said = true;
                eprintln!("planlead: {why}");
            }
            (false, (false, why))
        } else if at - start < self.first_tick_s {
            self.skipped_unset_said = false;
            (false, (false, "before first tick".to_owned()))
        } else if let Err(why) = self.check_state() {
            self.skipped_unset_said = false;
            self.quiet = true;
            if self.quiet_why.as_deref() != Some(why.as_str()) {
                eprintln!("planlead: {why}; sending no looks or rows");
                self.quiet_why = Some(why.clone());
            }
            (true, (false, format!("{why}; sending no looks or rows")))
        } else if let Some((last, _)) = self.cooldown(s, at) {
            self.skipped_unset_said = false;
            (false, (false, format!("last row sent at {}; next at tick_s after it", last as i64)))
        } else {
            self.skipped_unset_said = false;
            let repeat_s = self.pair_repeat_s;
            self.kept.offered.retain(|_, when| repeat_s > 0.0 && at - *when < repeat_s);
            let recent: BTreeSet<String> = self.kept.offered.keys().cloned().collect();
            let waited_before = self.kept.move_waited.clone();
            let held_lanes_before = self.kept.held_lanes.clone();
            let (move_look, reused) = self.move_rows(s, at, None);
            self.check_tier_brief_floor(s, at);
            if !move_look.moved.is_empty() || self.kept.move_waited != waited_before || self.kept.held_lanes != held_lanes_before {
                write_state(&self.root, &self.kept);
            }
            self.tell_own_accounts(s, at);
            self.ask_morning_notes(s, at);
            let starved_before = self.kept.starved.clone();
            let look_tries_before = self.kept.look_tries.clone();
            let mut wrote = false;
            let mut polled = match self.compose(s, at, &recent, reused) {
                Ok(rows) => {
                    self.sent = true;
                    self.quiet = false;
                    self.quiet_why = None;
                    let (told, attempted, delivered, sent, forgotten_only) = self.send(s, &rows, at);
                    self.last_cases.0 = self.last_cases.0.saturating_add(attempted);
                    self.last_cases.1 = self.last_cases.1.saturating_add(delivered);
                    self.forgotten_noted = forgotten_only;
                    if sent.0 {
                        self.kept.last_sent = Some(at);
                        self.record_told(told, at, repeat_s);
                        write_state(&self.root, &self.kept);
                        wrote = true;
                    }
                    (true, sent)
                }
                Err(why) => {
                    self.quiet = true;
                    if self.quiet_why.as_deref() != Some(why.as_str()) {
                        eprintln!("planlead: {why}; the lead's row stays quiet");
                        self.quiet_why = Some(why.clone());
                    }
                    (false, (false, format!("{why}; the lead's row stays quiet")))
                }
            };
            if !self.move_waited.is_empty() {
                let waited: Vec<String> = self.move_waited.iter()
                    .map(|w| format!("{} stays with {}: {}", w.id, w.from, w.why))
                    .collect();
                polled.1.1.push_str(&format!("; waited: {}", waited.join("; ")));
            }
            // A quiet fire still keeps since when each seat has been starved and pruned look history.
            if !wrote && (self.kept.starved != starved_before || self.kept.look_tries != look_tries_before) {
                write_state(&self.root, &self.kept);
            }
            polled
        };
        let sent = last.0;
        self.last = Some(last);
        due.then_some(sent)
    }

    pub(super) fn tell_own_accounts(&mut self, s: &Settings, at: f64) {
        const DAY_S: f64 = 86_400.0;
        const LAST_LOOK_S: f64 = 6.0 * SECS_PER_HOUR;
        const USED_PCT: f64 = 3.0;
        let inputs = crate::capacity::Inputs::load(&self.root, at);
        if inputs.own_losses.is_empty() {
            return;
        }
        let room = crate::reading::Room::load(&self.root, &inputs.settings, at);
        let modes = crate::reading::look_modes(&inputs, &room, at).unwrap_or_default();
        for own in &inputs.own_losses {
            let lead = match self.recipient(s, Some(&own.project), at) {
                Ok(lead) => lead,
                Err(why) => {
                    eprintln!("planlead: {why}");
                    continue;
                }
            };
            let told = self.kept.own.get(&own.pool).copied().filter(|t| (t.refill_at - own.refill_at).abs() < DAY_S);
            let renews = inputs.clock.day_said(own.refill_at);
            let mut keep = told;
            if let Some(t) = told.filter(|t| !t.idle_said) {
                let last_look = own.refill_at - LAST_LOOK_S;
                let used = t.left_pct - own.left_pct;
                if (at - t.at >= DAY_S || (t.at < last_look && at >= last_look)) && used < USED_PCT {
                    let used = used.max(0.0);
                    let row = format!(
                        "[ACT] {}'s own account {}: {used:.0} point{} used since {lead} was told. {:.0} % left, renews {renews}, \
                         at this pace {:.0} % would be lost.",
                        own.project, own.pool, if format!("{used:.0}") == "1" { "" } else { "s" }, own.left_pct, own.lost_pct);
                    if self.tell_own(self.recipient(s, None, at), &row, &format!("plan-lead-account-idle@{}#{}", at as i64, own.pool)) {
                        keep = Some(OwnTold { idle_said: true, ..t });
                    }
                }
            }
            if told.is_none_or(|t| at - t.at >= DAY_S) {
                // Only a measured or a named rate of one helper is a pace; the shipped guess is none.
                let paced = modes.values().find(|m| m.pool == own.pool && (m.basis.starts_with("measured") || m.basis.starts_with("word:")))
                    .and_then(|m| crate::reading::waste_lanes(own.points, own.refill_at, at, Some(own.capacity_pct), m.per_lane));
                let helpers = |n: i64| format!("{n} helper{}", if n == 1 { "" } else { "s" });
                let k = match paced {
                    Some(n) => helpers(n),
                    None => {
                        let allowed = inputs.limit(&lead).ok().and_then(|c| c.lanes()).unwrap_or(crate::facts::OWN_LOSS_LANES);
                        format!("Up to {}", helpers(allowed.clamp(1, crate::facts::OWN_LOSS_LANES) as i64))
                    }
                };
                let row = format!(
                    "[ACT] your account {}: {:.0} % left, renews {renews}, at this pace {:.0} % would be lost. {k} at once would \
                     use it; at least one always. Which work is yours to choose.",
                    own.pool, own.left_pct, own.lost_pct);
                if self.tell_own(Ok(lead), &row, &format!("plan-lead-account@{}#{}", at as i64, own.pool)) {
                    keep = Some(OwnTold { at, left_pct: own.left_pct, refill_at: own.refill_at,
                                          idle_said: keep.is_some_and(|t| t.idle_said) });
                }
            }
            if let Some(now_told) = keep {
                self.kept.own.insert(own.pool.clone(), now_told);
                write_state(&self.root, &self.kept);
            }
        }
    }

    /// One own-account row to `to`, and whether it went; a refusal is said and the row is tried again at the next tick.
    pub(super) fn tell_own(&mut self, to: Result<String, String>, row: &str, key: &str) -> bool {
        self.last_cases.0 = self.last_cases.0.saturating_add(1);
        let sent = to.and_then(|to| self.reads.tell.as_ref().ok_or_else(|| "no delivery is bound".to_owned())?(&to, row, key));
        match sent {
            Ok(()) => self.last_cases.1 = self.last_cases.1.saturating_add(1),
            Err(ref why) => eprintln!("planlead: the own-account row did not go: {why}"),
        }
        sent.is_ok()
    }

    pub(super) fn record_told(&mut self, told: Vec<String>, at: f64, repeat_s: f64) {
        for id in told {
            if let Some(row) = id.strip_prefix(MOVED_ID) {
                self.kept.moved_told = at;
                if let Some(m) = self.kept.moved.get_mut(row) {
                    m.told = true;
                }
            } else if let Some(group) = id.strip_prefix(ROW_ID) {
                self.kept.rows_told.insert(group.to_owned(), at);
            } else if let Some(seat) = id.strip_prefix(STARVED_ID) {
                self.kept.asked.insert(seat.to_owned(), at);
            } else if let Some(rest) = id.strip_prefix(LOOK_SENT_ID) {
                if let Some((seat, row_id)) = rest.split_once(':') {
                    let entry = self.kept.look_tries.entry(row_id.to_owned()).or_default();
                    entry.last_at = at;
                    entry.seats.push(seat.to_owned());
                }
            } else if let Some(row_id) = id.strip_prefix(LOOK_ESCALATED_ID) {
                let entry = self.kept.look_tries.entry(row_id.to_owned()).or_default();
                entry.last_at = at;
                entry.escalated = true;
            } else if repeat_s > 0.0 {
                self.kept.offered.insert(id, at);
            }
        }
    }

    fn look_groups(pairs: &[LookPair], looks_per_seat: usize) -> Vec<Group> {
        let mut by_look_seat: BTreeMap<String, Vec<&LookPair>> = BTreeMap::new();
        for lp in pairs {
            let entry = by_look_seat.entry(lp.seat.clone()).or_default();
            if entry.len() < looks_per_seat {
                entry.push(lp);
            }
        }
        by_look_seat.into_iter().map(|(seat, items)| {
            let lines: Vec<String> = items.iter().map(|lp| {
                if lp.proposal {
                    let why_part = lp.event.as_deref().map(|w| format!("; {w}")).unwrap_or_default();
                    format!(
                        "- {} (close proposal by {}{why_part}): {}; inspect with fab task show {} and confirm with fab task close {} (same evidence) if it holds, or comment why not",
                        lp.id, lp.closer, lp.claimed_seen, lp.id, lp.id
                    )
                } else {
                    let cmd_part = match &lp.command {
                        Some(look) => format!("look: {look}"),
                        None => format!("inspect with fab task show {}", lp.id),
                    };
                    let ev_part = match &lp.event {
                        Some(ev) => format!(" (event came: {ev})"),
                        None => String::new(),
                    };
                    format!(
                        "- {} (ended by {}{ev_part}): claimed seen: {}; {}; record your look: fab task comment {} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'; a plain no opens it again: fab task reopen {} --because \"<reason>\"",
                        lp.id, lp.closer, lp.claimed_seen, cmd_part, lp.id, lp.id
                    )
                }
            }).collect();
            let noun = if items.len() == 1 { "look" } else { "looks" };
            let row = format!(
                "[ACT] {} {} owed (check in one turn; comment `SEEN: ...` if it holds):\n{}",
                items.len(),
                noun,
                lines.join("\n")
            );
            let ids = items.iter().map(|lp| format!("{LOOK_SENT_ID}{seat}:{}", lp.id)).collect();
            Group { what: "look", project: None, direct_seat: Some(seat), row, ids }
        }).collect()
    }

    fn published_looks(&mut self, s: &Settings, at: f64, ids: BTreeSet<String>) -> Result<bool, String> {
        self.last_cases = (0, 0);
        if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0
            || (s.text("runnext.plan_project").trim().is_empty() && s.text("runnext.tick_seat").trim().is_empty()) {
            return Ok(false);
        }
        self.check_state()?;
        let ids: Vec<_> = ids.into_iter().filter(|id| !self.kept.look_tries.contains_key(id)).collect();
        if ids.is_empty() { return Ok(false); }
        let read = self.reads.full_rows.as_ref().ok_or("proposal full_rows reader not bound")?;
        let mut rows = fleetd_bones::clock::note_spent("look_full_rows", || read(&ids))?;
        let held: Vec<_> = ids.iter().filter_map(|id| rows.remove(id).filter(|row| row_id(row) == id))
            .filter(|row| row.as_object().is_some_and(crate::board::open_status)).collect();
        let aliases = fleetd_seats::record::current_names(&self.root);
        let asks: BTreeSet<_> = close_asks(&held, &self.root, &aliases).into_iter().map(|a| a.id).collect();
        let looks: Vec<_> = held.into_iter().filter(|r| asks.contains(row_id(r))).collect();
        if looks.is_empty() { return Ok(false); }
        let clear = crate::rowmove::Clear::of(&self.root, s)?;
        let (seats, register) = self.rooms(s, at)?;
        let carried = self.carried_map(&seats, at);
        let empty = BTreeSet::new();
        let matched = match_pairs_with_looks_and_tries(&seats, None, None, &looks, s, &clear, 0, at,
            &empty, &empty, &self.kept.look_tries, Some(&register), &aliases, &carried, None);
        let groups = Self::look_groups(&matched.look_pairs, look_knobs(s).0);
        let (told, attempted, delivered, (_, why), _) = self.send(s, &groups, at);
        self.last_cases = (attempted, delivered);
        if delivered > 0 {
            self.record_told(told, at, self.pair_repeat_s);
            write_state(&self.root, &self.kept);
        }
        if attempted != delivered { return Err(why); }
        if !matched.nobody_free.is_empty() {
            return Err(format!("no eligible reviewer free for {:?}; scheduled look still owed", matched.nobody_free));
        }
        Ok(delivered > 0)
    }

    pub(super) fn poll_event(&mut self, s: &Settings, at: f64, freed: &std::collections::BTreeSet<String>) -> Option<bool> {
        self.last_cases = (0, 0);
        self.forgotten_noted = false;
        let start = *self.start.get_or_insert(at);
        let project = s.text("runnext.plan_project");
        let tick_seat = s.text("runnext.tick_seat");
        if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0 {
            return None;
        }
        if project.trim().is_empty() && tick_seat.trim().is_empty() {
            return None;
        }
        if at - start < self.first_tick_s {
            return None;
        }
        if let Err(why) = self.check_state() {
            self.quiet = true;
            if self.quiet_why.as_deref() != Some(why.as_str()) {
                eprintln!("planlead: {why}; sending no looks or rows");
                self.quiet_why = Some(why.clone());
            }
            self.last = Some((false, format!("{why}; sending no looks or rows")));
            return Some(false);
        }

        // Judge only the freed rows, not all rows.
        let repeat_s = self.pair_repeat_s;
        self.kept.offered.retain(|_, when| repeat_s > 0.0 && at - *when < repeat_s);
        let recent: BTreeSet<String> = self.kept.offered.keys().cloned().collect();
        let waited_before = self.kept.move_waited.clone();
        let held_lanes_before = self.kept.held_lanes.clone();

        // Read all rows but filter to only the freed ones for the move judgment.
        let (move_look, reused) = self.move_rows(s, at, Some(freed));
        self.check_tier_brief_floor(s, at);
        if !move_look.moved.is_empty() || self.kept.move_waited != waited_before || self.kept.held_lanes != held_lanes_before {
            write_state(&self.root, &self.kept);
        }

        let starved_before = self.kept.starved.clone();
        let look_tries_before = self.kept.look_tries.clone();
        let mut wrote = false;
        let polled = match self.compose(s, at, &recent, reused) {
            Ok(rows) => {
                self.sent = true;
                self.quiet = false;
                self.quiet_why = None;
                let (told, attempted, delivered, sent, forgotten_only) = self.send(s, &rows, at);
                self.last_cases.0 = self.last_cases.0.saturating_add(attempted);
                self.last_cases.1 = self.last_cases.1.saturating_add(delivered);
                self.forgotten_noted = forgotten_only;
                if sent.0 {
                    // Do NOT set kept.last_sent: the clock for all other rows stays where it stood.
                    self.record_told(told, at, repeat_s);
                    write_state(&self.root, &self.kept);
                    wrote = true;
                }
                Some(sent.0)
            }
            Err(why) => {
                self.quiet = true;
                if self.quiet_why.as_deref() != Some(why.as_str()) {
                    eprintln!("planlead: {why}; the lead's row stays quiet");
                    self.quiet_why = Some(why.clone());
                }
                Some(false)
            }
        };

        if !self.move_waited.is_empty() {
            let waited: Vec<String> = self.move_waited.iter()
                .map(|w| format!("{} stays with {}: {}", w.id, w.from, w.why))
                .collect();
            // Note: we don't append to polled.1.1 here since we're not using the last field for events.
            let _ = &waited;
        }

        if !wrote && (self.kept.starved != starved_before || self.kept.look_tries != look_tries_before) {
            write_state(&self.root, &self.kept);
        }

        polled
    }

    /// The seats with the free helper places the board counts, and the seat register: each seat's memo under its measured ceiling,
    /// 0 for one that is walled, resting or stopped. The pairs, the free seats, the hand-offs and the move all read this number.
    pub(super) fn rooms(&self, s: &Settings, at: f64) -> Result<(Vec<SeatRoom>, BTreeMap<String, crate::capacity::Seat>), String> {
        let doc = match &self.reads.seats {
            Some(f) => {
                let (doc, spent) = fleetd_bones::clock::Spent::of(|| f(at));
                if let Some(bytes) = spent.read {
                    fleetd_bones::clock::note_read("seat_rooms", bytes);
                }
                doc
            }
            None => json!({"state": "UNKNOWN", "why": "no seat read is bound"}),
        };
        let mut seats = seat_rooms(&doc, &fleetd_seats::duty::role_trait_rows(&self.root))?;
        let (register, spent) = fleetd_bones::clock::Spent::of(|| crate::capacity::read_register_with_front(&self.root, s));
        if let Some(bytes) = spent.read {
            fleetd_bones::clock::note_read("seat_register", bytes);
        }
        let register = register.map_err(|why| format!("the seat register did not read: {why}"))?;
        let (bounds, spent) = fleetd_bones::clock::Spent::of(|| PlaceBounds::load(&self.root, s, at));
        if let Some(bytes) = spent.read {
            fleetd_bones::clock::note_read("place_bounds", bytes);
        }
        for seat in seats.iter_mut() {
            if register
                .get(&seat.name)
                .and_then(|r| r.record.as_ref())
                .and_then(Value::as_object)
                .is_some_and(fleetd_seats::record::is_test_seat)
            {
                seat.no_offers = true;
            }
            if seat.room.is_some() {
                let free = if held_off(&self.root, s, &register, &seat.name, at) { 0 } else { places(&self.root, s, seat, &bounds, at) };
                seat.room = Some(free);
            }
        }
        Ok((seats, register))
    }

    pub(super) fn carried_map(&self, seats: &[SeatRoom], _at: f64) -> CarriedMap {
        let mut out = CarriedMap::new();
        let Some(carried) = &self.reads.carried else { return out };
        fleetd_tasks::resident::lanefill::with_pass_scope(|| {
            for seat in seats {
                let read = match carried(&seat.name) {
                    Ok(rows) => CarriedRead::Rows(rows),
                    Err(why) => CarriedRead::Unread(why),
                };
                out.insert(seat.name.clone(), read);
            }
        });
        out
    }

    pub(super) fn mover_cases(&mut self, look: &crate::rowmove::Look, scoped: Option<&BTreeSet<String>>) -> (u64, u64) {
        let mut current_held: BTreeMap<String, String> = BTreeMap::new();
        for w in &look.waited {
            if !w.id.is_empty()
                && (w.why.starts_with("live lane")
                    || look.refused.get(&w.id).is_some_and(|c| c == "a live lane of its number"))
            {
                current_held.insert(w.id.clone(), format!("{}|{}", w.from, w.why));
            }
        }
        let mut refused_cases = 0u64;
        for (id, class) in &look.refused {
            if let Some(state) = current_held.get(id) {
                if self.kept.held_lanes.get(id) != Some(state) {
                    refused_cases += 1;
                }
            } else if class == "a live lane of its number" {
                let state = class.clone();
                if self.kept.held_lanes.get(id) != Some(&state) {
                    refused_cases += 1;
                }
                current_held.insert(id.clone(), state);
            } else {
                refused_cases += 1;
            }
        }
        match scoped {
            None => self.kept.held_lanes = current_held,
            Some(ids) => {
                for id in ids {
                    if let Some(state) = current_held.get(id) {
                        self.kept.held_lanes.insert(id.clone(), state.clone());
                    } else {
                        self.kept.held_lanes.remove(id);
                    }
                }
            }
        }
        (look.moved.len() as u64 + refused_cases, look.moved.len() as u64)
    }

    /// Hand ready rows to a seat with room and none of its own ([`crate::rowmove`]); nothing is read while `runnext.move_seats` names no seat.
    pub(super) fn move_rows(
        &mut self,
        s: &Settings,
        at: f64,
        freed: Option<&std::collections::BTreeSet<String>>,
    ) -> (crate::rowmove::Look, Option<MoveReuse>) {
        if s.words("runnext.move_seats").is_empty() && s.words(crate::lend::LEND_PROJECTS_KEY).is_empty() {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            self.kept.held_lanes.clear();
            return (crate::rowmove::Look::default(), None);
        }
        let (Some(read), Some(fill), Some(hand)) = (&self.reads.rows, &self.reads.fill, &self.reads.hand) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            self.kept.held_lanes.clear();
            return (crate::rowmove::Look::default(), None);
        };
        let (Ok((seats, register)), Ok(all_rows)) = (self.rooms(s, at), read(&|pick| pick(&crate::board::open_status))) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        };
        // Judge a filtered copy of the freed rows, else the rows themselves. The reused rows stay ALL rows.
        let freed_rows: Option<Vec<Value>> = freed.map(|ids| all_rows.iter()
            .filter(|r| r.get("id").and_then(|v| v.as_str()).is_some_and(|id| ids.contains(id)))
            .cloned()
            .collect());
        let judged: &[Value] = freed_rows.as_deref().unwrap_or(&all_rows);
        let unheard: Vec<String> = s.words("runnext.move_seats").into_iter()
            .filter(|w| w != crate::rowmove::MEASURED_WORD && !seats.iter().any(|x| x.name == *w) && !register.contains_key(w))
            .collect();
        if unheard != self.move_unheard {
            if !unheard.is_empty() {
                eprintln!("planlead: runnext.move_seats names nobody: {} (it reads bare seat names; `fleet seat list` has them)", unheard.join(", "));
            }
            self.move_unheard = unheard;
        }
        let doors = crate::rowmove::Doors { root: &self.root, fill, hand, move_rows: self.move_rows };
        let look = crate::rowmove::look_report_with(
            &doors,
            s,
            &seats,
            judged,
            &mut self.kept.moved,
            at,
            Some(&register),
            self.reads.lead_of.as_ref(),
        );
        self.move_waited = look.waited.clone();
        self.kept.move_waited = look.waited.clone();
        self.last_cases = self.mover_cases(&look, freed);
        let reused_rows = look.moved.is_empty().then_some(all_rows);
        (look, Some((seats, register, reused_rows)))
    }

    pub(super) fn check_tier_brief_floor(&self, s: &Settings, at: f64) {
        let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
        if tier_words.is_empty() {
            return;
        }
        let min_pct = fleetd_tasks::brief::DEFAULT_MIN_PCT;
        if min_pct == 0 {
            return;
        }
        let lands = self.reads.lands.as_ref().map(|f| fleetd_bones::clock::note_spent("lands", || f())).and_then(|f| f.ok());
        let sum = fleetd_tasks::brief::daily_summary(&self.root, at, min_pct, lands.as_deref());
        if !sum.below_floor || fleetd_tasks::brief::alarm_already_sent(&self.root, &sum.day) {
            return;
        }
        let keeper = fleetd_seats::realms::keeper_of(&self.root, None, &[fleetd_seats::here!()])
            .or_else(|| self.recipient(s, None, at).ok());
        let line = format!(
            "[ACT] tier 2/3 brief share fell under {min_pct}% on {}: {} of {} code jobs owing a brief ({}%) had one ({} had a draft test; {} begun owed none). Read `fleet capacity board` for the 'needs a brief' list.",
            sum.day, sum.with_brief, sum.owing, sum.brief_pct.unwrap_or(0), sum.with_draft_test, sum.owing_none
        );
        match (keeper, self.reads.tell.as_ref()) {
            (Some(keeper), Some(tell)) => match tell(&keeper, &line, &format!("tier-brief-floor@{}", sum.day)) {
                Ok(()) => {
                    let _ = fleetd_tasks::brief::mark_alarm_sent(&self.root, &sum.day, at);
                }
                Err(e) => eprintln!("planlead: {line}; the DM to {keeper} was refused: {e}"),
            },
            _ => eprintln!("planlead: {line}; no keeper or delivery to tell"),
        }
    }

    /// One fire's rows — one per project group — or why it stays quiet: the tick names work only as a (free seat,
    /// waiting row) pair — until it can name one it says nothing. Reads that did not answer are named in each row's
    /// Unread clause when a pair is still nameable, and in the quiet why when none is.
    pub(super) fn compose(
        &mut self,
        s: &Settings,
        at: f64,
        recent: &BTreeSet<String>,
        reused: Option<MoveReuse>,
    ) -> Result<Vec<Group>, String> {
        let mut unread: Vec<String> = Vec::new();
        let (reused_rooms, reused_rows) = match reused {
            Some((seats, register, rows)) => (Some((seats, register)), rows),
            None => (None, None),
        };
        let (seats, register) = match reused_rooms {
            Some((seats, register)) => (Some(seats), Some(register)),
            None => self.rooms(s, at).map_err(|why| unread.push(format!("seat rooms UNKNOWN ({why})"))).ok().unzip(),
        };
        if !self.move_unheard.is_empty() {
            unread.push(format!("runnext.move_seats names nobody: {} (it reads bare seat names)", self.move_unheard.join(", ")));
        }
        let held = match reused_rows {
            Some(rows) => Some(rows),
            None => self.reads.rows.as_ref()
                .map(|read| {
                    let (got, spent) = fleetd_bones::clock::Spent::of(|| read(&|pick| pick(&crate::board::open_status)));
                    if let Some(bytes) = spent.read {
                        fleetd_bones::clock::note_read("held_rows", bytes);
                    }
                    got
                })
                .unwrap_or_else(|| Err("duty 8's task fold is not bound".to_owned()))
                .map_err(|why| unread.push(format!("held rows UNKNOWN ({why})"))).ok(),
        };
        let pull = match &self.reads.pull {
            Some(p) => {
                let (got, spent) = fleetd_bones::clock::Spent::of(|| p(usize::MAX));
                if let Some(bytes) = spent.read {
                    fleetd_bones::clock::note_read("pull", bytes);
                }
                got
            }
            None => json!({"state": "UNKNOWN", "why": "no task fold is bound (duty 8's pull)"}),
        };
        let queued = if pull["state"] == "ok" {
            Some(pull["items"].as_array().cloned().unwrap_or_default())
        } else {
            unread.push(format!("queued rows UNKNOWN ({})", pull["why"].as_str().unwrap_or("no reason given")));
            None
        };
        let quiet = |unread: &[String]| {
            let mut parts = unread.to_vec();
            parts.push("no free seat and waiting row pair to name".to_owned());
            parts.join("; ")
        };
        const TICK_PAIRS: usize = 5;
        let n = TICK_PAIRS;
        let seat_aliases = fleetd_seats::record::current_names(&self.root);
        let asks = close_asks(held.as_deref().unwrap_or_default(), &self.root, &seat_aliases);
        let root = self.root.clone();
        let names = std::cell::RefCell::new(BTreeMap::<String, String>::new());
        let known = |p: &str| names.borrow_mut().entry(p.to_owned()).or_insert_with(|| fleetd_tasks::health::known(&root, p)).clone();
        let plan_project = known(s.text("runnext.plan_project").trim());
        let key = |project: Option<&str>| -> Option<String> {
            project.map(str::trim).filter(|p| !p.is_empty()).map(known).filter(|p| *p != plan_project)
        };
        let finished = held.as_deref().map(|rows| {
            fleetd_tasks::finished::Finished::of(&self.root,
                rows.iter().filter_map(Value::as_object), at, std::time::Duration::from_secs(30), None)
        });
        let fin: Vec<(String, Option<String>, f64)> = match (held.as_deref(), finished.as_ref()) {
            (Some(rows), Some(finished)) => rows.iter().filter_map(|row| {
                let since = row.as_object().and_then(|m| finished.since(m))?;
                Some((row_id(row).to_owned(), key(row["project"].as_str()), since))
            }).collect(),
            _ => Vec::new(),
        };
        let mut fin_groups: BTreeMap<Option<String>, Vec<(f64, String)>> = BTreeMap::new();
        let ask_by_id: BTreeMap<&str, &CloseAsk> = asks.iter().map(|a| (a.id.as_str(), a)).collect();
        for row in held.as_deref().unwrap_or_default() {
            let id = row_id(row);
            if let Some(ask) = ask_by_id.get(id) {
                let since = ask.at.unwrap_or(at);
                fin_groups.entry(key(row["project"].as_str())).or_default().push((since, id.to_owned()));
            }
        }
        fin_groups.values_mut().for_each(|rows| rows.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1))));
        let fin_due = fin_groups.values().any(|rows| rows.len() >= FINISHED_ROW_MIN);
        let mut skip = recent.clone();
        skip.extend(asks.iter().map(|a| a.id.clone()));
        skip.extend(fin.iter().map(|(id, _, _)| id.clone()));
        let seats = seats.unwrap_or_default();
        // Nothing is offered while the judge of a clear row does not read.
        let clear = crate::rowmove::Clear::of(&self.root, s).map_err(|why| unread.push(format!("which rows are clear UNKNOWN ({why})"))).ok();
        // A finished row is no row the seat can take.
        let mut closing: BTreeSet<String> = asks.iter().map(|a| a.id.clone()).collect();
        closing.extend(fin.iter().map(|(id, _, _)| id.clone()));
        let carried = self.carried_map(&seats, at);
        for (seat, read) in &carried {
            if let CarriedRead::Unread(why) = read {
                unread.push(format!("{seat}'s carried rows unread ({why})"));
            }
        }
        // Unread rows or register: no seat's places are read against a row, so none is named.
        let (idle, may_pair) = match (held.as_deref(), &register, &clear) {
            (Some(held), Some(register), Some(clear)) => self.place_clock(s, at, (&seats, register), clear, held, queued.as_deref(), &closing, &seat_aliases, &carried),
            _ => Default::default(),
        };
        let (looks_per_seat, look_repeat_s, look_max_tries) = look_knobs(s);
        let mut look_owed = self.reads.rows.as_ref()
            .and_then(|read| read(&|pick| pick(&fleetd_tasks::close_proposal::provisional_look_owed)).ok())
            .unwrap_or_default();
        if !asks.is_empty() {
            let ask_ids: BTreeSet<&str> = asks.iter().map(|a| a.id.as_str()).collect();
            for r in held.as_deref().unwrap_or_default() {
                if ask_ids.contains(row_id(r)) && !look_owed.iter().any(|x| row_id(x) == row_id(r)) {
                    look_owed.push(r.clone());
                }
            }
        }
        if !look_owed.is_empty() || held.is_some() {
            let live_ids: BTreeSet<&str> = look_owed.iter().map(row_id).filter(|id| !id.is_empty()).collect();
            self.kept.look_tries.retain(|id, _| live_ids.contains(id.as_str()));
        }
        if !look_owed.is_empty() && looks_per_seat > 0 {
            let need_ids: Vec<String> = look_owed.iter().filter_map(|r| {
                let id = row_id(r);
                if id.is_empty() {
                    return None;
                }
                let m = r.as_object()?;
                if !fleetd_tasks::close_proposal::provisional_look_owed_at(m, at)
                    || !fleetd_tasks::close_proposal::look_event_ready_with_aliases(m, Some(&seat_aliases))
                {
                    return None;
                }
                if let Some(t) = self.kept.look_tries.get(id) {
                    if t.escalated || t.seats.len() >= look_max_tries {
                        return None;
                    }
                    if look_waits(t, &seats, clear.as_ref(), at, look_repeat_s, &seat_aliases) {
                        return None;
                    }
                }
                Some(id.to_owned())
            }).collect();
            if !need_ids.is_empty() {
                let need_set: BTreeSet<&str> = need_ids.iter().map(String::as_str).collect();
                match self.reads.full_rows.as_ref() {
                    Some(full_rows) => match fleetd_bones::clock::note_spent("look_full_rows", || full_rows(&need_ids)) {
                        Ok(full) => {
                            let mut missing_full = Vec::new();
                            let mut rehydrated = Vec::with_capacity(look_owed.len());
                            for r in look_owed {
                                let id = row_id(&r);
                                if need_set.contains(id) {
                                    if let Some(f) = full.get(id) {
                                        rehydrated.push(f.clone());
                                    } else {
                                        missing_full.push(id.to_owned());
                                    }
                                } else {
                                    rehydrated.push(r);
                                }
                            }
                            if !missing_full.is_empty() {
                                unread.push(format!("look full rows missing ({})", missing_full.join(", ")));
                            }
                            look_owed = rehydrated;
                        }
                        Err(why) => {
                            unread.push(format!("look full rows UNKNOWN ({why})"));
                            look_owed.retain(|r| !need_set.contains(row_id(r)));
                        }
                    },
                    None => {
                        unread.push("look full rows UNKNOWN (full_rows reader not bound)".to_owned());
                        look_owed.retain(|r| !need_set.contains(row_id(r)));
                    }
                }
            }
        }
        let no_look_recent = BTreeSet::new();
        let m = clear.as_ref().map_or_else(Match::default, |clear| {
            match_pairs_with_looks_and_tries(
                &seats, held.as_deref(), queued.as_deref(), &look_owed, s, clear, n, at,
                &skip, &no_look_recent, &self.kept.look_tries, register.as_ref(), &seat_aliases, &carried, Some(&may_pair),
            )
        });
        let paused = fleetd_tasks::health::paused_projects(&self.root).ok();
        let mut escalated_looks: Vec<(String, Option<String>, String)> = Vec::new();
        if let Some(paused) = paused.as_ref() {
            for r in &look_owed {
                let id = row_id(r);
                let Some(map) = r.as_object() else { continue };
                let is_proposal = !fleetd_tasks::record::closed(map) && map.get("close_proposal").is_some_and(Value::is_object);
                let nobody = m.nobody_free.contains(id)
                    && (is_proposal || clear.as_ref().is_some_and(|c| fleetd_tasks::close_proposal::is_restricted_look(map, c.owner_names())));
                let tried = self.kept.look_tries.get(id);
                match tried {
                    Some(t) => {
                        if t.escalated || (t.seats.len() < look_max_tries && !nobody) || at - t.last_at < look_repeat_s
                            || look_waits(t, &seats, clear.as_ref(), at, look_repeat_s, &seat_aliases)
                        {
                            continue;
                        }
                    }
                    None => {
                        let prop_at = r["close_proposal"]["at"].as_f64().filter(|t| t.is_finite()).unwrap_or(at);
                        if !is_proposal || !nobody || at - prop_at < look_repeat_s {
                            continue;
                        }
                    }
                }
                if !is_proposal
                    && (!fleetd_tasks::close_proposal::provisional_look_owed_at(map, at)
                        || !fleetd_tasks::close_proposal::look_event_ready_with_aliases(map, Some(&seat_aliases)))
                {
                    continue;
                }
                let proj = crate::rowmove::row_project(r);
                if proj.is_some_and(|p| paused.contains(&fleetd_tasks::health::known(&self.root, p))) {
                    continue;
                }
                let closer = if is_proposal {
                    r["close_proposal"]["by"].as_str().unwrap_or("another seat")
                } else {
                    r.get("closed").and_then(|c| c.get("look")).and_then(|l| l.get("by")).and_then(Value::as_str)
                        .or_else(|| r.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                        .unwrap_or("another seat")
                };
                let closer = now_named(&seat_aliases, closer);
                let line = match tried {
                    Some(t) => {
                        let tries_n = t.seats.len();
                        let try_noun = if tries_n == 1 { "try" } else { "tries" };
                        let said = if nobody { "nobody free" } else { "unanswered" };
                        format!("{id} ({} by {closer}; {said} after {tries_n} {try_noun}: {})", if is_proposal { "proposed" } else { "ended" }, t.seats.iter().map(|s| now_named(&seat_aliases, s)).collect::<Vec<_>>().join(", "))
                    }
                    None => format!("{id} (proposed by {closer}; nobody free after 0 tries)"),
                };
                escalated_looks.push((id.to_owned(), proj.map(str::to_owned), line));
            }
            escalated_looks.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let briefs = match (held.as_deref(), finished.as_ref()) {
            (Some(rows), Some(finished)) => self.needs_brief_lines(s, at, &seats, register.as_ref(), rows, recent, finished),
            _ => Vec::new(),
        };
        if m.pairs.is_empty() && m.look_pairs.is_empty() && escalated_looks.is_empty() && idle.is_empty() && briefs.is_empty() && !fin_due {
            return Err(quiet(&unread));
        }
        let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, at));
        let (rooms, pools_spent) = fleetd_bones::clock::Spent::of(|| {
            crate::pools::read_pools(&s.path(&self.root, "planner.pace_record"), at,
                                     s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                     crate::vendorread::MAX_AGE_S, Some(&says))
        });
        if let Some(bytes) = pools_spent.read {
            fleetd_bones::clock::note_read("pools", bytes);
        }
        let rooms = rooms.map(|pools| crate::offboard::drop_pools(pools, s).0.into_iter().map(|p| {
                // The pool's own reason for an UNKNOWN room (crate::pools `Pool::why`), which the digest names.
                let mut room = p.room;
                if let Some(why) = p.why {
                    room.entry("why").or_insert(Value::String(why));
                }
                room
            }).collect());
        let digest = match &self.reads.digest {
            Some(d) => fleetd_bones::clock::note_spent("digest", || d()),
            None => json!({"state": "UNKNOWN", "why": "actuator receipts are not bound"}),
        };
        let stale = self.stale_targets(s, &m.pairs);
        let mut groups: BTreeMap<Option<String>, GroupLines> = BTreeMap::new();
        for p in &m.pairs {
            let group = groups.entry(key(p.project.as_deref())).or_default();
            let flag = match stale.get(&p.id) {
                Some(Ok(f)) => format!(" - {f}"),
                _ => String::new(),
            };
            group.pairs.push(format!("{} <- {} {} ({}){flag}", p.seat, p.id, p.title, p.why));
            group.ids.push(p.id.clone());
        }
        for (seat, project, line) in idle {
            let group = groups.entry(key(Some(&project))).or_default();
            group.idle.push(line);
            group.ids.push(format!("{STARVED_ID}{seat}"));
        }
        // A brief goes to who owes it; the lead's row keeps what the lead owes, and what nobody else can take now.
        // A line past the fifth is not marked told: it goes into the next row.
        let mut owed_rows: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for (id, project, owed, line) in briefs {
            let lead = self.recipient(s, key(project.as_deref()).as_deref(), at).ok();
            let writer = seats.iter()
                .find(|x| x.name.eq_ignore_ascii_case(&owed) && x.live != Some(false))
                .filter(|x| lead.as_deref() != Some(x.name.as_str()))
                .filter(|x| register.as_ref().is_some_and(|r| !held_off(&self.root, s, r, &x.name, at)));
            let (lines, ids) = match writer {
                Some(writer) => {
                    let entry = owed_rows.entry(writer.name.clone()).or_default();
                    (&mut entry.0, &mut entry.1)
                }
                None => {
                    let group = groups.entry(key(project.as_deref())).or_default();
                    (&mut group.briefs, &mut group.ids)
                }
            };
            if lines.len() < 5 {
                lines.push(line);
                ids.push(format!("{BRIEF_ID}{id}"));
            }
        }
        for (id, project, line) in escalated_looks {
            let group = groups.entry(key(project.as_deref())).or_default();
            group.escalated_looks.push(line);
            group.ids.push(format!("{LOOK_ESCALATED_ID}{id}"));
        }
        for (project, line) in &m.handoffs {
            groups.entry(key(project.as_deref())).or_default().hands.push(line.clone());
        }
        // How many rows this tick moved, in a row that goes out anyway and at most once an hour.
        if at - self.kept.moved_told >= SECS_PER_HOUR {
            for (id, m) in self.kept.moved.iter().filter(|(_, m)| !m.told) {
                if let Some(group) = groups.get_mut(&key(Some(&m.project))) {
                    group.moved += 1;
                    group.ids.push(format!("{MOVED_ID}{id}"));
                }
            }
        }
        for (g, rows) in &fin_groups {
            if rows.len() >= FINISHED_ROW_MIN {
                groups.entry(g.clone()).or_default();
            }
        }
        let group_seats = |project: &Option<String>| -> Vec<&SeatRoom> {
            seats.iter().filter(|seat| key(seat.project.as_deref()).as_deref() == project.as_deref()).collect()
        };
        let pool_tail = tail(&rooms, &digest);
        let look_groups = Self::look_groups(&m.look_pairs, looks_per_seat);
        // One row for a lead, or for one who owes briefs, in `runnext.tick_s` and never under an hour.
        let every = s.number("runnext.tick_s").unwrap_or(3600.0).max(SECS_PER_HOUR);
        self.kept.rows_told.retain(|_, when| at - *when < every);
        let brief_rows: Vec<Group> = owed_rows.into_iter().filter_map(|(seat, (lines, mut ids))| {
            let marker = format!("{BRIEF_ID}{seat}");
            if self.kept.rows_told.contains_key(&marker) {
                return None;
            }
            ids.push(format!("{ROW_ID}{marker}"));
            let row = format!("[ACT] briefs you owe ({}): {}. Write each on its row.", lines.len(), lines.join("; "));
            Some(Group { what: "brief", project: None, direct_seat: Some(seat), row, ids })
        }).collect();
        let rows_out: Vec<Group> = groups.into_iter().filter_map(|(project, GroupLines { pairs, hands, idle, briefs, escalated_looks, mut ids, moved })| {
            // A single trunk read can fail for several offers. Only their leads need the reason, once per DM.
            let trunk_error = ids.iter().find_map(|id| stale.get(id)?.as_ref().err());
            let reasons: Vec<_> = unread.iter().chain(trunk_error).map(String::as_str).collect();
            let unknown = if reasons.is_empty() { String::new() } else { format!(" Unread: {}.", reasons.join("; ")) };
            let helpers = helpers_line(&group_seats(&project)).unwrap_or_else(|| "helper places unread".to_owned());
            let pairs = if pairs.is_empty() { String::new() } else { format!(" {}.", pairs.join("; ")) };
            let hand = if hands.is_empty() { String::new() } else { format!(" Hand off: {}.", hands.join("; ")) };
            let fin = match fin_groups.get(&project) {
                Some(rows) if rows.len() >= FINISHED_ROW_MIN => {
                    let age = ((at - rows[0].0) / SECS_PER_HOUR).max(0.0);
                    let ids: Vec<&str> = rows.iter().take(FINISHED_ROW_NAMES).map(|(_, id)| id.as_str()).collect();
                    let more = match rows.len() - ids.len() {
                        0 => String::new(),
                        n => format!(" and {n} more"),
                    };
                    format!("{} finished, wait for the lead (oldest {age:.0} h): {}{more}. ", rows.len(), ids.join(", "))
                }
                _ => String::new(),
            };
            let moved = if moved == 0 { String::new() } else { format!(" Rows moved to a seat with room: {moved}.") };
            let briefs_clause = if briefs.is_empty() { String::new() } else {
                format!(" Needs a brief ({}): {}.", briefs.len(), briefs.join("; "))
            };
            let escalated_clause = if escalated_looks.is_empty() { String::new() } else {
                format!(" Looks now yours ({}): {}. Record each look: fab task comment ID 'SEEN: I ran <what you typed>, it said \"<what came back>\"'.", escalated_looks.len(), escalated_looks.join("; "))
            };
            let marker = project.clone().unwrap_or_default();
            let due = !self.kept.rows_told.contains_key(&marker)
                && !(pairs.is_empty() && hand.is_empty() && idle.is_empty() && briefs_clause.is_empty() && fin.is_empty());
            if !due {
                // A look that fell to the lead waits for no clock and takes nothing else with it.
                if escalated_clause.is_empty() {
                    return None;
                }
                ids.retain(|id| id.starts_with(LOOK_ESCALATED_ID));
                let row = format!("[ACT]{escalated_clause}{unknown}");
                return Some(Group { what: "tick", project, direct_seat: None, row, ids });
            }
            ids.push(format!("{ROW_ID}{marker}"));
            let only_idle = pairs.is_empty() && hand.is_empty();
            let idle = if idle.is_empty() { String::new() } else {
                format!(" Free helper places and no row to take: {}. Name 2 or 3 rows for it; test cuts, reads and sweeps fit it.", idle.join("; "))
            };
            let row = if only_idle && (!idle.is_empty() || !briefs_clause.is_empty() || !escalated_clause.is_empty()) {
                format!("[ACT] run next:{fin}{idle}{briefs_clause}{escalated_clause}{moved}{unknown}")
            } else {
                format!("[ACT] run next (hourly):{fin}{pairs} {helpers}.{hand}{idle}{briefs_clause}{escalated_clause}{moved}{unknown} Read `fleet plan`.{pool_tail}")
            };
            Some(Group { what: "tick", project, direct_seat: None, row, ids })
        }).chain(brief_rows).chain(look_groups).collect();
        if rows_out.is_empty() {
            return Err(quiet(&unread));
        }
        Ok(rows_out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn needs_brief_lines(
        &self,
        s: &Settings,
        at: f64,
        seats: &[SeatRoom],
        register: Option<&BTreeMap<String, crate::capacity::Seat>>,
        held: &[Value],
        recent: &BTreeSet<String>,
        finished: &fleetd_tasks::finished::Finished,
    ) -> Vec<(String, Option<String>, String, String)> {
        let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
        if tier_words.is_empty() {
            return Vec::new();
        }
        let grace_h = fleetd_tasks::brief::DEFAULT_GRACE_H;
        let mut fams: BTreeMap<String, String> = BTreeMap::new();
        for seat in seats {
            if let Some(fam) = seat.family.as_deref() {
                fams.insert(seat.name.to_ascii_lowercase(), fam.to_owned());
            }
        }
        if let Some(reg) = register {
            for (name, seat) in reg {
                if let Ok(fam) = seat.family.as_deref() {
                    fams.entry(name.to_ascii_lowercase()).or_insert_with(|| fam.to_owned());
                }
            }
        }
        struct BriefNeed<'a> {
            map: &'a Map<String, Value>,
            owner: &'a str,
            age_s: f64,
            missing: Vec<&'static str>,
            self_brief_ignored: bool,
        }
        let mut brief_cache = fleetd_tasks::brief::PassCache::from_families(
            fams.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        );
        let mut candidates: Vec<BriefNeed<'_>> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        for row in held {
            let Some(map) = row.as_object() else { continue };
            if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
                continue;
            }
            if fleetd_tasks::brief::no_cure_hold(Some(self.root.as_path()), map).is_some() {
                continue;
            }
            let Some(who) = owner(row) else { continue };
            let Some(fam) = fams.get(&who.to_ascii_lowercase()) else { continue };
            if seats.iter().any(|seat| seat.name.eq_ignore_ascii_case(who) && seat.live != Some(true)) {
                continue;
            }
            if fleetd_tasks::brief::policy_for_family(Some(fam), &tier_words) != fleetd_tasks::brief::Policy::Brief {
                continue;
            }
            let id = row_id(row);
            if id.is_empty() || recent.contains(&format!("{BRIEF_ID}{id}")) || no_work_now(map, at) {
                continue;
            }
            let (check, verdict) = fleetd_tasks::brief::gate_row_cached(
                &self.root,
                map,
                Some(fam),
                &tier_words,
                grace_h,
                at,
                finished,
                &mut brief_cache,
            );
            let (missing, age_s) = match verdict {
                fleetd_tasks::brief::GateVerdict::Allow => continue,
                fleetd_tasks::brief::GateVerdict::Stop { missing, age_s }
                | fleetd_tasks::brief::GateVerdict::Grace { missing, age_s, .. } => (missing, age_s),
            };
            if age_s < fleetd_tasks::brief::BRIEF_LIST_MIN_AGE_S {
                continue;
            }
            ids.push(id.to_owned());
            candidates.push(BriefNeed { map, owner: who, age_s, missing, self_brief_ignored: check.self_brief_ignored });
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        let makers = self.reads.makers.as_ref().map(|f| fleetd_bones::clock::note_spent("makers", || f(&ids))).unwrap_or_default();
        candidates.sort_by(|a, b| b.age_s.total_cmp(&a.age_s));
        candidates
            .into_iter()
            .map(|BriefNeed { map, owner: who, age_s, missing, self_brief_ignored }| {
                let id = map.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                let project = crate::rowmove::row_project(&Value::Object(map.clone())).map(str::to_owned);
                let lead = project
                    .as_deref()
                    .and_then(|p| self.recipient(s, Some(p), at).ok());
                let maker = makers.get(&id).map(String::as_str).or_else(|| {
                    (map.get("ev").and_then(Value::as_str) == Some("add"))
                        .then(|| map.get("by").and_then(Value::as_str))
                        .flatten()
                });
                let maker_fam = maker.and_then(|m| fams.get(&m.to_ascii_lowercase())).map(String::as_str);
                let owed = fleetd_tasks::brief::owed_by(maker, lead.as_deref(), maker_fam, &tier_words, who);
                let age = fleetd_tasks::brief::format_age(age_s);
                let self_note = if self_brief_ignored {
                    " (self-written brief lines ignored until a stronger seat answers)"
                } else {
                    ""
                };
                let line = format!("{id} ({who}, owed by {owed}, {age}; missing: {}){self_note}", missing.join(", "));
                (id, project, owed, line)
            })
            .collect()
    }

    /// The one clock of empty places (`kept.starved`): since when a place of each live seat has stood empty beside a
    /// ready row, or, for an always-on seat, with none. -> (the line for each always-on seat whose lead is due to be
    /// told it has free places and no row of its project, the seats a pair may name). A seat whose places or carried
    /// rows do not read is in neither.
    #[allow(clippy::too_many_arguments)] // the clock, the seats and their register, the judge, the two reads, what to leave out and the lineage
    pub(super) fn place_clock(&mut self, s: &Settings, at: f64, (seats, register): (&[SeatRoom], &BTreeMap<String, crate::capacity::Seat>),
                   clear: &crate::rowmove::Clear, held: &[Value], queued: Option<&[Value]>,
                   closing: &BTreeSet<String>, aliases: &BTreeMap<String, String>, carried: &CarriedMap)
                   -> (Vec<(String, String, String)>, BTreeSet<String>) {
        let after = self.starved_after_s;
        let again = 21_600.0_f64;
        self.kept.asked.retain(|_, when| at - *when < again);
        let tier = teammate_families();
        let projects = s.words("runnext.projects");
        let plan = s.text("runnext.plan_project");
        // Who a pair would name with no cap on how many go in one row, a peer's hand-off counted.
        let paired: BTreeSet<String> = match_pairs(seats, Some(held), queued, s, clear, usize::MAX, at, closing, aliases, carried)
            .pairs.into_iter().map(|p| p.seat).collect();
        let mut clock = BTreeMap::new();
        let mut may_pair = BTreeSet::new();
        let mut due = Vec::new();
        for seat in seats {
            if seat.live != Some(true) || seat.no_offers || seat.room.unwrap_or_default() <= 0
                || matches!(carried.get(&seat.name), Some(CarriedRead::Unread(_))) {
                continue;
            }
            // Asked alone too: another seat may have taken the last shared row above.
            let holds_ready = paired.contains(&seat.name)
                || !match_pairs(std::slice::from_ref(seat), Some(held), queued, s, clear, 1, at, closing, aliases, carried).pairs.is_empty();
            if holds_ready {
                let mark = format!("{READY}{}", seat.name);
                let since = self.kept.starved.get(&mark).copied().unwrap_or(at);
                clock.insert(mark, since);
                if at - since >= self.pair_empty_s {
                    may_pair.insert(seat.name.clone());
                }
                continue;
            }
            let project = seat.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
            let idle = after > 0.0 && project.is_some_and(|p| projects.is_empty() || projects.iter().any(|w| w == p))
                && !project.is_some_and(|p| fleetd_tasks::health::quiet(&self.root, p, at))
                && always_on(&tier, seat);
            let Some(project) = project.filter(|_| idle) else { continue };
            // The queued rows unread: no seat is newly called empty-handed, and no clock is lost.
            if queued.is_none() {
                if let Some(since) = self.kept.starved.get(&seat.name) {
                    clock.insert(seat.name.clone(), *since);
                }
                continue;
            }
            let since = self.kept.starved.get(&seat.name).copied().unwrap_or(at);
            clock.insert(seat.name.clone(), since);
            if at - since < after || self.kept.asked.contains_key(&seat.name) {
                continue;
            }
            let group = Some(project).filter(|p| *p != plan.trim());
            let lead_nonlive = |lead: &str| seats.iter().any(|x| x.name == lead && x.live == Some(false));
            if self.recipient(s, group, at).is_ok_and(|lead| lead != seat.name && !lead_nonlive(&lead) && !held_off(&self.root, s, register, &lead, at)) {
                due.push(Starved { seat: seat.name.clone(), project: project.to_owned(), places: seat.room.unwrap_or_default(), since });
            }
        }
        self.kept.starved = clock;
        if due.is_empty() {
            return (Vec::new(), may_pair);
        }
        let finished = self.last_finished(&due);
        let lines = due.into_iter().map(|d| {
            let since = fleetd_infra::time::UtcTimestamp::from_unix_parts(d.since as i64, 0)
                .map_or_else(|| "unread".to_owned(), |t| t.format_utc_seconds());
            let last = finished.get(&d.seat).map_or_else(String::new, |(_, row)| format!("; last finished {row}"));
            let line = format!("{} has {} helper places free and no ready row of {} since {since} ({:.0} min){last}",
                               d.seat, d.places, d.project, (at - d.since) / 60.0);
            (d.seat, d.project, line)
        }).collect();
        (lines, may_pair)
    }

    /// Each due seat's latest closed row, as (closed at, "id title"); empty when the rows do not read.
    pub(super) fn last_finished(&self, due: &[Starved]) -> BTreeMap<String, (f64, String)> {
        let mine = |row: &Map<String, Value>| {
            fleetd_tasks::record::work_status(row) == Some("closed")
                && due.iter().any(|d| d.seat == fleetd_tasks::record::owner_of(row))
        };
        let rows = self.reads.rows.as_ref().and_then(|read| read(&|pick| pick(&mine)).ok()).unwrap_or_default();
        let mut out: BTreeMap<String, (f64, String)> = BTreeMap::new();
        for row in &rows {
            let (Some(who), Some(at)) = (owner(row), row["closed"]["at"].as_f64()) else { continue };
            if out.get(who).is_none_or(|(best, _)| *best < at) {
                let title: String = row["title"].as_str().unwrap_or_default().chars().take(60).collect();
                out.insert(who.to_owned(), (at, format!("{} {title}", row_id(row))));
            }
        }
        out
    }

    /// An explicit tick seat stays pinned. Otherwise tell the project's stand-in when it has one.
    pub(super) fn recipient(&self, s: &Settings, group: Option<&str>, at: f64) -> Result<String, String> {
        let lead_of = self.reads.lead_of.as_ref();
        match group {
            Some(p) => lead_of.ok_or_else(|| format!("{p} dropped: no project registry, so no lead to tell"))?(p)
                .map(|lead| fleetd_seats::team::instead(&self.root, p, lead, at))
                .map_err(|w| format!("{p} dropped: {w}")),
            None => match s.text("runnext.tick_seat") {
                seat if !seat.is_empty() => Ok(seat),
                _ => {
                    let plan = s.text("runnext.plan_project");
                    lead_of.ok_or_else(|| format!("no project registry, so no lead of {plan} to tell"))?(&plan)
                        .map(|lead| fleetd_seats::team::instead(&self.root, &plan, lead, at))
                        .map_err(|w| format!("no lead ({w}) and no home-room fallback post is available in fleet 0.1 yet"))
                }
            },
        }
    }

    /// Row id to stale flag or read error: each project's cited paths are read against its own trunk, once a project.
    pub(super) fn stale_targets(&self, s: &Settings, pairs: &[Pair]) -> BTreeMap<String, Result<String, String>> {
        let plan = s.text("runnext.plan_project");
        let mut by_project: BTreeMap<Option<&str>, Vec<&Pair>> = BTreeMap::new();
        for pair in pairs.iter().filter(|p| !p.cites.is_empty()) {
            let Some(project) = pair.project.as_deref() else { continue };
            by_project.entry((project != plan.trim()).then_some(project)).or_default().push(pair);
        }
        let mut out = BTreeMap::new();
        for (project, read) in by_project {
            let paths: Vec<String> = read.iter().flat_map(|p| p.cites.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
            let cited = match self.reads.trunk.as_ref().map(|t| fleetd_bones::clock::note_spent("trunk", || t(project, &paths)))
                .unwrap_or_else(|| Err("no trunk read is bound".to_owned())) {
                Ok(cited) => cited,
                Err(why) => {
                    out.extend(read.into_iter().map(|p| (p.id.clone(), Err(format!("cited paths UNKNOWN ({why})")))));
                    continue;
                }
            };
            out.extend(read.into_iter().filter_map(|p| {
                let absent = p.cites.iter().filter(|c| !cited.present.contains(*c)).count();
                let noun = if p.cites.len() == 1 { "cited path" } else { "cited paths" };
                (absent > 0).then(|| (p.id.clone(), Ok(format!("stale target: {absent} of {} {noun} absent at {}", p.cites.len(), cited.at))))
            }));
        }
        out
    }

    pub(super) fn send(&self, s: &Settings, groups: &[Group], at: f64) -> (Vec<String>, u64, u64, (bool, String), bool) {
        let mut said: Vec<String> = Vec::new();
        let mut sent_any = false;
        let mut told: Vec<String> = Vec::new();
        let mut attempted = 0u64;
        let mut delivered = 0u64;
        let mut dropped = 0u64;
        let mut forgotten_dropped = 0u64;
        let mut refused = 0u64;
        for group in groups {
            let seat = match &group.direct_seat {
                Some(seat) => seat.clone(),
                None => match self.recipient(s, group.project.as_deref(), at) {
                    Ok(seat) => seat,
                    Err(why) => {
                        dropped += 1;
                        let kept = group.project.as_deref()
                            .and_then(|p| self.reads.forgotten.as_ref().map(|f| f(p)))
                            .and_then(|r| r.ok());
                        if kept == Some(true) {
                            forgotten_dropped += 1;
                            let p = group.project.as_deref().unwrap_or_default();
                            said.push(format!("{why}; {p} is in the registry only as forgotten, its rows stay owed to whoever ends them"));
                        } else {
                            said.push(why);
                        }
                        continue;
                    }
                },
            };
            let key = match (&group.direct_seat, &group.project) {
                // Two distinct proposal batches can reach the same reviewer in one second.
                (Some(seat), _) if group.what == "look" => format!("plan-lead-look@{}#{seat}:{}", at as i64, group.ids.join(",")),
                (Some(s_name), _) => format!("plan-lead-{}@{}#{s_name}", group.what, at as i64),
                (None, Some(p)) => format!("plan-lead-tick@{}:{p}", at as i64),
                (None, None) => format!("plan-lead-tick@{}", at as i64),
            };
            attempted += 1;
            match self.reads.tell.as_ref().map_or_else(|| Err("no delivery is bound".to_owned()), |t| t(&seat, &group.row, &key)) {
                Ok(()) => {
                    delivered += 1;
                    sent_any = true;
                    told.extend(group.ids.iter().cloned());
                    said.push(format!("told {seat}"));
                }
                Err(e) => {
                    refused += 1;
                    said.push(format!("the DM to {seat} was refused: {e}"));
                }
            }
        }
        let forgotten_only = !sent_any && refused == 0 && dropped > 0 && dropped == forgotten_dropped;
        (told, attempted, delivered, (sent_any, said.join("; ")), forgotten_only)
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let (s, settings_spent) = fleetd_bones::clock::Spent::of(|| Settings::load(&self.root));
        if let Some(bytes) = settings_spent.read {
            ctx.note_read("settings_load", bytes);
        }
        let s = match s {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());

        // wake_in replaces the one deadline. An early task.freed borrows only the time left;
        // a coincident event must do the full check unless the saved send still bars it.
        let cooldown = self.cooldown(&s, now).map(|(_, due)| due);
        let pending = self.next_check.filter(|due| *due > now);
        let freed: BTreeSet<_> = ctx.events().iter().filter(|e| e.etype == fleetd_tasks::resident::after::FREED)
            .map(|e| e.key.clone()).collect();
        let published: BTreeSet<_> = ctx.events().iter().filter(|e| e.etype == fleetd_tasks::close_proposal::PUBLISHED)
            .map(|e| e.key.clone()).collect();
        // A due full pass or an active freed pass already composes all looks. During startup and
        // cooldown, borrow the existing deadline without starting or postponing the broad pass.
        let starting = now - *self.start.get_or_insert(now) < self.first_tick_s;
        let early = pending.is_some() || cooldown.is_some();
        if !published.is_empty() && (starting || (early && freed.is_empty())) {
            let result = fleetd_tasks::resident::lanefill::with_pass_scope(|| self.published_looks(&s, now, published));
            ctx.cases(self.last_cases.0, self.last_cases.1);
            let due = pending.unwrap_or_else(|| cooldown.unwrap_or(now + 60.0).min(now + 60.0));
            self.next_check = Some(due);
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(due - now));
            return match result {
                Ok(true) => Outcome::Changed,
                Ok(false) => Outcome::Unchanged,
                Err(why) => Outcome::Failed(why),
            };
        }
        let filtered = ctx.trigger.starts_with("event:") && early;
        let polled = if filtered {
            fleetd_tasks::resident::lanefill::with_pass_scope(|| self.poll_event(&s, now, &freed))
        } else {
            self.poll(&s, now)
        };
        ctx.cases(self.last_cases.0, self.last_cases.1);
        // A filtered send can set `sent` during restart cooldown. Keep checking by the minute
        // until the saved deadline, not a whole period after that filtered send.
        let due = pending.filter(|_| filtered).unwrap_or_else(|| {
            cooldown.map_or_else(|| now + self.every_s(&s), |end| end.min(now + 60.0))
        });
        self.next_check = Some(due);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs((due - now).min(86_400.0)));
        if filtered {
            return if polled == Some(true) { Outcome::Changed } else { Outcome::Unchanged };
        }
        match (polled, &self.last) {
            (Some(true), _) => Outcome::Changed,
            (Some(false), Some((_, why))) if self.forgotten_noted => Outcome::Unchanged,
            (Some(false), Some((_, why))) => Outcome::Failed(why.clone()),
            _ => Outcome::Unchanged,
        }
    }
}
