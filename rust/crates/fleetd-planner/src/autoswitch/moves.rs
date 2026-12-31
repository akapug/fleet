use super::*;

impl Pass<'_> {
    // -- the seats ---------------------------------------------------------------------------------------------------
    /// `autoswitch.rehomed_seats_hold`: whether the owner door's mark holds a seat on its home (default true).
    pub(super) fn rehome_hold_on(&self) -> bool {
        self.s.get("autoswitch.rehomed_seats_hold").as_bool() != Some(false)
    }

    /// An expired pin ends the temporary owner mark, not the project's own account.
    pub(super) fn project_hold(&self, rec: &Map<String, Value>) -> Option<String> {
        fleetd_seats::rehome::homed_by_settings(rec, |key| Some(self.s.get(key))).unwrap_or_else(Some)
    }

    /// Why the seat of `rec`, running on `home`, is never moved onto the fleet home, as (label, sentence), or None for a pool
    /// seat: THE POOL-SEAT LAW the seat doors ask (fleetd_seats::rehome::homed_by_settings, no answer holding too), then the
    /// owner door's mark (fleetd_seats::rehome::HOMED_FIELD) while its hold is on.
    pub(super) fn held_on(&self, rec: &Map<String, Value>, home: &Path) -> Option<(String, String)> {
        if let Some(why) = self.project_hold(rec) {
            return Some((format!("project-homed: {why}"), why));
        }
        if !self.rehome_hold_on() { return None; }
        fleetd_seats::rehome::rehomed_onto(rec, home).map(|why| ("homed by rehome (owner door)".into(), format!("it is {why}")))
    }

    pub(super) fn record(&self, seat: &str) -> Result<Option<Value>, String> {
        // Fresh read right before CAS mutations (move_seat / unpin) so concurrent rehome marks or pin renewals hold.
        Ok(self.seams.records()?.into_iter().find(|(s, _)| s == seat).map(|(_, r)| r))
    }

    /// Point a seat's record at `target` and relaunch it there, its session resumed and topped up from `from`, the home its
    /// live process was observed on (the record's own config_home can already name the target, or nothing). Refused
    /// before any write when `from` holds no transcript of its session (a resume there would lose every turn written on
    /// the walled home). A relaunch refused while the old process still runs puts the record back (a record naming a home
    /// the seat does not run on is a lie the next pass would act on); one that failed after the old process was stopped
    /// keeps the target, which is the only home the seat can resume on now.
    pub(super) fn move_seat(&self, seat: &str, session: &str, from: &Path, target: &Path, why: &str, turn_end: bool) -> (Moved, String) {
        let rec = match self.record(seat) {
            Ok(Some(r)) if r.get("error").is_none() => r,
            Ok(_) => return (Moved::Refused, format!("seat {seat} has no record the move can read")),
            Err(e) => return (Moved::Refused, format!("the seat register did not read ({e})")),
        };
        if let Some((_, held)) = rec.as_object().and_then(|m| self.held_on(m, from)) {
            return (Moved::Refused, format!("{held}; nothing was written"));
        }
        self.move_validated(seat, &rec, session, from, target, why, turn_end)
    }

    /// [`Self::move_seat`] over a record the caller already read and validated: the record write is a compare-and-swap
    /// against exactly that record, so a change since the caller's read (a renewed rehome pin) fails it and nothing moves.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn move_validated(&self, seat: &str, rec: &Value, session: &str, from: &Path, target: &Path, why: &str, turn_end: bool) -> (Moved, String) {
        let rec = rec.clone();
        // THE ONE CONVERSATION: the session its live process holds is the record's, or nothing moves; that same session is
        // carried, relaunched and proved (a stale transcript in the right home must never resume another conversation).
        let recorded = rec["session"].as_str().unwrap_or_default();
        if recorded != session {
            return (Moved::Refused, format!("its live process holds session {session} but its record names {}; nothing was written",
                                            if recorded.is_empty() { "none" } else { recorded }));
        }
        let Some(source) = session_at(&rec, from, session).filter(|p| p.is_file()) else {
            return (Moved::Refused, format!("its session {} is not on disk in {} where it runs, so nothing would carry its last turns; nothing was written",
                                            if session.is_empty() { "(none)" } else { session }, from.display()));
        };
        let mut moved = rec.clone();
        moved["launched_home"] = json!(from.display().to_string());
        // The relaunch tops up the transcript from the home it left once the old process has ended (duty 2's
        // `carry_session` over `rehomed_from`, as `fleet seat rehome` writes it), so the resume reads its last turns.
        moved["rehomed_from"] = json!(from.display().to_string());
        moved["config_home"] = json!(target.display().to_string());
        // A move onto the fleet home ends any rehome pin (`fleet seat rehome --pin-until`) and the owner door's mark: the
        // seat is home again.
        if let Some(m) = moved.as_object_mut() {
            m.remove(REHOME_PIN);
            m.remove(fleetd_seats::rehome::HOMED_FIELD);
        }
        if let Err(e) = self.seams.put_record(seat, &rec, &moved) {
            return (Moved::Refused, format!("{e}; nothing was written"));
        }
        self.invalidate_pass_reads();
        let outcome = match self.seams.relaunch(seat, &Relaunch { why: why.into(), session: Some(session.to_owned()), turn_end, ..Relaunch::default() }) {
            Ok(st) if st.ok => (Moved::Done(session.to_owned()), format!("{}; carried from {}", st.detail, source.display())),
            Ok(st) if st.queued && st.old_gone == Some(true) => (Moved::Kept, format!("{}; its record keeps {} (its session was carried there or the relaunch said why not)", st.detail, target.display())),
            Ok(st) if st.queued => (Moved::Unknown, format!("{}; its record keeps {}", st.detail, target.display())),
            other => {
                let said = other.map_or_else(|e| e, |st| st.detail);
                let back = self.seams.put_record(seat, &moved, &rec).map_or_else(|e| format!("; NOT put back ({e})"), |()| "; its record was put back".into());
                (Moved::Refused, format!("{said}{back}"))
            }
        };
        self.invalidate_pass_reads();
        outcome
    }

    /// The moves a pass started and the host accepted, proved or given up (`off_home_pending`): proved when the census shows
    /// the seat's process on the fleet home holding the session it was moved with (the success row is posted then), paged
    /// to the seat's lead when no such process shows within MOVE_PROOF_S, else still PENDING. A dry pass changes nothing.
    pub(super) fn prove_moves(&mut self, alias: &Path, procs: &[Proc]) -> Vec<String> {
        let mut pending = self.get("off_home_pending").as_object().cloned().unwrap_or_default();
        if pending.is_empty() {
            return vec![];
        }
        let homes: Vec<PathBuf> = [real(alias), self.alias_target()].into_iter().flatten().collect();
        let records: BTreeMap<String, Value> = self.pass_records().map(|r| r.into_iter().collect()).unwrap_or_default();
        let hold = self.rehome_hold_on();
        let mut lines = Vec::new();
        for (seat, p) in pending.clone() {
            let (at, session) = (p["at"].as_f64().unwrap_or(self.now), p["session"].as_str().unwrap_or_default());
            let (email, why) = (p["email"].as_str().unwrap_or("?"), p["why"].as_str().unwrap_or("?"));
            let resumed = procs.iter().any(|r| r.claude && !r.child && !r.headless && r.seat.as_deref() == Some(seat.as_str())
                && r.session.as_deref() == Some(session) && !session.is_empty()
                && r.home.as_deref().and_then(|h| real(Path::new(h))).is_some_and(|h| homes.contains(&h)));
            // A STALE MOVE IS CLEARED, NEVER PAGED. The record no longer starts the seat on the fleet home: the owner door put
            // it on its own home again, or it runs on the home its record names.
            let rec = records.get(&seat).and_then(Value::as_object).filter(|r| r.get("error").is_none());
            let own = rec.and_then(|r| r.get("config_home")).and_then(Value::as_str).and_then(|h| real(Path::new(h))).filter(|h| !homes.contains(h));
            if let (false, Some(own), Some(rec)) = (resumed, own, rec) {
                let held = if hold { fleetd_seats::rehome::rehomed_onto(rec, &own) } else { None };
                let runs = procs.iter().any(|r| r.claude && !r.child && !r.headless && r.seat.as_deref() == Some(seat.as_str())
                    && r.home.as_deref().and_then(|h| real(Path::new(h))).as_deref() == Some(own.as_path()));
                if held.is_some() || runs {
                    let because = held.unwrap_or_else(|| format!("its record starts it on {} and it runs there", own.display()));
                    lines.push(format!("off home {seat}: its pending move onto the fleet home {}: {because}", if self.dry { "WOULD be cleared" } else { "is cleared" }));
                    pending.remove(&seat);
                    continue;
                }
            }
            if self.dry {
                lines.push(format!("off home {seat}: {}", if resumed { "WOULD prove its move" } else { "PENDING proof of its move" }));
                continue;
            }
            // A move queued to the turn end waits on that turn, however long: while the seat's old process still runs on the
            // home it left, the clock is not running out on it.
            let from = p["from"].as_str().and_then(|f| real(Path::new(f)));
            let waiting = p["turn_end"] == true && from.is_some() && procs.iter().any(|r| r.claude && !r.child && !r.headless
                && r.seat.as_deref() == Some(seat.as_str()) && r.home.as_deref().and_then(|h| real(Path::new(h))) == from);
            if !resumed && waiting {
                if !self.dry {
                    let mut kept = p.clone();
                    kept["at"] = json!(self.now);
                    pending.insert(seat.clone(), kept);
                }
                lines.push(format!("off home {seat}: PENDING: its move is queued to its turn end, and its process still runs on {}", p["from"].as_str().unwrap_or("?")));
                continue;
            }
            if resumed {
                lines.push(format!("off home {seat}: moved onto the fleet home, its session {session} resumed there"));
                lines.push(self.say(&format!("fleet-autoswitch: {seat} ran on {email} at its {why}; it was moved onto the fleet home and resumed its session there, so the fleet gauge covers it from now on.")));
                pending.remove(&seat);
            } else if self.now - at > MOVE_PROOF_S {
                let body = format!("fleet-autoswitch RED: {seat} was relaunched onto the fleet home off {email} ({why}), and no process of it holding session {session} showed there within {}s; it needs a look.", rule::g(MOVE_PROOF_S));
                lines.push(self.page_lead(Some(&seat), &body, &format!("{}|move-unproved", p["key"].as_str().unwrap_or(&seat))));
                pending.remove(&seat);
            } else {
                lines.push(format!("off home {seat}: PENDING until its process is seen on the fleet home holding session {session} ({}s since its start)", rule::g((self.now - at).round())));
            }
        }
        if !self.dry {
            self.set("off_home_pending", Value::Object(pending));
        }
        lines
    }

    /// The UNKNOWN-stop latch (`off_home_unknown`) is released only by proved liveness on the fleet home, never by a wall or
    /// a reset changing: the census shows exactly one live non-headless process of the seat there, so the move's outcome is
    /// read. A process still on the walled home, or none (this census names no completeness, so absence is unproved), keeps
    /// it held for its lead: a retry there could type a second stop into an unread one.
    pub(super) fn release_unknown(&mut self, alias: &Path, procs: &[Proc]) -> Vec<String> {
        let homes: Vec<PathBuf> = [real(alias), self.alias_target()].into_iter().flatten().collect();
        let mut held = self.get("off_home_unknown").as_object().cloned().unwrap_or_default();
        let mut lines = Vec::new();
        for seat in held.keys().cloned().collect::<Vec<_>>() {
            let live: Vec<&Proc> = procs.iter().filter(|p| p.claude && !p.child && !p.headless && p.seat.as_deref() == Some(seat.as_str())).collect();
            let [p] = live.as_slice() else { continue };
            if !p.home.as_deref().and_then(|h| real(Path::new(h))).is_some_and(|h| homes.contains(&h)) {
                continue;
            }
            let said = format!("one process on {}, session {}", p.home.as_deref().unwrap_or("?"), p.session.as_deref().unwrap_or("?"));
            if self.dry {
                lines.push(format!("off home {seat}: its liveness reads ({said}); WOULD release its UNKNOWN hold"));
                continue;
            }
            held.remove(&seat);
            lines.push(format!("off home {seat}: its liveness reads ({said}), so its UNKNOWN hold is released"));
        }
        if !self.dry && !lines.is_empty() {
            self.set("off_home_unknown", Value::Object(held));
        }
        lines
    }

    pub(super) fn pins(&mut self, alias: &Path, census: &Result<Vec<Proc>, String>, lines: &mut Vec<String>) -> BTreeSet<String> {
        let records = match self.pass_records() {
            Ok(r) => r,
            Err(e) => {
                lines.push(format!("off home: rehome pins UNKNOWN (the seat register is {e}); every off-home seat is read as unpinned"));
                return BTreeSet::new();
            }
        };
        let mut pinned = BTreeSet::new();
        for (seat, rec) in records.iter().filter(|(_, r)| r.get("error").is_none()) {
            let Some(pin) = rec.get(REHOME_PIN) else { continue };
            let Some(until) = pin.get("until").and_then(Value::as_f64) else {
                lines.push(format!("off home {seat}: its rehome pin does not read ({pin}); gauged as unpinned"));
                continue;
            };
            pinned.insert(seat.clone());
            if until > self.now {
                lines.push(format!("off home {seat}: pinned on {} until {} ({}); not counted off-home", rec["config_home"].as_str().unwrap_or("?"),
                                   rule::short(Some(until)), pin["because"].as_str().unwrap_or("no reason recorded")));
                continue;
            }
            let line = self.unpin(seat, alias, census, &mut pinned);
            lines.push(line);
        }
        pinned
    }

    /// Move a seat whose rehome pin has expired back onto the fleet home. Every fact is read at the move, never from the
    /// pass's earlier read: the record is read again and its pin must still have expired (a renewed or cleared pin moves
    /// nothing). The fleet home must already hold its session's transcript, as the wall moves require, or nothing moves
    /// and its lead is paged once for this pin. A live seat is relaunched there at its turn end from the home its live
    /// process runs on (`move_seat` refuses when that home does not hold the transcript); a seat with no live process has
    /// its record pointed at the fleet home only when the fleet home's copy is at least as long as its pinned home's, since a
    /// plain start carries nothing. It shares the off-home move's bookkeeping: PENDING until proved (`prove_moves`), a
    /// refused one is not asked again for ORDER_RETRY_S, one whose stop is UNKNOWN is held.
    pub(super) fn unpin(&mut self, seat: &str, alias: &Path, census: &Result<Vec<Proc>, String>, pinned: &mut BTreeSet<String>) -> String {
        let rec = match self.record(seat) {
            Ok(Some(r)) if r.get("error").is_none() => r,
            Ok(_) => return format!("off home {seat}: its rehome pin expired, but its record no longer reads; nothing moved"),
            Err(e) => return format!("off home {seat}: its rehome pin expired, but the seat register did not read again ({e}); nothing moved"),
        };
        let Some(until) = rec[REHOME_PIN]["until"].as_f64() else {
            return format!("off home {seat}: its rehome pin was cleared since this pass read it; nothing moved");
        };
        let because = rec[REHOME_PIN]["because"].as_str().unwrap_or("no reason recorded").to_owned();
        if until > self.now {
            return format!("off home {seat}: its rehome pin was renewed to {} ({because}) since this pass read it; nothing moved", rule::short(Some(until)));
        }
        let why = format!("rehome pin expired {} ({because})", rule::short(Some(until)));
        let key = format!("{seat}|rehome-pin|{}", rule::g(until));
        if self.get("off_home_pending").get(seat).is_some() {
            return format!("off home {seat}: {why}; its move back is PENDING (above); nothing asked again");
        }
        let procs = match census {
            Ok(p) => p,
            Err(e) => return format!("off home {seat}: {why}; whether it runs is UNKNOWN (the census is {e}); nothing moved"),
        };
        let live: Vec<&Proc> = procs.iter().filter(|p| p.claude && !p.child && !p.headless && p.seat.as_deref() == Some(seat)).collect();
        // The session and the home it is read from: the live process's own, else the record's.
        let (session, from) = match live.as_slice() {
            [] => (rec["session"].as_str().unwrap_or_default().to_owned(), rec["config_home"].as_str().map(PathBuf::from)),
            [p] => (p.session.clone().unwrap_or_default(), p.home.as_deref().and_then(|h| real(Path::new(h))).or_else(|| p.home.as_deref().map(PathBuf::from))),
            more => return format!("off home {seat}: {why}; {} live processes name it, not exactly one; nothing moved", more.len()),
        };
        let Some(from) = from else { return format!("off home {seat}: {why}; it names no home to move from; nothing moved") };
        if from.as_path() == alias || real(&from).is_some_and(|f| Some(f) == real(alias)) {
            return self.clear_pin(seat, &rec, &why);
        }
        // A project may have acquired its own account during the pin. Gauge and page it as usual,
        // but never move it. Ignore rehomed_by: the rehome door marks even temporary pool pins.
        if let Some(held) = rec.as_object().and_then(|m| self.project_hold(m)) {
            pinned.remove(seat);
            return format!("off home {seat}: {why}, but {held}; nothing moved");
        }
        // THE DESTINATION: the fleet home holds its transcript, or a resume there starts a fresh conversation.
        if session.is_empty() || Self::session_files(alias, &session, false).is_empty() {
            let body = format!("fleet-autoswitch RED: {seat}'s rehome pin expired ({because}), and the fleet home does not hold its session {}'s \
transcript, so moving it would start a fresh conversation. Nothing was moved; it needs a seat move that carries the transcript.",
                               if session.is_empty() { "(none)" } else { &session });
            return self.page_once(seat, &body, &format!("{key}|no-transcript"), &why);
        }
        if self.dry {
            return format!("off home {seat}: {why} -> WOULD move it back onto the fleet home {}{}", alias.display(), if live.is_empty() { "" } else { " at its turn end" });
        }
        if !self.moves {
            return format!("off home {seat}: {why}; WAITS: this pass's caller holds no autoswitch.run, so it moves no seat; nothing was written");
        }
        if let Some(at) = self.get("off_home_order_refused").get(seat).and_then(Value::as_f64).filter(|at| self.now - at < ORDER_RETRY_S) {
            return format!("off home {seat}: {why}; its move back was refused {}s ago; asked again after {}s", rule::g((self.now - at).round()), rule::g(ORDER_RETRY_S));
        }
        let mut held = self.get("off_home_unknown").as_object().cloned().unwrap_or_default();
        if held.contains_key(seat) {
            return format!("off home {seat}: {why}; a move whose stop is UNKNOWN is held; read its liveness before any start");
        }
        if live.is_empty() {
            // No process: a plain start carries no transcript, so the fleet home's copy that a resume reads must hold the
            // pinned home's transcript byte for byte (the same bytes, or more after them); a length alone proves nothing.
            let source = session_at(&rec, &from, &session);
            let here = session_at(&rec, alias, &session);
            let proof = match (source.as_deref(), here.as_deref()) {
                (Some(s), Some(h)) => holds_prefix(h, s).map_err(|e| format!("did not read ({e})")),
                _ => Err("names no worktree to find it by".into()),
            };
            if !matches!(proof, Ok(true)) {
                let said = match proof { Ok(_) => "does not hold the bytes of the one on".to_owned(), Err(e) => format!("is unproved ({e}) against the one on") };
                let body = format!("fleet-autoswitch RED: {seat}'s rehome pin expired ({because}); it is not running, and the fleet home's transcript of \
its session {session} {said} its pinned home {}, so pointing it at the fleet home could resume another conversation. Nothing was moved; a \
relaunch carries the transcript.", from.display());
                return self.page_once(seat, &body, &format!("{key}|stale-transcript"), &why);
            }
            let mut moved = rec.clone();
            moved["config_home"] = json!(alias.display().to_string());
            if let Some(m) = moved.as_object_mut() {
                m.remove(REHOME_PIN);
                m.remove(fleetd_seats::rehome::HOMED_FIELD);
                m.remove("rehomed_from");
            }
            return match self.seams.put_record(seat, &rec, &moved) {
                Ok(()) => {
                    self.invalidate_pass_reads();
                    format!("off home {seat}: {why}; it is not running, so its record now starts it on the fleet home {} (its transcript there is final)", alias.display())
                }
                Err(e) => format!("off home {seat}: {why}; its record was not moved ({e})"),
            };
        }
        let (how, detail) = self.move_validated(seat, &rec, &session, &from, alias, &why, true);
        match how {
            Moved::Done(session) => {
                let mut pending = self.get("off_home_pending").as_object().cloned().unwrap_or_default();
                pending.insert(seat.to_owned(), json!({"at": self.now, "session": session, "email": "its pinned home", "why": why, "key": key,
                                                       "from": from.display().to_string(), "turn_end": true}));
                self.set("off_home_pending", Value::Object(pending));
                format!("off home {seat}: {why}; moving back onto the fleet home, PENDING until its process is seen there holding its session ({detail})")
            }
            Moved::Refused => {
                let mut refused = self.get("off_home_order_refused").as_object().cloned().unwrap_or_default();
                refused.insert(seat.to_owned(), json!(self.now));
                self.set("off_home_order_refused", Value::Object(refused));
                format!("off home {seat}: {why}; move back REFUSED ({detail})")
            }
            Moved::Unknown => {
                held.insert(seat.to_owned(), json!(key));
                self.set("off_home_unknown", Value::Object(held));
                let page = self.page_lead(Some(seat), &format!("fleet-autoswitch RED: {seat}'s rehome pin expired; the move back onto the fleet home did not start its new process, and whether its old process ended is UNKNOWN ({detail}). Read its liveness (`fleet seat where {seat}`) before any start."), &format!("{key}|unknown"));
                format!("off home {seat}: {why}; move back UNKNOWN ({detail}); {page}")
            }
            Moved::Kept => {
                let page = self.page_lead(Some(seat), &format!("fleet-autoswitch RED: {seat}'s rehome pin expired; its old process was stopped for the move back onto the fleet home, and the new one did not start ({detail}); it needs a start on the fleet home."), &format!("{key}|kept"));
                format!("off home {seat}: {why}; move back INCOMPLETE ({detail}); {page}")
            }
        }
    }

    /// An expired pin on a seat already on the fleet home: the pin is cleared, nothing else moves.
    pub(super) fn clear_pin(&mut self, seat: &str, rec: &Value, why: &str) -> String {
        if self.dry || !self.moves {
            return format!("off home {seat}: {why}; it is already on the fleet home, so its pin {}", if self.dry { "WOULD be cleared" } else { "waits on autoswitch.run to be cleared" });
        }
        let mut cleared = rec.clone();
        if let Some(m) = cleared.as_object_mut() {
            m.remove(REHOME_PIN);
        }
        match self.seams.put_record(seat, rec, &cleared) {
            Ok(()) => {
                self.invalidate_pass_reads();
                format!("off home {seat}: {why}; it is already on the fleet home, so its pin was cleared")
            }
            Err(e) => format!("off home {seat}: {why}; it is already on the fleet home, and its pin was not cleared ({e})"),
        }
    }

    /// Page `seat`'s lead once for `key` (off_home_notified), a dry pass saying it would; the line names `why`.
    pub(super) fn page_once(&mut self, seat: &str, body: &str, key: &str, why: &str) -> String {
        if self.dry {
            return format!("off home {seat}: {why}; WOULD page its lead (nothing moved)");
        }
        let mut notified = self.get("off_home_notified").as_object().cloned().unwrap_or_default();
        if notified.contains_key(key) {
            return format!("off home {seat}: {why}; paged already, nothing moved");
        }
        let page = self.page_lead(Some(seat), body, key);
        notified.insert(key.to_owned(), json!(self.now));
        self.set("off_home_notified", Value::Object(notified));
        format!("off home {seat}: {why}; nothing moved; {page}")
    }

    /// After the alias moved: its walled seats' dialogs answered FIRST, and only then the move recorded (`fleet_target`):
    /// a pass that could not read or answer a pane leaves the move unrecorded, so the next pass answers it again.
    pub(super) fn after_move(&mut self, old: &Path, now_on: &Path, accounts: Result<&[HostAccount], &String>) -> Vec<String> {
        let (lines, complete) = self.dialogs(old, accounts, false);
        if complete {
            self.set("fleet_target", json!(now_on.display().to_string()));
            self.end_streak();
        }
        lines
    }

    /// A switch that stays unrecorded pass after pass is told, never only logged: at 3 passes running, the lead of a
    /// seat whose debt holds it is paged once, with what this pass said of its dialogs; the streak's count is kept in
    /// the state file (`unrecorded_streak`) and ends when the switch is recorded or the fleet home moves again.
    pub(super) fn unrecorded_streak(&mut self, held: &Path, now_on: &Path, why: &[String]) -> Vec<String> {
        const UNRECORDED_PAGE_PASSES: u64 = 3;
        let at = now_on.display().to_string();
        let was = self.get(STREAK).clone();
        let same = was["target"].as_str() == Some(at.as_str());
        let passes = if same { was["passes"].as_u64().unwrap_or(0) + 1 } else { 1 };
        let since = if same { was["since"].as_f64().unwrap_or(self.now) } else { self.now };
        let mut paged = same && was["paged"] == true;
        let bar = UNRECORDED_PAGE_PASSES;
        let mut out = Vec::new();
        if passes >= bar && !paged && !self.dry {
            let holder = self.get("dialog_pending").as_object().and_then(|m| m.keys().next().cloned());
            let body = format!("fleet-autoswitch: the fleet home moved to {at}, and {passes} passes running have left the switch unrecorded \
(fleet_target still names {}) since {}: {}. Answer or clear what holds it; autoswitch.json's dialog_pending names each seat's owed dialog.",
                held.display(), crate::clock::utc_stamp(since), if why.is_empty() { "no pass said why".to_owned() } else { why.join("; ") });
            let key = format!("autoswitch/unrecorded/{}", fleetd_infra::crypto::sha256_hex(format!("{at}@{since}").as_bytes()).get(..16).unwrap_or_default());
            let told = self.page_lead(holder.as_deref(), &body, &key);
            out.push(format!("unrecorded for {passes} passes running (bar {bar}): {told}"));
            if told.starts_with("page: ") || told.ends_with("posted") {
                paged = true;
            }
        }
        self.set(STREAK, json!({"target": at, "passes": passes, "since": since, "paged": paged}));
        out
    }

    /// A recorded switch ends the unrecorded streak.
    pub(super) fn end_streak(&mut self) {
        if !self.get(STREAK).is_null() {
            self.set(STREAK, Value::Null);
        }
    }
}
