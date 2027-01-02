use super::*;

/// The folder a helper's transcript says it started in.
fn first_cwd(transcript: &Path) -> Option<String> {
    use std::io::{BufRead, Read};
    let file = fleetd_infra::fs::open_no_follow(transcript, fs::OpenOptions::new().read(true), true).ok()?; // fail-open-allow: an unread transcript is asked again
    let mut line = String::new();
    std::io::BufReader::new(file.take(1 << 20)).read_line(&mut line).ok()?;
    serde_json::from_str::<Value>(&line).ok()?.get("cwd")?.as_str().map(str::to_owned)
}

impl ProductionRuleHost {
    pub(super) fn deliver_post_compact_rules_on_tool(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        staged_notes: &mut Vec<String>,
        after: &mut Vec<ValidatedEffect>,
    ) -> Result<(), EvaluationError> {
        if ["agent_id", "agentId", "isSidechain"]
            .iter()
            .any(|k| call.payload().get(*k).is_some_and(crate::facts::truthy))
        {
            return Ok(());
        }
        let Some(sid) = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
        if !crate::settle::prompt::is_post_compact_epoch(&seen_dir, sid)
            || matches!(crate::settle::prompt::heard_pinned(&seen_dir, sid), Ok(Some(_)))
            || !self.live_settings.current().get("inject.enabled").and_then(Value::as_bool).unwrap_or(false)
        {
            return Ok(());
        }
        let stamp = crate::settle::prompt::context_stamp(&seen_dir, sid);
        if !crate::settle::prompt::claim_post_compact_tool(&seen_dir, sid) {
            return Ok(());
        }
        let seat = self.call_seat(call);
        let project = self.lane.project_of(call.payload()).or_else(|| seat.as_deref().and_then(|s| self.seat_project(s)));
        let mut rendered = crate::settle::prompt::Rendered { seat, ..Default::default() };
        // The staged first-turn message stays for the next prompt, which alone settles it.
        if let Err(err) = self.deliver_post_compact_rules(call, "", project.as_deref(), None, false, judgment, staged_notes, &mut rendered) {
            crate::settle::prompt::release_post_compact_tool_claim(&seen_dir, sid);
            return Err(err);
        }
        if let Some(digest) = rendered.pinned_block {
            after.extend(crate::settle::prompt::session_pinned_effect_at(sid, &digest, Some(stamp)));
        }
        Ok(())
    }

    pub(super) fn push_first_turn_notes(
        &self,
        call: &Call,
        text: String,
        judgment: &mut Judgment,
        staged_notes: &mut Vec<String>,
    ) {
        let harness = call
            .harness_words()
            .get("FLEET_AGENT_HARNESS")
            .map_or(crate::answer_limit::CLAUDE, |h| h.trim());
        let limit = crate::answer_limit::limit(self.config.answer_max_chars, harness);
        if limit.is_some_and(|lim| crate::answer_limit::len(&text) > lim) {
            judgment.notes.push(text);
            return;
        }
        let parts: Vec<String> = text
            .split("\n\n")
            .filter(|p| !p.trim().is_empty())
            .map(str::to_owned)
            .collect();
        if parts.is_empty() {
            staged_notes.push(text);
        } else {
            staged_notes.extend(parts);
        }
    }

    pub(super) fn post_compact_seen_digest(
        &self,
        call: &Call,
        lane: &crate::pinned::PinnedLane,
        pinned_cfg: &crate::pinned::PinnedConfig,
        prompt_budget: usize,
        seat: Option<&str>,
        fallback: &str,
    ) -> String {
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let cwd = call.payload().get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let is_agy = call
            .payload
            .get("conversationId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let live = self.live_settings();
        let loaded = crate::static_notes::StaticLoaded::load(
            &self.config.global_dir,
            self.config.front_state_root(),
            &live,
            environ,
            seat,
            cwd,
            is_agy,
        );
        let mut filtered = lane.clone();
        filtered
            .always
            .retain(|entry| !loaded.covers(&entry.id, &entry.gloss, &entry.statement));
        if filtered.always.is_empty() {
            return fallback.to_owned();
        }
        let Ok(mut admitted) = pinned_admission(&filtered, &[], pinned_cfg) else {
            return fallback.to_owned();
        };
        if prompt_budget > 0 {
            admitted.by_prompt = true;
        }
        let lines = render_pinned(&admitted, pinned_cfg);
        if lines.is_empty() {
            fallback.to_owned()
        } else {
            crate::settle::prompt::pinned_digest(&lines.join("\n"))
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn deliver_post_compact_rules(
        &self,
        call: &Call,
        prompt: &str,
        project: Option<&str>,
        agy_carry_remaining: Option<usize>,
        with_first_turn: bool,
        judgment: &mut Judgment,
        staged_notes: &mut Vec<String>,
        rendered: &mut crate::settle::prompt::Rendered,
    ) -> Result<(), EvaluationError> {
        let Some(sid) = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &self.config.settings, home);
        let kept = crate::inject_format::keeps(
            &self.config.settings,
            self.live_settings().get(fleetd_infra::seatkeeps::KEY),
            environ,
            home,
            rendered.seat.as_deref(),
        );
        let staged = if with_first_turn && kept.keeps("rules") {
            self.config
                .fallback_root
                .get()
                .and_then(|root| crate::powercompact::pending_first_turn(root, sid))
        } else {
            None
        };
        let compact_epoch = crate::settle::prompt::is_compact_epoch(&seen_dir, sid);
        let heard_state = crate::settle::prompt::heard_pinned(&seen_dir, sid);
        let compact_pending = compact_epoch && !matches!(heard_state, Ok(Some(_)));
        if staged.is_none() && !compact_pending {
            return Ok(());
        }
        let mut restored = String::new();
        if let Some((digest, text)) = staged {
            rendered.first_turn = Some(digest);
            restored.clone_from(&text);
            self.push_first_turn_notes(call, text, judgment, staged_notes);
        }
        if !kept.keeps("store") {
            return Ok(());
        }
        let mut pinned_cfg = self.effective_pinned_config();
        let prompt_budget = if pinned_cfg.pinned_budget > crate::pinned::DEFAULT_PINNED_BUDGET {
            0
        } else {
            crate::inject_format::PROMPT_BUDGET
        };
        let Some(mut lane) = self.lane.build_pinned_lane(project) else {
            return Ok(());
        };
        let canonical_lane = lane.clone();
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
        if lines.is_empty() {
            return Ok(());
        }
        let text = lines.join("\n");
        let digest = crate::settle::prompt::pinned_digest(&text);
        let seen_digest = self.post_compact_seen_digest(
            call,
            &canonical_lane,
            &pinned_cfg,
            prompt_budget,
            rendered.seat.as_deref(),
            &digest,
        );
        if !restored.is_empty() && crate::answer_limit::unsaid(&text, &restored).is_empty() {
            rendered.pinned_block = Some(seen_digest);
            return Ok(());
        }
        if !compact_pending {
            return Ok(());
        }
        let max_bytes = self.config.setting_usize("inject.max_bytes", 200);
        if text.len() >= max_bytes || agy_carry_remaining.is_some_and(|room| text.len() > room) {
            return Ok(());
        }
        let remainder = if restored.is_empty() {
            text
        } else {
            crate::answer_limit::unsaid(&text, &restored)
        };
        rendered.pinned = remainder.len();
        rendered.pinned_block = Some(seen_digest);
        if !remainder.is_empty() {
            let fired_ids = if restored.is_empty() {
                delivered_ids
            } else {
                delivered_ids
                    .into_iter()
                    .filter(|id| {
                        let slug = id.split_once(':').map_or(id.as_str(), |(_, s)| s);
                        remainder.contains(slug)
                    })
                    .collect()
            };
            rendered.fired_pinned = fired_ids.clone();
            rendered.fired.extend(fired_ids);
            self.push_first_turn_notes(call, remainder, judgment, staged_notes);
        }
        Ok(())
    }

    /// PostToolUse/PostToolUseFailure enrichment for Devin (`adapter == "devin"`):
    /// 1. Placed Devin helpers (`agent_id` resolved from `sessions.db`, excluding `UNNAMED`) fire no
    ///    `SubagentStart` or `SessionStart`, so their first `devin:PostToolUse` delivers the helper
    ///    guide and all always-on rules ONCE per helper context (stamped under an isolated seen key).
    /// 2. Main Devin agent after `devin:PostCompact` carries the owner's words + standing grants
    ///    once per compaction generation if a tool call runs before the next prompt.
    pub(super) fn enrich_devin_post_tool(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        after: &mut Vec<ValidatedEffect>,
    ) -> Result<(), EvaluationError> {
        let text = |k: &str| call.payload().get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let Some(sid) = text("session_id") else {
            return Ok(());
        };
        if let Some(aid) = text("agent_id").map(str::trim).filter(|a| !a.is_empty()) {
            if aid == fleetd_seats::devinstore::UNNAMED {
                return Ok(());
            }
            let settings = self.live_settings.current();
            if !settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false) {
                return Ok(());
            }
            let home = self.config.environ.get("HOME").map(String::as_str);
            let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &settings, home);
            let helper_key = crate::settle::prompt::devin_helper_seen_key(sid, aid);
            let mut probe = Judgment { verdict: Verdict::Allow { updated_input: None }, notes: Vec::new() };
            let pinned = self.enrich_subagent_start(call, &mut probe)?;
            let Some(note) = probe.notes.into_iter().next().filter(|n| !n.is_empty()) else {
                return Ok(());
            };
            let digest_source = pinned.as_deref().unwrap_or(note.as_str());
            let digest = crate::settle::prompt::pinned_digest(digest_source);
            let already_heard = matches!(
                crate::settle::prompt::heard_pinned(&seen_dir, &helper_key),
                Ok(Some(ref prior)) if prior.digest_matches(&digest)
            );
            if !already_heard {
                judgment.notes.push(note);
                after.extend(crate::settle::prompt::session_pinned_effect(&helper_key, &digest));
            }
            return Ok(());
        }
        if !self.is_stamped_machine(call) {
            let seat = self.call_seat(call);
            if let Some((carry, consume)) = crate::powercompact::devin_compact_carry(
                &self.config.global_dir,
                Some(self.config.front_state_root()),
                &self.live_settings(),
                call.payload(),
                seat.as_deref(),
                true,
            ) {
                judgment.notes.insert(0, carry);
                after.push(consume);
            }
        }
        Ok(())
    }

    fn lent_project(&self, payload: &Map<String, Value>, own: Option<&str>) -> Option<Option<String>> {
        let text = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let agent = text("agent_id")?;
        let agy = text("transcript_path").or_else(|| text("transcriptPath")).filter(|_| text("agent_type") == Some("agy-subagent")).and_then(|p| {
            let path = PathBuf::from(fleetd_tasks::lane_census::normalize_agy_transcript_path(p).as_ref());
            fleetd_seats::census::agy_parent(&path).map(|(_, parent)| (path, parent))
        });
        let told = match agy {
            Some((path, parent)) => crate::history::agy_told_again(&path, &parent, 0, usize::MAX),
            None => crate::history::told_again(payload, 0, usize::MAX),
        };
        let brief = told.brief.filter(|_| !agent.trim().is_empty())?;
        let said = brief.lines().map(|l| l.split("PRIOR-ART").next().unwrap_or("")).collect::<Vec<_>>().join("\n");
        let ids = said_task_ids(&said);
        let Some(id) = explicit_worked_row(&said, &ids).or_else(|| ids.first().cloned()) else { return Some(None) };
        let row = match self.config.tasks.get() {
            Some(tasks) => tasks.row_strict(&id),
            None => fleetd_tasks::Tasks::open(&self.config.global_dir).row_strict(&id),
        };
        let canon = |raw: &str| fleetd_tasks::custodyserve::project_key(&self.config.global_dir, Some(raw)).unwrap_or_else(|| raw.to_owned());
        // fail-open-allow: a row that does not read moves no rules
        let project = row.ok().flatten().and_then(|row| ["project", "about"].iter().find_map(|k| row.get(*k).and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(canon)));
        Some(project.filter(|p| own.map(canon).as_deref() != Some(p.as_str())))
    }

    pub(super) fn deliver_lent_rules_on_tool(
        &self,
        call: &Call,
        staged_notes: &mut Vec<String>,
        after: &mut Vec<ValidatedEffect>,
    ) {
        let payload = call.payload();
        let text = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(sid), Some(agent)) = (text("session_id"), text("agent_id")) else { return };
        let settings = self.live_settings.current();
        if call.adapter() == Some("devin") || !settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false) {
            return;
        }
        let home = self.config.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&self.config.global_dir, &settings, home);
        let key = format!("lent-rules.{agent}.{sid}");
        if !matches!(crate::settle::prompt::heard_pinned(&seen_dir, &key), Ok(None)) {
            return;
        }
        // The folder the start chose the rules by: the helper may have moved into the row's own since.
        let Some(started_in) = crate::history::transcript(payload, agent).and_then(|path| first_cwd(&path)) else { return };
        let own = self.lane.project_for_cwd(&started_in);
        let Some(lent) = self.lent_project(payload, own.as_deref()) else { return };
        let mut said = String::new();
        if let Some((project, mut lane)) = lent.and_then(|p| self.lane.build_pinned_lane(Some(&p)).map(|lane| (p, lane))) {
            let heard: BTreeSet<String> = self.lane.build_pinned_lane(own.as_deref()).map(|own| own.always.into_iter().map(|rule| rule.id).collect()).unwrap_or_default();
            lane.always.retain(|rule| !heard.contains(&rule.id));
            let config = self.effective_pinned_config();
            // fail-open-allow: rules that do not admit are tried again on the next tool call
            let Ok(admitted) = pinned_admission(&lane, &[], &config) else { return };
            let lines = render_pinned(&admitted, &config);
            if !lane.always.is_empty() && !lines.is_empty() {
                said = format!("This row belongs to project {project}; its rules:\n{}", lines.join("\n"));
                staged_notes.push(said.clone());
            }
        }
        after.extend(crate::settle::prompt::session_pinned_effect(&key, &crate::settle::prompt::pinned_digest(&said)));
    }

    pub(super) fn enrich_subagent_start(
        &self,
        call: &Call,
        judgment: &mut Judgment,
    ) -> Result<Option<String>, EvaluationError> {
        let settings = self.live_settings.current();
        if !settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(None);
        }
        let mut inject_cfg = self.config.inject_config.clone().with_settings(&|key| settings.get(key).cloned());
        inject_cfg.subagent_helper_lines = self.config.subagent_helper_lines.clone();
        // A SessionStart (startup or compact) already carries the constitution's line (sessionstart::answer).
        let owed = call.event() != Event::SessionStart;
        if let Some(path) = crate::sessionstart::constitution_path(&self.config.global_dir, &settings).filter(|_| owed) {
            inject_cfg.subagent_helper_lines.push(crate::inject::subagent_constitution_line(&path));
        }
        inject_cfg.pinned = self.effective_pinned_config();
        let dir = call.payload().get("cwd").and_then(Value::as_str).map(std::path::Path::new);
        inject_cfg.subagent_helper_lines.push(fleetd_infra::helperplaces::helper_lessons(dir));
        let text = |key| call.payload().get(key).and_then(Value::as_str);
        let scratch = text("transcript_path").zip(text("agent_id"));
        inject_cfg.subagent_helper_lines.extend(scratch.and_then(|(t, a)| crate::helperscratch::line(std::path::Path::new(t), a)));
        if let Some(own) = self.own_checkout_project(&settings) {
            if !inject_cfg.own_projects.contains(&own) {
                inject_cfg.own_projects.push(own);
            }
        }
        let cwd = call
            .payload()
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let seat = self.call_seat(call);
        if let Some(seat) = &seat {
            for line in &mut inject_cfg.subagent_helper_lines {
                *line = line.replace("fleet dm SEAT", &format!("fleet dm {seat}"));
            }
        }
        let mut project = self
            .lane
            .project_of(call.payload())
            .or_else(|| {
                if cwd.is_some() {
                    None
                } else {
                    seat.as_deref()
                        .and_then(|s| self.seat_project(s))
                }
            });
        if let Some(lent) = self.lent_project(call.payload(), project.as_deref()).flatten() {
            inject_cfg.subagent_helper_lines.push(format!("This row belongs to project {lent}; its rules:"));
            project = Some(lent);
        }
        let agent_type = call
            .payload()
            .get("agent_type")
            .or_else(|| call.payload().get("subagent_type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let live = self.live_settings();
        let environ = call.peer_environ().unwrap_or(&self.config.environ);
        let is_agy = call
            .payload()
            .get("conversationId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let is_compact = call.event() == Event::SessionStart
            && call.payload().get("source").and_then(Value::as_str) == Some("compact");
        let omits_claude_md = crate::static_notes::agent_omits_claude_md(
            &self.config.global_dir,
            self.config.front_state_root(),
            &live,
            environ,
            seat.as_deref(),
            cwd,
            agent_type.as_deref(),
        );
        let mut pinned_lane = self.lane.build_pinned_lane(project.as_deref());
        if omits_claude_md {
            inject_cfg
                .subagent_helper_lines
                .push(crate::inject::SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE.to_owned());
            if let Some(repo_md) = crate::static_notes::repo_claude_md_for_cwd(cwd) {
                inject_cfg.subagent_helper_lines.push(format!(
                    "Repo rules: read {} before editing or landing.",
                    repo_md.display()
                ));
            }
            if let Some(ref mut lane) = pinned_lane {
                lane.always.retain(crate::inject::is_helper_safety_premise);
            }
        } else if !is_compact {
            if let Some(ref mut lane) = pinned_lane {
                let loaded = crate::static_notes::StaticLoaded::load(
                    &self.config.global_dir,
                    self.config.front_state_root(),
                    &live,
                    environ,
                    seat.as_deref(),
                    cwd,
                    is_agy,
                );
                lane.always
                    .retain(|entry| !loaded.covers(&entry.id, &entry.gloss, &entry.statement));
            }
        }
        let req = SubagentStartRequest {
            project: project.clone(),
            agent_type,
            guidance: self.config.subagent_guidance.clone(),
            spawn_steers: self.config.subagent_spawn_steers.clone(),
            pinned_lane,
        };
        if let Some(guide) = render_subagent_start(&req, &inject_cfg)
            .map_err(|e| EvaluationError::Failed(format!("subagent guide: {e}")))?
        {
            if !guide.additional_context.is_empty() {
                judgment.notes.push(guide.additional_context);
            }
            return Ok(guide.pinned_text);
        }
        Ok(None)
    }

    pub(crate) fn render_agy_wake_pinned(
        &self,
        cwd: Option<&str>,
        seat: Option<&str>,
        environ: &BTreeMap<String, String>,
        post_compact: bool,
    ) -> Result<Option<(WakePinned, Vec<String>)>, String> {
        let project = cwd.and_then(|c| self.lane.project_for_cwd(c));
        let Some(mut lane) = self.lane.build_pinned_lane(project.as_deref()) else {
            return Ok(None);
        };
        let candidates = lane.always.len();
        let mut static_quieted = Vec::new();
        if !post_compact {
            let live = self.live_settings();
            let loaded = crate::static_notes::StaticLoaded::load(
                &self.config.global_dir,
                self.config.front_state_root(),
                &live,
                environ,
                seat,
                cwd,
                true,
            );
            let mut kept = Vec::with_capacity(lane.always.len());
            for entry in lane.always {
                if loaded.covers(&entry.id, &entry.gloss, &entry.statement) {
                    static_quieted.push(format!("{}:{}", entry.etype, entry.id));
                } else {
                    kept.push(entry);
                }
            }
            lane.always = kept;
        }
        let pinned_cfg = self.effective_pinned_config();
        let admitted = pinned_admission(&lane, &[], &pinned_cfg)
            .map_err(|e| format!("pinned admission: {e}"))?;
        let lines = render_pinned(&admitted, &pinned_cfg);
        if lines.is_empty() && static_quieted.is_empty() {
            return Ok(None);
        }
        Ok(Some(((lines.join("\n"), admitted, candidates, project), static_quieted)))
    }

    pub(super) fn commit_fable_reasoned_pass(
        &self,
        call: &Call,
        judgment: &mut Judgment,
        after: &mut Vec<ValidatedEffect>,
        modes: &fleetd_infra::guardmodes::GuardModes,
        friction: &mut crate::settle::friction::Tally,
        deadline: Option<Instant>,
    ) {
        let Some(pos) = after.iter().position(|e| e.op == "friction_record" && e.args.get("guard").and_then(Value::as_str) == Some("fable-spawn")) else { return };
        let effect = after.remove(pos);
        let tool = call.payload().get("tool_name").and_then(Value::as_str).unwrap_or("Agent");
        let model = effect.args.get("facts").and_then(|f| f.get("model")).and_then(Value::as_str).unwrap_or("fable");
        let reason = effect.args.get("reason").and_then(Value::as_str).unwrap_or("bypass:fable-reasoned");
        let live_settings = self.live_settings.current();
        let per_day = live_settings.get("capacity.fable_reasoned_spawns_per_day").and_then(Value::as_i64).unwrap_or(3);
        let retain = crate::settle::friction::DEFAULT_RETAIN_DAYS;
        let index_bytes = crate::friction::FRICTION_TAIL_MAX_BYTES;
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let tail = "name opus, or have the owner run `fleet settings set capacity.fable_lanes_allowed true --because <why>`.";
        let unwritten = || format!("this {tool} spawn asks for the Fable model '{model}' with a FABLE: reason, but its pass could not be written to the friction ledger, so the bound capacity.fable_reasoned_spawns_per_day ({per_day}) cannot be held: {tail}");
        let seat = friction.seat.clone();
        let mut fail = |msg: String| {
            if let Some(reason) = friction.stands(modes, "fable-spawn", msg, &mut judgment.notes) {
                judgment.notes.clear();
                judgment.verdict = Verdict::Refuse { reason };
            }
        };
        let _ = fs::create_dir_all(self.config.global_dir.join(".state"));
        let five_s = Instant::now() + std::time::Duration::from_secs(5);
        let lock_until = deadline.map_or(five_s, |d| d.min(five_s));
        let Ok(_guard) = fleetd_infra::fs::LockGuard::exclusive_until(&self.config.global_dir.join(".state/friction.jsonl.lock"), lock_until, std::time::Duration::from_millis(5)) else {
            return fail(unwritten());
        };
        match crate::friction::count_friction_passes(&self.config.global_dir, "fable-spawn", reason, 86_400, now, retain, index_bytes) {
            Ok(count) if count >= per_day => return fail(format!("this {tool} spawn asks for the Fable model '{model}' with a FABLE: reason, but {count} reasoned Fable spawns already ran on this host in the last 24 hours, the bound capacity.fable_reasoned_spawns_per_day ({per_day}): {tail}")),
            Err(_) => return fail(unwritten()),
            Ok(_) => {}
        }
        if crate::settle::friction::try_append_effect(&self.config.global_dir, &effect, seat.as_deref(), now).is_err() {
            fail(unwritten());
        }
    }
}

