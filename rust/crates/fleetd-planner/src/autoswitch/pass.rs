use super::*;

impl Pass<'_> {
    /// The switch is recorded, and Claude Code asks its account question only at a seat's next message: each pass within
    /// one week (`604800` s) of the fleet home's move still looks for it on the running seats, and for a seat
    /// the account it left refused as the home moved.
    pub(super) fn look_for_questions(&mut self, now_on: &Path, accounts: Result<&[HostAccount], &String>) -> Vec<String> {
        const ACCOUNT_QUESTION_LOOK_S: f64 = 604_800.0;
        let moved = self.alias().and_then(|a| a.symlink_metadata().ok()).map(|m| m.mtime() as f64);
        if moved.is_none_or(|at| self.now - at >= ACCOUNT_QUESTION_LOOK_S) {
            return vec![];
        }
        self.dialogs(now_on, accounts, true).0
    }

    /// The move's own step, as a kick's look takes it between passes: its dialogs while the switch is unrecorded (which record
    /// it once they are answered), the account question once it is recorded. No streak is counted: that is the passes'.
    pub(super) fn move_step(&mut self) -> Vec<String> {
        const ACCOUNT_QUESTION_LOOK_S: f64 = 604_800.0;
        let Some(now_on) = self.alias_target() else { return vec![] };
        match self.get("fleet_target").as_str().map(PathBuf::from) {
            Some(held) if held != now_on => {
                let accounts = self.seams.host_accounts();
                self.after_move(&held, &now_on, accounts.as_deref())
            }
            Some(_) => {
                let moved = self.alias().and_then(|a| a.symlink_metadata().ok()).map(|m| m.mtime() as f64);
                if moved.is_none_or(|at| self.now - at >= ACCOUNT_QUESTION_LOOK_S) {
                    return vec![];
                }
                let accounts = self.seams.host_accounts();
                self.dialogs(&now_on, accounts.as_deref(), true).0
            }
            None => vec![],
        }
    }

    // -- the pass ----------------------------------------------------------------------------------------------------
    pub fn claude(&mut self, threshold: Option<f64>, assume: Option<f64>) -> Vec<String> {
        // Check the spares even on a hold or unreadable gauge. Share one host list with the switch,
        // and keep delivery after the decision so an alarm cannot delay a needed switch.
        let accounts = self.seams.host_accounts();
        let mut lines = self.claude_switch(threshold, assume, accounts.as_deref());
        lines.extend(self.unread_exclusions());
        match accounts {
            Ok(rows) => self.chain_life(&rows, &mut lines),
            Err(_) => lines.push("chain life UNKNOWN: the pane host account list did not read".into()),
        }
        lines
    }

    pub(super) fn claude_switch(&mut self, threshold: Option<f64>, assume: Option<f64>, accounts: Result<&[HostAccount], &String>) -> Vec<String> {
        let mut lines = Vec::new();
        let max = self.bytes("autoswitch.claude_json_max_bytes");
        let (Some(alias), Some(now_on)) = (self.alias(), self.alias_target()) else {
            let why = "no fleet Claude account resolved";
            lines.push(format!("{why}: the alias {} names no account", self.alias().map_or("?".into(), |a| a.display().to_string())));
            lines.extend(self.off_home(threshold, Err(why.into())));
            if self.alias().is_some_and(|a| a.symlink_metadata().is_ok()) && assume.is_none() {
                rehearse::note_reading(self, "claude", Err(why));
                if rehearse::should_rehearse(self, "claude") {
                    let rlines = vec![format!("rehearsal claude: would not move fleet-claude-home from ?: {why} (no move)")];
                    rehearse::record_rehearsal(self, "claude", &rlines);
                    lines.extend(rlines);
                }
            }
            return lines;
        };
        let Some(account) = email_of(&now_on, max) else {
            let why = "no fleet Claude account resolved";
            lines.push(format!("{why}: the alias {} names no account", alias.display()));
            lines.extend(self.off_home(threshold, Err(why.into())));
            if assume.is_none() {
                rehearse::note_reading(self, "claude", Err(why));
                if rehearse::should_rehearse(self, "claude") {
                    let rlines = vec![format!("rehearsal claude: would not move fleet-claude-home from ?: {why} (no move)")];
                    rehearse::record_rehearsal(self, "claude", &rlines);
                    lines.extend(rlines);
                }
            }
            return lines;
        };
        match self.get("fleet_target").as_str().map(PathBuf::from) {
            Some(held) if held != now_on => {
                // TWO READERS OF ONE FACT: the alias (what the host selected and every seat burns) and `fleet_target` (the switch
                // this file has recorded). They disagree from a switch until its walled seats' dialogs are answered; the pass says
                // so every time, never silently.
                let said = |p: &Path| email_of(p, max).unwrap_or_else(|| "no account".into());
                let (was, is) = (said(&held), said(&now_on));
                let why = self.after_move(&held, &now_on, accounts);
                let recorded = self.get("fleet_target").as_str() == Some(now_on.display().to_string().as_str());
                lines.extend(why.iter().cloned());
                lines.push(format!("fleet_target {} ({was}) disagreed with the fleet home's account {} ({is}): {}", held.display(), now_on.display(),
                                   if recorded { "the switch is recorded now" } else { "the switch stays unrecorded until its limit dialogs are answered; the next pass tries again" }));
                if recorded {
                    self.end_streak();
                } else {
                    lines.extend(self.unrecorded_streak(&held, &now_on, &why));
                }
            }
            Some(_) => {
                self.end_streak();
                lines.extend(self.look_for_questions(&now_on, accounts));
            }
            None => self.set("fleet_target", json!(now_on.display().to_string())),
        }
        let live = login(&now_on, self.now, self.num("autoswitch.token_margin_s"), max).is_some_and(|l| l.live);
        let (mut reading, mut err) = match if live { self.usage(&account).0 } else { Err("no live access token".into()) } {
            Ok(r) => (Some(r), None),
            Err(e) => (None, Some(e)),
        };
        if let Some(p) = assume {
            reading = Some(Reading { percent: Some(p), ..reading.unwrap_or_default() });
            err = None;
        } else {
            match (&reading, err.as_deref()) {
                (Some(_), _) => rehearse::note_reading(self, "claude", Ok(())),
                (None, Some(e)) => rehearse::note_reading(self, "claude", Err(e)),
                (None, None) => {}
            }
        }
        let (mut why, mut hard_read) = (None, None);
        if let Some(r) = &reading {
            if assume.is_none() {
                self.remember(&account, r);
            }
            why = self.rule.wall(r, threshold.map(|t| t * 100.0));
            hard_read = self.rule.hard(r);
        }
        // THE REFUSALS: the vendor's own answer to the seats outranks any reading and makes a soft wall hard.
        let (mut refused, mut under) = (None, None);
        let window = REFUSAL_WINDOW_S;
        if hard_read.is_none() {
            let moved = alias.symlink_metadata().ok().map(|m| m.mtime() as f64);
            let floor = (self.now - window).max(moved.unwrap_or_default());
            match self.pass_census() {
                Ok(procs) => {
                    let sessions = self.sessions_on(&procs, &[alias.clone(), now_on.clone()]);
                    let new = self.session_refusals(&now_on, &sessions, floor, &mut Vec::new());
                    let got = self.cached(&self.account_of_home(&now_on), new, floor);
                    (refused, under) = self.refusal_wall(&got, "on the fleet home");
                    if refused.is_some() && !self.dry {
                        self.remember_refused(&account, &got);
                    }
                }
                Err(e) => under = Some(format!("refusals UNKNOWN (the census is {e}): the gauge alone answers this pass")),
            }
        }
        // JUST BEFORE THE WALL (`near_wall`): the use computed between two whole percents, softer than either reason above.
        let near = if assume.is_none() { self.near_wall(&account, threshold.map_or(self.rule.week_wall, |t| t * 100.0)) } else { near_wall::Near::default() };
        let computed = near.fire.filter(|_| why.is_none() && refused.is_none());
        // THE FLEET HOME'S OWN LOGIN ENDS (`login_end`): a reason to leave it beside the walls, never a hard one.
        let mut ending = Vec::new();
        let mut leaving = self.leaving(&now_on, &account, &mut ending);
        if let Some(l) = &mut leaving { l.alone = why.is_none() && refused.is_none() && computed.is_none(); }
        let only_computed = computed.is_some() && leaving.is_none();
        let fire = [why.clone(), refused.clone(), computed, leaving.as_ref().map(|l| l.why.clone())].into_iter().flatten().collect::<Vec<_>>().join("; ");
        let tail = if fire.is_empty() { "hold".to_owned() } else { format!("FIRE: {fire}") };
        lines.push(match &reading {
            None => format!("gauge unavailable for {account} ({}){}", err.as_deref().unwrap_or_default(), if fire.is_empty() { ": retry next pass".into() } else { format!(" -> {tail}") }),
            Some(r) => format!("gauge {account}: weekly_all {}% resets {}, session {}% -> {tail}", r.percent.map_or("None".into(), rule::g),
                               rule::short(r.resets_at), r.session_percent.map_or("None".into(), rule::g)),
        });
        lines.extend(near.said);
        let refusing = under.is_some();
        lines.extend(under);
        if leaving.is_none() && self.login_ends(&now_on).is_ok() { self.rearm_login_end(); }
        lines.extend(ending);
        // The fleet home takes a moved seat only when its own gauge read and it holds (no wall, no refusal).
        let onto = match (&reading, fire.is_empty()) {
            (Some(r), true) => Ok(r.resets_at.map(|at| (account.clone(), at))),
            (None, _) => Err(format!("its own gauge for {account} did not read")),
            (Some(_), false) if leaving.as_ref().is_some_and(|l| l.alone) => Err(format!("{account} is being left ({fire})")),
            (Some(_), false) => Err(format!("{account} is at its own wall ({fire})")),
        };
        lines.extend(self.off_home(threshold, onto));
        if assume.is_none() && rehearse::should_rehearse(self, "claude") {
            let rlines = rehearse::claude(self, &alias, &now_on, &account, reading.as_ref(), err.as_deref(), accounts);
            rehearse::record_rehearsal(self, "claude", &rlines);
            lines.extend(rlines);
        }
        if fire.is_empty() {
            // An unavailable gauge can also leave `fire` empty; that is not evidence of recovery.
            if reading.is_some() { self.clear_headroom_page(); }
            // Room read and no refusal standing against it: the helpers an ended wall left dead are named to their parents.
            if reading.is_some() && !refusing { lines.extend(helpers::tell(self, None)); }
            return lines;
        }
        if near.close { self.near_wall_tried(); }
        let hard = refused.is_some() || hard_read.is_some();
        let accounts = match accounts {
            Ok(a) => a,
            Err(e) => {
                lines.push(format!("the pane host is unreachable ({e}): cannot switch yet, retrying every pass"));
                return lines;
            }
        };
        let found = self.candidates(accounts, &account, leaving.as_ref());
        // Before the wall no account near its own is worth the move (switchrule.week_room_pct alone may admit one at 99).
        let room = self.rule.week_room;
        if only_computed { self.rule.week_room = room.min(near_wall::WALL_LOOK_PCT); }
        let (mut target, mut rows, proofs) = self.pick_plan(found.clone(), hard, self.rule.blind);
        self.rule.week_room = room;
        if leaving.is_some() && target.is_some() {
            target = rule::lasting(&self.rule, &rows, self.now, self.now + 259_200.0);
        }
        self.rule.say_last_resort(&mut rows, target);
        let (evidence, proven) = self.evidence(&rows, &account);
        self.set("candidate_evidence", evidence);
        self.set("switch_proven", proven);
        lines.push(format!("candidates{}:", if hard { format!(" (HARD WALL: {})", refused.clone().or(hard_read.clone()).unwrap_or_default()) } else { String::new() }));
        lines.extend(Self::row_lines(&rows));
        lines.extend(proofs);
        let mut blind_lines = Vec::new();
        if self.dry && !self.rule.blind {
            let (bt, brows, bproofs) = self.pick_plan(found, hard, true);
            if !bproofs.is_empty() || brows.iter().any(|r| r.basis.as_deref() == Some(OBSERVED)) {
                blind_lines.push("with switchrule.blind_destination on (it is off: no real pass takes this yet):".into());
                blind_lines.extend(Self::row_lines(&brows).into_iter().chain(bproofs).map(|l| format!("  {l}")));
                blind_lines.push(format!("  {}", Self::blind_answer(bt.map(|i| &brows[i]))));
            }
        }
        let Some(t) = target.map(|i| rows[i].clone()) else {
            if let Some(l) = leaving.as_ref().filter(|l| l.alone) {
                self.nowhere_to_go(&account, l, &rows, &mut lines);
                lines.extend(blind_lines);
                return lines;
            }
            if only_computed {
                // The last account with room is used to its end: nobody is told of a wall that is not there yet.
                lines.push("no other account has room, so this one is used to its end: nothing switched".into());
                lines.extend(blind_lines);
                return lines;
            }
            let unlive: Vec<String> = rows.iter().filter(|r| r.unlive).map(|r| format!("{} ({})", r.email, r.basis.as_deref().unwrap_or("none"))).collect();
            if unlive.is_empty() {
                lines.push("no eligible account has weekly headroom: nothing switched, still watching".into());
                self.say(&format!("fleet-autoswitch: {account} hit its {fire}. No other Claude account has room, so nothing was switched; still watching."));
            } else {
                lines.push(format!("no account read live this pass has room; passed over for no live reading: {} (switchrule.require_live_reading): nothing switched, still watching", unlive.join(", ")));
                self.say(&format!("fleet-autoswitch: {account} hit its {fire}. No account read live this pass has room, and {} were passed over for no live reading \
(switchrule.require_live_reading), so nothing was switched; still watching.", unlive.join(", ")));
            }
            self.page_headroom(&rows, false, &mut lines);
            lines.extend(blind_lines);
            return lines;
        };
        self.clear_headroom_page();
        let pick = Self::pick_said(&t);
        let resort = self.last_resort_said(&rows, &t);
        let (planned, plan) = self.retarget(&t.home, true);
        let guard = self.s.text("seats.orca_switch_guard");
        let exposure = self.seams.host_exposure().unwrap_or_else(|e| Some(format!("its switch reader failed ({e})")));
        if self.dry {
            if t.proof.as_deref() == Some(PENDING) {
                lines.push(Self::blind_answer(Some(&t)));
            }
            lines.push(format!("WOULD select host account {} -> {pick}{resort}", t.id));
            if let Some(why) = &exposure {
                lines.push(if guard == "refuse" { format!("WOULD BE REFUSED at the host's door, nothing switched: {why}") }
                           else { format!("WOULD switch despite the host's exposure (seats.orca_switch_guard warn): {why}") });
            }
            lines.push(format!("WOULD retarget the fleet home onto {} ({plan})", t.home));
            lines.extend(self.dialogs(&now_on, Ok(accounts), false).0);
            lines.extend(blind_lines);
            return lines;
        }
        if !planned {
            lines.push(format!("switch to {} REFUSED before the host was touched: {plan}", t.email));
            self.say(&format!("fleet-autoswitch RED: {account} hit its {fire}; the pick {} has no home the fleet home can follow ({plan}), so nothing was switched.", t.email));
            return lines;
        }
        // The proofs can take minutes: a sign-in completed meanwhile is the cure, and the move it makes needless is not made.
        if leaving.as_ref().is_some_and(|l| l.alone) && self.leaving(&now_on, &account, &mut Vec::new()).is_none() {
            lines.push(format!("login end {account}: its login no longer reads as ending (signed in again while this pass ran): nothing switched"));
            return lines;
        }
        let selected = match &exposure {
            Some(why) if guard == "refuse" => Err(format!("the host refuses: the switch would disturb running panes ({why})")),
            _ => {
                let res = self.seams.host_select(&t.id);
                self.invalidate_pass_reads();
                res
            }
        };
        if let Err(refusal) = selected {
            lines.push(format!("switch to {} FAILED: {refusal}", t.email));
            if self.get("host_refused").as_str() != Some(&refusal) {
                self.set("host_refused", json!(refusal));
                self.say(&format!("fleet-autoswitch RED: {account} hit its {fire} but the pane host refused the switch to {} ({refusal}).", t.email));
            }
            return lines;
        }
        match &exposure {
            Some(why) => {
                let seats: Vec<String> = self.pass_census().unwrap_or_default().iter().filter(|p| p.claude && !p.child)
                    .filter(|p| p.home.as_deref().and_then(|h| real(Path::new(h))) == Some(now_on.clone())).filter_map(|p| p.seat.clone()).collect();
                let mut line = format!("switching despite the host's exposure (seats.orca_switch_guard warn): {why}; seats on {account}'s home: {}",
                                       if seats.is_empty() { "none named".into() } else { seats.join(", ") });
                if self.get("host_exposed").as_str() != Some(why) {
                    let posted = self.say(&format!("fleet-autoswitch WARN: switching {account} to {} although {why}. Seats on {account}'s home, which the host may restart: {}. \
seats.orca_switch_guard is warn; set it to refuse once the host keeps running panes.", t.email, seats.join(", ")));
                    if posted == "posted" { self.set("host_exposed", json!(why)) } else { line += &format!("; warning not delivered: {posted}") }
                }
                lines.push(line);
            }
            None if !self.get("host_exposed").is_null() => self.set("host_exposed", Value::Null),
            None => {}
        }
        lines.push(self.seams.prepare_home(&t.home).unwrap_or_else(|e| format!("harness keys: NOT rendered onto {} ({e}); its own file's compaction and cache lifetime run until the next release selection", t.home)));
        let (ok, detail) = self.retarget(&t.home, false);
        lines.push(format!("retarget: {detail}"));
        let after = self.alias_target();
        let verified = ok && after.is_some() && after == real(Path::new(&t.home)) && after.as_ref().and_then(|a| email_of(a, max)).as_deref() == Some(t.email.as_str());
        for (k, v) in [("last_switch_epoch", json!(self.now)), ("retiring", json!(account)), ("target", json!(t.email)), ("host_refused", Value::Null),
                       ("target_id", json!(t.id)), ("basis", json!(t.basis)), ("verify", json!(detail)),
                       ("last", json!(format!("{} {}", if verified { "switched" } else { "switch failed" }, crate::clock::utc_stamp(self.now))))] {
            self.set(k, v);
        }
        lines.push(format!("switch {} ({}): {detail}", if verified { "VERIFIED" } else { "NOT VERIFIED" }, t.basis.as_deref().unwrap_or("?")));
        if ok {
            lines.push(self.seams.after_switch().unwrap_or_else(|e| format!("precompute: the guard pass after the switch is {e}; the kernel's next pass forces the new home")));
            self.invalidate_pass_reads();
        }
        if verified {
            self.rearm_login_end();
            self.say(&format!("fleet-autoswitch: switched the fleet from {account} ({fire}) to {pick}; the fleet home follows it.{resort}"));
            let to = after.unwrap_or_default();
            lines.extend(self.after_move(&now_on, &to, Ok(accounts)));
            lines.extend(helpers::tell(self, Some(&now_on)));
        } else {
            let body = format!("fleet-autoswitch RED: switched the pane host to {} but the fleet home did not follow ({detail}); its seats keep burning {account}.", t.email);
            self.say(&body);
            if self.phone_alarm_enabled("verify") {
                self.phone_alarm("Autoswitch selected a destination, but could not verify that the fleet home followed.", &mut lines);
            }
        }
        lines
    }
}
