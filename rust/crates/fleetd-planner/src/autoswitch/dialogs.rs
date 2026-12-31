use super::*;

impl Pass<'_> {
    /// The subagents whose latest task notification in these transcripts is a failure on a limit refusal, and that do not run
    /// again (`helpers::ended`).
    pub(super) fn walled_agents(&self, paths: &[PathBuf]) -> Vec<(String, Option<String>)> {
        helpers::ended(&self.s, self.now, paths, &|_, _| false).into_iter().map(|d| (d.id, d.name)).collect()
    }

    /// After the alias moved: every Claude seat pane on the fleet home showing the limit dialog with its cursor on
    /// option 1 gets ONE Enter (never a digit, an arrow or option 3), is read again, and once the dialog is gone is typed
    /// one `resume_line`. -> (lines, complete: every pane on the fleet home was read and answered or proved clear).
    ///
    /// A seat no process of which is running (the census) holds nothing once it is archived or its pane handle is
    /// dropped: no later pass could read that pane either, and a debt it owed ended with its process. So does one whose
    /// process the seat's own state reader proves gone too (`stopped`), when its pane reads blank, not at all, or as
    /// nobody's: with no process there is no dialog, and one raised after a wake is found by the later passes' look. A
    /// running seat whose pane does not read still holds it.
    ///
    /// THE ACCOUNT QUESTION COMES FIRST (`account_question`): it covers the pane until it is answered. `look` is the
    /// pass after the switch was recorded: only a running seat's pane is read, and only for that question. A seat
    /// passed over says why: a pane that did not read, a CLI's question that is not this one, and, while a kick follows
    /// the move ([`ACCOUNT_QUESTION_FOLLOW_S`]), who was read and showed none.
    pub(super) fn dialogs(&mut self, old: &Path, accounts: Result<&[HostAccount], &String>, look: bool) -> (Vec<String>, bool) {
        let (Some(alias), target) = (self.alias(), self.alias_target()) else { return (vec![], true) };
        let (procs, census_gap) = match self.pass_census_with_gap() {
            Ok(p) => p,
            // A front with no seat doors has nothing to look at, on this pass or a later one.
            Err(e) if look && e == NOT_BOUND => return (vec![], true),
            Err(e) => return (vec![format!("limit dialogs UNKNOWN (the census is {e}): no pane was answered this pass")], false),
        };
        let on: Vec<PathBuf> = [Some(alias.clone()), real(&alias), target.clone()].into_iter().flatten().collect();
        let live: BTreeSet<String> = self.sessions_on(&procs, &on).into_values().flatten().collect();
        let records = match self.pass_records() {
            Ok(r) => r,
            Err(e) => return (vec![format!("limit dialogs UNKNOWN (the seat register is {e}): no pane was answered this pass")], false),
        };
        let (mut lines, mut complete, mut unbound) = (Vec::new(), true, Vec::<String>::new());
        let named: BTreeSet<String> = records.iter().map(|(s, _)| s.to_lowercase()).collect();
        let last_rows = self.num("autoswitch.dialog_last_rows").max(1.0) as usize;
        let auto = self.s.flag("autoswitch.dialog_auto_send");
        let settle = safe_secs(self.num("autoswitch.dialog_settle_s"), 60.0, 0.0);
        let on_stop = |screen: &str| rule::dialog_state(screen, last_rows) == "on-stop";
        let cleared = |screen: &str| !screen.trim().is_empty() && rule::dialog_state(screen, last_rows) == "none";
        // An Enter incurs debt until a clear read and a successful resume on that very pane and generation.
        let book = |key: &str| self.get(key).as_object().cloned().unwrap_or_default();
        let (pending_was, stuck_was, done_was, asked_was) = (book("dialog_pending"), book("dialog_stuck"), book("dialog_done"), book("account_question"));
        let by_now = |m: Map<String, Value>| -> Map<String, Value> { fleetd_seats::record::by_current_name(&self.root, m, |_| true).into_iter().collect() };
        let (mut pending, mut stuck, mut done) = (by_now(pending_was.clone()), by_now(stuck_was), by_now(done_was));
        let renamed = fleetd_seats::record::current_names(&self.root);
        for (former, owed) in &pending_was {
            let Some(now) = renamed.get(&former.to_lowercase()) else { continue };
            lines.push(if pending.get(now) == Some(owed) {
                format!("limit dialog {former}: renamed {now}; the dialog it owed is read under that name")
            } else {
                format!("limit dialog {former}: renamed {now}, which owes a dialog of its own; the former name's debt ends")
            });
        }
        // When the fleet home moved, as its link says; a pass that just moved it reads this moment.
        let moved = alias.symlink_metadata().ok().map(|m| m.mtime() as f64);
        let grace = REFUSAL_WINDOW_S;
        let mut asked = by_now(asked_was);
        asked.retain(|seat, _| records.iter().any(|(s, _)| s == seat));
        let mut gone = Vec::<String>::new();
        // A seat with a debt that this pass reads nothing of, and why.
        let mut unread = BTreeMap::<String, &str>::new();
        let cli_questions = fleetd_seats::cliprompt::guarding(&CliQuestions(self.s.get(fleetd_seats::cliprompt::KEY)));
        let (mut quiet, mut idle) = (Vec::<String>::new(), Vec::<String>::new());
        for (seat, rec) in records {
            let native = rec["harness"].as_str().is_some_and(|h| h.starts_with(&self.s.text("seats.native_harness")));
            let skip = if !native {
                Some("not a native Claude seat")
            } else if rec.get("error").is_some() {
                Some("its record does not read")
            } else if rec["retired"] == true {
                Some("retired")
            } else if rec["archived"] == true {
                Some("archived")
            } else if !(live.contains(&seat) || rec["config_home"].as_str() == Some(&alias.display().to_string())) {
                Some("not on the fleet home")
            } else {
                None
            };
            if let Some(why) = skip {
                if pending.contains_key(&seat) {
                    unread.insert(seat, why);
                }
                continue;
            }
            let session = rec["session"].as_str().filter(|s| !s.is_empty());
            let running = procs.iter().any(|p| p.seat.as_ref() == Some(&seat) || (session.is_some() && p.session.as_deref() == session));
            // Absence from `procs` proves a seat stopped only on a complete local census, and never for a remote-node seat.
            let proven_not_running = !running && census_gap.is_none() && fleetd_seats::census::remote_node(&rec).is_none();
            if look && !running {
                idle.push(seat.clone());
                continue;
            }
            if !auto {
                unbound.push(seat.clone());
                continue;
            }
            // The archive is a file of its own (duty 2's .state/seat-archive), never a field of the record read here.
            if proven_not_running && matches!(fleetd_seats::record::archive_live(&self.root, &seat), Ok((Some(_), None))) {
                let debt_cleared = pending.remove(&seat).is_some() | stuck.remove(&seat).is_some();
                gone.push(format!("{seat} (archived{})", if debt_cleared { ", debt cleared" } else { "" }));
                continue;
            }
            let debt = pending.get(&seat);
            if look && debt.is_none() && !asked.contains_key(&seat) {
                let could_be_walled = match (target.as_deref(), moved) {
                    (Some(home), Some(m)) => {
                        if census_gap.is_some() {
                            true
                        } else {
                            let main_procs: Vec<&Proc> = procs.iter()
                                .filter(|p| !p.child && !p.headless && (p.seat.as_ref() == Some(&seat) || (session.is_some() && p.session.as_deref() == session)))
                                .collect();
                            let any_unnamed = main_procs.iter().any(|p| p.session.as_deref().filter(|s| !s.is_empty()).is_none());
                            any_unnamed || main_procs.iter().filter_map(|p| p.session.as_deref().filter(|s| !s.is_empty())).chain(session).any(|s| {
                                self.walled_at(home, s).is_some_and(|(_, at)| {
                                    at < m + grace && done.get(&seat).and_then(|d| d["at"].as_f64()).is_none_or(|told| told < m || at < told)
                                })
                            })
                        }
                    }
                    _ => false,
                };
                if !could_be_walled {
                    if let Some(Ok(Some(screen))) = self.seams.pane_screen(&seat) {
                        if !screen.trim().is_empty()
                            && !self.asks_account(&screen)
                            && fleetd_seats::cliprompt::asking(&screen, &cli_questions).is_none()
                            && !self.screen_may_be_unknown(&screen, &cli_questions)
                            && rule::dialog_state(&screen, last_rows) == "none"
                        {
                            if !self.dry { fleetd_seats::accountpage::forget_told(&self.root, &seat); }
                            quiet.push(seat.clone());
                            continue;
                        }
                    }
                }
            }
            let read = self.seams.pane(&seat);
            let nobodys = match &read {
                Ok(Some(pane)) => pane.screen.trim().is_empty() || !pane.binding.as_ref().is_some_and(DialogBinding::known),
                Ok(None) => debt.is_some(),
                Err(e) => e != NOT_BOUND && !e.contains(PANE_GONE),
            };
            if let Some(state) = (proven_not_running && nobodys).then(|| self.seams.stopped(&seat).ok().flatten()).flatten() {
                let debt_cleared = pending.remove(&seat).is_some() | stuck.remove(&seat).is_some();
                gone.push(format!("{seat} ({state}, no process{})", if debt_cleared { ", debt cleared" } else { "" }));
                continue;
            }
            self.copy_went_through(&seat, &read, &mut asked, &mut lines);
            self.helpers_follow(&seat, &rec, read.as_ref().ok().and_then(Option::as_ref).and_then(|p| p.binding.as_ref()), &mut asked, &mut lines);
            self.name_copy(&seat, &read, &mut asked, &mut lines);
            let pane = match read {
                Ok(Some(pane)) => pane,
                Ok(None) => {
                    if debt.is_some() {
                        lines.push(format!("limit dialog {seat}: no pane read can prove the owed dialog clear"));
                    }
                    continue;
                }
                // No pane read is bound on this front at all: no later pass could read or answer this dialog either, so it
                // is one UNKNOWN line for the pass, not a reason to hold the switch unrecorded forever.
                Err(e) if e == NOT_BOUND => {
                    unbound.push(seat.clone());
                    continue;
                }
                Err(e) if proven_not_running && e.contains(PANE_GONE) => {
                    let debt_cleared = pending.remove(&seat).is_some() | stuck.remove(&seat).is_some();
                    gone.push(format!("{seat} (dropped pane{})", if debt_cleared { ", debt cleared" } else { "" }));
                    continue;
                }
                Err(e) if look => {
                    lines.push(format!("account question {seat}: its pane did not read ({e}), so whether it asks is UNKNOWN; the next look reads it again"));
                    continue;
                }
                Err(e) => {
                    lines.push(format!("limit dialog {seat}: its pane did not read ({e})"));
                    complete = false;
                    continue;
                }
            };
            if pane.screen.trim().is_empty() {
                lines.push(format!("limit dialog {seat}: a blank pane does not prove it clear; pressed and typed nothing"));
                complete = false;
                continue;
            }
            let pane = self.owner_proven(&seat, pane, &mut lines);
            let (pane, copied) = if self.asks_account(&pane.screen) {
                match self.account_question(&seat, &rec, &pane, accounts, &mut asked, &mut lines) {
                    Some(after) => (after, true),
                    None => {
                        complete = false;
                        continue;
                    }
                }
            } else {
                match fleetd_seats::cliprompt::asking(&pane.screen, &cli_questions) {
                    Some(prompt) if !self.pages().is_own_prompt(&prompt.text) => {
                        self.forget_unknown(&seat, &mut asked);
                        lines.push(format!("account question {seat}: its screen asks {:?}, which does not read as the account question; pressed nothing", prompt.text));
                    }
                    _ if self.unknown_page(
                        &account_question::UnknownPageSeat { seat: &seat, rec: &rec, home: target.as_deref() },
                        &pane, &cli_questions, &mut asked, &mut lines,
                    ) => {
                        complete = false;
                        continue;
                    }
                    Some(prompt) => lines.push(format!("account question {seat}: its screen asks {:?}, which does not read as the account question; pressed nothing", prompt.text)),
                    None => {
                        if !self.dry { fleetd_seats::accountpage::forget_told(&self.root, &seat); }
                        quiet.push(seat.clone());
                    }
                }
                (pane, false)
            };
            // THE WALL THE MOVE ENDED: the refusal this seat stands at came from the account it left. One after fleet's own line
            // for this move is the new account's, and so is one long after the move.
            let walled = target.as_ref().zip(pane.binding.as_ref()).and_then(|(home, b)| self.walled_at(home, &b.session)).filter(|(_, at)| {
                moved.is_some_and(|m| *at < m + grace && done.get(&seat).and_then(|d| d["at"].as_f64()).is_none_or(|told| told < m || *at < told))
            });
            if look && !copied && walled.is_none() {
                continue;
            }
            // A stuck answer to an earlier refusal says nothing of this one.
            if let (Some((_, at)), Some(old)) = (&walled, stuck.get(&seat).and_then(|s| s["at"].as_f64())) {
                if old < *at {
                    pending.remove(&seat);
                    stuck.remove(&seat);
                }
            }
            if copied {
                // What the conversation before the copy owed ended with it.
                pending.remove(&seat);
                stuck.remove(&seat);
            }
            let unproven = pane.unproven();
            let Some(binding) = pane.binding.filter(DialogBinding::known) else {
                lines.push(format!("limit dialog {seat}: {unproven}; pressed and typed nothing"));
                complete = false;
                continue;
            };
            let bound = json!(binding);
            if let Some(owed) = pending.get(&seat).filter(|owed| owed["generation"].as_str().is_some_and(|g| !g.trim().is_empty() && g != binding.generation)).cloned() {
                pending.remove(&seat);
                stuck.remove(&seat);
                let said = |k: &str| owed[k].as_str().unwrap_or("?").to_owned();
                lines.push(format!("limit dialog {seat}: the dialog it owed was on conversation generation {} (pane {}), and its pane now holds \
generation {}: that debt ended with its generation", said("generation"), said("pane"), binding.generation));
            }
            let debt = pending.get(&seat);
            let (refusal, refused_at) = walled.map_or((String::new(), None), |(id, at)| (id, Some(at)));
            let answered = done.get(&seat).is_some_and(|d| ["pane", "generation", "session"].iter().all(|k| d[*k] == json!(binding)[*k])
                && refused_at.is_none_or(|at| d["at"].as_f64().is_some_and(|told| at < told)));
            let mut dialog = rule::dialog_state(&pane.screen, last_rows);
            if dialog == "elsewhere" && debt.is_none() && !answered && !self.dry && matches!(self.seams.held(&seat), Ok(None)) {
                dialog = self.cursor_to_stop(&seat, &binding, &refusal, &pane.screen, last_rows, settle, &mut lines);
            }
            if dialog == "none" && debt.is_none() && (refused_at.is_none() || answered) {
                continue;
            }
            if dialog == "elsewhere" {
                lines.push(format!("limit dialog {seat}: showing, but its cursor is not proven on option 1; pressed nothing"));
                complete = false;
                continue;
            }
            if debt.is_some_and(|owed| *owed != bound) {
                lines.push(format!("limit dialog {seat}: this pane and conversation generation do not prove the owed dialog; pressed and typed nothing"));
                continue;
            }
            // A stuck generation is sent nothing more. Read clear on the same generation, it was answered by hand.
            if let Some(why) = stuck.get(&seat).filter(|s| s["binding"] == bound).map(|s| s["why"].as_str().unwrap_or("stuck").to_owned()) {
                if dialog == "none" {
                    pending.remove(&seat);
                    stuck.remove(&seat);
                    lines.push(format!("limit dialog {seat}: read clear after its stuck attempt ({why}); nothing more was typed into this generation"));
                } else {
                    lines.push(format!("limit dialog {seat}: stuck ({why}); nothing more is sent to this conversation generation"));
                    complete = false;
                }
                continue;
            }
            let resume = || {
                let mut paths: Vec<PathBuf> = [Some(old.to_path_buf()), target.clone()].into_iter().flatten()
                    .flat_map(|h| Self::session_files(&h, &binding.session, false)).collect();
                paths.dedup();
                let agents = self.walled_agents(&paths);
                (rule::resume_line(&agents, None), agents.into_iter().map(|(id, _)| id).collect::<Vec<_>>())
            };
            let hold = || match self.seams.held(&seat) {
                Ok(None) => None,
                Ok(Some(why)) => Some(format!("the seat is held ({why})")),
                Err(e) => Some(format!("its hold did not read ({e})")),
            };
            // Stuck: the debt stays, nothing more is sent to this generation, and the seat's lead is told once.
            let mut stick = |kind: &str, why: String, lines: &mut Vec<String>, pending: &mut Map<String, Value>| {
                pending.insert(seat.clone(), bound.clone());
                stuck.insert(seat.clone(), json!({"binding": bound, "why": why, "kind": kind, "at": self.now}));
                let body = format!("fleet-autoswitch: limit dialog {seat} is stuck: {why}. Nothing more is sent to its conversation \
generation ({}); answer its dialog by hand and tell it to continue.", binding.generation);
                let key = format!("autoswitch/dialog-stuck/{seat}/{}", fleetd_infra::crypto::sha256_hex(binding.generation.as_bytes()).get(..16).unwrap_or_default());
                let told = self.page_lead(Some(&seat), &body, &key);
                lines.push(format!("limit dialog {seat}: STUCK, {why}; nothing more is sent to this generation; {told}"));
            };
            let present = |why: &str| {
                let body = format!("fleet-autoswitch: limit dialog {seat} was not answered: a person is at its pane ({why}). Nothing was \
typed; a later pass answers it once the pane is left alone, or answer it by hand.");
                let key = format!("autoswitch/dialog-present/{seat}/{}", fleetd_infra::crypto::sha256_hex(binding.generation.as_bytes()).get(..16).unwrap_or_default());
                self.page_lead(Some(&seat), &body, &key)
            };
            let went_on = || target.as_ref().is_some_and(|home| self.went_on(home, &binding.session));
            if dialog == "none" && debt.is_some() && !self.dry && went_on() {
                pending.remove(&seat);
                lines.push(format!("limit dialog {seat}: read clear, and its transcript shows it went on; typed nothing"));
                continue;
            }
            let proof = if dialog == "none" {
                if self.dry {
                    if debt.is_none() { lines.push(format!("limit dialog {seat}: stopped at a limit refusal with no dialog; WOULD type: {}", resume().0)); }
                    continue;
                }
                if debt.is_some() { "read clear after an earlier pass's Enter" } else { NO_DIALOG }
            } else {
                if debt.is_some() {
                    lines.push(format!("limit dialog {seat}: waiting for the same dialog to clear after Enter; did not press it again"));
                    continue;
                }
                if self.dry {
                    lines.push(format!("limit dialog {seat}: WOULD press Enter on option 1 and type: {}", resume().0));
                    continue;
                }
                if answered {
                    stick("second-dialog", "a second limit dialog in a conversation generation already answered".into(), &mut lines, &mut pending);
                    complete = false;
                    continue;
                }
                if let Some(why) = hold() {
                    lines.push(format!("limit dialog {seat}: {why}; pressed nothing"));
                    complete = false;
                    continue;
                }
                let sent = match self.seams.enter(&seat, &binding, &refusal, &on_stop) {
                    Ok(sent) => {
                        self.invalidate_pass_reads();
                        sent
                    }
                    Err(e) if e.contains(DIALOG_SPENT) => {
                        stick("second-dialog", format!("its Enter was already spent on this generation ({e})"), &mut lines, &mut pending);
                        complete = false;
                        continue;
                    }
                    Err(e) if e.contains(DIALOG_PRESENT) => {
                        let told = present(&e);
                        lines.push(format!("limit dialog {seat}: Enter on option 1 was not sent: a person is at the pane ({e}); {told}"));
                        complete = false;
                        continue;
                    }
                    Err(e) => {
                        lines.push(format!("limit dialog {seat}: Enter on option 1 was not sent ({e})"));
                        complete = false;
                        continue;
                    }
                };
                pending.insert(seat.clone(), bound.clone());
                if !sent.confirmed {
                    lines.push(format!("limit dialog {seat}: Enter on option 1 UNKNOWN ({})", sent.window));
                    stick("unconfirmed", format!("the host did not confirm the Enter ({})", sent.why.as_deref().unwrap_or("no reason given")), &mut lines, &mut pending);
                    continue;
                }
                lines.push(format!("limit dialog {seat}: Enter on option 1 sent ({})", sent.window));
                std::thread::sleep(settle);
                if !matches!(self.seams.pane(&seat), Ok(Some(pane)) if pane.binding.as_ref() == Some(&binding) && cleared(&pane.screen)) {
                    stick("reread-failed", "Enter on option 1 sent, but no read proved the same dialog clear; typed nothing, the move stays unrecorded".into(), &mut lines, &mut pending);
                    continue;
                }
                "option 1 taken"
            };
            // A hold can arrive during settle or between passes. Only the line is still owed.
            if let Some(why) = hold() {
                lines.push(format!("limit dialog {seat}: {proof}; {why}; typed nothing"));
                continue;
            }
            let (line, named) = resume();
            // With no dialog to prove the turn ended, the transcript does, read again at the fence's last look: a message that
            // came since the first look started a turn of its own, and nothing is typed into that. Nor after a dialog.
            let standing = |screen: &str| cleared(screen) && if proof == NO_DIALOG {
                target.as_ref().and_then(|home| self.walled_at(home, &binding.session)).is_some_and(|(id, _)| id == refusal)
            } else {
                !went_on()
            };
            let sent = match self.seams.type_line(&seat, &binding, &refusal, &line, &standing) {
                Ok(sent) => {
                    self.invalidate_pass_reads();
                    sent
                }
                Err(e) if e.contains(DIALOG_SPENT) => {
                    stick("second-dialog", format!("{proof}; its line was already spent on this generation ({e})"), &mut lines, &mut pending);
                    continue;
                }
                Err(e) if e.contains(DIALOG_PRESENT) => {
                    let told = present(&e);
                    lines.push(format!("limit dialog {seat}: {proof}; the line was not typed: a person is at the pane ({e}); {told}"));
                    continue;
                }
                Err(e) => {
                    lines.push(format!("limit dialog {seat}: {proof}; the line was not typed ({e})"));
                    continue;
                }
            };
            if !sent.confirmed {
                lines.push(format!("limit dialog {seat}: {proof}; the line UNKNOWN ({})", sent.window));
                stick("unconfirmed", format!("the host did not confirm the line ({})", sent.why.as_deref().unwrap_or("no reason given")), &mut lines, &mut pending);
                continue;
            }
            lines.push(format!("limit dialog {seat}: {proof}; the line sent ({})", sent.window));
            std::thread::sleep(settle);
            let after = self.seams.pane(&seat).ok().flatten().filter(|p| p.binding.as_ref() == Some(&binding));
            // The line is this conversation's first message on the new account: the account question it raises is the line
            // delivered, and the question holds the switch until it is answered.
            let asks = after.as_ref().is_some_and(|p| self.asks_account(&p.screen));
            if !asks && after.is_none_or(|p| fleetd_seats::host::holds_line(&p.screen, &line) != Some(false)) {
                stick("reread-failed", "the line was sent, but no read proved it left the input box".into(), &mut lines, &mut pending);
                continue;
            }
            pending.remove(&seat);
            let mut told = bound;
            told["at"] = json!(self.now);
            done.insert(seat.clone(), told);
            // The line named them: no row says it again.
            if let Err(e) = helpers::record(&self.root, &self.s, &seat, &named, Some(self.now), self.now) {
                lines.push(format!("helpers {seat}: named in its line, but that did not record ({e})"));
            }
            lines.push(format!("limit dialog {seat}: {proof}; told to continue and resume its subagents"));
            if asks {
                lines.push(format!("account question {seat}: raised by that line; the next pass reads it"));
                complete = false;
            }
        }
        if moved.is_some_and(|m| self.now - m < ACCOUNT_QUESTION_FOLLOW_S) && !(quiet.is_empty() && idle.is_empty()) {
            let names = |seats: &[String]| if seats.is_empty() { "none".to_owned() } else { seats.join(", ") };
            lines.push(format!("account question: read and not shown by {}; not running, so not read: {}", names(&quiet), names(&idle)));
        }
        if !gone.is_empty() {
            lines.push(format!("limit dialogs: {} seat(s) not running, archived or with a dropped pane, hold nothing ({})", gone.len(), gone.join(", ")));
        }
        // No record names it, under any name, and a whole census shows no process under that name or the debt's session.
        let unheld = |seat: &str, owed: Option<&Value>| census_gap.is_none() && !procs.iter().any(|p| {
            p.seat.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(seat))
                || owed.and_then(|o| o["session"].as_str()).is_some_and(|s| !s.is_empty() && p.session.as_deref() == Some(s))
        });
        let (mut orphans, mut kept) = (Vec::<String>::new(), Vec::<String>::new());
        for seat in pending.keys().chain(stuck.keys()).filter(|s| !named.contains(&s.to_lowercase())).cloned().collect::<BTreeSet<_>>() {
            if unheld(&seat, pending.get(&seat)) {
                orphans.push(seat);
            } else if pending.contains_key(&seat) {
                kept.push(seat);
            }
        }
        if !orphans.is_empty() {
            for seat in &orphans {
                pending.remove(seat);
                stuck.remove(seat);
            }
            lines.push(format!("limit dialogs: {} debt(s) whose seat no record names, under any name, and no process runs as, hold nothing and end ({})",
                orphans.len(), orphans.join(", ")));
        }
        // A held debt is said once per change of (debt, reason), and again only when either changes or the debt ends and comes
        // back: a pass runs every few seconds, and a line per pass floods the log its reader reads. The last said pair per seat
        // is kept in the pass's own state (`dialog_held_said`); a seat no longer held leaves it.
        if !look {
            let kept_why = if census_gap.is_some() { "the census is incomplete" } else { "a process still runs under that name or session" };
            let held = kept.iter().map(|seat| (seat, format!("no record names it, under any name, but {kept_why}")))
                .chain(unread.iter().map(|(seat, why)| (seat, format!("this pass reads nothing of it ({why})"))))
                .filter(|(seat, _)| pending.contains_key(*seat));
            let was = self.get(HELD_SAID).as_object().cloned().unwrap_or_default();
            let mut said = Map::new();
            for (seat, why) in held {
                let owed = &pending[seat];
                let key = format!("{owed}|{why}");
                if was.get(seat).and_then(Value::as_str) != Some(key.as_str()) {
                    lines.push(format!("limit dialog {seat}: owes the dialog of conversation generation {} (pane {}), and {why}; \
that debt holds the switch unrecorded (said once until it or its reason changes)", owed["generation"].as_str().unwrap_or("?"), owed["pane"].as_str().unwrap_or("?")));
                }
                said.insert(seat.clone(), Value::String(key));
            }
            if said != was {
                self.set(HELD_SAID, Value::Object(said));
            }
        }
        if !unbound.is_empty() && !look {
            let why = if auto { "no pane read is bound on this front" } else { "autoswitch.dialog_auto_send is off" };
            lines.push(format!("limit dialogs UNKNOWN for {} seat(s) on the fleet home ({}): {why}, so none was read or answered; \
a seat showing the limit dialog needs Enter on option 1 by hand", unbound.len(), unbound.join(", ")));
        }
        complete &= pending.is_empty();
        self.set("dialog_pending", Value::Object(pending));
        self.set("dialog_stuck", Value::Object(stuck));
        self.set("dialog_done", Value::Object(done));
        self.set("account_question", Value::Object(asked));
        (lines, complete)
    }

    /// The limit dialog with its cursor below option 1: one Up at a time, each on a page read to show that very row, until
    /// option 1 is proven selected. Option 3 spends credits, so no Enter ever goes from here. -> the dialog state read last.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn cursor_to_stop(&self, seat: &str, binding: &DialogBinding, refusal: &str, screen: &str, last_rows: usize, settle: std::time::Duration,
                      lines: &mut Vec<String>) -> &'static str {
        let mut at = rule::dialog_cursor(screen, last_rows);
        while let Some(row) = at.filter(|row| *row > 1) {
            let sent = self.seams.account_key(seat, binding, DialogKey::Up, &format!("limit/{refusal}/up/{row}"), &|s| rule::dialog_cursor(s, last_rows) == Some(row));
            match sent {
                Ok(sent) => lines.push(format!("limit dialog {seat}: Up from option {row} {} ({})", if sent.confirmed { "sent" } else { "UNKNOWN" }, sent.window)),
                Err(e) => {
                    lines.push(format!("limit dialog {seat}: Up from option {row} was not sent ({e})"));
                    return "elsewhere";
                }
            }
            std::thread::sleep(settle);
            let read = self.seams.pane(seat).ok().flatten().filter(|p| p.binding.as_ref() == Some(binding));
            at = read.as_ref().and_then(|p| rule::dialog_cursor(&p.screen, last_rows)).filter(|now| *now == row - 1);
        }
        if at == Some(1) { "on-stop" } else { "elsewhere" }
    }
}
