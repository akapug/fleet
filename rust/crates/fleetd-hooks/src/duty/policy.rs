use super::*;

impl HooksDuty {
    pub(super) fn handle_policy(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let began = self.host.deadline_now();
        let asked_at = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64);
        let cpu_began = thread_cpu();
        // What the rule workers ran before this call is not this call's.
        let _ = crate::apart::take_worker_cpu();
        let spoken = extract_hook_event(call.request).ok_or_else(|| {
            self.record_unavailable(None);
            Refusal::with("hook_unavailable", "None is not served")
        })?;
        let none = Map::new();
        let raw_payload: &Object = match call.request.get("payload") {
            None | Some(Value::Null) => &none,
            Some(Value::Object(map)) => map,
            Some(_) => {
                self.record_unavailable(None);
                return Err(Refusal::with(
                    "invalid_request",
                    "hook.policy payload must be an object",
                ));
            }
        };

        // Vendor adapter normalization & dynamic `agy:PreInvocation` routing.
        let adapter = adapter_for(spoken, raw_payload);
        let mut routed = false;
        let mut helper_told = None;
        let (canonical_event, mut norm_payload) = if let Some(kind) = adapter {
            if kind.is_answered_here(spoken) {
                let mut cached_checkpoint = None;
                if kind == crate::adapters::AdapterKind::Agy {
                    helper_told = self.agy_helper_carry(spoken, raw_payload, call, &mut cached_checkpoint);
                }
                if let Some((ev, mapped)) = self.adapters.route(kind, spoken, raw_payload) {
                    routed = true;
                    (ev, mapped)
                } else {
                    let carry = helper_told.take().map(|told| (told, 0)).or_else(|| self.agy_wake_checkpoint_carry(
                        kind,
                        spoken,
                        raw_payload,
                        call,
                        &mut cached_checkpoint,
                    ));
                    let max_alongside = carry.as_ref().and_then(|(c, inline_max)| {
                        (*inline_max > 0).then(|| inline_max.saturating_sub(c.len().saturating_add(2)))
                    });
                    let wake = self.agy_wake_pinned(
                        kind,
                        spoken,
                        raw_payload,
                        call,
                        max_alongside,
                        &mut cached_checkpoint,
                    );
                    let combined = match (carry.map(|(c, _)| c), wake.is_empty()) {
                        (Some(c), true) => c,
                        (Some(c), false) => format!("{c}\n\n{wake}"),
                        (None, true) => String::new(),
                        (None, false) => wake,
                    };
                    let action = if combined.is_empty() {
                        self.adapters.answer_here(kind, spoken, raw_payload)
                    } else {
                        self.adapters.answer_here_with_wake(kind, spoken, raw_payload, combined)
                    };
                    let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                    *st.adapter_here.entry(kind.name().to_string()).or_insert(0) += 1;
                    st.served += 1;
                    return Ok(json!({ "action": action }));
                }
            } else {
                match self.adapters.normalize_request(kind, spoken, raw_payload) {
                    Ok(pair) => pair,
                    Err(why) => {
                        self.record_unavailable(None);
                        return Err(Refusal::with(
                            "hook_unavailable",
                            format!("{spoken}: {why}"),
                        ));
                    }
                }
            }
        } else {
            let ev = spoken.parse::<Event>().map_err(|_| {
                self.record_unavailable(None);
                Refusal::with("hook_unavailable", format!("{spoken} is not served"))
            })?;
            let harness = call.request.get("env").and_then(Value::as_object)
                .and_then(|e| e.get("FLEET_AGENT_HARNESS")).and_then(Value::as_str);
            if ev == Event::UserPromptSubmit
                && harness.is_some_and(|h| AdapterKind::importing_claude_hooks(h).is_some())
            {
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).devin_claude_copy += 1;
                return Ok(json!({ "action": "" }));
            }
            (ev, raw_payload.clone())
        };

        if !self.config.served_events.contains(canonical_event.as_str()) {
            self.record_unavailable(None);
            return Err(Refusal::with(
                "hook_unavailable",
                format!("{} is not served", canonical_event.as_str()),
            ));
        }

        if canonical_event == Event::PreToolUse {
            if let Some(holds) = &self.holds {
                let cfg = self.host.config();
                holds.refresh(false, &cfg.settings);
            }
        }

        let prev = self.inflight.fetch_add(1, Ordering::SeqCst);
        if prev >= self.config.max_inflight {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.unavailable += 1;
            st.inflight_full += 1;
            return Err(Refusal::with("hook_unavailable", "over the in-flight limit"));
        }
        let _inflight_guard = InflightGuard(&self.inflight);

        if let Some(peer_pid) = call.request.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) {
            let bound = client_max_births_per_call(&self.host.config().settings);
            let reading = ClientBirthReading::read(&self.proc_root, peer_pid, bound);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).client_births.note(reading);
        }

        // Per-event deadline budget, under the caller's own patience, clamped to the front's call deadline.
        let event_budget = self.config.budget_for(canonical_event, call.request.get("env").and_then(Value::as_object));
        let left = self.host.config().fixture_clock.as_ref().map_or_else(
            || call.left(),
            |clock| call.deadline.saturating_duration_since(clock.wall_now()),
        );
        let effective_budget = event_budget.min(left);
        if effective_budget.is_zero() {
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.deadline += 1;
            return Err(Refusal::with(
                "hook_deadline",
                format!("{}: {} before evaluation (no budget left)", canonical_event.as_str(), crate::apart::LATE),
            ));
        }

        // The internal front supplies peer cwd separately. Keep a valid tool cwd:
        // it can name a tool workspace other than the client's process cwd.
        let tool_cwd = norm_payload.get("cwd").and_then(Value::as_str);
        if !tool_cwd.is_some_and(|s| s.starts_with('/')) {
            let peer_cwd = call.request.get("cwd").and_then(Value::as_str);
            if let Some(cwd) = peer_cwd.filter(|s| s.starts_with('/')) {
                norm_payload.insert("cwd".into(), Value::String(cwd.to_owned()));
            }
        }
        // A headless helper's start carries FLEET_HELPER_AGENT (fleetd-seats launch_headless_helper): promote it to the
        // payload fields a Claude subagent's own hook call carries (agent_id, agent_type), so every rule and fact treats
        // the helper as a child agent of its seat, never as the seat's main process (beacon, mood, stop holds, carry).
        if !norm_payload.get("agent_id").is_some_and(json::truthy) {
            if let Some(agent) = helper_agent(call.request) {
                norm_payload.insert("agent_id".into(), Value::String(agent.to_owned()));
                if !norm_payload.get("agent_type").is_some_and(json::truthy) {
                    norm_payload.insert("agent_type".into(), Value::String(HEADLESS_HELPER.into()));
                }
                norm_payload.insert("fleet_helper_agent".into(), Value::String(agent.to_owned()));
            }
        }
        // agy starts a subagent with the same event and environment as its seat, and names no parent. Its own record of the
        // child, written before the child's first hook, tells them apart.
        if canonical_event == Event::SessionStart && adapter == Some(AdapterKind::Agy) && !norm_payload.get("agent_id").is_some_and(json::truthy) {
            let child = norm_payload.get("transcript_path").or_else(|| norm_payload.get("transcriptPath")).and_then(Value::as_str)
                .and_then(|p| fleetd_seats::census::agy_child(std::path::Path::new(fleetd_tasks::lane_census::normalize_agy_transcript_path(p).as_ref())));
            if let Some(id) = child {
                norm_payload.insert("agent_id".into(), Value::String(id));
                norm_payload.insert("agent_type".into(), Value::String("agy-subagent".into()));
            }
        }
        // A Devin subagent's call reaches its hook as the seat's own: same session, no agent named. Its store names the
        // agent, so the seat's chat rows wait for the main agent (chat_delivery.ts, `boundary::pass_on`). Devin runs the
        // hooks of ~/.claude/settings.json beside its own, so each call comes a second time with a Claude event name and
        // no adapter: it is placed the same way.
        let imported = call.request.get("env").and_then(Value::as_object).and_then(|e| e.get("FLEET_AGENT_HARNESS")).and_then(Value::as_str)
            .and_then(AdapterKind::importing_claude_hooks);
        let spawns = canonical_event == Event::PreToolUse
            && norm_payload.get("tool_name").and_then(Value::as_str) == Some(fleetd_seats::seathooks::DEVIN_SPAWN);
        if adapter.or(imported) == Some(AdapterKind::Devin)
            && (spawns || matches!(canonical_event, Event::PostToolUse | Event::PostToolUseFailure))
            && !norm_payload.get("agent_id").is_some_and(json::truthy)
        {
            // The count of its running helpers is read by the seat's record, so the call names the seat
            // (and any raw caller-supplied "seat" is cleared when devin_seat resolves none).
            if spawns {
                match self.devin_seat(call) {
                    Some(seat) => { norm_payload.insert("seat".into(), Value::String(seat)); }
                    None => { norm_payload.remove("seat"); }
                }
            }
            // A spawn its store cannot place yet stays the seat's, under the seat's cap: a guess must not refuse the main agent.
            let placed = self.devin_subagent(call, &norm_payload);
            if let Some(agent) = placed.filter(|agent| !spawns || agent != fleetd_seats::devinstore::UNNAMED) {
                norm_payload.insert("agent_id".into(), Value::String(agent));
            }
        }
        // agy names no agent on any call, and agy's own records say which conversation is a helper's (helper.rs). Its id
        // goes into the payload, so the native chat pass and settlement leave the seat's rows and records to the seat, not
        // the hosted rules alone. PreToolUse stays as sent: the nested-spawn guard would look for this id in Claude's
        // files and refuse every spawn of the helper's.
        let caller = crate::helper::of(adapter, &norm_payload, &self.host.config().external_facts);
        if let (Some(AdapterKind::Agy), crate::helper::Caller::Helper(id)) = (adapter, &caller) {
            if canonical_event != Event::PreToolUse {
                norm_payload.insert("agent_id".into(), Value::String(id.clone()));
            }
        }
        let mut norm_payload = crate::payload::Payload::from(norm_payload);
        let hook_call = Call::new(canonical_event, norm_payload.clone()).map_err(|e| {
            self.record_unavailable(None);
            Refusal::with("hook_unavailable", format!("decode call: {e:?}"))
        })?;
        let hook_call = match call.request.get("env").and_then(Value::as_object) {
            Some(peer_environ) => hook_call.with_peer_environ(peer_environ),
            None => hook_call,
        };
        let hook_call = match caller {
            crate::helper::Caller::Helper(id) => hook_call.with_helper(id),
            crate::helper::Caller::Main => hook_call,
            crate::helper::Caller::Untold(_) => {
                let program = adapter.map_or("claude", |kind| kind.name());
                *self.stats.lock().unwrap_or_else(|e| e.into_inner()).helper_untold.entry(program).or_insert(0) += 1;
                hook_call
            }
        };
        let hook_call = match adapter {
            Some(kind) => hook_call.with_adapter(kind.name()),
            None => hook_call.with_surface("claude"),
        };
        // The front's key proof, read once: the seat's name and the session its identity is enrolled under. Everything
        // downstream reads the proved seat from this binding (Call::bound), never from the caller row again.
        let proved = call.seat();
        let hook_call = hook_call.with_bound(proved.map(|seat| {
            crate::Bound {
                seat: seat.to_string(),
                session: call.session_id().filter(|s| !s.is_empty()).map(str::to_string),
            }
        }));
        // The front's peer-credential pid: the root of the caller's pid tree (`caller.lineage`).
        let hook_call = hook_call
            .with_caller_pid(call.request.get("pid").and_then(Value::as_i64).and_then(|p| i32::try_from(p).ok()))
            .with_asked_at(asked_at);
        // SessionStart's caller is read here, natively, from the whole peer environment: its key file never reaches
        // hosted code, only the typed seat it proves (crate::sessionstart).
        let hook_call = if canonical_event == Event::SessionStart {
            let config = self.host.config();
            let env: BTreeMap<String, String> = call
                .request
                .get("env")
                .and_then(Value::as_object)
                .map(|e| e.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
                .unwrap_or_default();
            let key_dir = crate::sessionstart::key_dir(&config.global_dir, &config.settings);
            let mut caller = crate::sessionstart::Caller::read(&env, &crate::sessionstart::Reading {
                key_dir: key_dir.as_deref(),
                fleet_home: config.global_dir.parent(),
                seam: config.session_start.as_ref(),
                authenticated: proved,
            });
            caller.program = adapter.map(|kind| kind.name());
            hook_call.with_session_caller(caller)
        } else {
            hook_call
        };

        let chat_name = {
            let config = self.host.config();
            hook_call.peer_environ().and_then(|env| crate::facts::seat::chat_name(env, &config.global_dir, config.front_state_root()))
        };
        let chat_dir = {
            let config = self.host.config();
            crate::facts::call_chat_dir(
                hook_call.peer_environ().unwrap_or(&config.environ),
                config.chat.as_ref().map(|seam| seam.0.chat_dir()),
                &config.settings,
                &config.global_dir,
            )
        };
        let attempt = call.request.get("attempt").and_then(Value::as_str);
        let call_id = crate::settle::call_id(canonical_event, attempt, &norm_payload, || self.host.next_call_id());

        if matches!(canonical_event, Event::PreToolUse) {
            if let Some(usage) = &self.mcp_use {
                let seat = chat_name.as_deref().or(proved).unwrap_or("");
                let tool = norm_payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
                if let Ok(mut usage) = usage.lock() {
                    usage.note(seat, tool, None);
                }
            }
        }
        let deadline = began + effective_budget;
        let mode = if self.host.config().cheap_mode {
            SelectionMode::Cheap
        } else {
            SelectionMode::Full
        };
        let evaluated = self.host.evaluate_call_before_deadline(
            &hook_call,
            &call_id,
            mode,
            deadline,
        );

        let elapsed = self.host.deadline_now().saturating_duration_since(began);
        let mut evaluated = match evaluated {
            Ok(Ok(ev)) => ev,
            Ok(Err(late)) => {
                let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                st.deadline += 1;
                let stopped = late.stopped.as_deref().unwrap_or(crate::apart::LATE);
                let cmp = if elapsed > effective_budget { ">" } else { "of" };
                return Err(Refusal::with(
                    "hook_deadline",
                    format!(
                        "{} exceeded budget ({:.1}ms {cmp} {:.1}ms); {stopped}",
                        canonical_event.as_str(),
                        elapsed.as_secs_f64() * 1000.0,
                        effective_budget.as_secs_f64() * 1000.0
                    ),
                ));
            }
            Err(err) => {
                let detail = format_eval_error(&err);
                if detail.contains(NOT_MOVED_PREFIX) {
                    self.note_tail(elapsed.as_secs_f64() * 1000.0, true);
                }
                self.record_unavailable(Some(&detail));
                return Err(Refusal::with("hook_unavailable", detail));
            }
        };

        let mut render_cfg = self.adapters.config().clone();
        if !render_cfg.json_deny_pretool {
            let mut env = self.host.config().environ.clone();
            if let Some(req_env) = call.request.get("env").and_then(Value::as_object) {
                for (k, v) in req_env {
                    if let Some(s) = v.as_str() {
                        env.insert(k.clone(), s.to_string());
                    }
                }
            }
            if should_deny_json(&env, &self.host.config().settings) {
                render_cfg.json_deny_pretool = true;
            }
        }
        // The turn's last command: its Stop is asked now, because Claude Code asks none on a turn ended here (crate::turnend).
        let ended = (canonical_event == Event::PostToolUse && adapter.or(imported).is_none() && evaluated.stop_halt.is_none() && hook_call.helper().is_none())
            .then(|| self.turn_ends(call, &norm_payload, &evaluated.judgment.notes, &chat_dir))
            .flatten();
        if ended.as_ref().is_some_and(|e| e.goes_on.is_none()) {
            evaluated.stop_halt = Some(".".to_owned());
        }
        // Every lane has spoken: the answer is held to what its harness hands the model (crate::answer_limit).
        let harness = adapter.map_or(crate::answer_limit::CLAUDE, |kind| kind.name());
        let mut staged = std::mem::take(&mut evaluated.staged_notes);
        staged.extend(helper_told);
        if let Some(limit) = crate::answer_limit::limit(self.host.config().answer_max_chars, harness) {
            // The carry a session's notes wait in lives under the chain's front state root, which `at_state_root`
            // names; the config's own fallback root stays unset until then.
            let bound = self
                .host
                .config()
                .fallback_root
                .get()
                .or(self.state_root.as_ref())
                .map(std::path::PathBuf::as_path);
            let (past, held) = crate::answer_limit::fit(bound, canonical_event, &norm_payload, &mut evaluated.judgment, staged, limit);
            evaluated.after.extend(held);
            if past > 0 {
                evaluated.after.extend(crate::answer_limit::counted(canonical_event, &norm_payload));
                if evaluated.friction.seat.is_none() {
                    evaluated.friction.seat = chat_name.clone().or_else(|| proved.map(str::to_owned));
                }
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).events.entry(canonical_event.as_str().to_string()).or_default().over_limit += 1;
            }
        } else {
            evaluated.judgment.notes.extend(staged);
        }
        if let Some(why) = ended.as_ref().and_then(|e| e.goes_on.clone()) {
            evaluated.judgment.notes.push(why);
        }
        let mut rendered = render_judgment(canonical_event, &evaluated.judgment, &render_cfg);
        if canonical_event == Event::Stop && !rendered.denied {
            if let Some(reason) = evaluated.stop_halt.as_deref() {
                rendered.action = serde_json::to_string(&json!({
                    "continue": false,
                    "stopReason": reason,
                }))
                .unwrap_or_default();
                rendered.stderr.clear();
                rendered.exit = 0;
            }
        }
        // Beside whatever notes the answer carries: they were delivered with it and stand in the conversation after the restart.
        if let (Event::PostToolUse, Some(reason)) = (canonical_event, evaluated.stop_halt.as_deref()) {
            let mut answer = serde_json::from_str::<Map<String, Value>>(&rendered.action).unwrap_or_default();
            answer.insert("continue".into(), json!(false));
            answer.insert("stopReason".into(), json!(reason));
            rendered.action = Value::Object(answer).to_string();
        }
        let tokens = answer_tokens(&rendered.action, &rendered.stderr, 4);
        let budget = token_budget(canonical_event.as_str());
        let (action, stderr, exit, context_dropped) = if let Some(kind) = adapter {
            let adapted = self.adapters.translate_answer(
                kind,
                canonical_event,
                &rendered,
                Some(&*norm_payload),
            );
            if routed {
                self.adapters.settle(kind, spoken, &norm_payload);
            }
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            *st.adapter_adapted
                .entry(kind.name().to_string())
                .or_insert(0) += 1;
            if let Some(tool) = crate::adapters::unknown_tool(&norm_payload) {
                let seen = st.adapter_unknown_tool.entry(tool.to_string()).or_insert(0);
                *seen += 1;
                if *seen == 1 {
                    eprintln!("fleetd-hooks: {tool} is a tool no rule knows: it ran, and hook.stats counts it under adapter_unknown_tool");
                }
            }
            if adapted.context_dropped {
                *st.adapter_context_dropped
                    .entry(kind.name().to_string())
                    .or_insert(0) += 1;
            }
            (adapted.action, adapted.stderr, adapted.exit, adapted.context_dropped)
        } else {
            let action = match self.owed_title(call, canonical_event, &norm_payload, proved).filter(|_| !rendered.denied) {
                Some(title) => with_session_title(canonical_event, rendered.action, &title),
                None => rendered.action,
            };
            (action, rendered.stderr, rendered.exit, false)
        };

        {
            // The CPU read is /proc/thread-self/schedstat: taken before the lock, which holds memory updates only.
            let workers = crate::apart::take_worker_cpu();
            let read_bytes = crate::apart::take_worker_read_bytes();
            let cpu_ms = match (cpu_began, thread_cpu()) {
                (Some(a), Some(b)) => (b.saturating_sub(a) + workers).as_secs_f64() * 1000.0,
                _ => workers.as_secs_f64() * 1000.0,
            };
            // The tail meter has its own lock, taken before the counters' (never both at once).
            self.note_tail(elapsed.as_secs_f64() * 1000.0, false);
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.note_event(canonical_event, elapsed.as_secs_f64() * 1000.0, cpu_ms, tokens, budget, read_bytes);
            st.note_wall(self.started.elapsed().as_secs_f64(), elapsed.as_secs_f64() * 1000.0, cpu_ms);
            st.note_rungs(&evaluated.rung_timings);
            for deferral in &evaluated.deferred {
                st.note_deferral(deferral);
            }
            if rendered.denied {
                st.denied += 1;
            } else {
                st.served += 1;
            }
        }

        if matches!(canonical_event, Event::PreCompact | Event::PostCompact) && !norm_payload.contains_key("family") && !norm_payload.contains_key("harness") {
            let harness = adapter.map(|k| k.name().to_string()).or_else(|| {
                call.request.get("env").and_then(|e| e.get("FLEET_AGENT_HARNESS")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
            });
            if let Some(h) = harness { norm_payload.insert("_fleet_harness".into(), Value::String(h)); }
        }
        let mut after = evaluated.after;
        if context_dropped {
            after.retain(|e| {
                !matches!(
                    e.op.as_str(),
                    "mood_ask_mark"
                        | "lead_sentence_mark"
                        | "consume_note"
                        | "owed_told"
                        | "mark_scope_note"
                        | "hooktext_teach"
                        | "consume_nag"
                        | "chat_delivery_spend"
                        | "editcheck_spend"
                        | "editcheck_hint_spend"
                        | "answer_held"
                        | "session_pinned"
                        | "powercompact_consume"
                        | "powercompact_score"
                        | "powercompact_rules"
                )
            });
        }
        let turn_door_allowed = match canonical_event {
            Event::PreToolUse => {
                let tool = norm_payload
                    .get("tool_name")
                    .or_else(|| norm_payload.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                exit == 0
                    && !rendered.denied
                    && !crate::settle::blocks(&action, exit)
                    && crate::settle::GUARDED.contains(&tool)
            }
            Event::Stop => !crate::settle::stop_blocks(&action, exit),
            _ => false,
        };
        let turn_door_enabled = self
            .host
            .config()
            .settings
            .get("judge.native_turn_door")
            .or_else(|| crate::facts::catalog_default("judge.native_turn_door"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if turn_door_allowed && turn_door_enabled {
            let config = self.host.config();
            let environ = hook_call.peer_environ().unwrap_or(&config.environ);
            if let Some(eff) =
                crate::settle::turn_door::effect(&config.global_dir, &norm_payload, &chat_dir, environ, &config.settings)
            {
                after.push(eff);
            }
        }
        let held_notes = if canonical_event == Event::Stop && !rendered.denied && exit != 2 {
            evaluated
                .judgment
                .notes
                .iter()
                .filter(|n| !n.is_empty())
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let token = match self.commit_policy(
            call,
            canonical_event,
            norm_payload,
            proved,
            evaluated.call_id.clone(),
            &action,
            &stderr,
            exit,
            rendered.denied,
            after,
            evaluated.friction,
            Carried { chat_name, chat_dir: Some(chat_dir), hint: evaluated.hint, held_notes },
        ) {
            Ok(token) => token,
            Err(why) => {
                eprintln!("owner words: {why}");
                return Ok(json!({"action":"", "exit":2, "call_id":evaluated.call_id,
                    "stderr":"Fleet could not save your message to disk. Check the owner record and retry."}));
            }
        };

        if let Some(ended) = ended {
            // The turn's end is the last thing its observers hear of it, after the command that ended it.
            if ended.goes_on.is_none() {
                let stop = crate::payload::Payload::from(ended.stop);
                if let Some(observer) = &self.observer {
                    let seat = self.resolve_seat(call, &stop, proved);
                    self.observe(observer, call, Event::Stop, &stop, seat.as_deref(), None);
                }
                if let Some(on_event) = &self.event_observer {
                    on_event(Event::Stop.as_str(), &stop);
                }
            }
            // Its Stop is settled with this answer, and dropped with it.
            if let (Some(outer), Some(stop)) = (&token, ended.settle) {
                let mut ends = self.ends.lock().unwrap_or_else(|e| e.into_inner());
                if ends.len() >= self.config.settle_held_cap.max(1) {
                    ends.pop_first();
                }
                ends.insert(outer.clone(), stop);
            }
        }

        let mut out = Map::new();
        out.insert("action".to_string(), Value::String(action));
        if !stderr.is_empty() {
            out.insert("stderr".to_string(), Value::String(stderr));
        }
        if exit != 0 {
            out.insert("exit".to_string(), Value::from(exit));
        }
        out.insert("call_id".to_string(), Value::String(evaluated.call_id));
        if let Some(token) = token {
            out.insert(SETTLE.to_string(), Value::String(token));
        }
        Ok(Value::Object(out))
    }

    /// The Stop of a turn whose last command asks for its end (crate::turnend); None where nothing asks, where words that
    /// may be the owner's stand without an answer, and where this answer hands the agent something it has to read.
    fn turn_ends(&self, call: &DutyCall<'_>, payload: &Object, notes: &[String], chat_dir: &std::path::Path) -> Option<Ended> {
        use crate::turnend::{self, Asked};
        if payload.get("agent_id").is_some_and(json::truthy) {
            return None;
        }
        let session = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
        let settings = self.host.live_settings();
        if !turnend::on(&settings) {
            return None;
        }
        let waiting = || self.turn_end_waiting.lock().unwrap_or_else(|e| e.into_inner());
        let config = self.host.config();
        let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
        let refused_before = match tool {
            "Bash" => match turnend::asked(&turnend::written(&config.state_root, payload)?) {
                Asked::No => return None,
                Asked::Hidden(why) => return Some(Ended::going_on(format!("[fleet] This turn goes on: {why}."))),
                Asked::End if turnend::inside_script(payload) => {
                    waiting().mark_script(session, payload);
                    return None;
                }
                Asked::End => waiting().refused(session, payload),
            },
            "Poll" | "REPL" => waiting().take_script(session, payload)?,
            _ => return None,
        };
        if turnend::hands_rows(notes) || turnend::brings_more(payload) {
            return None;
        }
        let seat = self.resolve_seat(call, payload, call.seat());
        // Check before asking Stop: its second refusal is deliberately waived, even when no reply has gone out.
        let Some(turn) = crate::settle::owner_provenance::StopTurn::read(payload, &settings)
            .filter(|t| t.answered() || t.restartable(&config.global_dir, &settings)) else {
            return Some(Ended::going_on("[fleet] This turn goes on: its words may be the owner's, and no answer stands in it yet. Answer them in full, then end it the same way.".to_owned()));
        };
        let store = || fleetd_chat::store::resolve_chat_store(&config.global_dir, Some((chat_dir, config.front_state_root())));
        if let Some(id) = seat.as_deref().and_then(|name| turn.unanswered_chat(name, store)) {
            return Some(Ended::going_on(format!("[fleet] This turn goes on: the owner's chat row {id} has no answer. Reply to that row or answer in full here, then end the turn.")));
        }
        if turnend::has_goal(&config.global_dir, &settings, payload, session)
            && !seat.is_some_and(|seat| turnend::watched(&config.global_dir, &seat, &self.proc_root))
        {
            return Some(Ended::going_on(turnend::GOAL_LIES_STILL.to_owned()));
        }
        let stop = turnend::stop_payload(payload, refused_before);
        let mut request = call.request.clone();
        request.remove("attempt");
        request.insert("event".into(), json!(Event::Stop.as_str()));
        request.insert("payload".into(), Value::Object(stop.clone()));
        // A Stop nobody could answer ends nothing: the agent ends the turn itself, as before.
        let answer = self.handle_policy(&DutyCall { request: &request, op: call.op, caller: call.caller, roster: call.roster, deadline: call.deadline }).ok()?;
        let text = |key: &str| answer.get(key).and_then(Value::as_str).unwrap_or("");
        let held = turnend::held(text("action"), text("stderr"), answer.get("exit").and_then(Value::as_i64).unwrap_or(0));
        if held.is_some() {
            waiting().mark_refused(session, payload);
        } else {
            waiting().clear(session);
        }
        Some(Ended {
            goes_on: held.map(|why| format!("[fleet] This turn goes on: {why}")),
            settle: answer.get(SETTLE).and_then(Value::as_str).map(str::to_owned),
            stop,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit_policy(
        &self,
        call: &DutyCall<'_>,
        canonical_event: Event,
        norm_payload: crate::payload::Payload,
        proved: Option<&str>,
        call_id: String,
        action: &str,
        stderr: &str,
        exit: i64,
        denied_flag: bool,
        after: Vec<crate::effects::ValidatedEffect>,
        friction: crate::settle::friction::Tally,
        carried: Carried,
    ) -> Result<Option<String>, String> {
        // The answer-commit records are written now; the after-work is staged, never run here: the front settles it once
        // it has written this answer, and drops it when the write fails (Duty::settled). A body that ends past its
        // deadline was already answered hook_deadline, so it commits, observes, and stages nothing — except rolling back
        // any `answer_held` notes that `answer_limit::fit` already took or prepared for delivery on this call.
        let rollback = |after: &[crate::effects::ValidatedEffect]| {
            let env = self.record_env();
            for effect in after.iter().filter(|e| e.op == crate::answer_limit::HELD) {
                crate::answer_limit::settle(env.state_root, effect);
            }
        };
        if call.left().is_zero() {
            rollback(&after);
            return Ok(None);
        }
        Ok(Some({
            let refused = if exit == 2 { Some(stderr.to_string()) } else { denied(action) };
            let seat = self.resolve_seat(call, &norm_payload, proved);
            let at = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            let settlement = Settlement {
                call_id,
                event: canonical_event,
                payload: norm_payload,
                action: action.to_string(),
                stderr: stderr.to_string(),
                exit,
                denied: denied_flag,
                at,
                after,
                friction,
                chat_name: carried.chat_name,
                chat_dir: carried.chat_dir,
                canonical: crate::settle::runtime_session::canonical_of(call.caller),
                held_notes: carried.held_notes,
            };
            // Settlement runs after the answer is written. A verified owner message must
            // already be on disk at that point, not just queued for after-work.
            if canonical_event == Event::UserPromptSubmit && !denied_flag && !crate::settle::blocks(action, exit) {
                let live_settings = self.host.live_settings();
                let env = crate::settle::record::Env { settings: &live_settings, ..self.record_env() };
                if let Err(why) = crate::settle::ownerwords::record(&env, &settlement, false) {
                    rollback(&settlement.after);
                    return Err(why);
                }
            }
            // The seat's event goes to its observer (a hand-over: the memo writer runs on its own thread, after this answer).
            if let Some(observer) = &self.observer {
                self.observe(observer, call, canonical_event, &settlement.payload, seat.as_deref(), refused.clone());
            }
            if let Some(on_event) = &self.event_observer {
                on_event(canonical_event.as_str(), &settlement.payload);
            }
            crate::settle::committed(&self.record_env(), &settlement);
            self.stage(settlement, seat, refused, carried.hint)
        }))
    }

    /// Hold one answer's settlement until the front has tried to write it; the token goes in the answer.
    pub(super) fn stage(
        &self, settlement: Settlement, seat: Option<String>, refused: Option<String>,
        hint: Option<crate::settle::prompt::HintReservation>,
    ) -> String {
        let token = self.host.next_call_id();
        let mut afterfx_key = None;
        if self.journal_on() {
            let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
            *self
                .afterfx_staged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(key.clone())
                .or_insert(0) += 1;
            afterfx_key = Some(key.clone());
            let _append = self.afterfx_journal.read().unwrap_or_else(|e| e.into_inner());
            let _ = self.journal_afterfx(&self.journal_root(), &key, &token, &settlement);
        }
        let mut held = self.staged.lock().unwrap_or_else(|e| e.into_inner());
        held.push_back((token.clone(), settlement, seat, refused, afterfx_key, hint));
        let cap = self.config.settle_held_cap.max(1);
        let mut evicted = 0;
        let mut evicted_keys = Vec::new();
        while held.len() > cap {
            let (_, _, _, _, afterfx_key, _) = held.pop_front().expect("len checked");
            if let Some(key) = afterfx_key {
                evicted_keys.push(key);
            }
            evicted += 1;
        }
        drop(held);
        // An evicted entry's journal row stays open for the drain (settle_journaled is the
        // token-known path): its staged hold lifts with the entry.
        for key in evicted_keys {
            self.unstage_afterfx(&key);
        }
        if evicted > 0 {
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_evicted += evicted;
        }
        token
    }

    pub(super) fn settle_delivered(&self, settlement: &Settlement, token: &str, seat: Option<&str>, refused: Option<&str>) {
        let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
        let root = self.journal_root();
        let journaled = self.journal_on();
        // `after_done` first: a drain replay can complete this key without ever claiming
        // `after_seen` (its done row seeds the ring only at the next scan) — completed work is a
        // repeat, never a second apply.
        if self.after_done(&key) || !self.first_after(&key) {
            // Already attempted or completed this process: a completed key whose terminal row
            // never landed (crash between apply and mark) is healed; an open key belongs to its
            // pending/fail rows and the next drain.
            if journaled && self.after_done(&key) {
                let _ = self.mark_afterfx(&root, &key, token, "done", Some("already settled"));
            }
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_repeat += 1;
            return;
        }
        let held = loop {
            match self.claim_afterfx(&key) {
                AfterfxClaim::Held(held) => break held,
                AfterfxClaim::Waited => {
                    if self.after_done(&key) {
                        if journaled {
                            let _ = self.mark_afterfx(&root, &key, token, "done", Some("already settled"));
                        }
                        self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_repeat += 1;
                        return;
                    }
                }
            }
        };
        let outcome = self.run_after_work(settlement, seat);
        let marking = fleetd_infra::time::thread_cpu();
        // The terminal mark is a shared journal append: a compaction (exclusive) never drops it between its read and its
        // replace, and marks of other calls never wait on this one.
        let apply = self.afterfx_journal.read().unwrap_or_else(|e| e.into_inner());
        match outcome {
            AfterOutcome::Settled => {
                self.note_after_done(&key);
                if journaled {
                    let _ = self.mark_afterfx(&root, &key, token, "done", None);
                }
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).settled += 1;
            }
            AfterOutcome::Conflict(why) => {
                self.note_after_done(&key);
                if journaled {
                    let _ = self.mark_afterfx(&root, &key, token, "conflict", Some(&why));
                }
                let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                st.settled += 1;
                st.after_failed += 1;
            }
            AfterOutcome::Failed(why) => {
                if journaled {
                    let settings = self.host.live_settings();
                    let cap = crate::settle::afterfx::attempts_cap(&settings);
                    let prev_attempts = {
                        let mut map_opt = self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner());
                        if map_opt.is_none() {
                            let sc = crate::settle::afterfx::scan(&root);
                            let mut m = HashMap::new();
                            for k in &sc.open {
                                if let Some(st) = sc.keys.get(k) {
                                    if st.attempts > 0 {
                                        m.insert(k.clone(), st.attempts);
                                    }
                                }
                            }
                            *map_opt = Some(m);
                        }
                        map_opt.as_ref().and_then(|m| m.get(&key).copied()).unwrap_or(0)
                    };
                    let attempts = prev_attempts + 1;
                    if attempts >= cap {
                        let _ = self.mark_afterfx(&root, &key, token, "conflict", Some(&why));
                        if let Some(m) = self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            m.remove(&key);
                        }
                    } else {
                        let _ = self.fail_afterfx(&root, &key, token, attempts, &why, settlement);
                        if let Some(m) = self.afterfx_open_attempts.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            m.insert(key.clone(), attempts);
                        }
                        self.afterfx_retry_owed.fetch_add(1, Ordering::Relaxed);
                        // Arm retry backoff if not already armed so `maybe_drain_afterfx` does not
                        // immediately re-scan the entire journal 2 s later for a row that just failed.
                        let now_i = Instant::now();
                        let retry_policy = self.config.afterfx_retry;
                        let mut last = self.afterfx_last.lock().unwrap_or_else(|e| e.into_inner());
                        let wm = last.entry(root.clone()).or_default();
                        if wm.next_retry_at.is_none() {
                            let backoff = retry_policy.arm_backoff(wm.retry_backoff);
                            wm.retry_backoff = Some(backoff);
                            wm.next_retry_at = Some(now_i + backoff);
                        }
                        if !wm.tracked_bytes_init {
                            if let Ok(meta) = std::fs::metadata(crate::settle::afterfx::path(&root)) {
                                wm.tracked_bytes = meta.len();
                                wm.tracked_bytes_init = true;
                                wm.tracked_mtime = meta.modified().ok();
                            }
                        }
                    }
                }
                let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
                st.settled += 1;
                st.after_failed += 1;
            }
        }
        drop(apply);
        // The slot frees only now — after the terminal mark — so a same-key waiter wakes to the
        // finished outcome, never a half-settled key.
        drop(held);
        // The seat's measured mood is noted once per delivered answer, whatever the after-work's
        // outcome or retry — it is the answer's own fact, not the journaled work's (a drain replay
        // carries no seat and notes none).
        fleetd_infra::dutyio::book("settle:mark", None, marking);
        if let Some(seat) = seat {
            let env = self.record_env();
            let _mood = fleetd_infra::dutyio::Part::new("settle:mood");
            crate::facts::mood::note_measured_mood(env.global_dir, seat, settlement.event.as_str(), refused, &settlement.call_id, settlement.at);
        }
    }

    pub(super) fn run_after_work(&self, settlement: &Settlement, seat: Option<&str>) -> AfterOutcome {
        let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
        let mut conflicts = 0u64;
        if !settlement.after.is_empty() {
            match fleetd_infra::dutyio::spent("settle:effects", || self.host.apply_after(&key, &settlement.after, &crate::settle::owns)) {
                Err(why) => return AfterOutcome::Failed(why),
                Ok(ran) => {
                    if ran.failed > 0 {
                        return AfterOutcome::Failed(format!("{} after-effect(s) failed", ran.failed));
                    }
                    conflicts = ran.conflicts;
                }
            }
            if !settlement.denied {
                if let Some(seat) = seat {
                    let global_dir = &self.host.config().global_dir;
                    for eff in &settlement.after {
                        if eff.op == "mark_scope_note" {
                            if let Some(steer) = eff.args.get("steer").and_then(Value::as_str) {
                                crate::facts::lane_stop::mark_seat_heard(global_dir, seat, steer, settlement.at);
                            }
                        }
                    }
                }
            }
        }
        let part = fleetd_infra::dutyio::Part::new("settle:turn");
        self.slice_turn(settlement);
        self.aftlog_stop(settlement, seat);
        self.second_time_stop(settlement);
        drop(part);
        // The live settings, not the start's: a key set while the front runs reaches the records of the next call.
        let live_settings = self.host.live_settings();
        let env = crate::settle::record::Env { settings: &live_settings, ..self.record_env() };
        let part = fleetd_infra::dutyio::Part::new("settle:after");
        let turn_closed = crate::settle::after(&env, settlement);
        drop(part);
        if turn_closed || (settlement.event == Event::StopFailure && !settlement.payload.get("agent_id").is_some_and(crate::facts::truthy)) {
            if let Some(chat) = self.host.config().chat.as_ref() {
                if let Some(who) = seat.or(settlement.canonical.as_deref()).or(settlement.chat_name.as_deref()) {
                    let current = fleetd_seats::record::current_name(env.global_dir, env.state_root, who.to_owned());
                    chat.0.notify_idle(&current);
                    if current != who {
                        chat.0.notify_idle(who);
                    }
                }
            }
        }
        crate::settle::notary::record(env.global_dir, &live_settings, settlement, seat);
        let part = fleetd_infra::dutyio::Part::new("settle:record");
        let record = crate::settle::record::with_git_bin(
            self.host.config().git_bin.as_deref(),
            || crate::settle::rung_writes(&env, settlement, Some(&key)),
        );
        drop(part);
        let reset_conv = match settlement.event {
            Event::SessionStart if settlement.after.iter().any(|e| e.op == "sessionstart_boundary") => true,
            Event::PostCompact | Event::PreCompact => !crate::settle::blocks(&settlement.action, settlement.exit),
            _ => false,
        };
        if reset_conv && !settlement.payload.get("agent_id").is_some_and(crate::facts::truthy) {
            if let Some(session) = settlement.payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.adapters.agy_forget_conversation(session);
            }
        }
        if let Err(why) = record {
            AfterOutcome::Conflict(format!("the settlement's record did not commit: {why}"))
        } else if conflicts > 0 {
            AfterOutcome::Conflict(format!("{conflicts} after-effect(s) conflicted"))
        } else {
            AfterOutcome::Settled
        }
    }

    /// What a settlement's records read besides the call: the global dir, the effective settings, the host's home.
    pub(super) fn record_env(&self) -> crate::settle::record::Env<'_> {
        let config = self.host.config();
        crate::settle::record::Env {
            global_dir: &config.global_dir,
            state_root: self.state_root.as_deref().unwrap_or(&config.global_dir),
            settings: &config.settings,
            home: config.environ.get("HOME").map(String::as_str),
        }
    }

    /// Whether this call's after-work has not run yet, marking it run: one invocation settles once, whether its answer
    /// was written here twice (a redial of one attempt) or made elsewhere (`hook.after`). Keyed by [`crate::settle::settle_key`]
    /// (the claims call id and its payload's digest), so two distinct calls that share a turn-constant call id settle
    /// twice while a true retry settles once. Bounded by `after_seen_cap`; the after-work keeps no receipt of its own.
    pub(super) fn first_after(&self, call_id: &str) -> bool {
        let mut seen = self.after_seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.insert(call_id, self.config.after_seen_cap)
    }

    pub(super) fn handle_after(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let req = call.request;
        let invalid = || {
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_only_invalid += 1;
            Refusal::with("invalid_request", "hook.after requires event, payload, env, answer, at, call_id")
        };
        let event = req.get("event").and_then(Value::as_str);
        let payload = req.get("payload").and_then(Value::as_object);
        let answer = req.get("answer").and_then(Value::as_object);
        let at = req.get("at").filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|f| f.is_finite());
        let call_id = req.get("call_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let env_ok = req.get("env").is_some_and(Value::is_object);
        let cwd_ok = req.get("cwd").is_none_or(|v| v.is_null() || v.is_string());
        let (Some(event), Some(payload), Some(answer), Some(at), Some(call_id)) = (event, payload, answer, at, call_id)
        else {
            return Err(invalid());
        };
        if !(env_ok && cwd_ok) {
            return Err(invalid());
        }
        let Some(event) = event.parse::<Event>().ok().filter(|e| crate::settle::EVENTS.contains(e)) else {
            return Err(Refusal::with("not_settled", event.to_string()));
        };
        let action = answer.get("action").and_then(Value::as_str).unwrap_or("").to_string();
        let exit = answer.get("exit").and_then(Value::as_i64).unwrap_or(0);
        let mut payload = crate::payload::Payload::from(payload.clone());
        payload.entry("hook_event_name").or_insert_with(|| Value::String(event.as_str().to_string()));
        let settlement = Settlement {
            call_id: call_id.to_string(),
            event,
            payload,
            stderr: answer.get("stderr").and_then(Value::as_str).unwrap_or("").to_string(),
            action,
            exit,
            denied: false,
            at,
            after: Vec::new(),
            friction: Default::default(),
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        let global_dir = self.host.config().global_dir.clone();
        let state_root = self.state_root.clone().unwrap_or_else(|| global_dir.clone());
        let settings = self.host.config().settings.clone();
        let home = self.host.config().environ.get("HOME").cloned();
        // Same key as `settle`: an answer made elsewhere settles by its call id and payload digest (crate::settle::settle_key).
        let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
        let mut seen = self.after_seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.contains(&key) {
            drop(seen);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_only_duplicate += 1;
            return Ok(json!({"duplicate": true}));
        }
        let on_event = self.event_observer.clone();
        let slice_turn = self.slice_turn.clone();
        if self
            .after_pool
            .try_submit(AfterLane::Short, move || {
                run_slice_turn(slice_turn.as_ref(), &global_dir, &settings, &settlement);
                let env = crate::settle::record::Env {
                    global_dir: &global_dir,
                    state_root: &state_root,
                    settings: &settings,
                    home: home.as_deref(),
                };
                crate::settle::records(&env, &settlement);
                if let Some(on_event) = on_event {
                    on_event(event.as_str(), &settlement.payload);
                }
            })
            .is_err()
        {
            return Err(Refusal::with("work_saturated", "hook after short queue is saturated"));
        }
        seen.insert(&key, self.config.after_seen_cap);
        drop(seen);
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).after_only += 1;
        Ok(json!({}))
    }

}

/// A turn's Stop, asked with the command that ends it.
struct Ended {
    /// What keeps the turn open, told beside the command; None: it ends.
    goes_on: Option<String>,
    settle: Option<String>,
    stop: Object,
}

impl Ended {
    fn going_on(why: String) -> Self {
        Self { goes_on: Some(why), settle: None, stop: Object::new() }
    }
}
