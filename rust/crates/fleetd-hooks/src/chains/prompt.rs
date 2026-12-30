use super::*;

impl ProductionRuleHost {
    pub(super) fn monitor_truncated_owner_wake(&self, call: &Call, prompt: &str, rendered_seat: Option<&str>) -> Option<String> {
        let sidechain = ["agent_id", "agentId", "isSidechain"]
            .iter()
            .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy));
        if sidechain || !prompt.trim_start().starts_with("<task-notification>") {
            return None;
        }
        let seat = rendered_seat.map(str::to_owned).or_else(|| self.call_seat(call));
        let chat_settings = fleetd_chat::settings::Settings::new(&self.config.global_dir);
        let recover = |line: &str, label: &str| -> Option<String> {
            let chat_at = line.find("[fleet chat").or_else(|| line.find("[fab chat"))?;
            let (_, after_bracket) = line[chat_at..].split_once("] ")?;
            let (_, after_sender) = after_bracket.split_once(": ")?;
            let hdr = fleetd_chat::names::owner_header(after_sender);
            if hdr.is_empty() {
                return None;
            }
            let short_id = hdr.strip_prefix(fleetd_chat::names::OWNER_HEADER)?.strip_suffix(") ")?;
            let seen_prefix = &after_sender[hdr.len()..];
            let (speaker, shown) = fleetd_chat::ownerproof::wake_whole(&chat_settings, short_id, seen_prefix, seat.as_deref())?;
            Some(format!("[fleet chat whole \u{2014} {label}] {speaker}: {hdr}{shown}"))
        };
        let mut recovered = Vec::new();
        let mut blocks = prompt;
        while let Some(start) = blocks.find("<task-notification>") {
            let inner = &blocks[start + "<task-notification>".len()..];
            let (block, next_blocks) = match inner.find("</task-notification>") {
                Some(end) => (&inner[..end], &inner[end + "</task-notification>".len()..]),
                None => (inner, ""),
            };
            blocks = next_blocks;
            let before = recovered.len();
            let mut rest = block;
            while let Some(open) = rest.find("<event") {
                let after_tag = &rest[open + 6..];
                let Some(gt) = after_tag.find('>') else { break };
                let attrs = &after_tag[..gt];
                let body_start = &after_tag[gt + 1..];
                if !attrs.is_empty() && !attrs.starts_with(char::is_whitespace) {
                    rest = body_start;
                    continue;
                }
                let (ev, next) = match body_start.find("</event>") {
                    Some(end) => (&body_start[..end], &body_start[end + 8..]),
                    None => (body_start, ""),
                };
                rest = next;
                for ev_line in ev.lines() {
                    if let Some(trimmed) = ev_line.trim().strip_suffix("...(truncated)") {
                        let decoded = unescape_xml(strip_partial_xml_entity(trimmed));
                        recovered.extend(recover(&decoded, "Monitor cut the event above"));
                    }
                }
            }
            if recovered.len() == before && !block.contains("<result>") {
                let status = block
                    .split_once("<status>")
                    .and_then(|(_, r)| r.split_once("</status>"))
                    .map(|(s, _)| s.trim())
                    .unwrap_or("");
                let summary = block
                    .split_once("<summary>")
                    .and_then(|(_, r)| r.split_once("</summary>"))
                    .map(|(s, _)| s)
                    .unwrap_or("");
                if matches!(status, "" | "completed") && (summary.starts_with("Background command ") || summary.contains("chat wait")) {
                    if let Some(path) = block
                        .split_once("<output-file>")
                        .and_then(|(_, r)| r.split_once("</output-file>"))
                        .map(|(p, _)| p.trim())
                        .filter(|p| !p.is_empty())
                    {
                        let path = unescape_xml(path);
                        if let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(Path::new(&path), 64 * 1024, false) {
                            for line in String::from_utf8_lossy(&bytes).lines() {
                                let trimmed = line.trim();
                                if trimmed.starts_with("[fleet chat ") || trimmed.starts_with("[fab chat ") {
                                    recovered.extend(recover(trimmed, "background wait output"));
                                }
                            }
                        }
                    }
                }
            }
        }
        (!recovered.is_empty()).then(|| recovered.join("\n"))
    }

    /// The line a seat hears when its inbox Monitor timed out after a quiet window (`waiters::Arm::quiet`).
    pub(super) fn quiet_beacon(&self, prompt: &str, seat: Option<&str>) -> Option<String> {
        let rows = crate::settle::prompt::beacon_timeout_rows(prompt)?;
        let seat = seat?;
        let global = &self.config.global_dir;
        let register = fleetd_seats::record::Register::new(self.config.front_state_root().join("seats"), global.join("seats")).with_global_dir(global.clone());
        let names = fleetd_seats::recipe::arm_names(&register.get_map(seat).ok().flatten()?);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let settings = self.live_settings.current();
        fleetd_seats::wake::waiters::beacon_arm(&names, seat, &|k| settings.get(k).or_else(|| crate::facts::catalog_default(k)).cloned()).quiet(rows)
    }

    pub(super) fn enrich_user_prompt_submit(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        staged_notes: &mut Vec<String>,
        agy_carry_remaining: Option<usize>,
        deadline: Option<Instant>,
    ) -> Result<crate::settle::prompt::Rendered, EvaluationError> {
        let prompt = call
            .payload()
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("");
        let seat = self.call_seat(call);
        let has_cwd = call
            .payload()
            .get("cwd")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let project = self
            .lane
            .project_of(call.payload())
            .or_else(|| if has_cwd { None } else { seat.as_deref().and_then(|s| self.seat_project(s)) });
        let mut rendered = crate::settle::prompt::Rendered {
            words: call.harness_words().clone(),
            project: project.clone(),
            has_project: true,
            seat,
            ..Default::default()
        };
        // Ahead of the enrichment gate: a timeout that comes in one prompt with a helper's report passes that gate.
        if !self.is_stamped_machine(call) {
            judgment.notes.extend(self.quiet_beacon(prompt, rendered.seat.as_deref()));
        }

        // The seat's own lookup (crate::lookup) runs whatever the gates below say of fleet's prose: it is the seat's.
        let mut looked = self.seat_lookup(call, prompt, rendered.seat.as_deref(), deadline).and_then(|l| {
            rendered.lookup = Some(l.outcome.to_owned());
            l.note
        });

        let inject_enabled = self
            .config
            .settings
            .get("inject.enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let posture_budget: usize = 640;
        if !self.prompt_enrichment_allowed(call, prompt, inject_enabled) {
            let no_ending = fleetd_infra::seatkeeps::of_value(self.live_settings().get(fleetd_infra::seatkeeps::KEY), rendered.seat.as_deref())
                .is_some_and(|kept| !kept.contains("posture"));
            if !no_ending && (!self.is_stamped_machine(call) || self.is_helper_prompt(call)) {
                let session = call.payload().get("session_id").and_then(Value::as_str);
                let ending = crate::prompt_lanes::ending_lane(
                    &self.config.global_dir,
                    &self.config.settings,
                    call.peer_environ().unwrap_or(&self.config.environ),
                    rendered.seat.as_deref(),
                    session,
                    || {
                        use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
                        match hook_prompt(call.payload(), prompt, &self.config.global_dir, &self.config.settings) {
                            HookPrompt::Owner => crate::prompt_lanes::Arrival::Present,
                            HookPrompt::Unwritten => crate::prompt_lanes::Arrival::Pending,
                            HookPrompt::Other => crate::prompt_lanes::Arrival::Passive,
                        }
                    },
                    || {
                        let home = self.config.environ.get("HOME").map(String::as_str);
                        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
                        crate::settle::prompt::heard_ending(&seen_dir, session.unwrap_or_default())
                    },
                    || crate::away_ending::owner_quiet(&self.config.global_dir, &self.config.settings, call.payload(), rendered.seat.as_deref(), UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)),
                    self.ending_budget(),
                    call.payload().get("fleet_helper_agent").is_some(),
                );
                rendered.posture_ending = ending.memo;
                rendered.posture_over_budget = ending.over_budget;
                rendered.ending_short = ending.short;
                if let Some(lane) = ending.block {
                    rendered.posture = lane.len();
                    rendered.ending = Some(lane.clone());
                    judgment.notes.push(lane);
                }
            }
            if inject_enabled && !self.is_stamped_machine(call) && !crate::settle::prompt::bg_result(prompt) {
                let chat_dir = self.call_chat_dir(call.peer_environ().unwrap_or(&self.config.environ));
                let notice = crate::prompt_lanes::posture_lane_with_canonical(&self.config.global_dir, Some(&chat_dir), usize::MAX);
                if let Some(wish) = self.filter_posture_notice(call, prompt, notice, true, &mut rendered) {
                    rendered.posture += wish.len();
                    judgment.notes.insert(0, wish);
                }
            }
            if inject_enabled
                && !self.is_stamped_machine(call)
                && !crate::settle::prompt::bg_result(prompt)
            {
                self.deliver_post_compact_rules(
                    call,
                    prompt,
                    project.as_deref(),
                    agy_carry_remaining,
                    true,
                    judgment,
                    staged_notes,
                    &mut rendered,
                )?;
            }
            if !crate::settle::prompt::bg_result(prompt) {
                rendered.room_bundle = self.turn_room_bundle(call, rendered.seat.as_deref(), &BTreeSet::new());
            }
            judgment.notes.extend(looked);
            return Ok(rendered);
        }
        let max_bytes = self.config.setting_usize("inject.max_bytes", 200);
        let reflex_budget: usize = 840;
        let state_budget: usize = 400;
        let mut pinned_cfg = self.effective_pinned_config();
        let jit_budget: usize = 3200;
        let inject_cfg = &self.config.inject_config;
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let session = call.payload().get("session_id").and_then(Value::as_str);
        let session_str = session.unwrap_or("");
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
        let kept = crate::inject_format::keeps(
            &self.config.settings,
            self.live_settings().get(fleetd_infra::seatkeeps::KEY),
            environ,
            home,
            rendered.seat.as_deref(),
        );
        let keep = |kind: &str| kept.keeps(kind);
        let prompt_budget = if pinned_cfg.pinned_budget > crate::pinned::DEFAULT_PINNED_BUDGET {
            0
        } else {
            crate::inject_format::PROMPT_BUDGET
        };

        let cwd = call.payload().get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let is_agy = call
            .payload
            .get("conversationId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let agy_checkpoint = is_agy
            .then(|| crate::adapters::agy_transcript_checkpoint(&call.payload))
            .flatten();
        let heard_state = session
            .filter(|s| !s.is_empty())
            .map(|sid| crate::settle::prompt::heard_pinned(&seen_dir, sid));
        let compact_epoch = session
            .filter(|s| !s.is_empty())
            .is_some_and(|sid| crate::settle::prompt::is_compact_epoch(&seen_dir, sid));
        let compact_pending = compact_epoch && !matches!(heard_state, Some(Ok(Some(_))));
        let agy_checkpoint_pending = match agy_checkpoint {
            Some(crate::adapters::AgyTranscriptCheckpoint::Unread) => true,
            Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint: Some(cp),
                ..
            }) if cp > 0 => !matches!(
                heard_state,
                Some(Ok(Some(ref prior))) if prior.pinned_checkpoint_covered(cp)
            ),
            Some(crate::adapters::AgyTranscriptCheckpoint::Read { .. }) => matches!(
                heard_state,
                Some(Ok(Some(ref prior))) if prior.checkpoint_crossed(agy_checkpoint)
            ),
            None => false,
        };
        let post_compact = compact_pending || agy_checkpoint_pending;
        let static_loaded = if !post_compact && keep("store") {
            let live = self.live_settings();
            Some(crate::static_notes::StaticLoaded::load(
                &self.config.global_dir,
                self.config.front_state_root(),
                &live,
                environ,
                rendered.seat.as_deref(),
                cwd,
                is_agy,
            ))
        } else {
            None
        };
        let mut pinned_block: Option<(String, String)> = None;
        let mut pinned_delivered_ids: Vec<String> = Vec::new();
        let mut pinned_in_context = false;
        if keep("store") {
            if let Some(mut lane) = self.lane.build_pinned_lane(project.as_deref()) {
                if let Some(ref loaded) = static_loaded {
                    let mut kept_always = Vec::with_capacity(lane.always.len());
                    for entry in lane.always {
                        if loaded.covers(&entry.id, &entry.gloss, &entry.statement) {
                            rendered.withheld_static.push(format!("{}:{}", entry.etype, entry.id));
                            rendered.in_context = rendered.in_context.saturating_add(1);
                            pinned_in_context = true;
                        } else {
                            kept_always.push(entry);
                        }
                    }
                    lane.always = kept_always;
                }
                if prompt_budget > 0 {
                    crate::pinned::order_by_prompt(&mut lane.always, prompt);
                    pinned_cfg.pinned_budget = crate::inject_format::prompt_pinned_budget(
                        &self.config.settings,
                        prompt_budget,
                        pinned_cfg.pinned_budget,
                    );
                }
                let mut admitted = pinned_admission(&lane, &[], &pinned_cfg)
                    .map_err(|e| EvaluationError::Failed(format!("pinned admission: {e}")))?;
                if prompt_budget > 0 {
                    admitted.by_prompt = true;
                }
                let delivered_ids: Vec<String> = admitted
                    .plan
                    .iter()
                    .filter(|item| {
                        item.delivered && matches!(item.kind, PlanKind::Entry | PlanKind::GateEarned | PlanKind::Gate)
                    })
                    .filter_map(|item| item.typed_id.clone())
                    .collect();
                let lines = render_pinned(&admitted, &pinned_cfg);
                if !lines.is_empty() {
                    let text = lines.join("\n");
                    let deferred_by_carry = agy_carry_remaining.is_some_and(|room| text.len() > room);
                    if !deferred_by_carry {
                        let digest = crate::settle::prompt::pinned_digest(&text);
                        let notice = crate::settle::owner_provenance::opens_a_machine_envelope(prompt);
                        let (once_per_context, cadence) = self.pinned_delivery_policy();
                        let already_heard = once_per_context
                            && session
                                .filter(|s| !s.is_empty())
                                .is_some_and(|sid| {
                                    match heard_state.as_ref() {
                                        Some(Ok(Some(prior))) if prior.checkpoint_crossed(agy_checkpoint) => {
                                            let _removed_seen = crate::sessionstart::forget_seen_only(
                                                &self.config.global_dir,
                                                &self.config.settings,
                                                home,
                                                sid,
                                            );
                                            false
                                        }
                                        Some(Ok(Some(prior))) => prior.is_fresh(&digest, cadence, notice),
                                        _ => false,
                                    }
                                });
                        if already_heard {
                            pinned_in_context = true;
                            rendered.in_context = rendered.in_context.saturating_add(delivered_ids.len());
                        } else {
                            if let Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                                latest_checkpoint,
                                latest_step,
                                ..
                            }) = agy_checkpoint
                            {
                                rendered.pinned_checkpoint = latest_checkpoint.filter(|t| *t > 0);
                                rendered.pinned_step = latest_step.filter(|t| *t >= 0);
                            }
                            rendered.fired.extend(delivered_ids.iter().cloned());
                            pinned_delivered_ids = delivered_ids;
                            pinned_block = Some((text, digest));
                        }
                    }
                }
            }
        }

        let mut jit_block: Option<String> = None;
        let mut jit_bare: Option<String> = None;
        let mut jit_candidate_lines: Vec<(String, String, String)> = Vec::new();
        if keep("store") && !prompt.trim().is_empty() {
            if let (Some(store_dir), Some(now)) = (self.config.store_dir.as_deref(), UtcTimestamp::now()) {
                let store_wall = crate::heldwall::step_wall(
                    crate::heldwall::STORE_WALL_MS,
                    call.deadline(),
                );
                let store_dir_owned = store_dir.to_path_buf();
                let prompt_owned = prompt.to_string();
                let proj_owned = project.clone();
                let now_f64 = now.as_unix_f64();
                let (_, fresh_hits) = crate::heldwall::store_step().run(session_str, store_wall, move || {
                    fleetd_store::store_jit::resolve_prompt_scored_at(
                        &store_dir_owned,
                        &prompt_owned,
                        proj_owned.as_deref(),
                        now_f64,
                        fleetd_store::store_jit::resolve_prompt_cap(&store_dir_owned),
                    )
                });
                let mut hits = crate::heldwall::store_step().take_carried(session_str).unwrap_or_default();
                let carried_ids: BTreeSet<(String, String)> = hits
                    .iter()
                    .map(|(e, _)| (e.entry_type.clone(), e.id.clone()))
                    .collect();
                if let Some(fresh) = fresh_hits {
                    for pair in fresh {
                        if !carried_ids.contains(&(pair.0.entry_type.clone(), pair.0.id.clone())) {
                            hits.push(pair);
                        }
                    }
                }
                if !hits.is_empty() {
                    let prior_jit = session
                        .map(|sid| crate::settle::prompt::seen_jit(&seen_dir, sid))
                        .unwrap_or_default();
                    let mut text_by_id: BTreeMap<String, String> = BTreeMap::new();
                    let mut meta_by_id: BTreeMap<String, (String, f64, String)> = BTreeMap::new();
                    let mut jit_items: Vec<RankedItem> = Vec::new();
                    for (entry, score) in &hits {
                        let typed_id = format!("{}:{}", entry.entry_type, entry.id);
                        if static_loaded
                            .as_ref()
                            .is_some_and(|loaded| loaded.covers(&entry.id, &entry.gloss, &entry.statement))
                        {
                            rendered.withheld_static.push(typed_id);
                            continue;
                        }
                        let fp = crate::inject_format::entry_content_fp(entry);
                        let prior = prior_jit.get(&typed_id);
                        let prior_score = prior.map(|(s, _)| *s);
                        let prior_fp = prior.and_then(|(_, f)| f.as_deref());
                        if crate::inject_format::is_cooled(&self.config.settings, prior_score, prior_fp, *score, &fp) {
                            rendered.withheld_cooled.push(typed_id);
                            continue;
                        }
                        let already_in_context = prior_score.is_some()
                            && prior_fp.is_some_and(|f| f == fp.as_str());
                        if already_in_context {
                            rendered.in_context = rendered.in_context.saturating_add(1);
                            continue;
                        }
                        let text = crate::inject_format::render_jit_entry(
                            entry,
                            &self.config.settings,
                            false,
                        );
                        let bytes = text.len();
                        text_by_id.insert(entry.id.clone(), text);
                        meta_by_id.insert(entry.id.clone(), (typed_id.clone(), *score, fp));
                        jit_items.push(RankedItem {
                            lane: BudgetLane::Jit,
                            id: entry.id.clone(),
                            typed_id,
                            bytes,
                        });
                    }
                    if !jit_items.is_empty() {
                        let composed = compose_turn_budget(
                            &[],
                            &jit_items,
                            &BTreeSet::new(),
                            inject_cfg,
                        );
                        rendered.withheld_budget.extend(
                            composed
                                .cut
                                .iter()
                                .filter(|c| c.why != "duplicate")
                                .map(|c| match c.lane {
                                    BudgetLane::Reflex => crate::settle::firelog::reflex_id(&c.id),
                                    BudgetLane::Jit => c.typed_id.clone(),
                                }),
                        );
                        let mut jit_lines: Vec<String> = Vec::new();
                        let mut entries = Vec::new();
                        for item in composed.kept {
                            if let Some(line) = text_by_id.remove(&item.id) {
                                jit_lines.push(line);
                                entries.push(item);
                            }
                        }
                        // Fired, cooled and counted: what the lane's own fit says, by the words that go out.
                        let fit = crate::prompt_lanes::join_within_budget_kept(&jit_lines, jit_budget);
                        // A hit the byte budget leaves out is named (jit_alarm), never absent as if it had not matched.
                        // A budget of 0 is the lane switched off, which names nothing.
                        let over: Vec<String> = match &fit {
                            Some((_, kept)) => entries.iter().enumerate().filter(|(at, _)| !kept.iter().any(|(k, _)| k == at)).map(|(_, item)| item.typed_id.clone()).collect(),
                            None => Vec::new(),
                        };
                        rendered.withheld_budget.extend(over.iter().cloned());
                        for (at, said) in fit.into_iter().flat_map(|(_, kept)| kept) {
                            if let Some(item) = entries.get(at) {
                                rendered.fired.push(item.typed_id.clone());
                                rendered.jit_delivered.extend(meta_by_id.remove(&item.id));
                                jit_candidate_lines.push((item.id.clone(), item.typed_id.clone(), said));
                            }
                        }
                        jit_block = crate::prompt_lanes::join_within_budget(&jit_lines, jit_budget);
                        // The lines that say what was left out are not charged to the budget that left it out.
                        let said: Vec<String> = [budget_marker(&composed.cut, inject_cfg), jit_alarm(&over, jit_budget, inject_cfg)].into_iter().flatten().collect();
                        if !said.is_empty() {
                            jit_bare = jit_block.clone();
                            jit_block = Some(jit_block.into_iter().chain(said).collect::<Vec<_>>().join("\n"));
                        }
                    }
                }
            }
        }

        if inject_enabled {
            if let Some((ref p, _)) = pinned_block {
                if p.len() >= max_bytes {
                    pinned_block = None;
                } else if let Some(ref j) = jit_block {
                    // The line naming what was dropped never costs a delivered entry.
                    if p.len() + 1 + j.len() + 1 > max_bytes && jit_bare.as_ref().is_some_and(|b| p.len() + 1 + b.len() < max_bytes) {
                        jit_block = jit_bare.take();
                    } else if p.len() + 1 + j.len() + 1 > max_bytes {
                        pinned_block = None;
                        jit_block = None;
                    }
                }
            }
        }

        let aftlog_on = crate::aftlog::active(&self.live_settings());
        let mut whisper_block = session
            .filter(|s| aftlog_on && keep("aftlog") && !s.is_empty())
            .and_then(|sid| crate::aftlog::pending(&self.config.global_dir, sid));

        // 3. Reflex, owner posture (plus ghost-tip pilot), and bones state pulse lanes (`gap-prompt-lanes-every-harness`).
        let arrival_kind = crate::prompt_lanes::classify_prompt_arrival(call.payload(), prompt);
        // The guard that keeps refusing this seat (crate::refusaltell) leads the lane, inside the lane's own budget.
        let refusal_tell = keep("reflex")
            .then(|| self.refusal_tell(call, project.as_deref(), rendered.seat.as_deref(), session_str))
            .flatten()
            .filter(|t| t.line.len() <= reflex_budget);
        let (mut reflex_block, reflex_candidate_lines) = if keep("reflex") {
            let lead = refusal_tell.as_ref().map(|t| t.line.clone());
            let room = lead.as_ref().map_or(reflex_budget, |l| reflex_budget.saturating_sub(l.len() + 1));
            let heard_reflex = session
                .filter(|s| !s.is_empty())
                .map(|sid| crate::settle::prompt::seen_reflex(&seen_dir, sid))
                .unwrap_or_default();
            let (matched, items) = crate::prompt_lanes::reflex_lane_items_for_arrival(
                &self.config.global_dir,
                project.as_deref(),
                prompt,
                Some(arrival_kind),
                room,
                &heard_reflex,
            )
            .unzip();
            let block = match (lead, matched) {
                (Some(l), Some(m)) => Some(format!("{l}\n{m}")),
                (l, m) => l.or(m),
            };
            (block, items.unwrap_or_default())
        } else {
            (None, Vec::new())
        };
        let chat_dir = environ
            .get("FLEET_CHAT_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.config.chat.as_ref().map(|s| s.0.chat_dir().to_path_buf()));
        let mut ending_block: Option<String> = None;
        let posture_block = if keep("posture") || kept.by_seat() {
            let notice_block = crate::prompt_lanes::posture_lane_with_canonical(
                &self.config.global_dir,
                chat_dir.as_deref(),
                posture_budget,
            );
            // A budget of 0 turns the lane off, the wish with it.
            let notice_block = self.filter_posture_notice(call, prompt, notice_block, false, &mut rendered);
            let noticed = notice_block.is_some();
            let mut parts: Vec<String> = notice_block.into_iter().collect();
            // The ending and the ghost tip are the `posture` kind; the notice above is the away posture's safety line.
            if keep("posture") {
                let mut resolved_arrival: Option<crate::prompt_lanes::Arrival> = None;
                let ending = crate::prompt_lanes::ending_lane(
                    &self.config.global_dir,
                    &self.config.settings,
                    environ,
                    rendered.seat.as_deref(),
                    session,
                    || {
                        use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
                        let a = match hook_prompt(call.payload(), prompt, &self.config.global_dir, &self.config.settings) {
                            HookPrompt::Owner => crate::prompt_lanes::Arrival::Present,
                            HookPrompt::Unwritten => crate::prompt_lanes::Arrival::Pending,
                            HookPrompt::Other => crate::prompt_lanes::Arrival::Passive,
                        };
                        resolved_arrival = Some(a);
                        a
                    },
                    || crate::settle::prompt::heard_ending(&seen_dir, session_str),
                    || crate::away_ending::owner_quiet(&self.config.global_dir, &self.config.settings, call.payload(), rendered.seat.as_deref(), UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)),
                    self.ending_budget(),
                    call.payload().get("fleet_helper_agent").is_some(),
                );
                rendered.posture_ending = ending.memo;
                rendered.posture_over_budget = ending.over_budget;
                ending_block = ending.block.or(ending.short.filter(|_| noticed));
                if crate::ghosttip::enabled(&self.config.settings, rendered.seat.as_deref()) {
                    let passive = resolved_arrival.unwrap_or_else(|| {
                        use crate::settle::owner_provenance::{hook_prompt, HookPrompt};
                        match hook_prompt(call.payload(), prompt, &self.config.global_dir, &self.config.settings) {
                            HookPrompt::Owner => crate::prompt_lanes::Arrival::Present,
                            HookPrompt::Unwritten => crate::prompt_lanes::Arrival::Pending,
                            HookPrompt::Other => crate::prompt_lanes::Arrival::Passive,
                        }
                    }) == crate::prompt_lanes::Arrival::Passive;
                    let flag_dir = chat_dir.clone().unwrap_or_else(|| fleetd_chat::store::resolve_store_paths(&self.config.global_dir, None).0);
                    let away_now = matches!(
                        fleetd_chat::owneraway::read(&flag_dir),
                        fleetd_chat::owneraway::Flag::Away { .. }
                    );
                    let now_f64 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    let (tip_line, tip_after) = crate::ghosttip::turn_line(
                        &self.config.global_dir,
                        &self.config.state_root,
                        home,
                        &self.config.settings,
                        rendered.seat.as_deref(),
                        session,
                        call.payload(),
                        passive,
                        away_now,
                        now_f64,
                        None,
                    );
                    rendered.ghost_tip = tip_after;
                    if let Some(line) = tip_line {
                        parts.push(line);
                    }
                }
            }
            crate::prompt_lanes::join_within_budget(&parts, posture_budget)
        } else {
            None
        };
        let lanes_active = inject_enabled
            || whisper_block.is_some()
            || pinned_block.is_some()
            || pinned_in_context
            || reflex_block.is_some()
            || posture_block.is_some()
            || ending_block.is_some()
            || jit_block.is_some();
        let mut state_lane_out: Option<crate::prompt_lanes::StateLane> = None;
        rendered.his = self.his_words(call, rendered.seat.as_deref());
        let his_rooms: BTreeSet<String> = rendered
            .his
            .as_ref()
            .into_iter()
            .flat_map(|(_, moves)| moves.iter())
            .filter_map(|mv| mv.get("room").and_then(Value::as_str).map(fleetd_chat::store::slug))
            .collect();
        if !crate::settle::prompt::bg_result(prompt) {
            rendered.room_bundle = self.turn_room_bundle(call, rendered.seat.as_deref(), &his_rooms);
        }
        let said_rows: std::collections::BTreeSet<(String, String)> = rendered
            .his
            .as_ref()
            .into_iter()
            .flat_map(|(_, moves)| moves.iter())
            .flat_map(|mv| {
                let room = mv.get("room").and_then(Value::as_str).unwrap_or_default().to_owned();
                mv.get("delivered")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(move |id| (id.chars().take(8).collect::<String>(), room.clone()))
            })
            .collect();
        let mut state_block = if keep("state") && state_budget > 0 {
            let state_wall = crate::heldwall::step_wall(
                crate::heldwall::STATE_WALL_MS,
                call.deadline(),
            );
            let global_owned = self.config.global_dir.clone();
            let chat_owned = self.call_chat_dir(environ);
            let settings_owned = self.config.settings.clone();
            let seat_owned = rendered.seat.clone();
            let seen_dir_owned = seen_dir.clone();
            let session_owned = session_str.to_string();
            let transcript_owned = call.payload().get("transcript_path").and_then(Value::as_str).map(str::to_string);
            let now_f64 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            let owed_cache_s = self.config.owed_cache_s;
            let tasks_owned = self.config.tasks.get().cloned();
            let (answered, got) = crate::heldwall::state_step().run(session_str, state_wall, move || {
                let owed = match seat_owned.as_deref() {
                    Some(seat) => crate::facts::owed_by::counts_for_state(
                        &global_owned,
                        &chat_owned,
                        seat,
                        now_f64,
                        &said_rows,
                        owed_cache_s,
                        tasks_owned,
                    ),
                    None => crate::facts::owed_by::OwedCounts::default(),
                };
                let fill = crate::prompt_lanes::fill_clause(
                    &global_owned,
                    &settings_owned,
                    seat_owned.as_deref(),
                    transcript_owned.as_deref(),
                );
                let heard = crate::settle::prompt::heard_state_owes(&seen_dir_owned, &session_owned);
                Some(crate::prompt_lanes::state_lane_with_fill(
                    &global_owned,
                    state_budget,
                    lanes_active,
                    owed,
                    fill.as_deref(),
                    seat_owned.as_deref(),
                    heard.as_deref(),
                ))
            });
            let carried = crate::heldwall::state_step().take_carried(session_str).flatten();
            let out = if answered { got.flatten() } else { carried };
            state_lane_out = out.clone();
            out.and_then(|lane| lane.line)
        } else {
            None
        };

        // Bound non-pinned arrival lanes (`state` first, then `reflex`, then `jit`) by `PROMPT_BUDGET - pinned_bytes`
        // and the seat's own prose budget (`inject.prose_budget_by`, else its `inject.window_cap_ladder` tier); the owner's
        // posture stays outside both. A lane the bound cuts or drops is named in the fire log as `lane:<name>` under
        // `withheld.budget`: a seat at its budget is a finding (bloat), never a silent loss.
        let pinned_bytes = pinned_block.as_ref().map_or(0, |(p, _)| p.len());
        let mut arrival_limit = crate::inject_format::seat_prose_budget(
            &self.config.global_dir,
            &self.config.settings,
            environ,
            rendered.seat.as_deref(),
        );
        if prompt_budget > 0 {
            let rem = prompt_budget.saturating_sub(pinned_bytes);
            arrival_limit = Some(arrival_limit.map_or(rem, |c| c.min(rem)));
        }
        // The lookup is what this prompt asked for: it is kept whole and the other lanes give way to it.
        let looked_bytes = looked.as_ref().map_or(0, String::len);
        arrival_limit = arrival_limit.map(|limit| limit.saturating_sub(looked_bytes));
        if let Some(limit) = arrival_limit {
            let mut used = 0usize;
            for (name, slot) in [("state", &mut state_block), ("reflex", &mut reflex_block), ("jit", &mut jit_block)] {
                if let Some(text) = slot.as_ref() {
                    let room = limit.saturating_sub(used);
                    if text.len() <= room {
                        used += text.len();
                        continue;
                    }
                    rendered.withheld_budget.push(format!("lane:{name}"));
                    if room == 0 {
                        *slot = None;
                    } else {
                        let cut = crate::prompt_lanes::join_within_budget(std::slice::from_ref(text), room);
                        used += cut.as_ref().map_or(0, String::len);
                        *slot = cut;
                    }
                }
            }
        }

        // The aftlog line counts inside inject.max_bytes with every lane this answer delivers beside it, after those lanes'
        // own bounds, and yields to them: a line that does not fit whole is deferred, not marked delivered and named as
        // withheld by budget, and is said once on a later prompt that has the room.
        if inject_enabled {
            if let Some((_, line)) = whisper_block.as_ref() {
                let lane = |n: Option<usize>| n.map_or(0, |n| n + 1);
                let used = lane(looked.as_ref().map(String::len))
                    + lane(pinned_block.as_ref().map(|(p, _)| p.len()))
                    + lane(reflex_block.as_ref().map(String::len))
                    + lane(posture_block.as_ref().map(String::len))
                    + lane(ending_block.as_ref().map(String::len))
                    + lane(state_block.as_ref().map(String::len))
                    + lane(jit_block.as_ref().map(String::len));
                if used + line.len() + 1 > max_bytes {
                    whisper_block = None;
                    rendered.withheld_budget.push(crate::aftlog::FIRED_ID.to_string());
                }
            }
        }

        // The first-turn message after a compaction (crate::powercompact::practices): the practices, and the rules restore
        // when the start's answer had no room for it, staged by SessionStart(compact) so they ride IN ADDITION to the
        // owner words that answer holds. Its own section, each part under its own budget and outside inject.max_bytes;
        // said once: settlement removes it when this answer has left with it. It goes ahead of the pinned lane.
        let mut restored = String::new();
        if inject_enabled && keep("rules") {
            let staged = session
                .filter(|s| !s.is_empty())
                .and_then(|sid| self.config.fallback_root.get().and_then(|root| crate::powercompact::pending_first_turn(root, sid)));
            if let Some((digest, text)) = staged {
                rendered.first_turn = Some(digest);
                restored.clone_from(&text);
                self.push_first_turn_notes(call, text, judgment, staged_notes);
            }
        }
        // The pinned lane, without the rules the restore beside it already says. Beside a first-turn message it goes only
        // where the whole answer still reaches the model (crate::answer_limit); else it is not said, and the next prompt
        // renders it again.
        if let Some((lane, digest)) = pinned_block {
            let lane = if restored.is_empty() { lane } else { crate::answer_limit::unsaid(&lane, &restored) };
            let room = (!restored.is_empty())
                .then(|| crate::answer_limit::limit(self.config.answer_max_chars, call.harness_words().get("FLEET_AGENT_HARNESS").map_or(crate::answer_limit::CLAUDE, |h| h.trim())))
                .flatten();
            let beside = judgment.notes.iter().chain(staged_notes.iter()).chain([&reflex_block, &posture_block, &ending_block, &state_block, &jit_block].into_iter().flatten()).chain(whisper_block.as_ref().map(|(_, l)| l));
            let used: usize = beside.chain(looked.as_ref()).map(|n| crate::answer_limit::len(n) + 2).sum();
            if !lane.is_empty() && room.is_some_and(|room| used + crate::answer_limit::len(&lane) > room) {
                rendered.fired.retain(|id| !pinned_delivered_ids.contains(id));
                rendered.withheld_budget.push("lane:pinned".to_string());
            } else {
                rendered.pinned = lane.len();
                rendered.pinned_block = Some(digest);
                rendered.fired_pinned = pinned_delivered_ids;
                if !lane.is_empty() {
                    if post_compact {
                        self.push_first_turn_notes(call, lane, judgment, staged_notes);
                    } else {
                        judgment.notes.push(lane);
                    }
                }
            }
        }
        // After the pinned lane, which repeats, and ahead of the lanes that change by the turn: in this prompt's context
        // alone, never an earlier turn's, and past an answer's bound the lanes behind it wait, not it.
        judgment.notes.extend(looked.take());
        if let Some(lane) = reflex_block {
            let delivered_lines: BTreeSet<&str> = lane.lines().collect();
            for (id, line) in &reflex_candidate_lines {
                if delivered_lines.contains(line.as_str()) {
                    rendered.fired_reflex.push(id.clone());
                }
            }
            rendered.reflex = lane.len();
            // A line the budget cut is not said: only a whole one ends the seat's wait for it.
            if let Some(tell) = refusal_tell.filter(|t| lane.lines().any(|l| l == t.line)) {
                rendered.fired.push(crate::settle::firelog::reflex_id(&tell.id));
                rendered.refusal_tell = Some(tell.guard);
            }
            judgment.notes.push(lane);
        }
        if let Some(lane) = posture_block {
            rendered.posture = lane.len();
            judgment.notes.push(lane);
        }
        if let Some(lane) = ending_block {
            rendered.posture += lane.len();
            rendered.ending = Some(lane.clone());
            judgment.notes.push(lane);
        }
        if let Some((id, line)) = whisper_block {
            rendered.whisper = line.len();
            rendered.aftlog = Some(id);
            rendered.fired.push(crate::aftlog::FIRED_ID.to_string());
            judgment.notes.push(line);
        }
        if let Some(lane) = state_block {
            rendered.state = lane.len();
            if let Some(out) = state_lane_out.as_ref() {
                rendered.state_owes = if out.clear_owes {
                    Some(String::new())
                } else {
                    match out.clause.as_ref() {
                        Some(clause) if lane.contains(clause.as_str()) => Some(
                            fleetd_infra::crypto::sha256_hex(clause.as_bytes())[..16].to_string(),
                        ),
                        Some(_) => Some(String::new()),
                        None => None,
                    }
                };
            }
            judgment.notes.push(lane);
        }
        let mut delivered_jit_typed_ids: BTreeSet<&str> = BTreeSet::new();
        if let Some(lane) = jit_block {
            let delivered_lines: BTreeSet<&str> = lane.lines().collect();
            for (id, typed_id, line) in &jit_candidate_lines {
                if delivered_lines.contains(line.as_str()) {
                    rendered.fired_jit.push(id.clone());
                    delivered_jit_typed_ids.insert(typed_id.as_str());
                }
            }
            rendered.jit = lane.len();
            judgment.notes.push(lane);
        }
        // Only JIT entries whose rendered line actually went out fired or cooled (covers both `inject.max_bytes`
        // drops and `arrival_limit` drops/truncations in one place).
        if !rendered.jit_delivered.is_empty() {
            rendered.fired.retain(|id| {
                delivered_jit_typed_ids.contains(id.as_str())
                    || rendered.jit_delivered.iter().all(|(jit, _, _)| jit != id)
            });
            rendered.jit_delivered.retain(|(jit, _, _)| delivered_jit_typed_ids.contains(jit.as_str()));
        }
        if keep("state") {
            let aux_budget = if state_budget > 0 { state_budget } else { 512 };
            let transcript_str = call.payload().get("transcript_path").and_then(Value::as_str);
            let now_f64 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
            if let Some(lane) = crate::selfsense::sense_turn(
                &self.config.global_dir,
                &self.config.settings,
                rendered.seat.as_deref(),
                session,
                transcript_str,
                now_f64,
                aux_budget,
            ) {
                judgment.notes.push(lane);
            }
        }
        Ok(rendered)
    }

    /// Resolve the seat's chat store, session, and primary room for prompt-time chat delivery.
    fn prompt_chat_target<'a>(&'a self, call: &'a Call, seat: Option<&'a str>) -> Option<(fleetd_chat::store::ChatStore, &'a str, &'a str, String)> {
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let text = |key: &str| call.payload().get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let seam = &self.config.chat.as_ref()?.0;
        if self.is_stamped_machine(call) || text("agent_id").is_some() {
            return None;
        }
        let seat = seat.filter(|s| !s.is_empty())?;
        let session = environ.get("FLEET_CHAT_SESSION").map(String::as_str).filter(|s| !s.is_empty()).or(text("session_id"))?;
        // The store the spend writes: the seam's, as a tool call's discharge opens it.
        let root = seam.state_root().unwrap_or(&self.config.global_dir);
        let store = fleetd_chat::store::ChatStore::new(seam.chat_dir(), root).with_settings_root(&self.config.global_dir);
        let primary = text("cwd").and_then(|cwd| fleetd_chat::readop::room_of(&store.global_dir, cwd)).unwrap_or_else(|| "main".into());
        Some((store, seat, session, primary))
    }

    /// The owner's unread words for this prompt and the moves that mark them shown ([`fleetd_chat::boundary::his_words`]).
    fn his_words(&self, call: &Call, seat: Option<&str>) -> Option<(String, Vec<Value>)> {
        let (store, seat, session, primary) = self.prompt_chat_target(call, seat)?;
        let (lines, moves) = fleetd_chat::boundary::his_words(&store, seat, session, &primary);
        (!lines.is_empty()).then(|| (lines.join("\n"), moves))
    }

    fn turn_room_bundle(&self, call: &Call, seat: Option<&str>, skip_rooms: &BTreeSet<String>) -> Option<(String, Vec<Value>)> {
        let (store, seat, session, primary) = self.prompt_chat_target(call, seat)?;
        let (line, moves) = fleetd_chat::boundary::turn_room_bundle(&store, seat, session, &primary, skip_rooms);
        line.map(|l| (l, moves))
    }

    /// `inject.seat_lookup` (crate::lookup): the seat's program run on this prompt's question. None when the seat has no
    /// word, or the prompt asks nothing.
    pub(super) fn seat_lookup(&self, call: &Call, prompt: &str, seat: Option<&str>, deadline: Option<Instant>) -> Option<crate::lookup::Looked> {
        let live = self.live_settings();
        let program = crate::lookup::program(live.get(crate::lookup::KEY), seat)?;
        if self.is_stamped_machine(call) {
            return None;
        }
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
        let words = if crate::settle::owner_provenance::opens_a_machine_envelope(prompt) {
            let chat = self.call_chat_dir(environ);
            let root = self.config.front_state_root();
            let store = fleetd_chat::store::resolve_chat_store(&self.config.global_dir, Some((&chat, root)));
            let own_lane = seat.map(fleetd_chat::store::dm_room).unwrap_or_default();
            let asked: Vec<String> = crate::settle::prompt::woken_rows(prompt)
                .into_iter()
                .filter_map(|(author, shown)| {
                    // A cut line names its row: that row is read whole, when it is the sender's own and no other
                    // seat's direct lane.
                    let whole = shown
                        .rsplit_once(" chat read --id ")
                        .and_then(|(_, rest)| rest.strip_suffix(" --full]"))
                        .and_then(|id| fleetd_chat::locate::row_by_id_for_seat(&store, id, seat.unwrap_or_default()))
                        .filter(|(room, row)| {
                            (*room == own_lane || !room.starts_with(fleetd_chat::store::DM_PREFIX))
                                && row.get("from").and_then(Value::as_str) == Some(author.as_str())
                        })
                        .and_then(|(_, row)| row.get("text").and_then(Value::as_str).map(str::to_owned));
                    crate::lookup::row_words(whole.as_deref().unwrap_or(&shown))
                })
                .collect();
            crate::lookup::typed(&asked.join("\n"))
        } else if crate::prompt_hold::fired_by_schedule(call.payload(), now) {
            None
        } else {
            crate::lookup::typed(prompt)
        }?;
        let clock = fleetd_chat::ownerclock::OwnerClock::of(&fleetd_chat::settings::Settings::new(&self.config.global_dir));
        let at = UtcTimestamp::now().map(|t| clock.beside(&t.to_string())).unwrap_or_default();
        let left = deadline.map(|d| d.saturating_duration_since(self.deadline_now()));
        Some(crate::lookup::run(&program, &words, environ, left, at.trim()))
    }

    /// The refusal tell this prompt owes its seat (crate::refusaltell), counted under the state lane's wall; a count past the
    /// wall is said at the session's next prompt. Reads live settings so skip-list or wall changes apply without restart.
    pub(super) fn refusal_tell(&self, call: &Call, project: Option<&str>, seat: Option<&str>, session: &str) -> Option<crate::refusaltell::Tell> {
        let seat = seat.filter(|s| !s.is_empty())?.to_string();
        let steer = crate::prompt_lanes::refused_steer(&self.config.global_dir, project)?;
        let live = self.live_settings();
        let wall = crate::heldwall::step_wall(crate::heldwall::STATE_WALL_MS, call.deadline());
        let prefix = live
            .get("friction.bypass_prefix")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| DEFAULT_BYPASS_PREFIX.to_string());
        let (global, front, settings) = (
            self.config.global_dir.clone(),
            self.config.front_state_root().to_path_buf(),
            (*live).clone(),
        );
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64)?;
        let step = crate::heldwall::refusal_step();
        let seat_work = seat.clone();
        let (answered, got) = step.run(session, wall, move || {
            crate::refusaltell::owed(&global, &front, &settings, &prefix, steer, &seat_work, now)
        });
        let carried = step.take_carried(session).flatten();
        if answered {
            got.flatten()
        } else {
            carried.filter(|t| crate::refusaltell::still_owed(&self.config.global_dir, &live, &seat, t))
        }
    }

    pub(super) fn is_stamped_machine(&self, call: &Call) -> bool {
        crate::history::stamped_machine(call.payload())
    }

    pub(super) fn is_helper_prompt(&self, call: &Call) -> bool {
        let payload = call.payload();
        crate::MACHINE_ENVELOPE_STAMPS.iter().all(|k| !payload.get(*k).is_some_and(crate::facts::truthy))
            && payload.get("agent_id").and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty())
    }

    pub(super) fn prompt_enrichment_allowed(&self, call: &Call, prompt: &str, inject_enabled: bool) -> bool {
        if self.is_stamped_machine(call) {
            return false;
        }
        if crate::settle::owner_provenance::opens_a_machine_envelope(prompt)
            || prompt.trim_start().starts_with("[ghost tip]")
        {
            return inject_enabled
                && crate::settle::prompt::is_peer_wake_or_handback(
                    prompt,
                    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64),
                );
        }
        true
    }

    pub(super) fn seat_project(&self, seat: &str) -> Option<String> {
        let mut roots: Vec<PathBuf> = Vec::with_capacity(3);
        if let Some(fb) = self.config.fallback_root.get() {
            roots.push(fb.clone());
        }
        let front_state = self.config.global_dir.join("fleetd-front");
        if !roots.iter().any(|r| r == &front_state) {
            roots.push(front_state);
        }
        let legacy_state = self.config.global_dir.join("fleetd");
        if !roots.iter().any(|r| r == &legacy_state) {
            roots.push(legacy_state);
        }
        let refs: Vec<&std::path::Path> = roots.iter().map(PathBuf::as_path).collect();
        crate::pinnedlane::seat_project_in(&refs, seat)
    }

    pub(super) fn effective_pinned_config(&self) -> crate::pinned::PinnedConfig {
        let mut pinned_cfg = self.config.inject_config.pinned.clone();
        let settings = self.live_settings.current();
        if let Some(budget) = settings
            .get("inject.pinned_budget")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
        {
            if pinned_cfg.pinned_budget == crate::pinned::DEFAULT_PINNED_BUDGET
                || self.config.settings.get("inject.pinned_budget").and_then(Value::as_u64) != Some(budget as u64)
            {
                pinned_cfg.pinned_budget = budget;
            }
        }
        pinned_cfg
    }

    pub(super) fn own_checkout_project(&self, settings: &BTreeMap<String, Value>) -> Option<String> {
        let repo = crate::facts::lane_stop::measured_repo(settings, self.config.release_root.as_deref())?;
        self.lane.project_for_cwd(&repo)
    }

}
