use super::*;
use fleetd_infra::guardmodes::{GuardModes, TurnedDown};

impl ProductionRuleHost {
    pub(super) fn refused_call(
        &self,
        call: &Call,
        call_id: &str,
        rung: &str,
        verdict: Verdict,
        after: Vec<ValidatedEffect>,
        turned: Vec<TurnedDown>,
    ) -> EvaluatedCall {
        EvaluatedCall {
            judgment: Judgment { verdict, notes: Vec::new() },
            call_id: call_id.to_string(),
            effects_committed: 0,
            after,
            rung_timings: vec![RungTiming { id: rung.to_string(), wall_ms: 0.0, read_bytes: 0 }],
            friction: crate::settle::friction::Tally {
                seat: self.friction_seat(call),
                turned,
                ..crate::settle::friction::Tally::refused(rung, &self.config.effective_bypass_prefix())
            },
            deferred: Vec::new(),
            hint: None,
            staged_notes: Vec::new(),
            stop_halt: None,
        }
    }

    pub(super) fn evaluate_call_inner(
        &self,
        call: &Call,
        call_id: &str,
        mode: SelectionMode,
        deadline: Option<Instant>,
    ) -> Result<Result<EvaluatedCall, Late>, EvaluationError> {
        if deadline.is_some_and(|d| self.deadline_now() >= d) {
            return Ok(Err(Late::at("before chain evaluation")));
        }

        let event = call.event();
        // The spawn door's lane reservation this call took, if any: carried to the answer's settlement so the
        // subagent's own record, not a TTL, frees it (crate::spawnreserve, step 1 below).
        let mut lane_reservation: Option<ValidatedEffect> = None;
        let mut row_note: Option<String> = None;
        // What the owner made of each guard, read once a call; the refusals it took out of this one are in `turned`.
        let live_pass = self.live_settings();
        let mut modes = GuardModes::of_value(live_pass.get(fleetd_infra::guardmodes::KEY));
        let mut owner_pass = crate::owner_turn_pass::TurnPass::new(call, call.peer_environ().unwrap_or(&self.config.environ), &self.config.global_dir, &live_pass);
        // A turn somebody from outside called for (crate::outside_turn): what the owner eased is eased for his Fleet alone.
        let mut outside = self.outside_marks(call, &live_pass);
        if let Some((_, marks, _)) = &mut outside {
            let marked = |marks: &crate::outside_turn::Marks| !matches!(marks, Ok(rows) if rows.is_empty());
            // His pass is for his own words: a member's row beside them shuts it too.
            if marked(marks) { owner_pass.shut(); }
            // A member of the project is no guest in its own Fleet: nothing else is narrower for him.
            if let Ok(rows) = marks { rows.retain(|mark| !mark.member); }
            if marked(marks) { modes = modes.only(crate::outside_turn::RULE); }
        }
        let turned = std::cell::RefCell::new(Vec::new());
        let stands = |rung: &str, reason: String| modes.stands(rung, reason, &mut turned.borrow_mut());
        // The seat the caller's key proves (crate::Bound, set once by the duty), by name.
        let proved = call.bound().map(|b| b.seat.as_str());
        let scalars = Scalars::of_call(call);
        let normalized_tool = call.payload().get("tool_name").and_then(Value::as_str).filter(|s| !s.is_empty());

        if let Some(tool) = normalized_tool.filter(|t| SPAWN_TOOLS.contains(t)) {
            let sync_done = event == Event::PostToolUse
                && (tool == DEVIN_SPAWN || !is_async_spawn(call.payload()));
            if event == Event::PostToolUseFailure || sync_done {
                if let Some(id) = call.payload().get("tool_use_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    let _ = crate::spawnreserve::release(&self.config.state_root, id);
                }
            }
        }
        // Release an in-flight spawn reservation immediately if evaluation returns early (Err/Late) or ends in a
        // refusal, so a refused spawn never leaves a stale row/lane lock behind even if settled() is not called.
        struct DropTake<'a> {
            root: &'a Path,
            id: Option<String>,
        }
        impl Drop for DropTake<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.id.take() {
                    let _ = crate::spawnreserve::release(self.root, &id);
                }
            }
        }
        let mut drop_take = DropTake { root: &self.config.state_root, id: None };

        if event == Event::PreToolUse {
            let guest = outside.as_ref().and_then(|(seat, marks, kinds)| self.outside_refusal(call, &live_pass, seat, marks, kinds)).and_then(|r| Some((crate::outside_turn::RULE, stands(crate::outside_turn::RULE, r)?)));
            let max_chars = self.config.effective_max_command_chars();
            let max_chars_refusal = check_max_command_chars(&scalars, max_chars).and_then(|r| stands("max-command-chars", r)).and_then(|r| {
                (!owner_pass.passes("max-command-chars", None)).then_some(("max-command-chars", r))
            });
            let gate = guest.or(max_chars_refusal).or_else(|| {
                crate::holds::nested(&self.config.settings, call.payload()).and_then(|r| Some(("nested-spawn", stands("nested-spawn", r)?)))
            }).or_else(|| {
                let tool = call.payload().get("tool_name").and_then(Value::as_str).filter(|t| fleetd_seats::helperdoor::SPAWNS.contains(t))?;
                let seat = self.judged_seat(call)?;
                let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                let knobs = fleetd_seats::helperdoor::Knobs::of(&|key| self.config.settings.get(key).and_then(Value::as_f64));
                fleetd_seats::helperdoor::refusal(&self.config.front_state_root().join("seats"), &seat, tool, now, knobs)
                    // Nor while a whole-fleet drain's soft phase stands, or the drain runs.
                    .or_else(|| fleetd_seats::fleetdrain::refusal(&self.config.global_dir, &seat, tool, now))
                    .and_then(|r| Some(("restart-door", stands("restart-door", r)?)))
            }).or_else(|| crate::adapters::unread_write(call.payload()).and_then(|r| Some(("unread-write", stands("unread-write", r)?))));
            if let Some((rung, refusal)) = gate {
                return Ok(Ok(self.refused_call(call, call_id, rung, Verdict::Refuse { reason: refusal }, Vec::new(), turned.into_inner())));
            }
            let spawns = call.payload().get("tool_name").and_then(Value::as_str).is_some_and(crate::plancases::is_spawn_tool);
            if let Some(seat) = spawns.then(|| self.judged_seat(call)).flatten() {
                let bindings = self.resolve_plan_bindings(&seat, call.payload().get("cwd").and_then(Value::as_str));
                if let Some(refusal) = crate::plancases::refusal(call.payload(), &bindings).and_then(|r| stands(PLAN_CASES, r)) {
                    return Ok(Ok(self.refused_call(call, call_id, PLAN_CASES, Verdict::Refuse { reason: refusal }, Vec::new(), turned.into_inner())));
                }
            }
            let (spawn_rows, row_refusal, beside) = self.check_spawn_row_guard(call, proved);
            row_note = beside;
            if let Some(refusal) = row_refusal.and_then(|r| stands(ROW_GUARD, r)) {
                return Ok(Ok(self.refused_call(call, call_id, ROW_GUARD, Verdict::Refuse { reason: refusal }, Vec::new(), turned.into_inner())));
            }
            let (reservation, refusal) = self.reserve_spawn_lane(call, proved, &spawn_rows);
            if let Some(refusal) = refusal.and_then(|r| stands(SPAWN_GUARD, r)) {
                // A refused launch's take is dropped too (settle::answered releases on either outcome).
                return Ok(Ok(self.refused_call(call, call_id, SPAWN_GUARD, Verdict::Refuse { reason: refusal }, reservation.into_iter().collect(), turned.into_inner())));
            }
            lane_reservation = reservation;
            drop_take.id = lane_reservation
                .as_ref()
                .and_then(|e| e.args.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
        }

        if event == Event::UserPromptSubmit {
            let environ = call.peer_environ().unwrap_or(&self.config.environ);
            let payload = call.payload();
            let session = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
            let chat_dir = self.config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()).unwrap_or_default();
            let seat = crate::facts::seat::seat_of(scalars.seat.as_deref(), environ, session, &self.config.state_root, &chat_dir, &self.config.global_dir, self.config.front_state_root());
            let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            if let Some(reason) = crate::prompt_hold::refusal(&self.config.global_dir, seat.as_deref(), payload, now).and_then(|r| stands("prompt-hold", r)) {
                return Ok(Ok(self.refused_call(call, call_id, "prompt-hold", Verdict::Refuse { reason }, Vec::new(), turned.into_inner())));
            }
        }

        let mut fence_note: Option<String> = None;
        if event == Event::UserPromptSubmit {
            let (note, block) = self.check_identity_fence(call);
            if let Some(reason) = block.and_then(|r| stands("identity-fence", r)) {
                return Ok(Ok(self.refused_call(call, call_id, "identity-fence", Verdict::Refuse { reason }, Vec::new(), turned.into_inner())));
            }
            fence_note = note;
        }

        if event == Event::UserPromptSubmit { self.outside_turn_begins(call); }

        // 1.7. The harmless pre-judge rewrite (a supported `git grep | wc -l` -> `pa grep | wc -l`):
        //      rewritten BEFORE the hosted batch so every rung still judges the rewritten command (zero relaxation).
        let pa_hints = self.config.effective_pa_hints();
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let may_change = crate::adapters::may_change_input(call.adapter(), environ, call.payload());
        let pre_rewrite = if event == Event::PreToolUse
            && may_change
            && normalized_tool == Some("Bash")
            && self.config.rungs.iter().any(|r| pa_hints.rules.contains(r))
        {
            pa_hints.git_grep_wc_rewrite(call.payload(), environ.get("PATH").map(String::as_str))
        } else {
            None
        };
        let rewritten_call = pre_rewrite.map(|command| call.with_command(command));
        let eval_base = rewritten_call.as_ref().unwrap_or(call);

        // 2. Run the hosted batch ONCE through `BoundHostedHost::run_for_settlement_answering`.
        // 2. With the chat-delivery deferral the chat duty's boundary pass answers as it arrives: its beat, the entry it
        //    publishes and its cursor moves are After effects, settled with the answer and never for a call left unanswered.
        let payload = eval_base.payload();
        let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let no_post = event == Event::PreToolUse && crate::adapters::sends_no_post_tool_use(call.adapter());
        let agy_async = event == Event::PreToolUse && call.adapter() == Some("agy")
            && normalized_tool == Some("Bash")
            && payload.get("tool_input").and_then(|args| args.get("WaitMsBeforeAsync")).is_some_and(Value::is_number)
            && text("conversationId").is_some_and(|id| Some(id) == text("session_id"))
            // The census marks an agy child on the Call, not in PreToolUse's payload (duty/policy.rs).
            && call.helper().is_none()
            && !["agentId", "isSidechain"].iter().any(|k| payload.get(*k).is_some_and(crate::facts::truthy));
        let seam = self.config.chat.as_ref().filter(|_| no_post || agy_async || matches!(event, Event::PostToolUse | Event::PostToolUseFailure));
        let seat = seam.and_then(|seam| {
            crate::facts::seat::seat_of(scalars.seat.as_deref(), environ, text("session_id"), &self.config.state_root, seam.0.chat_dir(), &self.config.global_dir, self.config.front_state_root())
        });
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let rest = seat.as_deref().map_or(Ok(None), |s| crate::facts::seat::rest_sig_at(&self.config.global_dir, self.config.front_state_root(), s));
        let held = if rest.as_ref().ok().and_then(|o| o.as_ref()).is_some() {
            seat.as_deref().is_some_and(|s| crate::facts::seat::rest_held(&self.config.global_dir, s, now))
        } else {
            false
        };
        let helper_agent = environ
            .get(fleetd_chat::delivery::HELPER_AGENT_ENV)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let helper_to = helper_agent.or_else(|| {
            payload.get("agent_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        });
        let owner_opened = seam.is_some()
            && crate::owner_turn_pass::owner_opened_turn_record_id(payload, environ, &self.config.global_dir, &live_pass).is_some();
        let boundary = crate::chatdelivery::Boundary {
            seat: seat.as_deref(),
            harness: text("session_id"),
            session: environ.get("FLEET_CHAT_SESSION").map(String::as_str).filter(|s| !s.is_empty()).or(text("session_id")),
            cwd: text("cwd"),
            // A headless helper of such a program is marked by its environment alone.
            sidechain: payload.get("agent_id").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) || (no_post && helper_agent.is_some()),
            key_file: environ.get("FLEETD_KEY_FILE").map(String::as_str).filter(|s| !s.is_empty()),
            rest,
            tool_use_id: text("tool_use_id"),
            held,
            global_dir: &self.config.global_dir,
            now,
            payload: Some(&**payload),
            helper_agent,
            helper_to,
            tasks: self.config.tasks.get(),
            owner_opened,
        };
        // The host calls this for every answer, even one it then rejects. Capture the first explicit stop
        // before any Stop-specific downgrade; a batch failure or a late commit is not itself a worker stop.
        let mut late = None;
        let policy = self.config.deferral_policy();
        let mut turned = turned.into_inner();
        let life_now = UtcTimestamp::now().unwrap_or_else(|| UtcTimestamp::from_unix_parts(0, 0).expect("epoch"));
        let mut native = |row: &mut crate::host::RuleAnswer| {
            if let Some(desc) = self.hosted.as_ref().and_then(|h| h.descriptor(&row.id)) {
                // The owner's word on a guard goes before the trial its rule file set it.
                if desc.ends.is_some() && !crate::turned::named(&modes, row) {
                    crate::guard_life::apply(&self.config.state_root, desc, row, life_now);
                }
            }
            if let Some(seam) = seam {
                crate::chatdelivery::answer(seam, &boundary, row);
            }
            if let RuleVerdict::CannotDecide { fault: Fault::Wall, why } = &row.verdict {
                if why.starts_with(crate::apart::LATE) {
                    late.get_or_insert_with(|| Late { stopped: Some(format!("{}: {why}", row.id)) });
                }
            }
            if let RuleVerdict::CannotDecide { fault, why } = &row.verdict {
                let command = payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or("");
                if *fault != Fault::Rule
                    && !why.starts_with(crate::apart::LATE)
                    && row.id == crate::deferral::PUBLIC_PUSH
                    && policy.refuses_undecided(&row.id, event, normalized_tool)
                    && self.hosted.as_ref().is_some_and(|h| {
                        crate::deferral::push_may_leave(h.call_facts(call).as_mut(), command, &self.config.settings)
                    })
                {
                    row.verdict = RuleVerdict::Refuse { reason: crate::deferral::unjudged_push(*fault), name: None, cell: None };
                    row.effects.clear();
                }
            }
            // A rule whose answer is a note at most (`judge.advisory_rungs`) that ran out of a budget (its CPU wall, steps,
            // memory or stack) leaves the call to the others and says so, as its deferral does (crate::deferral): the call
            // never fails unavailable for it. Stop's state-claim keeps its own words (gap-state-claim-check.json).
            if let RuleVerdict::CannotDecide { fault: fault @ (Fault::Wall | Fault::Steps | Fault::Memory | Fault::Stack), why } = &row.verdict {
                let text = if event == Event::Stop && row.id == STATE_CLAIM && *fault == Fault::Wall {
                    Some("[fleet state-claim] could not check every claim: not read in time.".to_owned())
                } else if policy.advisory.iter().any(|rung| rung == &row.id) {
                    Some(format!("[fleet {}] did not answer this call ({}: {why}); the call goes on without it.", row.id, fault.name()))
                } else {
                    None
                };
                if let Some(text) = text {
                    row.verdict = RuleVerdict::Note { text };
                    row.effects.clear();
                }
            }
            // Last, over the answer as it would be composed: the chain then goes on, to what this rule has behind a refusal
            // he turned down and to the rules behind this one.
            crate::turned::answer(&modes, row, event, normalized_tool, &policy, &mut turned).or_else(|| owner_pass.answer(row))
        };
        let timed = deadline.map(|d| eval_base.clone().with_deadline(Some(d)));
        let down = modes.ids();
        let timed = if down.is_empty() { timed } else { Some(timed.unwrap_or_else(|| eval_base.clone()).with_turned_down(down)) };
        let timed_call = timed.as_ref().unwrap_or(eval_base);
        // The call's one fact host, built on the chain's first run and read by its settle packs too.
        let mut facts = None;
        let (answers, mut rung_timings) = match self.run_hosted_batch(timed_call, normalized_tool, mode, &mut native, &mut facts) {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(stop) = late {
                    return Ok(Err(stop));
                }
                if deadline.is_some_and(|d| self.deadline_now() >= d) {
                    return Ok(Err(Late::at("by the time the hosted batch returned an error")));
                }
                return Err(err);
            }
        };
        let mut owner_passes = owner_pass.passes;
        let mut answers = answers;
        if event == Event::UserPromptSubmit {
            unsaid_on_background(call, &mut answers, !self.is_stamped_machine(call));
        }
        // A seat with an `inject.seat_keeps` word hears no rung's note of a kind the word leaves out.
        let live = self.live_settings();
        if let Some(words) = live.get(fleetd_infra::seatkeeps::KEY).filter(|w| w.as_array().is_some_and(|w| !w.is_empty())) {
            if let Some(kept) = fleetd_infra::seatkeeps::of_value(Some(words), self.call_seat(call).as_deref()) {
                unsaid_for_seat(&kept, &mut answers);
            }
        }
        if matches!(event, Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure) {
            self.filter_angle_wait(event, call, &live, &mut answers);
        }

        // 2.5. Check deadline BEFORE committing any `Phase::Claim` effects.
        if deadline.is_some_and(|d| self.deadline_now() >= d) {
            return Ok(Err(late.unwrap_or_else(|| Late::before_commit(&answers))));
        }

        // 3. Validate the effects; commit the claims before publishing the judgment and stage the after-work with it.
        let (effects_committed, mut after) = if !answers.is_empty() {
            self.commit_effects(call_id, eval_base, &answers)?
        } else {
            (0, Vec::new())
        };

        // What the fact readers staged for after the answer (a carried power-compact fold's consumption) rides with it.
        after.extend(eval_base.take_staged());
        // The spawn's lane reservation is released once this answer has left, whatever the batch said: it is the
        // run's own take, not a rule's effect (crate::spawnreserve).
        after.extend(lane_reservation);

        // 4. Compose the hosted answers into a whole-hook Judgment via the single composer.
        let compose_opts = ComposeOptions {
            summary_chars: self.config.effective_summary_chars(),
            refusal_max_chars: self.config.effective_refusal_max_chars(),
            capacity_rungs: self.config.effective_capacity_rungs(),
            bypass_prefix: self.config.effective_bypass_prefix(),
            deferral: self.config.deferral_policy(),
            prior_art_sweep: self.config.effective_prior_art_sweep(),
            brief_lines_hold: self.config.brief_lines_hold(),
            pa: pa_hints,
            may_change_input: may_change,
        };
        let (mut judgment, composer_rewrite) = compose_answers(eval_base, &answers, &compose_opts)?;
        let over_cap_now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        for answer in &answers {
            if let RuleVerdict::CannotDecide { fault: Fault::FactUnresolved, why } = &answer.verdict {
                if let Some((fact_name, bytes, cap)) = crate::facts::parse_exceeds_cap(why) {
                    crate::facts::notify_guard_over_cap(
                        &self.config.global_dir,
                        self.config.front_state_root(),
                        &self.call_chat_dir(environ),
                        &live,
                        over_cap_now,
                        &answer.id,
                        &fact_name,
                        bytes,
                        cap,
                        false,
                    );
                }
            }
        }
        let mut pre_rewrite_rung: Option<&'static str> = None;
        if rewritten_call.is_some() {
            if let Verdict::Allow { ref mut updated_input } = judgment.verdict {
                if updated_input.is_none() {
                    *updated_input = eval_base.payload().get("tool_input").and_then(Value::as_object).cloned();
                }
                pre_rewrite_rung = Some(crate::pa_hint::GREP_REWRITE_RUNG);
            }
        }
        if let Some(note) = row_note.filter(|_| matches!(judgment.verdict, Verdict::Allow { .. })) {
            judgment.notes.push(note);
        }
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            judgment.notes.extend(owner_passes.iter().map(|p| crate::owner_turn_pass::pass_note(&p.rule, &p.guard_kind, &p.owner_record_id)));
        } else {
            owner_passes.clear();
        }
        let tool_name = eval_base.payload().get("tool_name").and_then(Value::as_str);
        judgment.notes.extend(turned.iter().filter_map(|t| t.said.clone()));
        let deferred = crate::deferral::deferrals(&answers, event, tool_name, &compose_opts.deferral);
        // A class-brief answer the composer said as a note refused nothing, so the ledger counts no refusal for it.
        let held = |a: &&RuleAnswer| compose_opts.brief_lines_hold || a.id != crate::hosted::CLASS_BRIEF || !matches!(a.verdict, RuleVerdict::Missing { .. });
        let counted: Vec<RuleAnswer> = answers.iter().filter(held).cloned().collect();
        let mut friction = crate::settle::friction::Tally::of(
            &counted,
            normalized_tool,
            &compose_opts.capacity_rungs,
            &compose_opts.bypass_prefix,
        );
        friction.turned = turned;
        friction.owner_passes = owner_passes;
        // The composer's own rewrite (a heavy `git grep` run as the configured assistant grep, crate::pa_hint) is one more counted row.
        friction.rewrites.extend(composer_rewrite.map(str::to_owned));
        if let Some(rung) = pre_rewrite_rung {
            if !friction.rewrites.iter().any(|r| r == rung) {
                friction.rewrites.push(rung.to_owned());
            }
        }
        if !may_change {
            friction.rewrites.clear();
        }
        // A skipped deferral is a step of its own in the table; a refusing one is the refusal the ledger counts when no
        // rule refused before it.
        for d in &deferred {
            if !d.refuses {
                rung_timings.push(RungTiming { id: format!("(advisory-skip)/{}/{}", d.rule, d.cause), wall_ms: 0.0, read_bytes: 0 });
            }
        }
        // A listed collective protection that could not decide (`hooks.refuse_on_cannot_decide`) refused the call: it is
        // the refusing rung when no rule refused before it, and never also a rung the call went through unsettled.
        let undecided = crate::deferral::undecided(&answers, event, tool_name, &compose_opts.deferral);
        if matches!(judgment.verdict, Verdict::Refuse { .. }) {
            if friction.rung.is_none() {
                friction.rung = deferred.iter().find(|d| d.refuses).map(|d| d.rule.clone()).or_else(|| undecided.first().cloned());
            }
            friction.through.retain(|r| !undecided.contains(r));
            friction.through_facts.retain(|r, _| !undecided.contains(r));
        }
        if crate::adapters::unknown_tool(call.payload()).is_some() {
            friction.through.push("unknown-tool".to_string());
        }
        if friction.writes() || after.iter().any(|e| crate::settle::friction::owns(e) || crate::settle::intent::owns(e)) {
            friction.seat = self.friction_seat(call);
        }
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            self.commit_fable_reasoned_pass(call, &mut judgment, &mut after, &modes, &mut friction, deadline);
        }
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            for effect in after.iter().filter(|e| e.op == "hubcost_trap") {
                crate::effects::sinks::write_hubcost_trap(effect, self.config.effects_config.script_mode)
                    .map_err(|e| EvaluationError::Uncertain(format!("hubcost_trap failed: {e}")))?;
            }
        }

        // 4.5. A Stop that lets the turn end runs its settle packs (said-done), explicitly, never as a rung: their effects
        //      ride this answer's settlement and are written only once it has left (crate::settle::after).
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            after.extend(self.settle_packs(timed_call, &mut facts));
        } else { after.retain(|e| e.op != "consume_note"); }

        // 5. Event-specific enrichment across all 12 canonical events.
        let mut staged_notes: Vec<String> = Vec::new();
        let mut stop_halt: Option<String> = None;
        match event {
            Event::UserPromptSubmit => {
                crate::editcheck::sweep_with(&self.config.global_dir, self.config.front_state_root(), &self.live_settings(), environ, call.payload(), false, self.config.edit_check);
                let prompt = call.payload().get("prompt").and_then(Value::as_str).unwrap_or("");
                let bg_held = crate::settle::prompt::bg_result(prompt)
                    && matches!(judgment.verdict, Verdict::Allow { .. })
                    && !after.iter().any(|e| e.op == "consume_note");
                if let Some(note) = fence_note.filter(|_| !crate::settle::prompt::bg_result(prompt)) {
                    judgment.notes.insert(0, note);
                }
                // AGY post-CHECKPOINT power-compaction owner-words carry (routed agy:PreInvocation -> UserPromptSubmit):
                // runs BEFORE prompt enrichment with beside=0 so owner words always win the full inline_max_bytes cap
                // untouched, and pinned rules yield behind them when the remaining room cannot hold them whole.
                let agy_carry = if matches!(judgment.verdict, Verdict::Allow { .. }) {
                    let agy_conv = call
                        .payload()
                        .get("conversationId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let sidechain = ["agent_id", "agentId", "isSidechain"]
                        .iter()
                        .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy));
                    if agy_conv.is_some()
                        && !call
                            .bound()
                            .and_then(|b| b.session.as_deref())
                            .is_some_and(|s| Some(s) != agy_conv)
                        && !sidechain
                        && !self.is_stamped_machine(call)
                    {
                        let seat = self.call_seat(call);
                        let live = self.live_settings();
                        let knobs = crate::powercompact::Knobs::new(&self.config.global_dir, &live)
                            .with_state_root(self.config.front_state_root());
                        if knobs.enabled(environ, seat.as_deref()) {
                            let checkpoint = crate::adapters::agy_transcript_checkpoint(call.payload());
                            let inline_max = knobs.inline_max_bytes(seat.as_deref());
                            crate::powercompact::agy_checkpoint_carry(
                                &self.config.global_dir,
                                Some(self.config.front_state_root()),
                                &live,
                                environ,
                                call.payload(),
                                seat.as_deref(),
                                checkpoint,
                                0,
                            )
                            .map(|block| (block, inline_max))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                // Devin main-agent post-compaction owner-words carry (Devin fires PreCompact/PostCompact
                // and never SessionStart(compact); delivered once on the first post-compaction prompt or tool call).
                let devin_carry = if matches!(judgment.verdict, Verdict::Allow { .. })
                    && call.adapter() == Some("devin")
                    && !self.is_stamped_machine(call)
                {
                    let devin_sid = call
                        .payload()
                        .get("session_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let bound_mismatch = call
                        .bound()
                        .and_then(|b| b.session.as_deref())
                        .is_some_and(|s| Some(s) != devin_sid);
                    if devin_sid.is_some() && !bound_mismatch {
                        let seat = self.call_seat(call);
                        let live = self.live_settings();
                        let knobs = crate::powercompact::Knobs::new(&self.config.global_dir, &live)
                            .with_state_root(self.config.front_state_root());
                        let inline_max = knobs.inline_max_bytes(seat.as_deref());
                        crate::powercompact::devin_compact_carry(
                            &self.config.global_dir,
                            Some(self.config.front_state_root()),
                            &live,
                            call.payload(),
                            seat.as_deref(),
                            false,
                        )
                        .map(|(block, consume)| (block, consume, inline_max))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let compact_carry_remaining = agy_carry
                    .as_ref()
                    .map(|(c, inline_max)| (c.len(), *inline_max))
                    .or_else(|| devin_carry.as_ref().map(|(c, _, inline_max)| (c.len(), *inline_max)))
                    .and_then(|(len, inline_max)| {
                        (inline_max > 0).then(|| inline_max.saturating_sub(len.saturating_add(2)))
                    });
                // The lanes' sample rides the answer to its settlement, which writes the prompt's ledgers.
                let mut rendered = self.enrich_user_prompt_submit(call, &mut judgment, &mut staged_notes, compact_carry_remaining, deadline)?;
                let rendered_seat = rendered.seat.clone();
                if bg_held {
                    if self.is_stamped_machine(call) {
                        judgment.notes.clear();
                    } else {
                        const BG_DEFAULT: usize = 480;
                        let budget = BG_DEFAULT;
                        let chat_dir = self.call_chat_dir(call.peer_environ().unwrap_or(&self.config.environ));
                        let bg_notice = crate::prompt_lanes::posture_lane_with_canonical(
                            &self.config.global_dir,
                            Some(&chat_dir),
                            usize::MAX,
                        );
                        let bg_notice = self.filter_posture_notice(call, bg_notice, false, &mut rendered);
                        // The line rides in its own room: out of `judgment.notes` before the budget sees them.
                        if let Some(ref notice) = bg_notice {
                            judgment.notes.retain(|n| n != notice);
                        }
                        // The mood ask and the lead-sentence nudge are marked said (`unsaid_on_background`), so the budget does not drop them.
                        let ask: Vec<String> = judgment.notes.iter()
                            .filter(|n| n.starts_with("MOOD: last check-in: ") || n.starts_with("The owner may ask how "))
                            .cloned()
                            .collect();
                        // The ending rides in its own room, said once per change: this budget must not drop what is remembered.
                        if let Some(ending) = &rendered.ending { judgment.notes.retain(|n| n != ending); }
                        let held = crate::prompt_lanes::keep_directives_within(&mut judgment.notes, budget);
                        if held > 0 {
                            rendered.withheld_budget.push(format!("bg_result_budget:{held}"));
                        }
                        judgment.notes.extend(ask);
                        judgment.notes.extend(rendered.ending.clone());
                        // The posture line rides last and whole, ahead of every lane and past every budget.
                        if let Some(notice) = bg_notice {
                            judgment.notes.insert(0, notice);
                        }
                        rendered.posture = judgment
                            .notes
                            .iter()
                            .filter(|n| n.starts_with("[fleet posture] "))
                            .map(String::len)
                            .sum();
                    }
                } else {
                    self.hold_heard_directives(call, prompt, &mut judgment.notes, &mut rendered);
                }
                if let Some(past) = rendered.posture_over_budget {
                    after.extend(crate::hooktext::over_budget_effect(
                        "away",
                        past,
                        crate::hooktext::POSTURE_LINE_LABEL,
                    ));
                }
                after.extend(rendered.effect());
                if matches!(judgment.verdict, Verdict::Allow { .. }) {
                    if let Some((carry, _)) = agy_carry {
                        judgment.notes.insert(0, carry);
                    }
                    if let Some((carry, consume, _)) = devin_carry {
                        judgment.notes.insert(0, carry);
                        after.push(consume);
                    }
                    if let Some(whole) = self.monitor_truncated_owner_wake(call, prompt, rendered_seat.as_deref()) {
                        judgment.notes.insert(0, whole);
                    }
                    // Ahead of every lane and past every budget: his words come first.
                    if let Some((words, moves)) = rendered.his.take() {
                        judgment.notes.insert(0, words);
                        after.extend(ValidatedEffect::from_value(&json!({"op": "chat_delivery_spend", "args": {"moves": moves}})));
                    }
                    if let Some((bundle, moves)) = rendered.room_bundle.take() {
                        judgment.notes.push(bundle);
                        after.extend(ValidatedEffect::from_value(&json!({"op": "chat_delivery_spend", "args": {"moves": moves}})));
                    }
                    {
                        let idle_seat = rendered_seat.clone().or_else(|| self.call_seat(call));
                        let idle_chat = self.call_chat_dir(environ);
                        let idle_settings = self.live_settings();
                        let idle_now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                        if let Some(line) = self.idle_answers.on_prompt(
                            &self.config.global_dir,
                            self.config.front_state_root(),
                            &idle_chat,
                            &idle_settings,
                            call.payload(),
                            idle_seat.as_deref(),
                            prompt,
                            idle_now,
                            self.config.idle_answers_max.unwrap_or(crate::idle_answers::DEFAULT_MAX),
                        ) {
                            judgment.notes.push(line);
                        }
                        if !bg_held
                            && !self.is_stamped_machine(call)
                            && crate::prompt_lanes::classify_prompt_arrival(call.payload(), prompt) == "typed"
                            && !crate::settle::owner_provenance::upkeep_prompt(prompt, &idle_settings)
                            && crate::settle::owner_provenance::hook_prompt(
                                call.payload(),
                                prompt,
                                &self.config.global_dir,
                                &idle_settings,
                            ) != crate::settle::owner_provenance::HookPrompt::Other
                        {
                            if let Some(seat) = idle_seat.as_deref() {
                                let ledger = fleetd_infra::stepins::said_done_path(&self.config.global_dir);
                                if let Ok((bytes, start)) = fleetd_infra::filecache::read_tail(
                                    &ledger,
                                    fleetd_infra::stepins::SAID_DONE_MAX_BYTES,
                                ) {
                                    let folded = fleetd_infra::stepins::fold_owner_promises_tail(
                                        &bytes,
                                        start,
                                        Some(seat),
                                        idle_now,
                                    );
                                    if let Some(note) = folded
                                        .get(seat)
                                        .and_then(|list| fleetd_infra::stepins::format_prompt_promises_note(list))
                                    {
                                        judgment.notes.push(note);
                                    }
                                }
                            }
                        }
                    }
                    if !crate::settle::prompt::bg_result(prompt) {
                        let state_dir = self.config.global_dir.join(".state");
                        let stop = fleetd_bones::health_passes::andon::prompt_line(&state_dir, None).and_then(|_| {
                            let seat = rendered_seat.or_else(|| self.call_seat(call));
                            fleetd_bones::health_passes::andon::prompt_line(&state_dir, seat.as_deref())
                        });
                        if let Some(line) = stop {
                            judgment.notes.insert(0, line);
                        }
                    }
                }
            }
            Event::SubagentStart => {
                let _ = self.enrich_subagent_start(call, &mut judgment)?;
                self.outside_helper(call, true);
                crate::history::History::started(&self.config.global_dir, &self.live_settings(), call.payload(), self.call_seat(call));
            }
            Event::PreCompact | Event::PostCompact => {
                let environ = call.peer_environ().unwrap_or(&self.config.environ);
                let devin_env;
                let pc_environ = if call
                    .harness_words()
                    .get("FLEET_AGENT_HARNESS")
                    .is_some_and(|h| h.trim().eq_ignore_ascii_case("devin"))
                    && !environ.get("FLEET_AGENT_HARNESS").is_some_and(|h| h.trim().eq_ignore_ascii_case("devin"))
                {
                    let mut m = environ.clone();
                    m.insert("FLEET_AGENT_HARNESS".to_string(), "devin".to_string());
                    devin_env = m;
                    &devin_env
                } else {
                    environ
                };
                let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
                let live_settings = self.live_settings();
                if let crate::powercompact::CallerSeat::Seat(seat) =
                    crate::powercompact::caller_seat(call.bound(), session, || self.compact_seat(call, pc_environ))
                {
                    let (hint, mut capture) = crate::powercompact::precompact_in(
                        Some(self.config.front_state_root()),
                        &self.config.global_dir,
                        &live_settings,
                        pc_environ,
                        call.payload(),
                        seat.as_deref(),
                        event == Event::PostCompact,
                    );
                    if let Some(effect) = capture.as_mut() {
                        let (power, folded) = {
                            let cap = effect.args.get("capture").and_then(Value::as_object);
                            (
                                cap.and_then(|c| c.get("power")).and_then(Value::as_bool).unwrap_or(false),
                                cap.and_then(|c| c.get("session")).and_then(Value::as_str).unwrap_or("").to_string(),
                            )
                        };
                        if power {
                            if let Some(root) = self.config.fallback_root.get() {
                                let generation = crate::powercompact::fallback::rules_generation();
                                let laid = fleetd_seats::profiles::laid(&live_settings, Some(self.config.front_state_root()), &self.config.global_dir, seat.as_deref());
                                let no_rules = fleetd_infra::seatkeeps::of_value(live_settings.get(fleetd_infra::seatkeeps::KEY), seat.as_deref())
                                    .is_some_and(|kept| !kept.contains("rules"));
                                let rules = if no_rules { String::new() } else { self.lane.rules_restore(call.payload(), laid.as_ref()).unwrap_or_default() };
                                // A start that gets no answer still prints what the seat measured as its best.
                                let best = self.call_seat(call).map_or_else(String::new, |s| {
                                    crate::powercompact::seat_pages(&self.config.global_dir, Some(self.config.front_state_root()), &live_settings, &s)
                                });
                                let rules = [rules, best].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
                                if let Some(cap) = effect.args.get_mut("capture").and_then(Value::as_object_mut) {
                                    cap.insert("rules".to_string(), json!(rules));
                                    cap.insert("rules_gen".to_string(), json!(generation));
                                }
                                crate::powercompact::fallback::publish_pointer(
                                    &crate::powercompact::fallback::folder(root),
                                    &folded,
                                    &rules,
                                    generation,
                                );
                            }
                        }
                    }
                    judgment.notes.extend(hint);
                    after.extend(capture);
                    if event == Event::PostCompact {
                        self.model_moment(call, environ, seat.clone(), fleetd_seats::duty::model::Moment::Compact);
                    }
                }
                if event == Event::PreCompact {
                    after.extend(crate::sessionstart::precompact_boundary_effect(
                        call,
                        &self.config.environ,
                        &live_settings,
                    ));
                }
            }
            Event::SubagentStop => {
                self.outside_helper(call, false);
                let chat_dir = self.call_chat_dir(environ);
                let chat_s = chat_dir.to_string_lossy().into_owned();
                if let Some(agent) = payload.get("agent_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    if let Some(sid) = text("session_id") {
                        if let Ok(eff) = ValidatedEffect::from_value(&json!({"op": "subagent_tombstone", "args": {"agent": agent, "chat_dir": chat_s, "session": sid}})) { after.push(eff); }
                    }
                    if let Some(seat) = crate::facts::seat::seat_of(proved, environ, text("session_id"), &self.config.state_root, &chat_dir, &self.config.global_dir, self.config.front_state_root()) {
                        if let Ok(eff) = ValidatedEffect::from_value(&json!({"op": "saecho_sweep", "args": {"agent_id": agent, "chat_dir": chat_s, "session_id": payload.get("session_id").cloned().unwrap_or(Value::Null), "transcript_path": payload.get("transcript_path").and_then(Value::as_str), "agent_transcript_path": payload.get("agent_transcript_path").and_then(Value::as_str), "seat": seat}})) { after.push(eff); }
                    }
                }
            }
            // THE DELEGATE MARK (crate::chatdelivery::mark_delegate): a delegate's chat read, ack, search or wait marks the
            // session it runs as, written here so the mark is on disk before an admitted PreToolUse answer leaves.
            Event::PreToolUse | Event::PostToolUse => {
                self.idle_answers.on_tool(call.payload());
                if event == Event::PreToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) && !judgment.notes.is_empty() {
                    let acts: Vec<String> = SEND_ACTS.iter().map(|s| (*s).to_owned()).collect();
                    if let Some(line) = scalars.command.as_deref().and_then(|c| send_line(&acts, c)) {
                        judgment.notes.push(line);
                    }
                }
                if event == Event::PreToolUse {
                    if let Some(reason) = matches!(judgment.verdict, Verdict::Allow { .. })
                        .then(|| {
                            crate::chatdelivery::claims_the_seats_run(payload)
                                .or_else(|| crate::chatdelivery::claims_a_helpers_run(payload))
                        })
                        .flatten()
                    {
                        if let Some(reason) = friction.stands(&modes, "chat-own-call", reason, &mut judgment.notes) {
                            judgment.notes.clear();
                            judgment.verdict = Verdict::Refuse { reason };
                            friction.rung = Some("chat-own-call".to_string());
                        }
                        friction.seat = self.friction_seat(call);
                    }
                    if let Verdict::Allow { updated_input } = &mut judgment.verdict {
                        let own = crate::chatdelivery::own_call(
                            &self.call_chat_dir(environ), &self.config.global_dir, payload, updated_input.is_some())
                            .or_else(|| crate::chatdelivery::helper_call(payload, updated_input.is_some()));
                        let given = payload.get("tool_input").and_then(Value::as_object);
                        if let (Some(own), Some(given)) = (own, given) {
                            let input = updated_input.get_or_insert_with(|| given.clone());
                            if let Some(command) = input.get("command").and_then(Value::as_str).map(|c| crate::hubcost::prefixed(&self.config.state_root, c, &own)) {
                                input.insert("command".into(), Value::String(command));
                            }
                        }
                    }
                }
                if event == Event::PostToolUse || matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::chatdelivery::mark_delegate(&self.call_chat_dir(environ), &self.config.global_dir, payload, environ);
                }
                // `edit_check.*`: an edit tool's call records (session, path) for the off-clock checker. The
                // observation is here, not in settlement, because the check must run under the caller's
                // environment — which only the chain holds. On PreToolUse, note any non-passive/non-readonly
                // tool start so an interrupted call still triggers the turn-end sweep.
                if event == Event::PreToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::editcheck::note_tool_start(&self.config.global_dir, &self.live_settings(), call.payload());
                }
                if event == Event::PostToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) {
                    crate::editcheck::observe_with(&self.config.global_dir, self.config.front_state_root(), &self.live_settings(), environ, call.payload(), self.config.edit_check);
                }
                if event == Event::PostToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) && call.adapter() == Some("devin") {
                    self.enrich_devin_post_tool(call, &mut judgment, &mut after)?;
                }
                if event == Event::PostToolUse && matches!(judgment.verdict, Verdict::Allow { .. }) && !self.is_stamped_machine(call) {
                    self.deliver_post_compact_rules_on_tool(call, &mut judgment, &mut staged_notes, &mut after)?;
                }
                if event == Event::PostToolUse {
                    if matches!(judgment.verdict, Verdict::Allow { .. }) {
                        self.deliver_lent_rules_on_tool(call, &mut staged_notes, &mut after);
                    }
                    staged_notes.extend(self.brief_lost(call, event));
                    staged_notes.extend(self.no_edit_yet(call));
                }
            }
            Event::Stop => {
                crate::editcheck::sweep_with(&self.config.global_dir, self.config.front_state_root(), &self.live_settings(), environ, call.payload(), true, self.config.edit_check);
                let seat = self.call_seat(call);
                let now = UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
                let settings = self.live_settings();
                let allowed = matches!(judgment.verdict, Verdict::Allow { .. });
                let away_refuse = if allowed {
                    crate::away_ending::stop_ending_in(
                        &self.config.global_dir,
                        &settings,
                        environ,
                        call.payload(),
                        seat.as_deref(),
                        || fleetd_chat::store::resolve_chat_store(&self.config.global_dir, Some((&self.call_chat_dir(environ), self.config.front_state_root()))),
                    )
                } else {
                    None
                };
                let idle_action = self.idle_answers.on_stop(
                    &self.config.global_dir,
                    self.config.front_state_root(),
                    &self.call_chat_dir(environ),
                    &settings,
                    call.payload(),
                    seat.as_deref(),
                    now as f64,
                    allowed && away_refuse.is_none(),
                    self.config.idle_answers_max.unwrap_or(crate::idle_answers::DEFAULT_MAX),
                );
                if allowed {
                    let stop_refuse = away_refuse.or_else(|| match idle_action {
                        crate::idle_answers::StopAction::Warn(reason) => Some(reason),
                        crate::idle_answers::StopAction::Halt(reason) => {
                            stop_halt = Some(reason);
                            None
                        }
                        crate::idle_answers::StopAction::None => None,
                    });
                    if let Some(reason) = stop_refuse {
                        judgment.verdict = Verdict::Refuse { reason };
                    } else {
                        let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
                        let home = self.config.environ.get("HOME").map(String::as_str);
                        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
                        let heard = || matches!(crate::settle::prompt::heard_ending(&seen_dir, session), Ok(Some(pair)) if pair[0] == crate::prompt_lanes::SILENT);
                        if !self.is_stamped_machine(call)
                            && heard()
                            && crate::away_ending::missed_silence(&self.config.global_dir, &settings, call.payload())
                        {
                            crate::settle::prompt::forget_ending(&seen_dir, session);
                        }
                        self.model_moment(call, environ, seat, fleetd_seats::duty::model::Moment::TurnEnd);
                    }
                }
            }
            Event::SessionStart if text("source") == Some("compact") && text("agent_id").is_some_and(|a| !a.trim().is_empty()) => {
                let headless = text("agent_type") == Some(crate::duty::HEADLESS_HELPER);
                if !headless {
                    let mut rules_judgment = Judgment { verdict: Verdict::Allow { updated_input: None }, notes: Vec::new() };
                    let pinned = self.enrich_subagent_start(call, &mut rules_judgment)?;
                    let harness = call.adapter().unwrap_or(crate::answer_limit::CLAUDE);
                    let used_utf16 = |notes: &[String]| -> usize { notes.iter().map(|n| n.encode_utf16().count() + 2).sum() };
                    let lead_room = crate::answer_limit::limit(self.config.answer_max_chars, harness)
                        .map(|lim| lim.saturating_sub(used_utf16(&judgment.notes) + used_utf16(&rules_judgment.notes) + 512));
                    staged_notes.extend(rules_judgment.notes);
                    let told = crate::history::told_again(call.payload(), self.carry_chars(call, crate::history::LEAD_CHARS), self.carry_chars(call, crate::history::BRIEF_CHARS));
                    if let Some(lead) = told.lead {
                        match lead_room {
                            Some(room) if room >= 400 && lead.encode_utf16().count() > room => {
                                let mut used = 0usize;
                                let end = lead.char_indices().find(|(_, c)| { used += c.len_utf16(); used > room }).map_or(lead.len(), |(at, _)| at);
                                let cut = lead[..end].rfind('\n').filter(|&at| at > 0).unwrap_or(end);
                                let head = &lead[..cut];
                                let tail = lead[cut..].strip_prefix('\n').unwrap_or(&lead[cut..]);
                                if !head.is_empty() {
                                    staged_notes.push(head.to_owned());
                                }
                                if !tail.is_empty() {
                                    staged_notes.push(tail.to_owned());
                                }
                            }
                            _ => staged_notes.push(lead),
                        }
                    }
                    if let Some(brief) = told.brief {
                        staged_notes.push(brief);
                    }
                    if text("agent_type") == Some("agy-subagent") {
                        if let (Some(pinned_text), Some(session)) = (pinned, text("session_id").or_else(|| text("conversationId"))) {
                            let digest = crate::settle::prompt::pinned_digest(&pinned_text);
                            after.extend(crate::settle::prompt::session_pinned_effect(session, &digest));
                        }
                    }
                } else {
                    let pinned = self.enrich_subagent_start(call, &mut judgment)?;
                    if let (Some(pinned_text), Some(session)) = (pinned, text("session_id").or_else(|| text("conversationId"))) {
                        let digest = crate::settle::prompt::pinned_digest(&pinned_text);
                        after.extend(crate::settle::prompt::session_pinned_effect(session, &digest));
                    }
                    let said = judgment.notes.iter().map(|n| n.chars().count() + 1).sum();
                    judgment.notes.extend(self.runner_again(call, said));
                }
            }
            // A headless helper or agy subagent never fires SubagentStart and its prompt hooks are silenced by
            // `is_stamped_machine`, so its fresh SessionStart delivers its standing brief and always-on rules once.
            Event::SessionStart
                if matches!(text("source"), None | Some("startup" | "clear" | ""))
                    && text("agent_id").is_some_and(|a| !a.trim().is_empty())
                    && matches!(text("agent_type"), Some(crate::duty::HEADLESS_HELPER | "agy-subagent")) =>
            {
                self.outside_helper(call, true);
                if let (Some(pinned_text), Some(session)) = (
                    self.enrich_subagent_start(call, &mut judgment)?,
                    text("session_id").or_else(|| text("conversationId")),
                ) {
                    let digest = crate::settle::prompt::pinned_digest(&pinned_text);
                    after.extend(crate::settle::prompt::session_pinned_effect(session, &digest));
                }
                if let (Some(helper_agent), Some(session), Some(seat)) = (
                    helper_agent,
                    text("session_id").or_else(|| text("conversationId")),
                    self.call_seat(call),
                ) {
                    let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    if let Some(effect) = crate::chatdelivery::seed_helper_row_start(
                        &self.config.global_dir,
                        session,
                        &seat,
                        helper_agent,
                        self.config.tasks.get(),
                        now,
                    ) {
                        if let Ok(valid) = ValidatedEffect::from_host_effect(&effect) {
                            after.push(valid);
                        }
                    }
                }
            }
            Event::PostToolUseFailure => {
                self.idle_answers.on_tool(call.payload());
                crate::editcheck::note_tool_failure(&self.config.global_dir, &self.live_settings(), call.payload());
                staged_notes.extend(self.brief_lost(call, event));
                staged_notes.extend(self.no_edit_yet(call));
                if matches!(judgment.verdict, Verdict::Allow { .. }) && call.adapter() == Some("devin") {
                    self.enrich_devin_post_tool(call, &mut judgment, &mut after)?;
                }
            }
            Event::SessionEnd => {
                self.outside_helper_session_end(call);
            }
            Event::SessionStart
            | Event::StopFailure => {}
        }

        // 5.5. A pane send's custody is written now, with every rule heard: a refused call changes no record, and an Enter
        //      whose record another call spent first is refused here, before any answer leaves (crate::panecustody).
        let (mine, rest): (Vec<_>, Vec<_>) = after.into_iter().partition(crate::panecustody::owns);
        after = rest;
        let (typed, custody): (Vec<_>, Vec<_>) = mine.into_iter().partition(|e| e.op == crate::panecustody::TYPED);
        if !custody.is_empty() && matches!(judgment.verdict, Verdict::Allow { .. }) {
            let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            let settings = self.live_settings();
            if let Err(reason) = crate::panecustody::commit(&self.config.global_dir, &settings, &self.config.effects_config, &custody, now) {
                if let Some(reason) = friction.stands(&modes, "pane-typing", reason, &mut judgment.notes) {
                    judgment.notes.clear();
                    judgment.verdict = Verdict::Refuse { reason };
                    friction.rung = Some("pane-typing".to_string());
                }
                friction.seat = self.friction_seat(call);
            }
        }
        // The typed record, once nothing is left that could refuse the send: written now, ahead of the keys.
        if !typed.is_empty() && matches!(judgment.verdict, Verdict::Allow { .. }) {
            let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            for e in crate::panecustody::typed(&self.config.global_dir, &self.live_settings(), &typed, now) {
                crate::settle::saiddone::swallow(&self.config.global_dir, "panetyped.record", &format!("{:?}", e.kind()), &e.to_string());
            }
        }

        let mut hint = None;
        // `edit_check.*` findings ride the soonest answer that can carry notes — the context events whose render
        // puts judgment.notes into additionalContext. A Stop's answer renders none, so a turn-end finding surfaces
        // on the next prompt's first context event instead of being spent unseen.
        if matches!(judgment.verdict, Verdict::Allow { .. })
            && matches!(
                event,
                Event::PreToolUse
                    | Event::PostToolUse
                    | Event::PostToolUseFailure
                    | Event::SubagentStart
                    | Event::SessionStart
                    | Event::UserPromptSubmit
            )
        {
            crate::editcheck::deliver(&self.config.global_dir, call.payload(), &mut judgment.notes, &mut after);
            crate::askedpane::deliver(&self.config.global_dir, &self.config.state_root, call.payload(), &mut judgment.notes, &mut after);
            crate::turnnote::deliver(&self.config.global_dir, &self.config.state_root, call.payload(), &mut judgment.notes, &mut after);
            // A helper of a seat whose restart is due is told once, at its next call, to commit and note where it is.
            if let (Some(agent), true) = (call.payload().get("agent_id").and_then(Value::as_str), matches!(event, Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure)) {
                if let Some(seat) = self.judged_seat(call) {
                    let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    judgment.notes.extend(fleetd_seats::helperdoor::tell(&self.config.front_state_root().join("seats"), &seat, agent, now));
                }
            }
            // The seat's own turn that still runs when its restart is due ends here, between two tool calls; one the owner
            // opened, or typed into, goes on.
            if event == Event::PostToolUse && helper_agent.is_none() && call.payload().get("agent_id").is_none() {
                use crate::settle::owner_provenance::StopTurn;
                stop_halt = self.judged_seat(call).and_then(|seat| {
                    let halt = fleetd_seats::relaunchqueue::ends_turn(&self.config.front_state_root().join("seats"), &seat)?;
                    let settings = self.live_settings();
                    let turn = StopTurn::read(call.payload(), &settings)?;
                    let store = || fleetd_chat::store::resolve_chat_store(&self.config.global_dir, Some((&self.call_chat_dir(environ), self.config.front_state_root())));
                    (turn.restartable(&self.config.global_dir, &settings) && turn.unanswered_chat(&seat, store).is_none()).then_some(halt)
                });
            }
            if event == Event::PreToolUse {
                if let Some(note) = self.grep_hint(call, &compose_opts.pa, composer_rewrite.is_some()) {
                    judgment.notes.push(note);
                }
                if let Some(seam) = seam.filter(|_| self.config.rungs.iter().any(|r| r == crate::chatdelivery::RULE)) {
                    let (note, effects) = crate::chatdelivery::before_tool(seam, &boundary);
                    judgment.notes.extend(note);
                    after.extend(effects.iter().filter_map(|e| ValidatedEffect::from_host_effect(e).ok()));
                }
            }
            if matches!(event, Event::PostToolUse | Event::PostToolUseFailure) {
                if let Some((note, hold)) = crate::pa_hint::test_failure::note(
                    &self.config, call.peer_environ().unwrap_or(&self.config.environ), &compose_opts.pa.assistant, call.payload(), event == Event::PostToolUseFailure, &self.pending_hints,
                ) {
                    hint = Some(hold);
                    judgment.notes.push(note);
                }
                judgment.notes.extend(crate::pa_hint::test_failure::unparsed(call.payload(), &self.config.state_root).map(str::to_string));
                judgment.notes.extend(crate::pa_hint::test_failure::masked_refusal(call.payload()));
                judgment.notes.extend(self.history.note(
                    &self.config.global_dir, &self.live_settings(), call.payload(), || self.call_seat(call),
                ));
            }
        }

        // Every notice is joined: one that only explains, and this context has heard, is left out (crate::answer_limit).
        crate::answer_limit::explain_once(&self.config.state_root, event, call.payload(), &mut judgment, &mut after);

        if event == Event::Stop && stop_halt.is_none() && matches!(judgment.verdict, Verdict::Allow { .. }) { self.outside_turn_ends(call); }

        // A refused or missing answer renders no door note (adapters.rs drops judgment.notes on PreToolUse deny),
        // so door-note latches must not be spent or stamp `door-last-line` when another rung refused the call.
        if matches!(judgment.verdict, Verdict::Allow { .. }) {
            // Keep the reservation alive until delivery settlement / transcript correlation / PostToolUse.
            drop_take.id = None;
        } else {
            after.retain(|e| {
                e.op != "spawn_reservation"
                    && (e.op != "mark_scope_note"
                        || !e.args.get("steer").and_then(Value::as_str).is_some_and(crate::door_index::is_door_steer))
            });
        }

        Ok(Ok(EvaluatedCall {
            judgment,
            call_id: call_id.to_string(),
            effects_committed,
            after,
            rung_timings,
            friction,
            deferred,
            hint,
            staged_notes,
            stop_halt,
        }))
    }

}
