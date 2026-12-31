use super::*;

impl ProductionRuleHost {
    pub(super) fn resolve_plan_bindings(
        &self,
        seat: &str,
        cwd: Option<&str>,
    ) -> Result<Vec<fleetd_tasks::PlanAssignment>, String> {
        if let Some(tasks) = self.config.tasks.get() {
            return tasks.active_plan_assignments(seat, cwd);
        }
        fleetd_tasks::Tasks::open(&self.config.global_dir)
            .active_plan_assignments_if_present(seat, cwd)
    }

    /// The seat's cap as `subagent_cap.ts` reads it (measured `subagent_cap.qualification.cap`, else `subagent_cap.limit`):
    /// `None` when it does not read (the rule defers), or when it reads 0 (a walled pool: the rule refuses with its own
    /// words and mood blocker, so this guard takes no lane ahead of it).
    /// Beside it, the number its whole login shares, where that is what the cap comes from.
    pub(super) fn spawn_reserve_limit(&self, call: &Call, seat: Option<&str>) -> Option<(i64, Option<crate::spawnreserve::Login>)> {
        let seat = seat.filter(|s| !s.is_empty())?;
        let mut host = self.fact_host(call);
        let mut ask = |fact: &str| host.read(fact, &Value::String(seat.to_owned())).ok();
        if let Some(qual) = ask("subagent_cap.qualification") {
            if qual.get("not_moved").is_some() || qual.get("raised").is_some() {
                return None;
            }
            if let Some(cap) = qual.get("cap").and_then(Value::as_i64) {
                return (cap > 0).then_some((cap, None));
            }
        }
        let limit = ask("subagent_cap.limit")?;
        if limit.get("not_moved").is_some() || limit.get("raised").is_some() {
            return None;
        }
        let cap = limit.get("limit").and_then(Value::as_i64).filter(|&cap| cap > 0)?;
        Some((cap, crate::spawnreserve::Login::of(&limit)))
    }

    /// The fact host of this call, as the hosted rules read it: every live reader and every fact another duty serves.
    pub(super) fn fact_host(&self, call: &Call) -> crate::facts::CallFactHost {
        let ctx = crate::facts::LiveFactContext::new(
            self.config.global_dir.clone(),
            self.config.state_root.clone(),
            Scalars::of_call(call),
            call.payload().clone(),
            call.peer_environ().unwrap_or(&self.config.environ).clone(),
            self.config.settings.clone(),
            Arc::new(self.config.fact_caps.clone()),
            None,
        );
        let ctx = Arc::new(ctx);
        let mut host = crate::facts::CallFactHost::with_live_readers(Arc::clone(&ctx));
        for (name, read) in &self.config.external_facts {
            let (read, ctx) = (Arc::clone(read), Arc::clone(&ctx));
            host.register_reader(name.as_str(), Box::new(move |args: &Value| read(args, ctx.handed_payload())));
        }
        host
    }

    pub(super) fn check_spawn_row_guard(&self, call: &Call, proved: Option<&str>) -> (Vec<String>, Option<String>, Option<String>) {
        const READ_ONLY: [&str; 5] = ["explore", "explorer", "research", "reviewer", "plan"];
        let payload = call.payload();
        let Some(tool) = payload.get("tool_name").and_then(Value::as_str) else {
            return (Vec::new(), None, None);
        };
        let wakes = tool == DEVIN_SPAWN
            && payload
                .get("tool_input")
                .and_then(|given| given.get("resume"))
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty());
        if !(SPAWN_TOOLS.contains(&tool) || tool == "Workflow") || wakes {
            return (Vec::new(), None, None);
        }
        let Some(ti) = payload.get("tool_input").and_then(Value::as_object) else {
            return (Vec::new(), None, None);
        };
        let kind = ti.get("subagent_type").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !kind.is_empty() && READ_ONLY.iter().any(|ro| ro.eq_ignore_ascii_case(kind)) {
            return (Vec::new(), None, None);
        }
        let desc = ti.get("description").and_then(Value::as_str).unwrap_or("");
        let prompt = ti.get("prompt").and_then(Value::as_str).unwrap_or("");
        let desc_rows = fleetd_tasks::custody::brief_task_ids(desc, "");
        let titled = !desc_rows.is_empty();
        // What follows PRIOR-ART on a line is history, never the row this helper works.
        let said: String = prompt
            .lines()
            .map(|l| l.split("PRIOR-ART").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let candidates = if titled { desc_rows } else { said_task_ids(&said) };
        if candidates.is_empty() {
            return (Vec::new(), None, None);
        }
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let lift_s = fleetd_tasks::resident::idleassigned::STANDDOWN_LIFT_S;
        // 1. Refuse when the row this brief WORKS on is closed, or when the row it targets is marked HOLD or DROP
        //    (uses the shared Tasks reader so both native and routed task rows are checked). A closed row is the work
        //    when the description names it (unless KIND is read/sweep/design/last-read), or when the brief states a
        //    working KIND and every row it names outside PRIOR-ART is closed. A helper that only cites a row (on
        //    PRIOR-ART, beside its own row, or with a read-only KIND) takes no reservation on the cited row.
        let kind_of_work = fleetd_infra::helperplaces::stated_kind(prompt);
        let kind_of_work = kind_of_work.as_deref();
        let is_reader = kind_of_work.is_some_and(|k| ["read", "sweep", "design", "last-read"].contains(&k));
        let is_worker = kind_of_work.is_some_and(|k| ["build", "cure", "guard", "path", "login", "deletion", "long-build"].contains(&k));
        let mut fallback_tasks: Option<fleetd_tasks::Tasks> = None;
        let mut read_row = |id: &str| match self.config.tasks.get() {
            Some(t) => t.row_strict(id).ok().flatten(),
            None => {
                let store = fallback_tasks.get_or_insert_with(|| fleetd_tasks::Tasks::open(&self.config.global_dir));
                store.row_strict(id).ok().flatten()
            }
        };
        let loaded: Vec<(String, Option<Map<String, Value>>)> =
            candidates.into_iter().map(|id| { let row = read_row(&id); (id, row) }).collect();
        // A description refuses on any closed row it names; a brief's text only when no row it names is left to work.
        let check_closed = if titled { !is_reader } else { is_worker };
        if check_closed {
            let mut shut: Option<(&str, &Map<String, Value>)> = None;
            for (id, row) in &loaded {
                match row.as_ref().filter(|r| fleetd_tasks::record::closed(r)) {
                    Some(row) => {
                        shut.get_or_insert((id.as_str(), row));
                        if titled {
                            break;
                        }
                    }
                    None if !titled => {
                        shut = None;
                        break;
                    }
                    None => {}
                }
            }
            if let Some((id, row)) = shut {
                let state = fleetd_tasks::record::s(row, "state");
                let closed = row.get("closed").and_then(Value::as_object);
                let by = closed
                    .and_then(|c| c.get("by"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("by").and_then(Value::as_str))
                    .unwrap_or("unknown");
                let why = closed
                    .and_then(|c| c.get("why"))
                    .and_then(Value::as_str)
                    .unwrap_or("no reason recorded");
                return (
                    Vec::new(),
                    Some(format!(
                        "[fleet row-guard] {id} is {state} (by {by}: {why}); do not start a helper on a closed or dropped row. If this helper only reads about {id}, begin the brief with the line `KIND: read`; {}",
                        fleetd_tasks::actuator::NEW_ROW
                    )),
                    None,
                );
            }
        }
        // The row(s) this brief targets: description rows when titled; otherwise open rows outside PRIOR-ART,
        // picking the explicitly worked row when multiple open rows are named so cited rows are never taken or held.
        let open_ids: Vec<String> = loaded
            .iter()
            .filter(|(_, row)| row.as_ref().is_none_or(|r| !fleetd_tasks::record::closed(r)))
            .map(|(id, _)| id.clone())
            .collect();
        let judged_rows: Vec<String> = if titled || open_ids.len() <= 1 {
            open_ids
        } else {
            let chosen = explicit_worked_row(&said, &open_ids).unwrap_or_else(|| open_ids[0].clone());
            vec![chosen]
        };
        let reads_one_commit = is_reader
            && said
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w.len() == 40 && fleetd_infra::notary_receipt::is_sha(w))
            && !["CURE", "LANE"].iter().any(|label| fleetd_infra::helperplaces::states_line(prompt, label));
        let mut held_note: Option<String> = None;
        for id in &judged_rows {
            let Some(row) = loaded.iter().find(|(k, _)| k == id).and_then(|(_, r)| r.as_ref()) else { continue };
            if let Some(hold) = fleetd_tasks::actuator::row_hold_or_drop(row, now, lift_s) {
                let dropped = fleetd_tasks::actuator::row_drop(row);
                let reads = if dropped.is_none() { "; a read of one commit passes: KIND: read and its full sha" } else { "" };
                // A reader is told of the drop, which no lifted hold takes off; a builder of the first mark, as before.
                let hold = match dropped {
                    None if reads_one_commit => {
                        held_note.get_or_insert_with(|| {
                            format!("[fleet row-guard] {id} is marked hold by {}: {}; this helper reads one commit and takes nothing on it.", hold.by, hold.why)
                        });
                        continue;
                    }
                    Some(dropped) if reads_one_commit => dropped,
                    _ => hold,
                };
                return (
                    Vec::new(),
                    Some(format!(
                        "[fleet row-guard] {id} is marked {} by {}: {}; do not start a helper on a held or dropped row{reads}. {}",
                        hold.kind, hold.by, hold.why, hold.lift
                    )),
                    None,
                );
            }
            if let Some(hold) = fleetd_tasks::brief::no_cure_hold(Some(self.config.global_dir.as_path()), row) {
                return (
                    Vec::new(),
                    Some(format!(
                        "[fleet row-guard] {id} ends: {}; do not start a helper on it — its owner closes it with `fab task close {id} --because`. {}",
                        hold.why(),
                        fleetd_tasks::actuator::NEW_ROW
                    )),
                    None,
                );
            }
        }
        // A helper that only reads/cites rows (or targets no open row) takes no reservation and blocks no worker.
        if is_reader || judged_rows.is_empty() {
            return (Vec::new(), None, held_note);
        }
        let part = fleetd_infra::helperplaces::stated_part(prompt);
        let judged_keys: Vec<String> = judged_rows
            .iter()
            .map(|id| fleetd_infra::helperplaces::row_take_key(id, part.as_deref()))
            .collect();
        let mut beside: Option<String> = None;
        let mut tell = |holders: &[(&String, &String)]| {
            let Some(part) = part.as_deref() else { return };
            if let Some((row, who)) = judged_rows.iter().find_map(|id| holders.iter().find(|(held, _)| *held == id)) {
                beside.get_or_insert_with(|| row_beside_note(row, who, part));
            }
        };
        // 2. Refuse when a living headless helper already works any target row.
        if let Ok(headless) = fleetd_seats::duty::headless_helper_owners(
            &self.config.global_dir,
            self.config.front_state_root(),
            None,
        ) {
            tell(&headless.iter().collect::<Vec<_>>());
            for key in &judged_keys {
                if let Some((held, who)) = headless
                    .iter()
                    .find(|(h, _)| fleetd_infra::helperplaces::row_keys_conflict(h, key))
                {
                    return (Vec::new(), Some(row_busy_refusal(held, who) + &self.helper_since(who)), None);
                }
            }
        }
        // 3. Refuse when another living in-agent helper in this session (or on the target row's owner seat when a
        //    different seat tries to work it) already works any target row.
        let seat_owned = proved
            .map(str::to_owned)
            .or_else(|| self.judged_seat(call))
            .unwrap_or_else(|| "seat".to_owned());
        let smap: Map<String, Value> = self.config.settings.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if let Ok(knobs) = fleetd_tasks::lane_census::Knobs::of(&smap) {
            let memo_s = smap
                .get("stopguard.slots_memo_s")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n > 0.0)
                .unwrap_or(300.0);
            let max_bytes = smap
                .get("planner.slots_memo_max_bytes")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n >= 1.0)
                .unwrap_or(65536.0) as u64;
            let has_tx = payload
                .get("transcript_path")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let own_session = if has_tx {
                Some(Value::Object(payload.iter().map(|(k, v)| (k.clone(), v.clone())).collect()))
            } else {
                let memo_path = fleetd_tasks::lane_census::slots_memo_path(&self.config.global_dir, &smap, &seat_owned);
                fleetd_tasks::lane_census::session_from_memo(&memo_path, &seat_owned, now, memo_s, max_bytes)
                    .ok()
                    .flatten()
            };
            let mut extra_seats: Vec<String> = Vec::new();
            for id in &judged_rows {
                let owner = loaded
                    .iter()
                    .find(|(k, _)| k == id)
                    .and_then(|(_, r)| r.as_ref())
                    .and_then(|r| r.get("owner"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case(&seat_owned));
                if let Some(owner) = owner {
                    if !extra_seats.iter().any(|s| s.eq_ignore_ascii_case(owner)) {
                        extra_seats.push(owner.to_owned());
                    }
                }
            }
            let mut check_seat = |seat_name: &str, session_val: Option<&Value>| -> Option<String> {
                let in_agent = fleetd_tasks::lane_census::running_helper_rows(
                    session_val,
                    seat_name,
                    now,
                    &knobs,
                    None,
                )
                .ok()?;
                tell(&in_agent.iter().collect::<Vec<_>>());
                for key in &judged_keys {
                    if let Some((held, who)) = in_agent
                        .iter()
                        .find(|(h, _)| fleetd_infra::helperplaces::row_keys_conflict(h, key))
                    {
                        return Some(row_busy_refusal(held, who));
                    }
                }
                None
            };
            if let Some(refusal) = check_seat(&seat_owned, own_session.as_ref()) {
                return (Vec::new(), Some(refusal), None);
            }
            for owner in &extra_seats {
                let memo_path = fleetd_tasks::lane_census::slots_memo_path(&self.config.global_dir, &smap, owner);
                let owner_session = fleetd_tasks::lane_census::session_from_memo(&memo_path, owner, now, memo_s, max_bytes)
                    .ok()
                    .flatten();
                if let Some(refusal) = check_seat(owner, owner_session.as_ref()) {
                    return (Vec::new(), Some(refusal), None);
                }
            }
        }
        let mut asked_notes: Vec<String> = Vec::new();
        for id in &judged_rows {
            if let Some(row) = loaded.iter().find(|(k, _)| k == id).and_then(|(_, r)| r.as_ref()) {
                if let Some(line) = fleetd_tasks::asked_line(&self.config.global_dir, row) {
                    if !prompt.contains(&line) && !asked_notes.contains(&line) {
                        asked_notes.push(line);
                    }
                }
                fleetd_tasks::hand_to(&self.config.global_dir, row, &seat_owned);
            }
        }
        let shape_note = (!fleetd_tasks::brief::text_has_same_shape(prompt))
            .then(|| {
                let row = judged_rows
                    .iter()
                    .find_map(|id| loaded.iter().find(|(k, _)| k == id).and_then(|(_, r)| r.as_ref()))?;
                match self.config.tasks.get() {
                    Some(t) => t.same_shape_line_nonblocking(row, 3),
                    None => fallback_tasks.as_ref().and_then(|t| t.same_shape_line(row, 3)),
                }
            })
            .flatten();
        let mut parts: Vec<String> = Vec::new();
        if let Some(b) = beside { parts.push(b); }
        parts.extend(asked_notes);
        if let Some(s) = shape_note { parts.push(s); }
        let note = (!parts.is_empty()).then(|| parts.join("\n"));
        (judged_keys, None, note)
    }

    /// `` for the headless helper `who` names, by its leader's kernel start; "" when unread.
    pub(super) fn helper_since(&self, who: &str) -> String {
        let since = || {
            let helpers = fleetd_seats::duty::headless_helpers(&self.config.global_dir, self.config.front_state_root(), None).ok()?;
            let pid = helpers.into_iter().find(|h| h.words() == who)?.pid?;
            let ticks = fleetd_infra::proc::process_starttime(u32::try_from(pid).ok()?)?;
            let stat = std::fs::read_to_string("/proc/stat").ok()?; // fail-open-allow: words only, the clause is left out
            let boot: u64 = stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
            let at = boot + u64::try_from(ticks).ok()? / fleetd_infra::proc::clock_ticks()?;
            Some(format!(" (running since {})", fleetd_bones::health_passes::clock_hm(at as f64)))
        };
        since().unwrap_or_default()
    }

    /// One lane of a spawn, taken before the hosted batch: `(the release owed, the refusal)`.
    ///
    /// No key signs a Claude seat's hook, so its launch is judged by the seat it names ([`Self::judged_seat`]), where its take
    /// ends with its helper's record. For it the door settles the race alone: a seat full by the count is left to
    /// `rules/subagent_cap.ts`, which reads the seat's family too and says what lifts the limit.
    pub(super) fn reserve_spawn_lane(&self, call: &Call, seat: Option<&str>, rows: &[String]) -> (Option<ValidatedEffect>, Option<String>) {
        let payload = call.payload();
        let Some(tool) = payload.get("tool_name").and_then(Value::as_str) else { return (None, None) };
        // A Devin call that wakes a finished helper is told by the rule and takes no lane, as a SendMessage does.
        let wakes = tool == DEVIN_SPAWN && payload.get("tool_input").and_then(|given| given.get("resume")).and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty());
        if !SPAWN_TOOLS.contains(&tool) || wakes {
            return (None, None);
        }
        let (on, ttl) = crate::spawnreserve::knobs(&self.config.settings);
        if !on {
            return (None, None);
        }
        // Without a key a Devin call is of the seat duty.rs named on it: one message starts several helpers, and the rule
        // alone counts none of them before the first is in the CLI's store.
        let seat = seat.or_else(|| payload.get("seat").and_then(Value::as_str).filter(|_| tool == DEVIN_SPAWN));
        let signed = seat.is_some();
        let judged_seat = seat.map(str::to_owned).or_else(|| self.judged_seat(call));
        let seat = seat.or_else(|| judged_seat.as_deref().filter(|_| crate::spawnreserve::settles_by_record(payload)));
        let cap_opt = self.spawn_reserve_limit(call, seat);
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        // When no numeric cap applies (uncapped, or no seat reads) but the brief targets task row(s), still serialize on `rows`
        // under the reservation lock when the payload carries a correlatable harness `tool_use_id`; calls without a
        // `tool_use_id` (e.g. policy probes) check live takes read-only without writing an un-settleable ghost lock.
        let rows_alone = || {
            if rows.is_empty() {
                return (None, None);
            }
            if !crate::spawnreserve::has_tool_use_id(payload) {
                return match crate::spawnreserve::busy_row(&self.config.state_root, rows, ttl, now) {
                    Ok(Some((row, holder))) => (None, Some(row_busy_refusal(&row, &holder))),
                    Ok(None) | Err(_) => (None, None),
                };
            }
            match crate::spawnreserve::reserve_with_rows(
                &self.config.state_root,
                i64::MAX,
                || Some(0),
                payload,
                judged_seat.as_deref(),
                rows,
                Some("in-agent"),
                ttl,
                now,
            ) {
                Ok(crate::spawnreserve::ReserveRowResult::Reserved(take)) => {
                    let mut args = Map::new();
                    args.insert("id".to_string(), Value::String(take.id));
                    (Some(ValidatedEffect { op: "spawn_reservation".to_string(), args }), None)
                }
                Ok(crate::spawnreserve::ReserveRowResult::RowBusy { row, holder }) => {
                    (None, Some(row_busy_refusal(&row, &holder)))
                }
                Ok(crate::spawnreserve::ReserveRowResult::Held | crate::spawnreserve::ReserveRowResult::Full) | Err(_) => (None, None),
            }
        };
        let Some((cap, login)) = cap_opt else { return rows_alone() };
        // The census is sampled INSIDE the record's lock (the closure below), so the count the decision uses is the
        // one at the decision: a count sampled before the lock can go stale while another launch's record appears.
        let mut sampled: Option<Option<i64>> = None;
        let census = |_| {
            *sampled.get_or_insert_with(|| self.census_live(call, cap, seat))
        };
        let outcome = crate::spawnreserve::reserve_counted(
            &self.config.state_root,
            cap,
            login.as_ref(),
            census,
            payload,
            seat,
            rows,
            Some("in-agent"),
            ttl,
            now,
        );
        let live = sampled.flatten().unwrap_or(0).max(0);
        match outcome {
            Ok(crate::spawnreserve::ReserveRowResult::Reserved(take)) => {
                let mut args = Map::new();
                args.insert("id".to_string(), Value::String(take.id));
                let effect = ValidatedEffect { op: "spawn_reservation".to_string(), args };
                (Some(effect), None)
            }
            Ok(crate::spawnreserve::ReserveRowResult::RowBusy { row, holder }) => {
                (None, Some(row_busy_refusal(&row, &holder)))
            }
            Ok(crate::spawnreserve::ReserveRowResult::Held) => (None, None),
            // A census that did not read is the rule's own unread case: it admits with a note, never a refusal here. What
            // the rule admits still holds the rows it works on.
            Ok(crate::spawnreserve::ReserveRowResult::Full) if sampled.flatten().is_none() || (!signed && live >= cap) => rows_alone(),
            Ok(crate::spawnreserve::ReserveRowResult::Full) => {
                let tail = self.xfam_tail(call, seat, cap);
                let reason = if tool == DEVIN_SPAWN {
                    format!(
                        "subagent cap (spawn): seat {} may run {cap} helper(s) at once and {live} run now{}, so this one is not started. {tail}",
                        seat.unwrap_or("?"),
                        if live < cap { ", with the rest of them just starting" } else { "" },
                    )
                } else if live >= cap {
                    format!(
                        "subagent cap (spawn): not started. Start it again when one of your helpers ends (its answer comes to you), or give its work to one of them; kill none. Seat {} has {live} live subagent(s) (subagents on disk and launch reservations), cap {cap}: this spawn would make {}, over the cap [source: subagent_cap.limit]. {tail}",
                        seat.unwrap_or("?"),
                        live.saturating_add(1),
                    )
                } else {
                    format!(
                        "subagent cap (spawn): not started. Start it again when one of them ends, or give its work to one of them: seat {} may run {cap} helper(s) at once and {live} run now, and starts sent with this one or just before it{} took the rest [source: subagent_cap.limit]. {tail}",
                        seat.unwrap_or("?"),
                        if login.is_some() { ", its own or those of the other agents on its login," } else { "" },
                    )
                };
                (None, Some(reason))
            }
            // Fail open: a record that does not read or lock admits unreserved, never a refusal.
            Err(_) => (None, None),
        }
    }

    /// The hook fact reads the disk census. The reservation adds this seat's outstanding takes under lock;
    /// the planner's separate free-slots memo uses `Knobs::reserving` to include them itself. What the reservation
    /// judges on is [`door_taken`], the places this seat's helpers take of `cap`: the census's `parts.waiting` names
    /// the ones that only wait, and they fill no lane up to the 2x waiting ceiling.
    pub(super) fn census_live(&self, call: &Call, cap: i64, seat: Option<&str>) -> Option<i64> {
        let got = self.fact_host(call).read("subagents.live", &json!({"enough": cap})).ok()?;
        let live = got.get("live").and_then(Value::as_i64).filter(|n| *n >= 0)?;
        let waiting = got.get("parts").and_then(|p| p.get("waiting")).and_then(Value::as_i64).filter(|n| *n >= 0);
        Some(door_taken(cap, live, waiting, seat, &self.config.settings))
    }

    pub(super) fn xfam_mates(&self, call: &Call, seat: &str) -> (Vec<String>, Option<String>, bool) {
        let word = |v: &Value| -> Option<String> {
            v.get("family_word")
                .and_then(Value::as_str)
                .or_else(|| v.get("family").and_then(Value::as_str))
                .filter(|f| !f.is_empty())
                .map(str::to_lowercase)
        };
        let mut host = self.fact_host(call);
        let read = host.read("capacity.read", &json!(seat)).unwrap_or(Value::Null);
        let Some(rows) = read
            .get("seats_room")
            .and_then(|room| room.get("seats"))
            .and_then(Value::as_array)
        else {
            return (Vec::new(), Some("the seats' room did not read".to_owned()), false);
        };
        struct Row {
            name: String,
            family: Option<String>,
            room: Option<f64>,
            live: Option<bool>,
        }
        let mut own: Option<String> = None;
        let mut rows_out: Vec<Row> = Vec::new();
        for row in rows {
            let Some(name) = row.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
            let fam = word(row);
            if name == seat {
                own = fam.clone();
            }
            rows_out.push(Row {
                name: name.to_owned(),
                family: fam,
                room: row.get("room").and_then(Value::as_f64),
                live: row.get("live").and_then(Value::as_bool),
            });
        }
        if own.is_none() {
            own = host.read("seat.record", &json!(seat)).ok().and_then(|rec| word(&rec));
        }
        let Some(own) = own else { return (Vec::new(), Some("your family did not read".to_owned()), false) };
        let mut names: Vec<String> = rows_out
            .iter()
            .filter(|row| {
                row.name != seat
                    && row.family.as_deref().is_some_and(|f| f != own)
                    && row.room.is_some_and(|r| r > 0.0)
                    && row.live == Some(true)
            })
            .map(|row| row.name.clone())
            .collect();
        let sendable = host.read("capacity.sendable", &json!({"seat": seat, "names": names})).unwrap_or(Value::Null);
        if let Some(allowed) = sendable.get("names").and_then(Value::as_array) {
            names.retain(|name| allowed.iter().any(|a| a.as_str() == Some(name)));
        }
        names.truncate(2);
        (names, None, sendable.get("cheap").and_then(Value::as_bool) == Some(true))
    }

    pub(super) fn xfam_tail(&self, call: &Call, seat: Option<&str>, cap: i64) -> String {
        let Some(seat) = seat.filter(|s| !s.is_empty()) else {
            return "the seats' room did not read, so no teammate of another family is named; a strong seat writes the red test, they build, you read the end.".to_owned();
        };
        let (names, why, cheap) = self.xfam_mates(call, seat);
        if cheap && cap > 0 && names.is_empty() && why.is_none() {
            return format!("all {cap} places are taken: this waits for the next one that ends; it stays yours.");
        }
        let room = if !names.is_empty() {
            let named: Vec<String> = names.iter().map(|name| match self.area_named(name) {
                Some(area) => format!("{name} (expert of {area:?})"),
                None => name.clone(),
            }).collect();
            format!(
                "{} of another family {} a free place",
                named.join(" and "),
                if names.len() == 1 { "has" } else { "have" },
            )
        } else if let Some(why) = &why {
            format!("{why}, so no teammate of another family is named")
        } else {
            "no teammate of another family has a free place".to_owned()
        };
        if cheap && why.is_none() {
            return format!("{room}.");
        }
        format!("{room}; a strong seat writes the red test, they build, you read the end.")
    }

    pub(super) fn area_named(&self, seat: &str) -> Option<String> {
        fleetd_seats::keycheck::recorded_area(&self.config.global_dir, &self.config.state_root, seat).ok().flatten()
    }

}

/// The last look before a start: the places this seat's helpers take of `cap`, as the board and the hand judge them, never every subagent alive.
pub fn door_taken(cap: i64, live: i64, waiting: Option<i64>, _seat: Option<&str>, settings: &BTreeMap<String, Value>) -> i64 {
    let holds = settings
        .get("subagent_cap.waiting_holds_lane")
        .or_else(|| crate::facts::catalog_default("subagent_cap.waiting_holds_lane"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parked_x = if holds { 1.0 } else { fleetd_infra::scoped_words::DEFAULT_WAITING_CEILING_X };
    fleetd_infra::helperplaces::taken_of(cap, live, waiting, parked_x)
}

pub(super) const SPAWN_WIP: &str = "spawn-wip";
/// Retired legacy release door fenced by hand (rules/legacy_fence.ts): native-only, so beside the list.
pub(super) const LEGACY_FENCE: &str = "legacy-fence";
pub(super) const IMAGE_READ: &str = "image-read";
pub(super) const POST_GUARD: &str = "post-guard";
/// The spawn door's lane reservation rung (crate::spawnreserve): the guard's own name in a refusal's friction tally.
pub(super) const SPAWN_GUARD: &str = "subagent-cap";
pub(super) const PLAN_CASES: &str = "plan-cases";
pub(super) const ROW_GUARD: &str = "row-guard";

/// Every distinct task row id named in `text` (after `PRIOR-ART` tails are stripped) in appearance order: explicit
/// task references (`task/N`, `tNNNNN`, ...) and `lane/<name>` tokens (which may hold bare 5-6 digit task numbers).
pub(super) fn said_task_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_all = |ids: Vec<String>| {
        for id in ids {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    };
    let bytes = text.as_bytes();
    let mut cursor = 0;
    let mut i = 0;
    while i + 5 < bytes.len() {
        let prev = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'/' | b'.' | b'-'));
        if !prev && bytes[i..].starts_with(b"lane/") && bytes[i + 5].is_ascii_alphanumeric() {
            let mut j = i + 6;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'.' | b'_' | b'-')) {
                j += 1;
            }
            push_all(fleetd_tasks::custody::explicit_task_ids(&text[cursor..i]));
            push_all(fleetd_tasks::custody::lane_task_ids(&text[i..j]));
            cursor = j;
            i = j;
            continue;
        }
        i += 1;
    }
    push_all(fleetd_tasks::custody::explicit_task_ids(&text[cursor..]));
    out
}

pub(super) fn row_busy_refusal(row: &str, holder: &str) -> String {
    let talk = if let Some(rest) = holder.strip_prefix("in-agent helper ") {
        let id = rest.split_whitespace().next().unwrap_or(holder);
        format!("send it to the running helper (`SendMessage` / `send_message` to `{id}`)")
    } else {
        format!("let {holder} finish or send it to its seat")
    };
    if holder.starts_with("headless helper ") {
        let task = row.split('#').next().unwrap_or(row);
        return format!(
            "[fleet row-guard] {row} is already worked by {holder}; do not start a second helper on the same row. Fleet started it itself: write a comment on {task} (`fab task comment {task}`), it is told at its next tool call, and it frees the row when it ends. Or name your own part: a line PART: <word> in your brief."
        );
    }
    format!(
        "[fleet row-guard] {row} is already worked by {holder}; do not start a second helper on the same row. To update it, {talk}, or name your own part: a line PART: <word> in your brief."
    )
}

/// The one note to a helper that takes a part beside `holder`, which holds the whole row.
pub(super) fn row_beside_note(row: &str, holder: &str, part: &str) -> String {
    let send = holder.strip_prefix("in-agent helper ").and_then(|rest| rest.split_whitespace().next())
        .map_or_else(String::new, |id| format!("send it to `{id}` (`SendMessage` / `send_message`), or "));
    format!("[fleet row-guard] {holder} works the rest of {row}: tell it which part you took: {send}`fab task comment {row} 'PART {part} is taken'`.")
}

/// When an untitled brief names more than one open row outside `PRIOR-ART`, pick the row explicitly designated as
/// this helper's work (`ROW:`/`TASK:` header, or a work-target phrase directly before a task or `lane/` token),
/// returning `None` when none matches so the caller falls back to the first open row.
pub(super) fn explicit_worked_row(said: &str, open_ids: &[String]) -> Option<String> {
    for line in said.lines() {
        let t = line.trim_start_matches([' ', '\t']);
        let t = t.strip_prefix(['-', '*']).filter(|l| l.starts_with([' ', '\t'])).unwrap_or(t).trim_start_matches([' ', '\t']);
        let t = t.strip_prefix('`').unwrap_or(t);
        let rest = ["ROW", "TASK"].iter().find_map(|h| {
            t.get(..h.len())
                .filter(|p| p.eq_ignore_ascii_case(h))
                .and_then(|_| t[h.len()..].strip_prefix('`').or(Some(&t[h.len()..])))
                .and_then(|r| r.trim_start_matches([' ', '\t']).strip_prefix(':'))
        });
        if let Some(rest) = rest {
            if let Some(id) = said_task_ids(rest).into_iter().find(|id| open_ids.contains(id)) {
                return Some(id);
            }
        }
    }
    const CUES: [&str; 10] = [
        "work on row",
        "work row",
        "work on",
        "work in",
        "work",
        "fix row",
        "fix",
        "finish it on",
        "finish on",
        "finish",
    ];
    let lower = said.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best: Option<(usize, String)> = None;
    for cue in CUES {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(cue) {
            let pos = from + rel;
            from = pos + cue.len();
            if pos > 0 && bytes[pos - 1].is_ascii_alphanumeric() {
                continue;
            }
            let after = pos + cue.len();
            if !bytes.get(after).is_some_and(|b| matches!(b, b' ' | b'\t')) {
                continue;
            }
            let rest = lower[after..].trim_start_matches([' ', '\t']);
            let tok = rest.split_whitespace().next().unwrap_or("").trim_matches(['`', '\'', '"']);
            let ids = if tok.starts_with("lane/") {
                fleetd_tasks::custody::lane_task_ids(tok)
            } else {
                fleetd_tasks::custody::explicit_task_ids(tok)
            };
            if let Some(id) = ids.into_iter().find(|id| open_ids.contains(id)) {
                if best.as_ref().is_none_or(|(best_pos, _)| pos < *best_pos) {
                    best = Some((pos, id));
                }
            }
        }
    }
    best.map(|(_, id)| id)
}

/// Whether a spawn `PostToolUse` payload launched an asynchronous/background subagent that continues running after
/// the tool returns (Claude `run_in_background` / `async_launched` / `isAsync`, or Antigravity `invoke_subagent` /
/// `conversationId`). A `PostToolUse` carrying a truthy `tool_response.error` failed and is never kept async.
pub(super) fn is_async_spawn(payload: &Map<String, Value>) -> bool {
    let tr = payload.get("tool_response").and_then(Value::as_object);
    let has_error = tr
        .and_then(|m| m.get("error"))
        .is_some_and(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.trim().is_empty(),
            _ => true,
        });
    if has_error {
        return false;
    }
    let agy_spawn = payload
        .get("toolCall")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        == Some("invoke_subagent");
    if agy_spawn {
        return true;
    }
    let bg_input = payload
        .get("tool_input")
        .and_then(Value::as_object)
        .and_then(|ti| ti.get("run_in_background"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if bg_input {
        return true;
    }
    let Some(tr) = tr else {
        return false;
    };
    tr.get("status").and_then(Value::as_str) == Some("async_launched")
        || tr.get("isAsync").and_then(Value::as_bool) == Some(true)
        || tr.get("conversationId").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
}
/// The tools that start a subagent, the cap's own subject (`rules/subagent_cap.ts`).
pub(super) const SPAWN_TOOLS: [&str; 3] = ["Agent", "Task", DEVIN_SPAWN];


