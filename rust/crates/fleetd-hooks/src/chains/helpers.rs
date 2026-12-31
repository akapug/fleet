use super::*;

/// Prompt events between repeats of unchanged open owner directives on machine notices.
const DIRECTIVES_EVERY_EVENTS: usize = 8;

impl ProductionRuleHost {
    /// The open owner directives go out with a machine notice only when they changed or [`DIRECTIVES_EVERY_EVENTS`]
    /// prompt events have passed since this context heard them (fleet/299: 7 MB a day of the same three lines). Any other
    /// prompt, his own above all, always carries them; so does a fresh context, whose seen file is gone.
    pub(super) fn hold_heard_directives(&self, call: &Call, prompt: &str, notes: &mut Vec<String>, rendered: &mut crate::settle::prompt::Rendered) {
        let Some((at, (span, said))) = notes.iter().enumerate().find_map(|(i, n)| Some((i, crate::facts::ownerwords::directives_in(n)?))) else { return };
        if crate::settle::owner_provenance::opens_a_machine_envelope(prompt) {
            let home = self.config.environ.get("HOME").map(String::as_str);
            let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
            let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
            if crate::settle::prompt::heard_directives(&seen_dir, session, &said, DIRECTIVES_EVERY_EVENTS) {
                notes[at].replace_range(span, "");
                if notes[at].trim().is_empty() { notes.remove(at); }
                return;
            }
        }
        rendered.directives = Some(crate::settle::prompt::pinned_digest(&said));
    }

    pub(super) fn filter_posture_notice(
        &self,
        call: &Call,
        prompt: &str,
        notice: Option<crate::prompt_lanes::PostureRender>,
        wish_only: bool,
        rendered: &mut crate::settle::prompt::Rendered,
    ) -> Option<String> {
        if let Some(unread) = notice.as_ref().filter(|n| !wish_only && n.canonical.contains("[fleet posture] unread:")) {
            return Some(unread.block.clone());
        }
        let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
        // An away notice stands until his next words after it. The minute's grace is the record of the very message
        // that wrote it.
        let standing = notice.as_ref().and_then(|n| n.noticed).filter(|&at| {
            let raw = self.config.settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str);
            let record = fleetd_infra::ownerwords::record_path(&self.config.global_dir, raw, None);
            let newest = crate::facts::ownerwords::newest_word(&record, &self.config.settings);
            !newest.is_some_and(|said| said > (at + 60) as f64)
        });
        // A team's wish that no standing notice is newer than is said in the notice's place: at a context's first prompt,
        // whatever its start said, and once per change. A helper is told neither.
        let helper = ["fleet_helper_agent", "agent_id"].iter().any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy));
        let wish = rendered.seat.as_deref().filter(|_| !helper).and_then(|seat| {
            fleetd_seats::duty::wish_of_seat_after(&self.config.global_dir, seat, standing.unwrap_or(i64::MIN))
        });
        if let Some(wish) = wish {
            let line = format!("[fleet posture] {wish}");
            let digest = crate::settle::prompt::pinned_digest(&line);
            if crate::settle::prompt::posture_notice_digest(&seen_dir, session).as_ref() == Some(&digest) {
                return None;
            }
            rendered.posture_notice = Some(digest);
            return Some(line);
        }
        let notice = notice.filter(|n| !wish_only && (n.noticed.is_none() || standing.is_some()))?;
        let digest = crate::settle::prompt::pinned_digest(&notice.canonical);
        let (once_per_context, cadence) = self.pinned_delivery_policy();
        if once_per_context && !session.is_empty() {
            let is_notice = crate::settle::owner_provenance::opens_a_machine_envelope(prompt);
            if crate::settle::prompt::heard_posture_notice(&seen_dir, session, &digest, cadence, is_notice) {
                return None;
            }
        }
        rendered.posture_notice = Some(digest);
        Some(notice.block)
    }

    /// The passive ending's own room (2400 B by default), beside the posture notice's 640 B room.
    pub(super) fn ending_budget(&self) -> usize {
        const DEFAULT_ENDING_BUDGET: usize = 2400;
        self.config.ending_budget.unwrap_or(DEFAULT_ENDING_BUDGET)
    }

    /// The call's settle packs ([`SETTLE_PACKS`]) run through the bound host with the call's own facts (the caller's environment names the seat, the payload its main-chain transcript).
    pub(super) fn settle_packs(&self, call: &Call, facts: &mut Option<Box<dyn FactHost>>) -> Vec<ValidatedEffect> {
        let (Some(hosted), Some(manifest)) = (self.hosted.as_ref(), self.manifest.as_ref()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &(id, event, at, op) in SETTLE_PACKS {
            if event != call.event() || manifest.digest(id).is_none() {
                continue;
            }
            let fault = |msg: String| crate::settle::saiddone::swallow_effect(at, "RuleFault", &msg);
            let facts = facts.get_or_insert_with(|| hosted.call_facts(call));
            let answer = BoundHostedHost::bind(hosted, manifest, &self.expected_engine)
                .and_then(|bound| bound.run_settle(call, &[id], facts))
                .ok()
                .and_then(|mut rows| rows.pop());
            let Some(answer) = answer else {
                out.push(fault(format!("{id}.rulehost_no_answer")));
                continue;
            };
            match answer.verdict {
                RuleVerdict::Abstain => {
                    for effect in answer.effects.iter().filter(|e| e.op == op) {
                        match ValidatedEffect::from_host_effect(effect) {
                            Ok(valid) => out.push(valid),
                            Err(e) => out.push(fault(format!("{id}.effect:{e:?}"))),
                        }
                    }
                }
                RuleVerdict::CannotDecide { why, fault: f } => out.push(fault(format!("{}:{why}", f.name()))),
                other => out.push(fault(format!("{id}.unexpected:{}", other.kind()))),
            }
        }
        out
    }

    /// The pa call for an admitted grep of a seat `pa_hint.grep_hint_seats` names, at most once per
    /// `pa_hint.grep_hint_every_s` per seat (crate::pa_hint). The seat is resolved only for a call that has a hint.
    pub(super) fn grep_hint(&self, call: &Call, pa: &crate::pa_hint::PaHints, rewrote: bool) -> Option<String> {
        if pa.grep_hint_seats.is_empty() {
            return None;
        }
        let note = pa.grep_hint(call.payload(), rewrote)?;
        let seat = self.call_seat(call).filter(|seat| pa.hints_seat(seat))?;
        let every = std::time::Duration::from_secs(pa.grep_hint_every_s);
        self.grep_hints.take(&seat, self.deadline_now(), every).then_some(note)
    }

    /// A headless helper's order and row for its own compaction ([`crate::history::order_again`]). The row is read as it stands,
    /// never from a hook's last copy; that read waits on the record's lock, so it has [`ROW_WAIT`] on a thread of its own.
    pub(super) fn runner_again(&self, call: &Call, said: usize) -> Option<String> {
        let agent = call.payload().get("agent_id").and_then(Value::as_str)?;
        let id = self.call_seat(call).and_then(|seat| fleetd_seats::duty::helper_row(agent, &seat));
        let row = match (&id, self.config.tasks.get()) {
            (None, _) => Err("its mark names no row of this seat".to_owned()),
            (_, None) => Err("the task record is not open here".to_owned()),
            (Some(id), Some(tasks)) => {
                let (tell, hear) = std::sync::mpsc::channel();
                let (tasks, id) = (Arc::clone(tasks), id.clone());
                std::thread::Builder::new().name("runner-row".into())
                    .spawn(move || fleetd_infra::dutyio::fold("runner-row", || { let _ = tell.send(tasks.row(&id)); }))
                    .map_err(|e| e.to_string())
                    .and_then(|_| hear.recv_timeout(ROW_WAIT).unwrap_or_else(|_| Err(format!("no answer in {} s", ROW_WAIT.as_secs()))))
            }
        };
        crate::history::order_again(call.payload(), id.as_deref(), row, said)
    }

    /// The seat a rule that only refuses or tells judges this call by: the one its key proves, else the one it names. A Claude
    /// seat's hook is unsigned, so a rule that waits for the proof is off for every Claude seat. Whatever grants, spends or
    /// acts as the seat asks [`Call::bound`] and never this.
    pub(super) fn judged_seat(&self, call: &Call) -> Option<String> {
        call.bound().map(|b| b.seat.clone()).filter(|s| !s.is_empty()).or_else(|| self.call_seat(call))
    }

    /// The helper this call is: a headless one by its environment, a native one by its payload.
    fn helper_of(&self, call: &Call) -> Option<String> {
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        environ.get(fleetd_chat::delivery::HELPER_AGENT_ENV).map(String::as_str)
            .or_else(|| call.payload().get("agent_id").and_then(Value::as_str))
            .map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned)
    }

    /// Before a tool call: whose words from outside its turn stands under, and what such a turn may do (crate::outside_turn). None
    /// where nobody outside can reach an agent, and on every other event.
    pub(super) fn outside_marks(&self, call: &Call, settings: &BTreeMap<String, Value>) -> Option<(String, crate::outside_turn::Marks, BTreeSet<String>)> {
        if call.event() != Event::PreToolUse { return None; }
        let kinds = crate::outside_turn::kinds(&self.config.global_dir, settings)?;
        let seat = self.judged_seat(call)?;
        let marks = crate::outside_turn::marks(&self.config.global_dir, &seat, self.helper_of(call).as_deref(), call.payload(), call.adapter());
        Some((seat, marks, kinds))
    }

    pub(super) fn outside_refusal(&self, call: &Call, settings: &BTreeMap<String, Value>, seat: &str, marks: &crate::outside_turn::Marks, kinds: &BTreeSet<String>) -> Option<String> {
        let payload = call.payload();
        let input = payload.get("tool_input").and_then(Value::as_object);
        let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
        // A member's mark holds no call of his own turn, but it goes along with his words (below).
        if tool != "SendMessage" && matches!(marks, Ok(rows) if rows.is_empty()) { return None; }
        let mut facts = self.call_facts(call);
        let mut look = crate::outside_turn::Look {
            seat, settings, kinds, cwd: payload.get("cwd").and_then(Value::as_str).filter(|c| c.starts_with('/')),
            environ: call.peer_environ().unwrap_or(&self.config.environ), facts: facts.as_deref_mut(), instead: None,
        };
        let refusal = crate::outside_turn::refusal(marks, &mut look, tool, input.unwrap_or(&Map::new()));
        if refusal.is_some() || tool != "SendMessage" { return refusal; }
        let to = input.and_then(|i| i.get("to").or_else(|| i.get("recipient"))).and_then(Value::as_str)?;
        let from = self.helper_of(call).filter(|_| !crate::outside_turn::helpers_untold(call.adapter()));
        crate::outside_turn::words_go(&self.config.global_dir, seat, from.as_deref(), to)
    }

    /// The seat whose own turn this event is of; none for a helper's, and where nobody outside can reach an agent.
    fn outside_seat(&self, call: &Call) -> Option<String> {
        if self.helper_of(call).is_some() { return None; }
        crate::outside_turn::kinds(&self.config.global_dir, &self.live_settings())?;
        self.judged_seat(call)
    }

    pub(super) fn outside_turn_begins(&self, call: &Call) {
        let Some(seat) = self.outside_seat(call) else { return };
        let (untold, text) = (crate::outside_turn::helpers_untold(call.adapter()), |key: &str| call.payload().get(key).and_then(Value::as_str));
        if let Err(why) = if untold { fleetd_infra::outside::began_untold(&self.config.global_dir, &seat, text("session_id"), text("prompt").unwrap_or("")) } else { crate::outside_turn::begins(&self.config.global_dir, &seat, call.payload()) } {
            eprintln!("fleetd: a turn of {seat} began and the marks of the last one could not be read or ended: {why}");
        }
    }

    pub(super) fn outside_turn_ends(&self, call: &Call) {
        let Some(seat) = self.outside_seat(call) else { return };
        let untold = crate::outside_turn::helpers_untold(call.adapter());
        if let Err(why) = if untold { fleetd_infra::outside::ended_untold(&self.config.global_dir, &seat, call.payload().get("session_id").and_then(Value::as_str)) } else { fleetd_infra::outside::ended(&self.config.global_dir, &seat) } {
            eprintln!("fleetd: a turn of {seat} ended and its marks could not be: {why}");
        }
    }

    /// A command of a marked turn goes on in the background: the turn that its end opens stands under the same marks.
    pub(super) fn outside_left_running(&self, call: &Call) {
        let Some(answer) = call.payload().get("tool_response").and_then(Value::as_object) else { return };
        let ids: Vec<&str> = crate::settle::workingset::BG_KEYS.iter().filter_map(|key| answer.get(*key)?.as_str()).filter(|id| !id.trim().is_empty()).collect();
        if ids.is_empty() || crate::outside_turn::waits_for_our_chat(call.payload()) { return; }
        let Some(seat) = self.outside_seat(call) else { return };
        for id in ids { crate::outside_turn::hand_on(&self.config.global_dir, &seat, id.trim(), false); }
    }

    /// A helper of a marked turn starts: the marks are its own for its life. Or it is over.
    pub(super) fn outside_helper(&self, call: &Call, starts: bool) {
        let Some(helper) = call.payload().get("agent_id").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()) else { return };
        if crate::outside_turn::kinds(&self.config.global_dir, &self.live_settings()).is_none() { return; }
        let Some(seat) = self.judged_seat(call) else { return };
        if starts { crate::outside_turn::hand_on(&self.config.global_dir, &seat, helper, true); }
        else if let Err(why) = fleetd_infra::outside::helper_over(&self.config.global_dir, &seat, helper) { eprintln!("fleetd: a helper of {seat} ended, and its mark still says it works ({why})"); }
    }

    /// A headless helper's session ends (`FLEET_HELPER_AGENT`): clear its `works_for` mark right away.
    pub(super) fn outside_helper_session_end(&self, call: &Call) {
        let Some(helper) = self.helper_of(call) else { return };
        let Some(seat) = self.judged_seat(call) else { return };
        if let Err(why) = fleetd_infra::outside::helper_over(&self.config.global_dir, &seat, &helper) {
            eprintln!("fleetd: a headless helper {helper} of {seat} ended, and its mark still says it works ({why})");
        }
    }

    /// A `compaction.*_chars` setting as this call's seat has it.
    pub(super) fn carry_chars(&self, call: &Call, key: &str) -> usize {
        carry_chars(&self.live_settings.current(), &self.config.global_dir, self.call_seat(call).as_deref(), key)
    }

    /// A helper's brief once more, when the answer that told it after its compaction never reached its chat.
    pub(super) fn brief_lost(&self, call: &Call, event: Event) -> Option<String> {
        let payload = call.payload();
        payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.trim().is_empty())?;
        crate::answer_limit::brief_owed(Some(self.config.front_state_root()), event, payload, |since, at| crate::history::brief_arrived(payload, since, at))
            .then(|| crate::history::told_again(payload, 0, self.carry_chars(call, crate::history::BRIEF_CHARS)).brief)?
    }

    /// The line a headless helper with no edit hears with a tool result (crate::wander).
    pub(super) fn no_edit_yet(&self, call: &Call) -> Option<String> {
        let (payload, settings) = (call.payload(), self.live_settings.current());
        let limits = [("hooks.first_edit_calls", 80), ("hooks.same_call_times", 5)].map(|(key, shipped)| settings.get(key).and_then(Value::as_u64).unwrap_or(shipped));
        crate::wander::note(payload, limits, &|| {
            let row = fleetd_seats::duty::helper_row(payload.get("agent_id")?.as_str()?, &self.call_seat(call)?)?;
            let row = self.config.tasks.get()?.row_nonblocking(&row).ok().flatten()?;
            let comments = row.get("comments").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("text"));
            Some(row.get("next").into_iter().chain(comments).filter_map(Value::as_str).collect::<Vec<_>>().join("\n"))
        })
    }

    /// Resolve the seat a call speaks for: caller env `FLEET_CHAT_NAME`/`MELD_CHAT_NAME`, else the seat its key proves
    /// (crate::Bound), else chat roster session binding.
    pub(super) fn call_seat(&self, call: &Call) -> Option<String> {
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let session = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let chat_dir = environ
            .get("FLEET_CHAT_DIR")
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()));
        crate::facts::seat::chat_name(environ, &self.config.global_dir, self.config.front_state_root())
            .or_else(|| call.bound().map(|b| b.seat.clone()).filter(|s| !s.is_empty()))
            .or_else(|| session.zip(chat_dir).and_then(|(sid, dir)| crate::facts::seat::roster_seat(&dir, sid)))
    }

    pub(super) fn model_moment(&self, call: &Call, environ: &BTreeMap<String, String>, seat: Option<String>, moment: fleetd_seats::duty::model::Moment) {
        use fleetd_seats::duty::model::{apply_pending_at, has_boundary_work};
        if call.payload().get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.trim().is_empty()) { return; }
        let (Some(seat), Some(root)) = (seat, self.config.fallback_root.get().cloned()) else { return };
        if !has_boundary_work(&self.config.global_dir, &root, &seat, moment) { return; }
        let (global, chat) = (self.config.global_dir.clone(), self.call_chat_dir(environ));
        let store = fleetd_chat::store::resolve_chat_store(&global, Some((&chat, &root)));
        let tell = Arc::new(move |to: &str, text: &str, key: &str| {
            let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
            let lane = store.resolve_dm_target(&fleetd_chat::store::dm_room(to)).map_err(|e| e.to_string())?;
            let addressed = fleetd_chat::store::address_dm_text(to, text);
            fleetd_chat::post::machine_row(&store, &lane, "seat-events", &addressed, seed.as_ref(), Some(key)).map(|_| ()).map_err(|e| e.to_string())
        });
        let _ = std::thread::Builder::new().name("seat-model-boundary".into()).spawn(move || {
            let _ = fleetd_infra::dutyio::fold("seat-model-boundary", || apply_pending_at(&global, &root, Some(chat), tell, &seat, moment));
        });
    }

    /// `friction._seat`: caller seat filtered to valid friction tokens.
    pub(super) fn friction_seat(&self, call: &Call) -> Option<String> {
        self.call_seat(call).filter(|n| crate::settle::friction::token(n))
    }

    pub(super) fn compact_seat(&self, call: &Call, environ: &BTreeMap<String, String>) -> Option<String> {
        let session = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let chat_dir = crate::facts::call_chat_dir(
            environ,
            self.config.chat.as_ref().map(|seam| seam.0.chat_dir()),
            &self.config.settings,
            &self.config.global_dir,
        );
        crate::facts::seat::seat_of(None, environ, session, &self.config.global_dir.join(".state").join("hooks"), &chat_dir, &self.config.global_dir, self.config.front_state_root())
    }

    /// The chat folder a call's lifecycle records live under: the caller's FLEET_CHAT_DIR, else the wired chat duty's,
    /// else the front's own placing (crate::facts::call_chat_dir).
    pub(super) fn call_chat_dir(&self, environ: &BTreeMap<String, String>) -> PathBuf {
        crate::facts::call_chat_dir(
            environ,
            self.config.chat.as_ref().map(|seam| seam.0.chat_dir()),
            &self.config.settings,
            &self.config.global_dir,
        )
    }

    pub(super) fn run_hosted_batch(
        &self,
        call: &Call,
        normalized_tool: Option<&str>,
        mode: SelectionMode,
        native: &mut dyn FnMut(&mut RuleAnswer) -> Option<String>,
        facts: &mut Option<Box<dyn FactHost>>,
    ) -> Result<(Vec<RuleAnswer>, Vec<RungTiming>), EvaluationError> {
        let (Some(hosted), Some(manifest)) = (self.hosted.as_ref(), self.manifest.as_ref()) else {
            return match self.config.config_state {
                ConfigState::Absent => Err(EvaluationError::Selection(SelectionError::Unknown(
                    UnknownSelection::ConfigAbsent,
                ))),
                ConfigState::Unreadable => Err(EvaluationError::Selection(
                    SelectionError::Unsettled(
                        crate::hosted::selection::UnsettledSelection::ConfigUnreadable,
                    ),
                )),
                ConfigState::Configured => Ok((Vec::new(), Vec::new())),
            };
        };

        let order_refs: Vec<&str> = self.config.rungs.iter().map(String::as_str).collect();
        let on_storage: Vec<Vec<On<'_>>> = self
            .config
            .descriptors
            .iter()
            .map(|d| {
                d.on.iter()
                    .map(|on| match on {
                        OwnedOn::Event(ev) => On::Event(*ev),
                        OwnedOn::Tool(ev, tool) => On::Tool(*ev, tool.as_str()),
                    })
                    .collect()
            })
            .collect();
        let desc_refs: Vec<SelectionDescriptor<'_>> = self
            .config
            .descriptors
            .iter()
            .zip(on_storage.iter())
            .map(|(d, on)| SelectionDescriptor {
                id: d.id.as_str(),
                on: on.as_slice(),
                dispatch: d.dispatch,
            })
            .collect();

        let selection = match self.config.config_state {
            ConfigState::Absent => ServerSelection::Absent,
            ConfigState::Unreadable => ServerSelection::Unreadable,
            ConfigState::Configured => ServerSelection::Configured {
                order: &order_refs,
                descriptors: &desc_refs,
            },
        };

        let auth_hook = AuthenticatedHook::new(call, normalized_tool, mode);
        let bound = BoundHostedHost::bind(hosted, manifest, &self.expected_engine)?;
        let facts = facts.get_or_insert_with(|| hosted.call_facts(call));
        match bound.run_for_settlement_answering(&auth_hook, &selection, facts, native) {
            Ok((checked, raw_timings)) => {
                let answers = checked.answers().to_vec();
                let timings = raw_timings
                    .into_iter()
                    .map(|(id, wall_ms, read_bytes)| RungTiming { id, wall_ms, read_bytes })
                    .collect();
                Ok((answers, timings))
            }
            Err(EvaluationError::Selection(SelectionError::Unknown(
                UnknownSelection::NoMatchingRules,
            ))) => Ok((Vec::new(), Vec::new())),
            Err(err) => Err(err),
        }
    }

    pub(super) fn commit_effects(
        &self,
        call_id: &str,
        call: &Call,
        answers: &[RuleAnswer],
    ) -> Result<(usize, Vec<ValidatedEffect>), EvaluationError> {
        let effects = batch_of(answers).map_err(|e| EvaluationError::Failed(format!("effects: {e}")))?;
        // The whole batch goes on to settlement, so an After effect keeps its batch index: its receipt
        // `call_id#index` never meets a claim's (a claim at index 0 would otherwise make the first After effect read as
        // Already and never run).
        let claims: Vec<ValidatedEffect> = effects.iter().filter(|e| e.phase() == Phase::Claim).cloned().collect();
        if claims.is_empty() {
            return Ok((0, effects));
        }
        // One turn's calls share a call id, so the call's own payload is in the key: on the id alone the turn's second claim
        // read as a replay of the first and was never written, while its answer said it was.
        let key = crate::settle::settle_key(call_id, call.payload());
        let committed = self
            .executor
            .commit_claims(&key, &claims)
            .map_err(|e| EvaluationError::Uncertain(format!("effect commit failed: {e}")))?;
        Ok((committed, effects))
    }

    pub(super) fn check_identity_fence(&self, call: &Call) -> (Option<String>, Option<String>) {
        const FENCE_HEAD: &str = "fleet: THIS SEAT'S IDENTITY FENCE IS UP (your prompt was kept):";
        let session = call.payload().get("session_id").and_then(Value::as_str).unwrap_or("");
        if session.is_empty() {
            return (None, None);
        }
        let chat_dir = call
            .peer_environ()
            .and_then(|e| e.get("FLEET_CHAT_DIR"))
            .or_else(|| self.config.environ.get("FLEET_CHAT_DIR"))
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|s| s.0.chat_dir().to_path_buf()))
            .unwrap_or_else(|| fleetd_chat::store::resolve_store_paths(&self.config.global_dir, None).0);
        let path = chat_dir.join("state").join("join").join(format!("refused.{}", fleetd_chat::store::slug(session)));
        let unknown = |why: String| {
            (Some(format!("{FENCE_HEAD} join admission is UNKNOWN, not refused (rung refusal record: {} {why}); the turn is allowed and the roster should be repaired, then `fleet chat join`", path.display())), None)
        };
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, None),
            Err(e) => return unknown(format!("unreadable: {e}")),
        };
        let rec: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return unknown(format!("unreadable: {e}")),
        };
        if rec.get("session").and_then(Value::as_str) != Some(session) {
            return unknown("is not this session's".to_string());
        }
        let refused = "JOIN REFUSED: this session has not rejoined; run `fleet chat join`".to_string();
        let blocks = self.config.settings.get("inject.identity_fence_blocks").and_then(Value::as_bool).unwrap_or(false);
        if blocks { (None, Some(refused)) } else { (Some(format!("{FENCE_HEAD} {refused}")), None) }
    }

}

pub(super) fn load_rules_dir(
    rules_dir: &Path,
    config: &ChainConfig,
    door_store: Arc<DoorStoreWarmService>,
    settings: &Arc<crate::facts::LiveSettings>,
    lane: &Arc<PinnedSource>,
) -> Result<Option<(HostedHost, PinnedManifest, Arc<ApartTracker>)>, String> {
    if !rules_dir.is_dir() {
        return Ok(None);
    }
    let mut files: Vec<PathBuf> = fs::read_dir(rules_dir)
        .map_err(|e| format!("read rules_dir {}: {e}", rules_dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.extension().and_then(|s| s.to_str()) == Some("ts")
                && !path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| name.ends_with(".d.ts"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Ok(None);
    }

    let mut pinned_rules = Vec::with_capacity(files.len());
    for path in files {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("invalid rule filename: {}", path.display()))?;
        let id = stem.replace('_', "-");
        let target = fleetd_infra::fs::shared_target(&path)
            .map_err(|e| format!("read rule {}: {e}", path.display()))?;
        let bytes = fleetd_infra::fs::read_regular(&target)
            .map_err(|e| format!("read rule {}: {e}", path.display()))?;
        pinned_rules.push(PinnedRule {
            id,
            digest: content_digest(&bytes),
        });
    }

    let manifest = PinnedManifest::new(pinned_rules)
        .map_err(|e| format!("pinned manifest: {e:?}"))?;
    // One base for every call's fact host: the settings, caps and other duties' facts are shared, never copied per call.
    let base = crate::facts::FactBase {
        global_dir: config.global_dir.clone(),
        state_root: config.state_root.clone(),
        settings: Arc::clone(settings),
        caps: Arc::new(config.fact_caps.clone()),
        environ: config.environ.clone(),
        chat_dir: config.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()),
        session_start: config.session_start.clone(),
        door_store,
        external: config.external_facts.clone(),
        lane: Some(Arc::clone(lane)),
        fallback_root: Arc::clone(&config.fallback_root),
        tasks: Arc::clone(&config.tasks),
        lands: Arc::clone(&config.lands),
        git_bin: config.git_bin.clone(),
        door_quiet_s: config.door_quiet_s,
        owed_cache_s: config.owed_cache_s,
        refocus_every_turns: config.refocus_every_turns,
    };
    let provider = Arc::new(move |call: &Call| -> Box<dyn FactHost> { Box::new(base.host_for(call)) });

    let mut qjs_cfg = config.quickjs_config.clone();
    qjs_cfg.limits = qjs_cfg
        .limits
        .with_settings(&|key| config.settings.get(key).cloned());
    let apart_limits = ApartLimits::from(qjs_cfg.limits);
    let qjs = Arc::new(QuickJsEngine::new(qjs_cfg));
    let apart = Arc::new(ApartEngine::with_pool(qjs, apart_limits, Arc::new(ApartTracker::new()), config.rulehost_pool_size).with_fact_provider(provider));
    let tracker = apart.tracker();
    let hosted = HostedHost::load(apart, rules_dir, &manifest)
        .map_err(|e| format!("load hosted rules: {e}"))?;
    Ok(Some((hosted, manifest, tracker)))
}

/// Shell acts that send a chat/store row and receive the post-send answer reminder when allowed with notes.
pub(super) const SEND_ACTS: &[&str] = &[
    "fleet chat post",
    "fleet chat dm",
    "fleet chat reply",
    "fleet chat meld say",
    "fleet dm",
    "fleet store add",
];
/// How long a headless helper's compaction waits for its row; the record is folded in memory, so only a held lock takes time.
pub(super) const ROW_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// A `compaction.*_chars` setting as SEAT has it, by its memory profile or the setting itself.
pub(crate) fn carry_chars(settings: &BTreeMap<String, Value>, global_dir: &Path, seat: Option<&str>, key: &str) -> usize {
    fleetd_seats::profiles::int(settings, None, global_dir, seat, key)
        .or_else(|| settings.get(key).or_else(|| crate::facts::catalog_default(key)).and_then(Value::as_i64))
        .and_then(|n| usize::try_from(n).ok()).unwrap_or(0)
}

pub(crate) fn send_line(acts: &[String], command: &str) -> Option<String> {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`'))
        .filter(|w| !w.is_empty())
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .collect();
    let ran_act = acts.iter().any(|act| {
        let want: Vec<&str> = act.split_whitespace().collect();
        !want.is_empty() && words.windows(want.len()).any(|w| w == want.as_slice())
    });
    if !ran_act {
        return None;
    }
    if crate::verbs::asks_help(&words) || words.iter().take_while(|w| **w != "--").any(|w| *w == "--dry-run" || *w == "--dry") {
        return None;
    }
    Some(
        "[fleet sent] the note above stops nothing. Read the answer of the command: if it says refused or NOT STORED, nothing went out, and you send it again in the form it names. If not, it went out as written: do not send it again; if the note shows it wrong, send ONE new row that says what it corrects."
            .to_owned(),
    )
}

pub(super) fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let decoded = [("&amp;", '&'), ("&lt;", '<'), ("&gt;", '>'), ("&quot;", '"'), ("&apos;", '\'')]
            .into_iter()
            .find_map(|(ent, ch)| after.strip_prefix(ent).map(|tail| (ch, tail)));
        match decoded {
            Some((ch, tail)) => {
                out.push(ch);
                rest = tail;
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Strip a trailing incomplete XML entity prefix left if Monitor's truncation cut mid-entity before `...(truncated)`.
pub(super) fn strip_partial_xml_entity(s: &str) -> &str {
    const PREFIXES: [&str; 15] = [
        "&amp", "&am", "&a", "&apos", "&apo", "&ap", "&quot", "&quo", "&qu", "&q", "&lt", "&l", "&gt", "&g", "&",
    ];
    for p in PREFIXES {
        if let Some(head) = s.strip_suffix(p) {
            return head;
        }
    }
    s
}

/// `mood_ask_mark`, refocus's and quote-check's `mark_scope_note`, beacon-stopped's `set_state` stay unwritten and the seat's next prompt that can carry the note says it.
pub(super) fn unsaid_on_background(call: &Call, answers: &mut [RuleAnswer], ask_said: bool) {
    let prompt = call.payload().get("prompt").and_then(Value::as_str).unwrap_or("");
    if !crate::settle::prompt::bg_result(prompt) || answers.iter().any(|a| a.effects.iter().any(|e| e.op == "consume_note")) {
        return;
    }
    for answer in answers.iter_mut().filter(|a| matches!(a.verdict, RuleVerdict::Note { .. })) {
        answer.effects.retain(|e| ask_said && matches!(e.op.as_str(), "mood_ask_mark" | "lead_sentence_mark"));
    }
}

/// The rungs whose note is text of a kind (`inject.seat_keeps`); a rung not named here is a guard or delivers rows, and
/// is never held back. A dropped note leaves its effects unwritten, so no ask or latch is spent on a seat that did not
/// hear it. Refocus says three things in one note: the owner's asks stay, the open directives and the refocus line are
/// kinds of their own, and its counters are written either way.
pub(super) fn unsaid_for_seat(kept: &BTreeSet<String>, answers: &mut [RuleAnswer]) {
    for answer in answers.iter_mut() {
        let RuleVerdict::Note { text } = &mut answer.verdict else { continue };
        let kind = match answer.id.as_str() {
            "mood-ask" => "mood",
            "lead-hand" => "hand",
            "door-notes" => "store",
            "skill-cue" => "reflex",
            "speaker-line" => "who",
            "width-note" => "state",
            "refocus" => {
                if !kept.contains("refocus") {
                    if let Some(at) = text.find("[fleet refocus]") {
                        text.truncate(at);
                    }
                }
                if !kept.contains("directives") {
                    if let Some((span, _)) = crate::facts::ownerwords::directives_in(text) {
                        text.replace_range(span, "");
                    }
                }
                text.truncate(text.trim_end().len());
                if text.is_empty() {
                    answer.verdict = RuleVerdict::Abstain;
                }
                continue;
            }
            _ => continue,
        };
        if !kept.contains(kind) {
            answer.verdict = RuleVerdict::Abstain;
            answer.effects.clear();
        }
    }
}

pub(super) fn descriptors_from_host(
    hosted: &HostedHost,
    manifest: &PinnedManifest,
) -> Vec<OwnedSelectionDescriptor> {
    let mut out = Vec::new();
    for rule in manifest.rules() {
        let Some(desc) = hosted.descriptor(&rule.id) else {
            continue;
        };
        if !matches!(desc.phase.as_str(), "preflight" | "judge") {
            continue;
        }
        let on = parse_descriptor_on(desc);
        if on.is_empty() {
            continue;
        }
        out.push(OwnedSelectionDescriptor {
            id: desc.id.clone(),
            on,
            dispatch: Dispatch::Hosted {
                costly: desc.cost != "cheap",
            },
        });
    }
    out
}

pub(super) fn parse_descriptor_on(desc: &Descriptor) -> Vec<OwnedOn> {
    let mut out = Vec::new();
    for entry in &desc.events {
        if let Some((ev_str, tool)) = entry.split_once(':') {
            if let Ok(ev) = ev_str.parse::<Event>() {
                if !tool.is_empty() {
                    out.push(OwnedOn::Tool(ev, tool.to_string()));
                }
            }
        } else if let Ok(ev) = entry.parse::<Event>() {
            out.push(OwnedOn::Event(ev));
        }
    }
    out
}

/// The settle packs a call dispatches explicitly once its answer lets it end, never rungs of the chain: (rule, event, where its fault is filed, the one effect op it hands on).
pub(super) const SETTLE_PACKS: &[(&str, Event, &str, &str)] =
    &[("said-done", Event::Stop, crate::settle::saiddone::WHERE, crate::settle::saiddone::RECORD)];

pub(super) fn resolved_chain(settings: &BTreeMap<String, Value>, descriptors: &[OwnedSelectionDescriptor]) -> Vec<String> {
    let listed = settings
        .get(JUDGE_RUNGS_KEY)
        .or_else(|| crate::facts::catalog_default(JUDGE_RUNGS_KEY))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let rungs: BTreeSet<&str> = descriptors.iter().map(|d| d.id.as_str()).collect();
    let mut seen = BTreeSet::new();
    std::iter::once(SPEAKER_LINE)
        .chain(listed.iter().filter_map(Value::as_str))
        .chain(AFTER_THE_LIST)
        .filter(|id| rungs.contains(id) && seen.insert(*id))
        .map(str::to_string)
        .collect()
}

/// Whether `judge.rungs` can take `id` in: a rule this release carries (rules/files.txt, its id the file's name) that runs by
/// the list, not beside it ([`resolved_chain`], [`SETTLE_PACKS`]).
pub fn is_listed_rung(id: &str) -> bool {
    fleetd_store::settings::rungs::has_rule(id)
        && id != SPEAKER_LINE
        && !AFTER_THE_LIST.contains(&id)
        && !SETTLE_PACKS.iter().any(|(rule, ..)| *rule == id)
}

pub const JUDGE_RUNGS_KEY: &str = "judge.rungs";
pub(super) const AFTER_THE_LIST: [&str; 11] = [WIDTH_NOTE, STATE_CLAIM, HUB_LOAD_GUARD, SPAWN_WIP, LEGACY_FENCE, IMAGE_READ, POST_GUARD, TEAMMATE_NOTE, ORCA_SEND_NOTE, OWING_STOP, CUT_TEXT];
pub(super) const TEAMMATE_NOTE: &str = "teammate-note";
pub(super) const ORCA_SEND_NOTE: &str = "orca-send-note";
pub(super) const OWING_STOP: &str = "owing-stop";
pub(super) const CUT_TEXT: &str = "cut-text";
pub(super) const SPEAKER_LINE: &str = "speaker-line";
pub(super) const WIDTH_NOTE: &str = "width-note";
pub(super) const STATE_CLAIM: &str = "state-claim";
pub(super) const HUB_LOAD_GUARD: &str = "hub-load-guard";
pub(super) fn check_max_command_chars(scalars: &Scalars, limit: usize) -> Option<String> {
    if limit == 0 || !matches!(scalars.tool.as_str(), Some("Bash" | "Monitor")) {
        return None;
    }
    let count = scalars.command_chars()?;
    (count > limit).then(|| format!("command is {count} chars, over judge.max_command_chars ({limit}): split or shorten it."))
}

impl ProductionRuleHost {
    pub(super) fn filter_angle_wait(
        &self,
        event: Event,
        call: &Call,
        live: &BTreeMap<String, Value>,
        answers: &mut [RuleAnswer],
    ) {
        let now = call.asked_at().unwrap_or_else(fleetd_infra::time::now_epoch);
        let window_s = 3600.0;
        let tool = call.payload().get("tool_name").and_then(Value::as_str).unwrap_or("");
        let is_shell = matches!(tool, "Bash" | "Monitor");
        let failed_now = event == Event::PostToolUseFailure
            || (event == Event::PostToolUse && is_shell && angle_wait_response_failed(call.payload(), live));

        for answer in answers.iter_mut() {
            if answer.id != "angle-wait" {
                continue;
            }
            if failed_now {
                angle_wait_stamp_red(&mut answer.effects, now);
            }
            let target = match &answer.verdict {
                RuleVerdict::Note { text } => angle_wait_note_target(text).map(str::to_owned),
                _ => {
                    if matches!(event, Event::PostToolUse | Event::PostToolUseFailure) {
                        for jid in angle_wait_tracked_jobs(&answer.effects) {
                            if angle_wait_response_ended(call.payload(), &jid) {
                                angle_wait_drop_job(&mut answer.effects, &jid);
                            }
                        }
                    }
                    continue;
                }
            };
            if let Some(jid) = target.as_deref().filter(|t| is_fab_job_id(t)) {
                if matches!(event, Event::PostToolUse | Event::PostToolUseFailure)
                    && angle_wait_response_ended(call.payload(), jid)
                {
                    answer.verdict = RuleVerdict::Abstain;
                    angle_wait_drop_job(&mut answer.effects, jid);
                    continue;
                }
                let project = self.lane.project_of(call.payload());
                match angle_wait_fabd_state(&self.config.global_dir, live, &self.config.environ, jid, project.as_deref()) {
                    Some(Some(true)) => {
                        angle_wait_stamp_red(&mut answer.effects, now);
                        answer.verdict = RuleVerdict::Abstain;
                        angle_wait_drop_job(&mut answer.effects, jid);
                        continue;
                    }
                    Some(Some(false)) => {
                        answer.verdict = RuleVerdict::Abstain;
                        angle_wait_drop_job(&mut answer.effects, jid);
                        continue;
                    }
                    Some(None) => {}
                    None => {
                        answer.verdict = RuleVerdict::Abstain;
                        if let Some(ref tgt) = target {
                            angle_wait_unsay_job(&mut answer.effects, tgt);
                        }
                        continue;
                    }
                }
            }
            let red_at = angle_wait_red_at(&answer.effects);
            let recent_red = red_at.is_some_and(|at| (-60.0..=window_s).contains(&(now - at)));
            if !recent_red {
                answer.verdict = RuleVerdict::Abstain;
                if let Some(ref tgt) = target {
                    angle_wait_unsay_job(&mut answer.effects, tgt);
                }
                continue;
            }
            // Read last: only a note that would be said costs a look into the transcript.
            if let Some(ref tgt) = target {
                if angle_wait_bg_ended(call.payload(), tgt, now - 2.0 * window_s) {
                    answer.verdict = RuleVerdict::Abstain;
                    angle_wait_drop_job(&mut answer.effects, tgt);
                }
            }
        }
    }
}

fn angle_wait_note_target(text: &str) -> Option<&str> {
    let rest = text.split_once(" waiting on ")?.1;
    let target = rest.split_once(',')?.0.trim();
    (!target.is_empty()).then_some(target)
}

fn is_fab_job_id(s: &str) -> bool {
    s.strip_prefix("job_").is_some_and(|h| h.len() >= 8 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn angle_wait_state_mut(effects: &mut [crate::Effect]) -> impl Iterator<Item = &mut serde_json::Map<String, Value>> {
    effects
        .iter_mut()
        .filter(|e| e.op == "set_state")
        .filter_map(|e| e.args.get_mut("value").and_then(Value::as_object_mut))
}

fn angle_wait_stamp_red(effects: &mut [crate::Effect], now: f64) {
    for val in angle_wait_state_mut(effects) {
        val.insert("red_at".to_owned(), json!(now));
    }
}

fn angle_wait_red_at(effects: &[crate::Effect]) -> Option<f64> {
    effects.iter().filter(|e| e.op == "set_state").find_map(|e| {
        e.args.get("value")?.get("red_at")?.as_f64().filter(|v| v.is_finite())
    })
}

fn angle_wait_drop_job(effects: &mut [crate::Effect], job_id: &str) {
    for val in angle_wait_state_mut(effects) {
        if let Some(jobs) = val.get_mut("jobs").and_then(Value::as_object_mut) {
            jobs.remove(job_id);
        }
        if let Some(said) = val.get_mut("said").and_then(Value::as_array_mut) {
            said.retain(|v| v.as_str() != Some(job_id));
        }
    }
}

/// The job ids angle-wait state holds: its `jobs` keys.
fn angle_wait_tracked_jobs(effects: &[crate::Effect]) -> Vec<String> {
    let mut out = Vec::new();
    for e in effects.iter().filter(|e| e.op == "set_state") {
        let Some(val) = e.args.get("value").and_then(Value::as_object) else { continue };
        if let Some(jobs) = val.get("jobs").and_then(Value::as_object) {
            out.extend(jobs.keys().filter(|k| is_fab_job_id(k)).cloned());
        }
    }
    out.sort();
    out.dedup();
    out
}

fn angle_wait_unsay_job(effects: &mut [crate::Effect], job_id: &str) {
    for val in angle_wait_state_mut(effects) {
        if let Some(said) = val.get_mut("said").and_then(Value::as_array_mut) {
            said.retain(|v| v.as_str() != Some(job_id));
        }
    }
}

fn response_texts(resp: &Value) -> Vec<&str> {
    let mut out = Vec::new();
    if let Some(s) = resp.as_str() {
        out.push(s);
    } else if let Some(o) = resp.as_object() {
        for k in ["stdout", "stderr"] {
            if let Some(s) = o.get(k).and_then(Value::as_str) {
                out.push(s);
            }
        }
    }
    out
}

fn text_indicates_failure(text: &str) -> bool {
    let clip = if text.len() > 65536 { &text[..text.floor_char_boundary(65536)] } else { text };
    [
        "test result: FAILED", "state=FAILED", "status=FAILED",
        "\"state\":\"FAILED\"", "\"state\": \"FAILED\"", "\"status\":\"FAILED\"",
        "--- FAIL: ", "FAILED (",
    ].iter().any(|p| clip.contains(p))
        || clip.lines().any(|l| {
            l.trim_start().starts_with("FAILED ")
                || ["exit_code=", "exited with code ", "exit status "]
                    .iter()
                    .any(|k| l.split_once(k).is_some_and(|(_, r)| r.bytes().next().is_some_and(|b| matches!(b, b'1'..=b'9'))))
        })
}

fn text_indicates_job_ended(text: &str) -> bool {
    if text_indicates_failure(text) {
        return true;
    }
    let clip = if text.len() > 65536 { &text[..text.floor_char_boundary(65536)] } else { text };
    [
        "state=SUCCEEDED", "status=SUCCEEDED", "\"state\":\"SUCCEEDED\"", "\"state\": \"SUCCEEDED\"", "\"status\":\"SUCCEEDED\"",
        "state=CANCELLED", "status=CANCELLED", "\"state\":\"CANCELLED\"", "\"state\": \"CANCELLED\"", "\"status\":\"CANCELLED\"",
        "state=CANCEL_REQUESTED", "status=CANCEL_REQUESTED", "\"state\":\"CANCEL_REQUESTED\"", "\"state\": \"CANCEL_REQUESTED\"",
        "test result: ok.", "exit_code=0", "exited with code 0", "exit status 0",
    ].iter().any(|p| clip.contains(p))
}

fn angle_wait_response_failed(payload: &crate::payload::Payload, settings: &BTreeMap<String, Value>) -> bool {
    let Some(resp) = payload.get("tool_response") else { return false };
    if let Some(o) = resp.as_object() {
        if ["is_error", "isError", "interrupted"].iter().any(|k| o.get(*k).and_then(Value::as_bool) == Some(true))
            || ["exit_code", "exitCode", "returncode", "code"].iter().any(|k| o.get(*k).and_then(Value::as_i64).is_some_and(|c| c != 0))
        {
            return true;
        }
    }
    let cmd = payload.get("tool_input").and_then(|v| v.get("command")).and_then(Value::as_str).unwrap_or("");
    if crate::settle::record::is_readonly_log_reader_bash(settings, cmd) {
        return false;
    }
    response_texts(resp).into_iter().any(text_indicates_failure)
}

fn angle_wait_response_ended(payload: &crate::payload::Payload, jid: &str) -> bool {
    let Some(resp) = payload.get("tool_response") else { return false };
    let cmd = payload.get("tool_input").and_then(|v| v.get("command")).and_then(Value::as_str).unwrap_or("");
    let texts = response_texts(resp);
    let mentions_jid = cmd.contains(jid) || texts.iter().any(|t| t.contains(jid));
    mentions_jid && texts.into_iter().any(text_indicates_job_ended)
}

fn angle_wait_fabd_state(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    job_id: &str,
    project: Option<&str>,
) -> Option<Option<bool>> {
    let home = environ.get("HOME").filter(|s| !s.is_empty()).map(String::as_str);
    let root = crate::settle::expand_dir(global_dir, settings, home, "fabd_node.root", Some("{global}/fabd"));
    let sock = environ
        .get("FABD_SOCKET")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("state/run/fabd.sock"));
    let tok_path = environ
        .get("FABD_TOKEN_FILE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let p = crate::settle::expand_dir(global_dir, settings, home, "fabd_node.admin_token", Some("state/credentials/domain-admin.token"));
            if p.is_absolute() { p } else { root.join(p) }
        });
    // fail-open-allow: angle-wait state check is advisory; missing or unreadable fabd token keeps the note.
    let token = std::fs::read_to_string(&tok_path).ok()?;
    let token = token.trim();
    if token.is_empty() { return None; }
    let mut s = std::os::unix::net::UnixStream::connect(&sock).ok()?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(200)));
    let _ = s.set_write_timeout(Some(std::time::Duration::from_millis(200)));
    fleetd_infra::frame::write_frame(&mut s, &json!({"op": "hello", "proto": 1u32, "client": "angle-wait-check", "token": token}), 1 << 20).ok()?;
    if fleetd_infra::frame::read_frame::<_, Value>(&mut s, 1 << 20).ok()?.get("ok").and_then(Value::as_bool) != Some(true) { return None; }
    let mut job_get = json!({"op": "job.get", "job": job_id});
    if let Some(p) = project {
        job_get["project"] = json!(p);
    }
    fleetd_infra::frame::write_frame(&mut s, &job_get, 1 << 20).ok()?;
    let resp: Value = fleetd_infra::frame::read_frame(&mut s, 1 << 20).ok()?;
    let job = (resp.get("ok").and_then(Value::as_bool) == Some(true)).then(|| resp.get("job"))??;
    match job.get("state").and_then(Value::as_str) {
        Some("FAILED") => Some(Some(true)),
        Some("SUCCEEDED" | "CANCELLED" | "CANCEL_REQUESTED") => Some(Some(false)),
        _ if job.get("terminal").and_then(Value::as_bool) == Some(true) => Some(Some(false)),
        Some("RUNNING" | "ACCEPTED" | "DISPATCHED" | "UNKNOWN") => Some(None),
        _ => None,
    }
}

fn angle_wait_bg_ended(payload: &crate::payload::Payload, target: &str, since: f64) -> bool {
    use fleetd_seats::followers::{lookup_parent_stop, StopLookup, StopSince};
    use fleetd_seats::helperdoor::{budget_deadline, StopSettings};
    let Some(id) = target.strip_prefix("tasks/").and_then(|t| t.strip_suffix(".output")) else { return false };
    let text = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let Some(transcript) = text("agent_id").map_or_else(|| text("transcript_path").map(PathBuf::from), |a| crate::history::transcript(payload, a)) else { return false };
    let stop = StopSettings::default();
    matches!(lookup_parent_stop(&transcript, id, StopSince::Epoch(since), &stop.stop_statuses, &stop.waiting_marker, stop.notify_window_bytes, Some(budget_deadline(std::time::Instant::now(), 0.2))), StopLookup::Stopped(..))
}

