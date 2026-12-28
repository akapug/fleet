use super::*;

impl HooksDuty {
    pub(super) fn agy_peer_env_and_seat(
        &self,
        payload: &Object,
        call: &DutyCall<'_>,
        session: Option<&str>,
    ) -> (BTreeMap<String, String>, Option<String>) {
        let cfg = self.host.config();
        let peer_env: BTreeMap<String, String> = call
            .request
            .get("env")
            .and_then(Value::as_object)
            .map(|e| e.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
            .unwrap_or_else(|| cfg.environ.clone());
        let chat_dir = peer_env
            .get("FLEET_CHAT_DIR")
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| cfg.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf()));
        let conv = session.or_else(|| {
            payload
                .get("conversationId")
                .or_else(|| payload.get("session_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
        let seat = crate::facts::seat::chat_name(&peer_env, &cfg.global_dir, cfg.front_state_root())
            .or_else(|| call.seat().filter(|s| !s.is_empty()).map(str::to_string))
            .or_else(|| {
                conv.zip(chat_dir)
                    .and_then(|(sid, dir)| crate::facts::seat::roster_seat(&dir, sid))
            });
        (peer_env, seat)
    }

    /// What an agy helper is told after its own CHECKPOINT ([`crate::powercompact::agy_helper_carry`]); None for the seat.
    pub(super) fn agy_helper_carry(&self, spoken: &str, payload: &Object, call: &DutyCall<'_>, cached_checkpoint: &mut Option<Option<crate::adapters::AgyTranscriptCheckpoint>>) -> Option<String> {
        // One that is named a helper's already is another program's shape, and no transcript is read for it.
        if spoken != "agy:PreInvocation" || ["agent_id", "agentId", "isSidechain"].iter().any(|k| payload.get(*k).is_some_and(crate::facts::truthy)) {
            return None;
        }
        let (_, seat) = self.agy_peer_env_and_seat(payload, call, None);
        let checkpoint = *cached_checkpoint.get_or_insert_with(|| crate::adapters::agy_transcript_checkpoint(payload));
        let live = self.host.live_settings();
        crate::powercompact::agy_helper_carry(&self.host.config().global_dir, payload, checkpoint, |key| {
            crate::chains::carry_chars(&live, &self.host.config().global_dir, seat.as_deref(), key)
        })
    }

    pub(super) fn agy_wake_checkpoint_carry(
        &self,
        kind: crate::adapters::AdapterKind,
        spoken: &str,
        payload: &Object,
        call: &DutyCall<'_>,
        cached_checkpoint: &mut Option<Option<crate::adapters::AgyTranscriptCheckpoint>>,
    ) -> Option<(String, usize)> {
        if !matches!(kind, crate::adapters::AdapterKind::Agy) || spoken != "agy:PreInvocation" {
            return None;
        }
        // Subagents/sidechains never carry powercompact checkpoints; skip before any transcript read.
        if ["agent_id", "agentId", "isSidechain"]
            .iter()
            .any(|k| payload.get(*k).is_some_and(crate::facts::truthy))
        {
            return None;
        }
        let conv = payload
            .get("conversationId")
            .or_else(|| payload.get("session_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        if call.seat().is_some()
            && call
                .session_id()
                .filter(|s| !s.is_empty())
                .is_some_and(|s| s != conv)
        {
            return None;
        }
        let (peer_env, seat) = self.agy_peer_env_and_seat(payload, call, Some(conv));
        let cfg = self.host.config();
        let live = self.host.live_settings();
        let knobs = crate::powercompact::Knobs::new(&cfg.global_dir, &live)
            .with_state_root(cfg.front_state_root());
        if !knobs.enabled(&peer_env, seat.as_deref()) {
            return None;
        }
        let checkpoint = *cached_checkpoint
            .get_or_insert_with(|| crate::adapters::agy_transcript_checkpoint(payload));
        let inline_max = knobs.inline_max_bytes(seat.as_deref());
        // Owner words always get the full `inline_max` budget untouched (beside = 0); pinned rules yield behind them.
        crate::powercompact::agy_checkpoint_carry(
            &cfg.global_dir,
            Some(cfg.front_state_root()),
            &live,
            &peer_env,
            payload,
            seat.as_deref(),
            checkpoint,
            0,
        )
        .map(|block| (block, inline_max))
    }

    pub(super) fn agy_wake_pinned(
        &self,
        kind: crate::adapters::AdapterKind,
        spoken: &str,
        payload: &Object,
        call: &DutyCall<'_>,
        max_alongside: Option<usize>,
        cached_checkpoint: &mut Option<Option<crate::adapters::AgyTranscriptCheckpoint>>,
    ) -> String {
        if !matches!(kind, crate::adapters::AdapterKind::Agy) || spoken != "agy:PreInvocation" { return String::new(); }
        let Some(conv) = payload
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return String::new();
        };
        let cfg = self.host.config();
        let sb = |k: &str, d: bool| cfg.settings.get(k).and_then(Value::as_bool).unwrap_or(d);
        if !sb("hooks.agy_wake_pinned", true) || !sb("inject.enabled", false) { return String::new(); }
        let cap = cfg.settings.get("inject.max_bytes").and_then(Value::as_u64).unwrap_or(200) as usize;
        let home = cfg.environ.get("HOME").map(String::as_str);
        let seen_dir = crate::settle::inject_seen_dir(&cfg.global_dir, &cfg.settings, home);
        let checkpoint = *cached_checkpoint
            .get_or_insert_with(|| crate::adapters::agy_transcript_checkpoint(payload));
        let heard = crate::settle::prompt::heard_pinned(&seen_dir, conv);
        let checkpoint_pending = matches!(
            checkpoint,
            Some(crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint: Some(cp),
                ..
            }) if cp > 0
                && !matches!(
                    heard,
                    Ok(Some(ref prior)) if prior.pinned_checkpoint_covered(cp)
                )
        );
        let opened = self.adapters.agy_invocation(payload);
        let marked = if checkpoint_pending {
            self.adapters.agy_forget_conversation(conv);
            opened.as_ref().is_some_and(|o| self.adapters.agy_mark_woken(o))
        } else {
            let Some(ref o) = opened else { return String::new(); };
            if !self.adapters.agy_mark_woken(o) { return String::new(); }
            true
        };
        let began = Instant::now();
        let cwd = payload.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| {
            payload.get("workspacePaths").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).filter(|s| !s.is_empty())
        });
        let req_env: BTreeMap<String, String> = call
            .request
            .get("env")
            .and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
            .unwrap_or_else(|| cfg.environ.clone());
        let seat = call.seat().map(str::to_owned).or_else(|| {
            crate::facts::seat::chat_name(&req_env, &cfg.global_dir, cfg.front_state_root())
        });
        let post_compact = checkpoint_pending
            || matches!(checkpoint, Some(crate::adapters::AgyTranscriptCheckpoint::Unread));
        let Ok(Some((wake, static_quieted))) =
            self.host.render_agy_wake_pinned(cwd, seat.as_deref(), &req_env, post_compact)
        else {
            if marked {
                if let Some(ref o) = opened {
                    self.adapters.agy_unmark_woken(o);
                }
            }
            return String::new();
        };
        if wake.0.is_empty() && !static_quieted.is_empty() {
            let rec = crate::settle::prompt::AgyWakeRecord {
                global_dir: &cfg.global_dir,
                settings: &cfg.settings,
                home,
                session: conv,
                wake: &wake,
                began,
            };
            crate::settle::prompt::record_agy_wake_static_quieted(&rec, &static_quieted);
            return String::new();
        }
        if wake.0.is_empty()
            || wake.0.len() + 1 > cap
            || max_alongside.is_some_and(|room| wake.0.len() > room)
        {
            if marked {
                if let Some(ref o) = opened {
                    self.adapters.agy_unmark_woken(o);
                }
            }
            return String::new();
        }
        let digest = crate::settle::prompt::pinned_digest(&wake.0);
        let (once_per_context, cadence) = self.host.pinned_delivery_policy();
        let rec = crate::settle::prompt::AgyWakeRecord {
            global_dir: &cfg.global_dir,
            settings: &cfg.settings,
            home,
            session: conv,
            wake: &wake,
            began,
        };
        let mut reset_seen = false;
        if once_per_context {
            if let Ok(Some(ref prior)) = heard {
                if prior.checkpoint_crossed(checkpoint) {
                    let _removed_seen = crate::sessionstart::forget_seen_only(
                        &cfg.global_dir,
                        &cfg.settings,
                        home,
                        conv,
                    );
                    reset_seen = true;
                } else if prior.is_fresh(&digest, cadence, false) {
                    crate::settle::prompt::record_agy_wake_suppressed(
                        &rec,
                        cadence.turns > 0,
                    );
                    return String::new();
                }
            }
        }
        crate::settle::prompt::record_agy_wake(&rec, &digest, checkpoint, reset_seen);
        wake.0
    }

    /// The seat a Devin call is of: the one its key proves, else the chat name its program was started with.
    pub(super) fn devin_seat(&self, call: &DutyCall<'_>) -> Option<String> {
        let env: BTreeMap<String, String> = call.request.get("env").and_then(Value::as_object)?
            .iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect();
        let cfg = self.host.config();
        call.seat().map(str::to_string).or_else(|| crate::facts::seat::chat_name(&env, &cfg.global_dir, cfg.front_state_root()))
    }

    /// The Devin subagent this tool call is, as the seat's own session store places it. None for the main agent's call and
    /// where nothing can place it (no seat, no record, a store that does not read): it is judged as the seat's, as before.
    pub(super) fn devin_subagent(&self, call: &DutyCall<'_>, payload: &Object) -> Option<String> {
        let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        // A call that names no id is an unplaced one, not the main agent's.
        let (session, id) = (text("session_id")?, text("tool_use_id").unwrap_or_default());
        let cfg = self.host.config();
        let seat = self.devin_seat(call)?;
        let register = fleetd_seats::record::Register::new(cfg.front_state_root().join("seats"), cfg.global_dir.join("seats"))
            .with_global_dir(&cfg.global_dir);
        let record = register.peek_map(&seat).ok().flatten()?;
        let agent = fleetd_seats::devinstore::subagent_of_call(&record, session, id).ok()?;
        let unplaced = agent.as_deref() == Some(fleetd_seats::devinstore::UNNAMED);
        if agent.is_none() {
            self.devin_spells.lock().unwrap_or_else(|e| e.into_inner()).remove(session);
        }
        agent.filter(|_| !unplaced || !self.devin_spell_over(&seat, session))
    }

    /// Whether this session's unplaced calls have gone on past `hooks.devin_unplaced_max_s` with none placed as the main
    /// agent's: they are the seat's again, as before its store was read, for a store or an id that changed shape must not
    /// leave the seat deaf. A named subagent's call ends no spell. Said once a spell, and counted in `hook.stats`.
    pub(super) fn devin_spell_over(&self, seat: &str, session: &str) -> bool {
        const SPELLS_KEPT: usize = 256;
        let max_s = self.host.live_settings().get("hooks.devin_unplaced_max_s").and_then(Value::as_u64).unwrap_or(600);
        let mut spells = self.devin_spells.lock().unwrap_or_else(|e| e.into_inner());
        if spells.len() >= SPELLS_KEPT && !spells.contains_key(session) {
            if let Some(oldest) = spells.iter().min_by_key(|(_, (began, _))| *began).map(|(s, _)| s.clone()) {
                spells.remove(&oldest);
            }
        }
        let (began, said) = spells.entry(session.to_owned()).or_insert_with(|| (Instant::now(), false));
        if began.elapsed() < Duration::from_secs(max_s) {
            return false;
        }
        if !std::mem::replace(said, true) {
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).devin_unplaced += 1;
            eprintln!("fleetd-hooks: no tool call of Devin seat {seat} (session {session}) was placed as its main agent's for {max_s}s: its unplaced calls take its chat rows again");
        }
        true
    }

    /// `fleet hooks ...` (crate::verbs) and `fleet friction ...` (crate::friction), the words after the verb.
    pub(super) fn handle_words(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let words = call.words();
        match words.first().map(String::as_str) {
            Some("hooks") => self.handle_hooks_words(&words),
            Some("friction") => {
                let cfg = self.host.config();
                let map = crate::facts::load_effective_settings_in_release(
                    &cfg.global_dir,
                    cfg.release_root.as_deref(),
                );
                // A window this verb cannot date is not a window. The failed read must reach the caller as a refusal,
                // never as 0.0 (1970), which would put every ledger row outside the window and print an empty census
                // as a measured zero; `friction::serve` refuses a nonpositive `now` too, as a second belt.
                let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).ok_or_else(|| {
                    Refusal::with(crate::friction::CLOCK_UNAVAILABLE, "fleet friction: the clock did not read; nothing was measured")
                })?;
                if words.get(1).map(String::as_str) == Some("record") && !crate::verbs::asks_help(&words[1..]) {
                    // The git hooks' counter: it writes the caller's row and latch, from the caller's session and cwd.
                    let text = |k: &str| call.request.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
                    let wired = cfg.chat.as_ref().map(|seam| seam.0.chat_dir().to_path_buf());
                    let chat_dir = crate::facts::call_chat_dir(&BTreeMap::new(), wired.as_deref(), &map, &cfg.global_dir);
                    let record = crate::friction_record::Call {
                        global_dir: &cfg.global_dir,
                        chat_dir: &chat_dir,
                        settings: &map,
                        name: call.seat(),
                        session: text("session").or_else(|| call.session_id()),
                        agent: helper_agent(call.request),
                        cwd: text("cwd"),
                        now,
                    };
                    let served = crate::friction_record::serve(&record, &words[2..]);
                    // The refusal is on disk now; this wake is the hint that drains it into the digest.
                    self.friction_wake();
                    return Ok(served.to_value());
                }
                let state_root = self.state_root.as_deref().unwrap_or(&cfg.global_dir);
                let answer = crate::friction::serve_with(
                    &cfg.global_dir,
                    state_root,
                    &map,
                    &words[1..],
                    now,
                    self.friction_tasks.as_deref(),
                    call.seat(),
                    self.friction_seams.as_ref(),
                )?;
                Ok(as_help(&words, answer).to_value())
            }
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    pub(super) fn handle_hooks_words(&self, words: &[String]) -> Result<Value, Refusal> {
        let config = self.host.config();
        let global_dir = config.global_dir.clone();
        let places = crate::verbs::Places {
            state_root: self.state_root.clone().unwrap_or_else(|| global_dir.clone()),
            artifacts: crate::verbs::artifact_root(
                &global_dir,
                config.settings.get(crate::verbs::ARTIFACT_ROOT_KEY).and_then(Value::as_str),
            ),
            global_dir,
        };
        let front = || crate::verbs::Front {
            stats: self.stats(),
            served: Event::ALL
                .iter()
                .map(|e| e.as_str())
                .filter(|e| self.config.served_events.contains(*e))
                .map(str::to_owned)
                .collect(),
        };
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let answer = crate::verbs::serve(&places, &front, &words[1..], now);
        Ok(as_help(words, answer).to_value())
    }

    pub(super) fn handle_relevance_score(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        let text = call
            .request
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score text must be a non-empty string",
                )
            })?;
        let raw_cands = call
            .request
            .get("candidates")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidates must be a non-empty list",
                )
            })?;
        if raw_cands.len() > self.inject_config.max_candidates {
            return Err(Refusal::with(
                "invalid_request",
                format!(
                    "relevance.score candidates over {}",
                    self.inject_config.max_candidates
                ),
            ));
        }

        let mut candidates = Vec::with_capacity(raw_cands.len());
        let mut scrub_inputs: Vec<&str> = Vec::with_capacity(raw_cands.len() + 1);
        scrub_inputs.push(text);
        for item in raw_cands {
            let obj = item.as_object().ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidate needs string id and note",
                )
            })?;
            let id = obj.get("id").and_then(Value::as_str).ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidate needs string id and note",
                )
            })?;
            let note = obj.get("note").and_then(Value::as_str).ok_or_else(|| {
                Refusal::with(
                    "invalid_request",
                    "relevance.score candidate needs string id and note",
                )
            })?;
            let keywords = obj
                .get("keywords")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            scrub_inputs.push(note);
            candidates.push(Candidate {
                id: id.to_string(),
                note: note.to_string(),
                keywords,
            });
        }

        if !self.config.relevance_scorer_enabled {
            return Err(Refusal::with(
                "scorer_unconfigured",
                "no relevance scorer is configured (relevance.scorer_url)",
            ));
        }

        let result = score_candidates(text, &candidates, None, &self.inject_config);
        let ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
        let keep = rerank(
            &ids,
            &result.scores,
            self.inject_config.relevance_threshold,
            self.inject_config.default_candidates,
        );
        let kept_set: BTreeSet<&str> = keep.iter().map(String::as_str).collect();
        let drop: Vec<String> = ids
            .into_iter()
            .filter(|id| !kept_set.contains(id.as_str()))
            .collect();
        let scrub = scrub_hits(&scrub_inputs);

        Ok(json!({
            "scores": result.scores,
            "keep": keep,
            "drop": drop,
            "threshold": self.inject_config.relevance_threshold,
            "model": "tfidf-keyword",
            "scrub": scrub,
        }))
    }

}

/// The front's own words its hooks read, by name: its environment can hold keys, so the rest is never handed on. They
/// answer where a setting or a record means the host's home; what a call says of its caller comes with the call
/// (`Call::with_peer_environ`). A name that is missing is said here, once a start.
pub(super) fn own_environ(env: &dyn Fn(&str) -> Option<String>) -> BTreeMap<String, String> {
    ["HOME", "PATH"]
        .into_iter()
        .filter_map(|name| {
            let value = env(name).filter(|v| !v.is_empty());
            if value.is_none() {
                eprintln!("fleetd: the hooks have no {name}: this process was started without one, and what they read by it stays silent");
            }
            Some((name.to_owned(), value?))
        })
        .collect()
}

pub(super) fn resolve_rules_dir(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    release_root: Option<&Path>,
) -> Option<std::path::PathBuf> {
    if let Some(configured) = settings
        .get("hooks.rules_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let p = std::path::PathBuf::from(configured);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Ok(env_dir) = std::env::var("FLEET_RULES_DIR") {
        let p = std::path::PathBuf::from(env_dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    let local = global_dir.join("rules");
    if release_root.is_none() && local.is_dir() {
        return Some(local);
    }
    if let Some(configured_release) = std::env::var_os("FLEET_RELEASE_ROOT") {
        let p = std::path::PathBuf::from(configured_release).join("rules");
        if p.is_dir() {
            return complete_release_rules(p);
        }
    }
    if let Some(release_root) = release_root {
        // A damaged running release is unavailable, not an invitation to load another release's policy.
        return complete_release_rules(release_root.join("rules"));
    }
    for rel in ["release/current/rules", "current/rules"] {
        let p = global_dir.join(rel);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

pub(super) fn complete_release_rules(dir: std::path::PathBuf) -> Option<std::path::PathBuf> {
    const FILES: &str = include_str!("../../../../../rules/files.txt");
    if !std::fs::symlink_metadata(&dir).ok()?.is_dir() {
        return None;
    }
    let mut files = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).ok()? {
        let entry = entry.ok()?;
        if entry.path().extension().is_some_and(|ext| ext == "ts") {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            files.insert(entry.file_name().into_string().ok()?);
        }
    }
    files.iter().map(String::as_str).eq(FILES.lines()).then_some(dir)
}

pub(super) fn writes_hook_after(_request: &Map<String, Value>) -> bool { true }
pub(super) fn writes_hook_policy(request: &Map<String, Value>) -> bool { request.get("attempt").and_then(Value::as_str).is_some() }

pub(super) fn format_eval_error(err: &EvaluationError) -> String {
    match err {
        EvaluationError::Missing(detail)
        | EvaluationError::Uncertain(detail)
        | EvaluationError::Failed(detail) => detail.clone(),
        EvaluationError::Selection(sel) => format!("selection:{sel:?}"),
    }
}

impl Duty for HooksDuty {
    /// Duty 6's resident memory: the after-seen ring (after_seen_cap), the staged settlements, the counters, the agy
    /// adapter's memory, the pinned rows, the warm door-store cache, QuickJS runtimes/modules, and measured mood seats.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{bytes_of, over_budget, shallow_tree, Reading, Skip};
        let mut out = self.host.census();
        out.push(self.adapters.census());
        out.push(
            Reading::new("hooks.after_seen", "duty.rs:HooksDuty::after_seen", "hooks.after_seen_cap")
                .bound(self.config.after_seen_cap)
                .read(&self.after_seen, |r, seen| r.entries(seen.len()).bytes(seen.heap_bytes())),
        );
        out.push(
            Reading::new("hooks.after_done", "duty.rs:HooksDuty::after_done", "hooks.after_seen_cap")
                .bound(self.config.after_seen_cap)
                .read(&self.after_done, |r, done| r.entries(done.len()).bytes(done.heap_bytes())),
        );
        out.push(Reading::new("hooks.staged", "duty.rs:HooksDuty::staged", "settled or evicted per answer").read(&self.staged, |r, staged| {
            r.entries(staged.len()).bytes((staged.capacity() * std::mem::size_of::<StagedEntry>()) as u64)
        }));
        out.extend(crate::tailmeter::FrontTail::census(&self.tail));
        out.push(Reading::new("hooks.afterfx.inflight", "duty.rs:HooksDuty::afterfx_inflight", "concurrent in-flight after-work keys").read(&self.afterfx_inflight, |r, m| {
            let slots = m.len().saturating_mul(2 * std::mem::size_of::<usize>() + std::mem::size_of::<AfterfxApply>());
            r.entries(m.len()).bytes(shallow_tree(m).saturating_add(slots) as u64)
        }));
        out.push(Reading::new("hooks.afterfx.staged", "duty.rs:HooksDuty::afterfx_staged", "unsettled staged after-work keys").read(&self.afterfx_staged, |r, m| {
            r.of(m.len(), m)
        }));
        out.push(Reading::new("hooks.afterfx.open_attempts", "duty.rs:HooksDuty::afterfx_open_attempts", "open failing after-work keys").read(&self.afterfx_open_attempts, |r, opt| {
            match opt {
                Some(m) => r.of(m.len(), m),
                None => r.entries(0).bytes(0),
            }
        }));
        out.push(Reading::new("hooks.aftlog_flight", "duty.rs:HooksDuty::aftlog_flight", "in-flight aftlog sessions").read(&self.aftlog_flight, |r, s| {
            r.of(s.len(), s)
        }));
        out.push(Reading::new("hooks.devin_spells", "duty.rs:HooksDuty::devin_spells", "active devin sessions").read(&self.devin_spells, |r, m| {
            r.of(m.len(), m)
        }));
        out.push(Reading::new("hooks.friction_tick_report", "duty.rs:HooksDuty::friction_tick_report", "last friction tick lines").read(&self.friction_tick_report, |r, v| {
            r.of(v.len(), v)
        }));
        out.push(Reading::new("hooks.stats", "duty.rs:HooksDuty::stats", "counter names").read(&self.stats, |r, s| {
            let keys = s.adapter_here.len() + s.adapter_adapted.len() + s.adapter_context_dropped.len() + s.adapter_unknown_tool.len() + s.not_moved.len() + s.not_moved_rules.len() + s.events.len() + s.rungs.len();
            let bytes = bytes_of(&s.adapter_here) + bytes_of(&s.adapter_adapted) + bytes_of(&s.adapter_context_dropped) + bytes_of(&s.adapter_unknown_tool) + bytes_of(&s.not_moved) + bytes_of(&s.not_moved_rules) + (shallow_tree(&s.events) + shallow_tree(&s.rungs)) as u64;
            r.entries(keys).bytes(bytes)
        }));
        let qjs_rt = Reading::new("hooks.quickjs.runtimes", "quickjs.rs:LIVE", "QuickJsLimits::memory_bytes (16 MiB)");
        let qjs_mod = Reading::new("hooks.quickjs.modules", "quickjs.rs:QuickJsEngine::modules", "rules/*.ts compiled modules");
        if over_budget() {
            out.push(qjs_rt.skipped(Skip::OverBudget));
            out.push(qjs_mod.skipped(Skip::OverBudget));
        } else {
            let qjs = self.host.engine_heap_census();
            if qjs.skipped {
                out.push(qjs_rt.skipped(Skip::Busy));
                out.push(qjs_mod.skipped(Skip::Busy));
            } else {
                let mut rt = qjs_rt.entries(qjs.runtimes).bytes(qjs.total_bytes);
                if qjs.bound_bytes > 0 {
                    rt = rt.bound_bytes(qjs.bound_bytes);
                }
                out.push(rt);
                out.push(qjs_mod.entries(qjs.modules).bytes(qjs.module_bytes));
            }
        }
        out.push(
            Reading::new(
                "hooks.afterfx.compact_index",
                "duty.rs:HooksDuty::afterfx_last",
                "COMPACT_INDEX_MAX_BYTES (16 MiB) write-through after-effects.jsonl compaction index",
            )
            .bound(crate::settle::afterfx::COMPACT_INDEX_MAX_ENTRIES)
            .bound_bytes(crate::settle::afterfx::COMPACT_INDEX_MAX_BYTES as u64)
            .read(&self.afterfx_last, |r, map| {
                let entries: usize = map.values().map(|wm| wm.compact_index.entry_count()).sum();
                let bytes: usize = map.values().map(|wm| wm.compact_index.approx_bytes()).sum();
                r.entries(entries).bytes(bytes as u64)
            }),
        );
        out.push(crate::facts::mood::seats_census_reading());
        out
    }

    fn number(&self) -> u8 {
        6
    }

    fn ops(&self) -> &[&'static str] {
        &HOOKS_OPS
    }

    fn verbs(&self) -> &[&'static str] {
        &crate::verbs::VERBS
    }

    /// `fleet friction record` reads the ONE caller-env name that can name an agent inside the caller's session: `FLEET_HELPER_AGENT`, the mark a headless helper's own start carries (fleetd-seats launch_headless_helper; the hooks duty already promotes it to `agent_id` on hook calls).
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        let words = fleetd_infra::duty::words(request).unwrap_or_default();
        match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
            (Some("friction"), Some("record")) => &["FLEET_HELPER_AGENT"],
            _ => &[],
        }
    }

    fn call(&self, call: &DutyCall<'_>) -> Result<Value, Refusal> {
        match call.op {
            "hook.policy" => self.handle_policy(call),
            "hook.after" => self.handle_after(call),
            "hook.stats" => self.handle_stats(),
            "relevance.score" => self.handle_relevance_score(call),
            WORDS_OP => self.handle_words(call),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    fn settled(&self, token: &str, delivered: bool) {
        let staged = {
            let mut held = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            held.iter().position(|entry| entry.0 == token).and_then(|at| held.remove(at))
        };
        let Some((_, settlement, seat, refused, afterfx_key, hint)) = staged else {
            self.settle_journaled(token, delivered);
            self.maybe_drain_afterfx();
            return;
        };
        // What one response holds is settled by that response, before the logical call's once-only after-work.
        crate::settle::answered(&self.record_env(), &settlement, delivered, self.config.fold_wait);
        drop(hint); // The ledger is visible before another answer can reserve this hint.
        if delivered {
            // Delivery is known: the journal row is now the drain's to judge alongside this settle —
            // `settle_delivered` claims the key's apply slot or waits out a drain already holding it.
            if let Some(key) = &afterfx_key {
                self.unstage_afterfx(key);
            }
            self.settle_delivered(&settlement, token, seat.as_deref(), refused.as_deref());
        } else {
            // KNOWN-undelivered: terminal `drop`, never replayed — only a crash's unknown delivery replays. The `drop` mark
            // lands BEFORE the staged hold lifts, so a drain never sees the row open and unmarked.
            let key = crate::settle::settle_key(&settlement.call_id, &settlement.payload);
            if self.journal_on() {
                let _ = self.mark_afterfx(&self.journal_root(), &key, token, "drop", Some("answer never written"));
            }
            if let Some(key) = &afterfx_key {
                self.unstage_afterfx(key);
            }
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).settle_dropped += 1;
        }
        self.maybe_drain_afterfx();
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        match op {
            "hook.after" => Some(writes_hook_after),
            "hook.policy" => Some(writes_hook_policy),
            // `fleet hooks` only reads (status, latency, unanswered); `fleet friction record` counts.
            WORDS_OP => Some(words_write),
            _ => None,
        }
    }

    fn closing(&self, deadline: Instant) {
        self.snapshot_clock.seal(deadline);
    }

    fn stop(&self) {
        let verdict = self.snapshot_clock.drain();
        if verdict != "drained" {
            let alive = self.snapshot_clock.alive();
            eprintln!(
                "fleetd: stop: rulehost publisher {verdict} at close (still running: {}); quiescence not certified",
                if alive.is_empty() { "none".to_owned() } else { alive.join(", ") }
            );
        }
        self.after_pool.shutdown();
        self.afterfx_syncer.shutdown(Duration::from_secs(5));
    }

    fn warm(&self) -> bool {
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let _ = self.friction_tick(now);
        // The hub-cost trap folder lives under the hook chain's state root (`hubcost.trap_env` hands the rule
        // `ChainConfig::state_root`, `<global>/.state/hooks` by default; the trap effect writes
        // `<that>/.state/hub-cost/scripts/<id>.sh`). The front's own state root (`fleetd-front`) is a different folder:
        // pruning it left the live trap folder untouched. Both bounds are settings; one pass is bounded
        // (hubcost::PRUNE_BATCH).
        let trap_root = &self.host.config().state_root;
        let settings = self.host.live_settings();
        let _ = crate::hubcost::sweep_with_settings(trap_root, &settings);
        let _ = crate::hubcost::prune_scripts_with_settings(trap_root, &settings, now);
        if let Some(extra) = self.state_root.as_deref() {
            if extra != trap_root {
                let _ = crate::hubcost::sweep_with_settings(extra, &settings);
                let _ = crate::hubcost::prune_scripts_with_settings(extra, &settings, now);
            }
        }
        true
    }
}

/// `cli.run`'s classifier for this duty's verbs: `fleet friction record` writes the caller's ledger row and latch; `fleet
/// hooks` and the friction census write nothing.
pub(super) fn words_write(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().map(String::as_str) == Some("friction")
        && words.get(1).map(String::as_str) == Some("record")
        && !crate::verbs::asks_help(&words[1..])
}

pub(super) fn as_help(words: &[String], answer: fleetd_infra::duty::CliAnswer) -> fleetd_infra::duty::CliAnswer { answer.as_help(words) }
pub(super) fn process_started() -> Option<f64> { fleetd_infra::proc::process_started_epoch() }
pub(crate) fn process_age_s() -> Option<f64> { fleetd_infra::proc::process_age_secs() }

/// What a policy call carries to its settlement besides the answer: the Stop's reads record, the caller's declared seat
/// and the chat store its facts read ([`Settlement`]).
#[derive(Default)]
pub(crate) struct Carried {
    pub(super) hint: Option<crate::settle::prompt::HintReservation>,
    pub(super) reads: Option<Arc<crate::settle::stopreads::ReadsRec>>,
    pub(super) chat_name: Option<String>,
    pub(super) chat_dir: Option<std::path::PathBuf>,
    /// A Stop's rule notes held for the seat's next answer that carries notes (crate::turnnote); empty elsewhere.
    pub(super) held_notes: Vec<String>,
}

