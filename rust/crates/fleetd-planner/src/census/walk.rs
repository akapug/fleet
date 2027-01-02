use super::census::*;

pub(super) struct ShellOwnersOut {
    pub(super) owners: BTreeMap<String, Option<PathBuf>>,
    pub(super) unproven: Vec<String>,
    pub(super) capped: usize,
}

impl Census {
    pub fn with_shared_walks(mut self) -> Census {
        self.shared_walks = true;
        self
    }

    pub fn live(&mut self, payload: &Value, enough: Option<u64>, now: f64, k: &Knobs) -> Value {
        let mut why = Map::new();
        let mut parts = Map::new();
        let live = self.count(payload, enough, now, k, &mut why, &mut parts);
        let mut live = live;
        if !k.reserve_root.as_os_str().is_empty() {
            let payload_session = payload.get("session_id").and_then(Value::as_str);
            let payload_seat = payload.get("seat").and_then(Value::as_str);
            match reserve_takes(&k.reserve_root, k.reserve_ttl_s, now) {
                Ok(takes) => {
                    let held = takes
                        .iter()
                        .filter(|t| t.belongs_to(payload_session, payload_seat))
                        .count() as u64;
                    if let Some(waiting) = parts.get("waiting").and_then(Value::as_u64) {
                        parts.insert("waiting".into(), json!(waiting + held));
                    }
                    if held > 0 {
                        parts.insert("reserved".into(), json!(held));
                    }
                    live = live.map(|n| n + held);
                }
                // An unread reservation is an unread part, never zero: the count is UNKNOWN with its reason.
                Err(why_text) => {
                    set(&mut why, "spawn-reservation", "the spawn door's lane reservations", &why_text);
                    live = None;
                }
            }
        }
        json!({"live": live, "why": why, "parts": parts})
    }

    /// The live subagents of `payload`'s session and how many of them only wait: a turn ended over its own background work, or
    /// a call that waits for somebody else (`Knobs::machine_wait_commands`) open past `subagent_cap.machine_call_s`. A launch's
    /// reserved lane is live and waits for nothing. None: the count did not read.
    pub fn live_split(&mut self, payload: &Value, now: f64, k: &Knobs) -> Option<LiveSplit> {
        let got = self.live(payload, None, now, k);
        let part = |name: &str| got["parts"][name].as_i64().unwrap_or(0);
        got["live"].as_i64().map(|live| LiveSplit {
            live,
            waiting: part("waiting") - part("reserved"),
            reported: got["parts"]["reported"].as_array().cloned().unwrap_or_default(),
            quiet: got["parts"]["quiet"].as_array().cloned().unwrap_or_default(),
            asked: got["parts"]["asked"].as_array().cloned().unwrap_or_default(),
        })
    }

    pub fn lanes(&mut self, payload: &Value, now: f64, k: &Knobs) -> Value {
        let live = self.live(payload, None, now, k);
        if session_dir(payload).is_none() {
            return json!({"live": live, "why": "no session transcript for this seat"});
        }
        // A budget the row walk spent is a row half that did not read: the shells still read below, and the caller prints
        // the rows' half UNKNOWN naming it rather than a count without them.
        let mut rows_why = None;
        let mut rows: Vec<Value> = Vec::new();
        match self.walk(payload, now, k) {
            Ok(walked) => {
                for (stop, path, read) in walked {
                    rows.push(json!({"agent": stop, "path": path.to_string_lossy(), "running": read}));
                }
            }
            Err(why) => rows_why = Some(why),
        }
        // The shell half rides beside the rows WHATEVER it read: `Ok` carries `shells`, `Err` carries `shells_why`. The
        // rows this walk measured are kept in both cases — an unread shell half must never discard a real row count and
        // turn it into a confident `0 running` (THE LAW: a table that did read is printed, a table that did not is
        // UNKNOWN with its reason).
        let mut half = self.shells(payload, now, k).unwrap_or_else(|half| half);
        if let Some(why) = rows_why {
            half.insert("why".into(), json!(why));
        }
        // lane_ledger::holding counts ended owners, not shells. Join the ownership already
        // proved by the shell read by full path (workflow children can share a short id).
        let mut owned: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for shell in half.get("shells").and_then(Value::as_array).into_iter().flatten() {
            if let (Some(path), Some(id)) = (shell["owner"].as_str().filter(|p| !p.is_empty()), shell["id"].as_str()) {
                owned.entry(path).or_default().push(id);
            }
        }
        for row in &mut rows {
            if let Some(ids) = row["path"].as_str().and_then(|path| owned.get(path)) {
                row["shells"] = json!(ids);
            }
        }
        half.insert("live".into(), live);
        half.insert("rows".into(), Value::Array(rows));
        Value::Object(half)
    }

    /// Each subagent transcript's running verdict by the id its parent's stop envelopes name (`<flow>/` before a Workflow
    /// child's): Some(running), or None when its tail did not read (UNKNOWN, never false). Err names a walk that did not
    /// read. This is the lane ledger's row half without its shells, for a reader that runs on every change (duty 8's
    /// lane-end tick): the parent's stop search reads on from this census's cursor and a settled transcript is not read
    /// again, so a run reads what was appended since the last, never the parent's window once per child.
    pub fn running(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<BTreeMap<String, Option<bool>>, String> {
        Ok(self.walk(payload, now, k)?.into_iter().map(|(stop, _, read)| (stop, read)).collect())
    }

    /// Subagent transcript rows `(agent, path, running)` without the live count or shell-owner `/proc` scan.
    /// Same row half as [`Census::lanes`] and [`Census::running`], for callers (`LiveChildCensus`) that
    /// only inspect subagent rows and discard `live` and `shells`.
    #[allow(clippy::type_complexity)]
    pub fn running_rows(
        &mut self,
        payload: &Value,
        now: f64,
        k: &Knobs,
    ) -> Result<Vec<(String, PathBuf, Option<bool>)>, String> {
        self.walk(payload, now, k)
    }

    /// Claude session subagent verdicts for the restart door ([`helper_census`]): walks ordinary and Workflow
    /// transcripts via `transcripts` + `is_running`, and calls any finished child still holding a live background shell
    /// (`holders`) `Runs::Shell`, so the restart door and [`Census::live`] count the same helpers. One untouched for
    /// `live_max_age_s`, which that count leaves out, is judged by the same reading and named `Runs::Silent`: the door ends
    /// its process, so it may not pass it over.
    #[cfg(test)]
    pub(super) fn helper_door_rows(
        &mut self,
        sess: &Path,
        now: f64,
        k: &Knobs,
    ) -> Result<Vec<(String, PathBuf, HelperVerdict)>, String> {
        self.helper_door_rows_mode(sess, now, k, false)
    }

    /// Like [`helper_door_rows`]; when `age_cap` is true (hourly list `planlead::carried` and `lane-fill-nudge`),
    /// transcripts untouched for `DEFAULT_LIVE_MAX_AGE_S` (4 h) settle as `HelperVerdict::Ended` without opening `.meta.json`
    /// or `.jsonl`, while `holders_mode` still upgrades any old helper holding a live `/proc` shell to `Runs::Shell`.
    pub(super) fn helper_door_rows_mode(
        &mut self,
        sess: &Path,
        now: f64,
        k: &Knobs,
        age_cap: bool,
    ) -> Result<Vec<(String, PathBuf, HelperVerdict)>, String> {
        let start = offer_budget().filter(|_| age_cap).map_or_else(Instant::now, |(start, _)| start);
        let deadline = budget_deadline(start, k.count_budget_s);
        let walked = transcripts(sess, now, Some(deadline), &Knobs { live_max_age_s: f64::INFINITY, ..k.clone() })
            .map_err(|Unread(what)| unread_words(what, start, None, k))?;
        let mut seen = BTreeSet::new();
        let mut rows = Vec::with_capacity(walked.len());
        for (stop, path, st) in walked {
            let silent = now - mtime(&st) >= k.live_max_age_s;
            let stamp = file_stamp(&st);
            if age_cap && silent {
                rows.push((stop, path, HelperVerdict::Ended));
                continue;
            }
            // Most old ones say so by their settled stamp, harness start time, meta, or workflow journal: no tail read.
            let settled_hit = self.settled.get(&path).is_some_and(|(kept, _)| *kept == stamp)
                || lookup_settled_walk(&path, stamp, k.tail_bytes, &k.interrupt_marker).is_some();
            let over = settled_hit
                || (silent && self.before_harness_cached(sess, &path, Some(&st), k) == Some(true))
                || (silent && {
                    let done = finished_record(&path, Some(&st)) || self.flow_ended(&path, Some(&st));
                    if done {
                        keep_within(&mut self.settled, SETTLED_MAX, path.clone(), (stamp, false));
                    }
                    done
                });
            if !over && Instant::now() >= deadline && (silent || (age_cap && offer_budget().is_some())) {
                return Err(unread_words("budget".into(), start, Some(rows.len() as u64), k));
            }
            let read = if over {
                Some(false)
            } else {
                self.is_running_at(sess, &stop, &path, Some(&st), Some(now), age_cap, true, true, k, Some(deadline))
                    .map(|r| r.0)
            };
            let verdict = match read {
                Some(true) => HelperVerdict::Runs(if silent { Runs::Silent } else { Runs::Working }),
                Some(false) => HelperVerdict::Ended,
                None => HelperVerdict::Unread,
            };
            if read == Some(true) {
                seen.insert(path.clone());
            }
            rows.push((stop, path, verdict));
        }
        let mut why = Map::new();
        let held = match self.holders_mode(sess, now, &seen, Some(deadline), k, age_cap, &mut why) {
            Ok(Some(held)) => held,
            Ok(None) => {
                return Err(why
                    .get("how")
                    .and_then(Value::as_str)
                    .unwrap_or("the live-shell owner search did not read")
                    .to_owned());
            }
            Err(Unread(what)) => return Err(unread_words(what, start, None, k)),
        };
        for owner_path in held.into_keys() {
            if let Some(existing) = rows.iter_mut().find(|(_, p, _)| *p == owner_path) {
                existing.2 = HelperVerdict::Runs(Runs::Shell);
            } else {
                let id = owner_path
                    .file_stem()
                    .map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned())
                    .unwrap_or_default();
                if !id.is_empty() {
                    rows.push((id, owner_path, HelperVerdict::Runs(Runs::Shell)));
                }
            }
        }
        Ok(rows)
    }

    /// The session's live subagent transcripts, each with its running verdict, or the walk's UNKNOWN in words.
    pub(super) fn walk(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<Vec<(String, PathBuf, Option<bool>)>, String> {
        if session_dir(payload).is_none() {
            return Err("no session transcript for this seat".into());
        }
        let start = Instant::now();
        let deadline = budget_deadline(start, k.count_budget_s);
        let unread = |(_, what, how): (&str, &str, String)| format!("{what} did not read ({how})");
        let sess = match layout(payload).map_err(unread)? {
            Layout::Agy(tpath) => {
                let walked = self.agy_walk(&tpath, None, now, k, deadline).map_err(unread)?;
                return Ok(walked.into_iter().map(|(cid, path, read)| (cid, path, read.map(|r| r.0))).collect());
            }
            Layout::Claude(sess) => sess,
        };
        let sess = sess.as_path();
        let walked = transcripts(sess, now, Some(deadline), k).map_err(|Unread(what)| unread_words(what, start, None, k))?;
        let walked = walked
            .into_iter()
            .map(|(stop, path, st)| {
                let read = self.is_running_at(sess, &stop, &path, Some(&st), Some(now), true, true, true, k, Some(deadline)).map(|r| r.0);
                (stop, path, read)
            })
            .collect::<Vec<_>>();
        Ok(walked)
    }

    /// One line per RUNNING helper of `payload`'s session, from the same walk [`Census::walk`] takes: `{id, label, act,
    /// age_s, state}`. `act` is the helper's last act in its own words (its last written sentence, else its last call's
    /// description - never the raw command); `age_s` the seconds since its newest stamp; `state` what it waits for. Err
    /// names a walk that did not read, never an empty list. Does not touch the spawn door's count, clock or budget.
    pub fn helpers(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<Vec<Value>, String> {
        if let Ok(Layout::Agy(tpath)) = layout(payload) {
            return self.agy_helpers(&tpath, now, k);
        }
        let mut out = Vec::new();
        for (stop, path, read) in self.walk(payload, now, k)? {
            // As the count: a child that did not read is UNKNOWN, never left out.
            if !read.ok_or_else(|| format!("{stop}'s transcript did not read"))? {
                continue;
            }
            let id = stop.rsplit('/').next().unwrap_or(&stop).to_owned();
            let walk = self.tails.get(&path).map(|m| &m.walk);
            let state = match walk {
                Some(w) if w.asked.is_some() => "stands at a permission question",
                Some(w) if !w.shells.is_empty() => "waits for its background shell",
                Some(w) if w.waiting => "waits for a job",
                Some(_) => "working",
                None => "running",
            };
            let age_s = walk.and_then(|w| w.newest.as_deref())
                .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)
                .map(|t| (now - t.as_unix_f64()).max(0.0));
            out.push(json!({"id": id, "label": label_of(&path), "act": walk.and_then(|w| w.last_act.clone()),
                            "age_s": age_s, "state": state}));
        }
        out.sort_by_key(helper_group);
        Ok(out)
    }

    /// [`Census::helpers`] of an agy conversation, over [`Census::agy_walk`] as the count: the name is the role its
    /// parent's subagent descriptor gives it, the act its last written sentence, else its last call's `toolSummary`.
    pub(super) fn agy_helpers(&mut self, tpath: &str, now: f64, k: &Knobs) -> Result<Vec<Value>, String> {
        let rows = self
            .agy_walk(tpath, None, now, k, budget_deadline(Instant::now(), k.count_budget_s))
            .map_err(|(_, what, how)| format!("{what} did not read ({how})"))?;
        let root = agy_parent_transcript(tpath, None).unwrap_or_else(|| tpath.to_owned());
        let parents: Vec<PathBuf> =
            std::iter::once(up(&root, 3)).chain(rows.iter().map(|(_, path, _)| up(&path.to_string_lossy(), 3))).collect();
        let mut out = Vec::new();
        for (cid, path, verdict) in rows {
            let (running, waiting) = verdict.ok_or_else(|| format!("{cid}'s transcript did not read"))?;
            if !running {
                continue;
            }
            let doc = parents.iter().find_map(|p| {
                let doc = read_head(&p.join(".system_generated/subagents").join(format!("{cid}.json")), 16384)?;
                serde_json::from_slice::<Value>(&doc).ok()
            });
            let label = doc.as_ref().and_then(|doc| {
                let d = &doc["subagentDescriptor"];
                d["role"].as_str().or_else(|| d["typeName"].as_str()).map(|s| s.trim().chars().take(60).collect::<String>())
            });
            let folder = doc.as_ref().and_then(|doc| doc["workspaceUris"][0].as_str()).map(|uri| uri.trim_start_matches("file://"));
            let records: Vec<Value> = tail(&path, k.tail_bytes)
                .ok_or_else(|| format!("{cid}'s transcript did not read"))?
                .iter()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            let said = records.iter().rev().filter(|r| r["type"] == "PLANNER_RESPONSE").find_map(|r| {
                r["content"].as_str().map(shown).filter(|t| !t.is_empty())
            });
            let called = || {
                records.iter().rev().flat_map(|r| r["tool_calls"].as_array().into_iter().flatten().rev()).find_map(|c| {
                    let raw = c["args"]["toolSummary"].as_str()?;
                    // agy writes an argument as JSON text, or bare.
                    let word = serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_owned());
                    Some(shown(&word)).filter(|t| !t.is_empty())
                })
            };
            let age_s = records.iter().rev().find_map(|r| r["created_at"].as_str())
                .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)
                .map(|t| (now - t.as_unix_f64()).max(0.0));
            let job_only = waiting && agyledger::read(&path, Some(budget_deadline(Instant::now(), k.count_budget_s))).is_ok_and(|l| l.each_open(fleetd_seats::gather::job_task));
            let state = if job_only { "waits for a fab job" } else if waiting { "waits for its background task" } else { "working" };
            out.push(json!({"id": cid, "label": label.unwrap_or_default(), "act": said.or_else(called), "age_s": age_s, "state": state, "job_only": job_only, "brief": path, "folder": folder}));
        }
        // The same order as [`Census::helpers`]: an agy helper stands at no permission question, so group 0 stays
        // empty and the ten-minute group is what the sort moves.
        out.sort_by_key(helper_group);
        Ok(out)
    }

    /// The shell half of the lane ledger (`_shells_for`'s inputs): every live background shell of the session with the owner
    /// the ONE owner search proved, the census's own harness rule applied, each shell's pids sorted. `shells` is
    /// `{id, pids, started, owner, unproven}` (`owner` null when no search proved one; an empty owner path is the session's
    /// own; `unproven` says the search could not read that id). `shells_why` names what did not read — the process table or
    /// the owner search — so a caller prints `shells UNKNOWN (<why>)` and never a confident zero. Err carries the same
    /// UNKNOWN document, so the caller that also read rows can still print them.
    pub fn shells(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<Map<String, Value>, Map<String, Value>> {
        let mut out = Map::new();
        let Some(sess) = session_dir(payload) else {
            return Err(unread_half("no session transcript for this seat".to_owned()));
        };
        let start = Instant::now();
        let deadline = budget_deadline(start, k.count_budget_s);
        let sid = sess.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let live = match self.held_shells(&sid, k) {
            Ok(live) => live,
            Err(e) => return Err(unread_half(format!("the process table did not read ({e})"))),
        };
        let live = match self.cached_harness_started(&sess, Path::new("/proc"), k) {
            Some(started) => live.into_iter().filter(|(_, s)| s.started.is_none_or(|at| at >= started)).collect(),
            None => live,
        };
        let (owners, unproven) = match self.shell_owners(&sess, &live, now, Some(deadline), k) {
            Ok(got) => got,
            Err(Unread(what)) => return Err(unread_half(unread_words(what, start, None, k))),
        };
        let mut shells = Vec::new();
        for (id, got) in live {
            let mut pids = got.pids;
            pids.sort_unstable();
            shells.push(json!({"id": id, "pids": pids, "started": got.started,
                               "owner": owners.get(&id).cloned().flatten().map(|p| p.to_string_lossy().into_owned()),
                               "unproven": unproven.contains(&id)}));
        }
        out.insert("shells".into(), Value::Array(shells));
        Ok(out)
    }

    pub(super) fn count(
        &mut self,
        payload: &Value,
        enough: Option<u64>,
        now: f64,
        k: &Knobs,
        why: &mut Map<String, Value>,
        parts: &mut Map<String, Value>,
    ) -> Option<u64> {
        let sess = match layout(payload) {
            Ok(Layout::Agy(tpath)) => return self.agy_count(&tpath, enough, now, k, why, parts),
            Ok(Layout::Claude(sess)) => sess,
            Err((reader, what, how)) => {
                set(why, reader, what, &how);
                return None;
            }
        };
        let start = Instant::now();
        let deadline = budget_deadline(start, k.count_budget_s);
        let (mut count, mut waiting, mut walked) = (0u64, 0u64, 0u64);
        let mut reported = Vec::new();
        let mut stuck = Vec::new();
        let mut asked = Vec::new();
        let mut seen = BTreeSet::new();
        let mut phase = "walk";
        let got: Result<Option<BTreeMap<PathBuf, Vec<String>>>, Unread> = (|| {
            for (stop, path, st) in transcripts(&sess, now, Some(deadline), k)? {
                walked += 1;
                let Some((running, wait, open)) = self.is_running_at(&sess, &stop, &path, Some(&st), Some(now), true, true, true, k, Some(deadline)) else {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    set(why, "child-tail", "a child transcript's tail", &format!("{name} did not read"));
                    return Ok(None);
                };
                if running {
                    count += 1;
                    if wait && now - mtime(&st) >= k.reported_quiet_s {
                        let id = stop.rsplit('/').next().unwrap_or(&stop).to_owned();
                        reported.push((id, path.clone(), self.tails.get(&path).map(|m| m.walk.shells.clone())));
                    }
                    if k.asked_call_s > 0.0 && asked.len() < REPORTED_MAX {
                        if let Some((a, shells)) = self.tails.get(&path).and_then(|m| m.walk.asked.as_ref().map(|a| (a, &m.walk.shells))) {
                            let since = a.at.unwrap_or_else(|| mtime(&st)) - a.stood;
                            if now - since >= k.asked_call_s {
                                let id = stop.rsplit('/').next().unwrap_or(&stop);
                                asked.push((json!({"id": id, "label": label_of(&path), "eval": a.eval, "cmd": a.cmd, "since": since}), shells.clone()));
                            }
                        }
                    }
                    if !wait && k.unasked_call_s > 0.0 && now - mtime(&st) >= k.unasked_call_s {
                        if let Some((act, own)) = self.tails.get(&path).and_then(|m| Some((m.walk.unanswered.clone()?, m.walk.shells.clone()))) {
                            stuck.push((stop.rsplit('/').next().unwrap_or(&stop).to_owned(), path.clone(), mtime(&st), act, own));
                        }
                    }
                    seen.insert(path);
                    let in_machine = !open.is_empty() && k.machine_call_s > 0.0 && now - mtime(&st) >= k.machine_call_s
                        && open.iter().all(|call| machinewait::waits(call, &k.machine_wait_commands));
                    waiting += u64::from(wait || in_machine);
                    if enough.is_some_and(|e| count - waiting >= e) {
                        parts.insert("working".into(), json!(count - waiting));
                        parts.insert("waiting".into(), json!(waiting));
                        parts.insert("partial".into(), json!(true));
                        return Ok(Some(BTreeMap::new()));
                    }
                }
            }
            phase = "owners";
            self.holders(&sess, now, &seen, Some(deadline), k, why)
        })();
        let held = match got {
            Ok(h) => h,
            Err(Unread(what)) => {
                let (reader, name) = if phase == "walk" {
                    ("census-walk", "the census's subagent transcript walk")
                } else {
                    ("shell-owners", "the census's live-shell owner search")
                };
                let how = if what == "budget" {
                    unread_words(what, start, Some(walked), k)
                } else {
                    format!("{what} did not list")
                };
                set(why, reader, name, &how);
                None
            }
        };
        if !why.is_empty() {
            why.insert("ms".into(), json!(start.elapsed().as_millis() as u64));
        }
        if parts.get("partial").is_some() {
            return Some(count);
        }
        let held = held?;
        let held_n = held.len() as u64;
        // One whose own shell still runs waits for it, a job's end or a test's, and goes on by itself: it has not reported.
        let sid = sess.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let live = self.held_shells(&sid, k).ok()?;
        let mut quiet = self.quiet_tasks(&sess, &live, now, k);
        // One whose own background shell still runs has something to wake it, and is left alone.
        quiet.extend(stuck.into_iter()
            .filter(|(.., own)| !own.iter().any(|id| live.contains_key(id)))
            .take(REPORTED_MAX)
            .map(|(id, path, since, act, _)| json!({"id": id, "helper": id, "label": label_of(&path), "since": since, "act": act})));
        let asked = asked.into_iter()
            .filter(|(_, shells)| asked_told(shells, &live))
            .map(|(v, _)| v)
            .collect::<Vec<_>>();
        if !asked.is_empty() {
            parts.insert("asked".into(), Value::Array(asked));
        }
        if !quiet.is_empty() {
            parts.insert("quiet".into(), Value::Array(quiet));
        }
        let reported = reported.into_iter()
            .filter(|(_, _, shells)| shells.as_ref().is_some_and(|own| !own.iter().any(|id| live.contains_key(id))))
            .take(REPORTED_MAX).map(|(id, path, _)| json!({"id": id, "label": label_of(&path)})).collect();
        parts.insert("reported".into(), Value::Array(reported));
        parts.insert("working".into(), json!(count - waiting));
        parts.insert("waiting".into(), json!(waiting + held_n));
        Some(count + held_n)
    }

    /// The session's background tasks whose output file was not written for `k.quiet_task_s` and are nobody's wait:
    /// `{id, cmd, since, started, helper, label}` each, `helper` empty for the seat's own. Named by state, never by age
    /// alone: a task whose output file was written lately, one that only waits for somebody else
    /// (`k.machine_wait_commands`), a proven seat waiter, the harness's idle wrapper, one whose own helper is not proven
    /// finished and one whose starter did not read are left out.
    pub(super) fn quiet_tasks(&mut self, sess: &Path, live: &BTreeMap<String, Shell>, now: f64, k: &Knobs) -> Vec<Value> {
        if k.quiet_task_s <= 0.0 {
            return Vec::new();
        }
        let proc = Path::new("/proc");
        let harness = self.cached_harness_started(sess, proc, k);
        let mut silent: BTreeMap<String, Shell> = BTreeMap::new();
        let mut since = BTreeMap::new();
        for (id, shell) in live {
            if harness.is_some_and(|h| shell.started.is_some_and(|at| at < h)) {
                continue;
            }
            let Ok(printed) = fs::metadata(&shell.output).map(|st| mtime(&st)) else { continue };
            if now - printed < k.quiet_task_s
                || with_children(&shell.pids, proc).iter().any(|p| waits_for_another(*p, proc, &k.machine_wait_commands))
                || !fleetd_tasks::laneboard::own_work_under(&shell.pids, proc)
            {
                continue;
            }
            since.insert(id.clone(), printed);
            silent.insert(id.clone(), shell.clone());
        }
        if silent.is_empty() {
            return Vec::new();
        }
        let deadline = budget_deadline(Instant::now(), k.count_budget_s);
        let Ok((owners, unproven)) = self.shell_owners(sess, &silent, now, Some(deadline), k) else { return Vec::new() };
        let mut out = Vec::new();
        for (id, shell) in &silent {
            let Some(Some(owner)) = owners.get(id) else { continue };
            let own = owner.as_os_str().is_empty();
            // The seat's own task has no helper to be running. Another's is named only when that helper is PROVEN not
            // running, as `holders` asks it: `running` is built from the transcripts this count walked, and those drop any
            // untouched for `k.live_max_age_s`, so a helper older than that stood outside the set and its task read as a
            // finished helper's. Absent from the set, or a verdict that does not read, is not proof it has finished.
            let stop = owner.file_stem().map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned()).unwrap_or_default();
            let finished = own || self.is_running_at(sess, &stop, owner, None, Some(now), false, false, true, k, Some(deadline)).map(|r| r.0) == Some(false);
            if unproven.contains(id) || !finished || out.len() >= REPORTED_MAX {
                continue;
            }
            let helper = owner.file_stem().map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned()).unwrap_or_default();
            out.push(json!({"id": id, "cmd": command_of(&shell.pids, proc), "since": since.get(id), "started": shell.started,
                            "helper": if own { String::new() } else { helper }, "label": if own { String::new() } else { label_of(owner) }}));
        }
        out
    }

    /// Whose work `pid`, found in `room`, is: a helper of one of `seats` (`(seat, census payload)`, the sessions the lane
    /// memos count) by the task output it or a parent of it writes, or the session's task itself when no record names its
    /// starter; else one of `asker`'s running helpers, the one whose open command names this room's path whole at its end,
    /// or the only one whose transcript does. None: nothing says whose it is, and the caller says no more than the pid.
    pub fn name_pid(&mut self, seats: &[(String, Value)], asker: &str, pid: i64, room: &str, now: f64, k: &Knobs) -> Option<String> {
        let proc = Path::new("/proc");
        let task = std::iter::successors(Some(pid), |p| stat_field(proc, *p, 1)?.parse().ok().filter(|up| *up > 1))
            .take(OWNER_HOPS)
            .find_map(|p| ["1", "2"].iter().find_map(|fd| task_output(&fs::read_link(proc.join(p.to_string()).join("fd").join(fd)).ok()?)));
        let named = |path: &Path| {
            let id = path.file_stem().map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned()).unwrap_or_default();
            let label = label_of(path);
            if label.is_empty() { format!("helper {id}") } else { format!("helper {id} ({label})") }
        };
        if let Some((sid, shell)) = &task {
            let of = seats.iter().find_map(|(seat, payload)| {
                session_dir(payload).filter(|s| s.file_name().is_some_and(|n| n.to_string_lossy() == sid.as_str())).map(|s| (seat, s))
            });
            if let Some((seat, sess)) = of {
                let one = BTreeMap::from([(shell.clone(), Shell::default())]);
                let deadline = budget_deadline(Instant::now(), k.count_budget_s);
                let owner = self.shell_owners(&sess, &one, now, Some(deadline), k).ok().and_then(|(mut owners, _)| owners.remove(shell)?);
                // The task block answers the pid: its helper, or the session's own task. What its output says is the
                // answer, so the mention rules below never take the pid on a room another seat's helper merely named.
                return Some(owner.filter(|o| !o.as_os_str().is_empty())
                    .map(|owner| format!("{} of {seat}, task {shell}", named(&owner)))
                    .unwrap_or_else(|| format!("task {shell} of {seat}'s session")));
            }
        }
        let mut said = Vec::new();
        for (seat, payload) in seats.iter().filter(|(seat, _)| seat == asker) {
            let Some(sess) = session_dir(payload) else { continue };
            for (stop, path, read) in self.walk(payload, now, k).unwrap_or_default() {
                if read != Some(true) {
                    continue;
                }
                // The room's path whole, at its END: `fleet-demokc-glm-2` is a room of its own and must not be answered for
                // `fleet-demokc-glm` by a prefix of its path, whatever the command words around it.
                let room_path = Path::new(room);
                let at_end = |text: &str| {
                    let got = Path::new(text);
                    let end = got.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    !end.is_empty() && got.ends_with(room_path)
                };
                let named_room = |text: &str| tail(&path, k.tail_bytes).is_some_and(|lines| lines.iter().any(|l| l.contains(text)));
                let open = self.is_running_at(&sess, &stop, &path, None, Some(now), true, true, true, k, None).map(|r| r.2).unwrap_or_default();
                if open.iter().flatten().any(|text| at_end(text)) {
                    return Some(format!("{} of {seat}, whose open command names this room", named(&path)));
                }
                if named_room(room) {
                    said.push(format!("{} of {seat}, the only running helper that names this room", named(&path)));
                }
            }
        }
        if let [only] = &said[..] {
            return Some(only.clone());
        }
        // Nothing says whose it is: the caller says no more than the pid.
        None
    }

    #[cfg(test)]
    pub(super) fn is_running(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        k: &Knobs,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        self.is_running_until(sess, stop, path, st, k, None)
    }

    #[cfg(test)]
    pub(super) fn is_running_until(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        self.is_running_at(sess, stop, path, st, None, true, true, true, k, deadline)
    }

    /// One transcript's running verdict.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn is_running_at(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        now: Option<f64>,
        age_cap: bool,
        skip_old_bg_scan: bool,
        check_pause: bool,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        let shared = self.shared_walks && now.is_some() && deadline.is_some() && skip_old_bg_scan && check_pause;
        if shared {
            let sig = shared_sig(stop, k);
            if let Some(hit) = shared_walk_get(sess, path, age_cap, sig) {
                hit.restore(self, path);
                return Some(hit.read);
            }
            let out = self.is_running_at_walk(sess, stop, path, st, now, age_cap, skip_old_bg_scan, check_pause, k, deadline);
            // An unread answer is never kept: it is the walk's UNKNOWN, retried live next time.
            if let Some(read) = out.clone() {
                shared_walk_keep(sess, path, age_cap, sig, read, self);
                #[cfg(test)]
                SHARED_WALK_WALKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            return out;
        }
        self.is_running_at_walk(sess, stop, path, st, now, age_cap, skip_old_bg_scan, check_pause, k, deadline)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn is_running_at_walk(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        now: Option<f64>,
        age_cap: bool,
        skip_old_bg_scan: bool,
        check_pause: bool,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        let owned = if st.is_none() { fs::metadata(path).ok() } else { None };
        let meta = st.or(owned.as_ref());
        let stamp = meta.map(file_stamp);
        let file_mtime = meta.map(mtime);
        let pause_now = now.unwrap_or_else(fleetd_infra::time::now_epoch);
        let old_silent = file_mtime.is_some_and(|m| pause_now - m >= k.live_max_age_s);
        if age_cap && old_silent {
            return Some((false, false, Vec::new()));
        }
        let subagents_dir = sess.join("subagents");
        let mut paused_memo: Option<bool> = (!check_pause).then_some(false);
        let is_paused = |memo: &mut Option<bool>| -> bool {
            *memo.get_or_insert_with(|| {
                let Some(at) = file_mtime else { return false };
                let stop_cfg = k.stop_settings();
                paused_for_own_work_at(&subagents_dir, stop, at, pause_now, &stop_cfg, deadline)
            })
        };
        if let Some(s) = stamp {
            if let Some(&(kept, waiting)) = self.settled.get(path) {
                if kept == s {
                    return Some((false, waiting, Vec::new()));
                }
            }
            if let Some(waiting) = lookup_settled_walk(path, s, k.tail_bytes, &k.interrupt_marker) {
                self.tails.remove(path);
                keep_within(&mut self.settled, SETTLED_MAX, path.to_path_buf(), (s, waiting));
                return Some((false, waiting, Vec::new()));
            }
            if (finished_record(path, meta) && !is_paused(&mut paused_memo)) || self.flow_ended(path, meta) {
                self.tails.remove(path);
                evict_planner_tail(path);
                keep_within(&mut self.settled, SETTLED_MAX, path.to_path_buf(), (s, false));
                return Some((false, false, Vec::new()));
            }
        }
        // 3. THEN the tail (and incremental `BgStartStore` open background shells).
        let mut walk = match stamp.and_then(|s| {
            self.tails.get(path).filter(|m| {
                m.stamp == s
                    && m.tail_bytes == k.tail_bytes
                    && m.interrupt_marker == k.interrupt_marker
                    && m.asked_min_stood_s == k.asked_min_stood_s.to_bits()
            })
        }) {
            Some(memo) => memo.walk.clone(),
            None => {
                let lines = tail(path, k.tail_bytes)?;
                let mut w = tail_walk(&lines, k);
                if w.ended
                    && !w.interrupted
                    && w.shells.is_empty()
                    && !is_paused(&mut paused_memo)
                    && !(old_silent && skip_old_bg_scan)
                {
                    match open_bg_shells_cached(path, deadline) {
                        OpenBgLookup::Open(open) if !open.is_empty() => {
                            w.shells = open;
                            w.running = true;
                            w.waiting = true;
                        }
                        OpenBgLookup::Open(_) => {}
                        OpenBgLookup::TimedOut | OpenBgLookup::Unread => return None,
                    }
                }
                if let Some(s) = stamp {
                    if !w.running && !is_paused(&mut paused_memo) {
                        record_settled_walk(path, s, k.tail_bytes, &k.interrupt_marker, w.waiting);
                    } else if w.running {
                        keep(
                            &mut self.tails,
                            path.to_path_buf(),
                            TailMemo {
                                stamp: s,
                                tail_bytes: k.tail_bytes,
                                interrupt_marker: k.interrupt_marker.clone(),
                                asked_min_stood_s: k.asked_min_stood_s.to_bits(),
                                walk: w.clone(),
                            },
                        );
                    }
                }
                w
            }
        };
        let paused_hold = walk.ended && !walk.interrupted && walk.shells.is_empty() && is_paused(&mut paused_memo);
        if paused_hold {
            walk.running = true;
            walk.waiting = true;
        }
        let done = walk.running
            && ((finished_record(path, meta) && !is_paused(&mut paused_memo)) || self.flow_ended(path, meta));
        let running = if !walk.running || done || self.before_harness_cached(sess, path, meta, k) == Some(true) {
            false
        } else if paused_hold {
            true
        } else {
            let parent = parent_transcript(sess);
            !self.notified_until(&parent, stop, walk.newest.as_deref(), k, deadline)
        };
        if !running {
            self.tails.remove(path);
            evict_planner_tail(path);
            if let Some(s) = stamp {
                keep_within(&mut self.settled, SETTLED_MAX, path.to_path_buf(), (s, walk.waiting));
            }
        } else {
            self.settled.remove(path);
        }
        Some((running, walk.waiting, walk.open))
    }

    /// Did the Workflow run that started this helper write that it ended (`result` or `failed` in the `journal.jsonl` beside
    /// its transcript)? Such a helper hands back its answer by a tool, so its transcript ends on a tool's result and reads
    /// as running until `live_max_age_s`; its `.meta.json` never carries `finished`. Only a row's kind and helper id are
    /// kept, and only what the journal gained is read.
    pub(super) fn flow_ended(&mut self, path: &Path, meta: Option<&fs::Metadata>) -> bool {
        #[derive(serde::Deserialize)]
        struct Row {
            r#type: String,
            #[serde(rename = "agentId")]
            agent: String,
        }
        const FLOW_JOURNAL_CHUNK: usize = 64 << 10;
        const FLOW_JOURNAL_LINE_MAX: usize = 256 << 10;
        let Some(flow) = path.parent().filter(|d| d.parent().and_then(Path::file_name).is_some_and(|n| n == "workflows")) else { return false };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some(id) = name.strip_prefix("agent-").and_then(fleetd_infra::transcript::stem) else { return false };
        let journal = flow.join("journal.jsonl");
        let Ok((mut f, st)) = open_regular(&journal) else { return false };
        // A helper whose transcript was written past the journal's mtime + slack is still alive (mirrors finished_record).
        let own = match meta {
            Some(s) => mtime(s),
            None => match fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file()) {
                Some(s) => mtime(&s),
                None => return false,
            },
        };
        if own > mtime(&st) + META_SLACK_S {
            return false;
        }
        let stamp = file_stamp(&st);
        if self.flows.get(&journal).is_none_or(|(kept, ..)| *kept != stamp) {
            let (mut read, mut ended) = match self.flows.remove(&journal) {
                Some((kept, read, ended)) if (kept.dev, kept.ino) == (stamp.dev, stamp.ino) && st.len() > kept.len => (read, ended),
                _ => (0, HashSet::new()),
            };
            if f.seek(SeekFrom::Start(read)).is_err() {
                return false;
            }
            let mut left = st.len().saturating_sub(read);
            let mut chunk = vec![0u8; FLOW_JOURNAL_CHUNK];
            let mut line = Vec::new();
            let mut overflow = false;
            let mut line_bytes: u64 = 0;
            while left > 0 {
                let want = (left as usize).min(chunk.len());
                let Ok(n) = f.read(&mut chunk[..want]) else { return false };
                if n == 0 {
                    break;
                }
                left -= n as u64;
                for &b in &chunk[..n] {
                    line_bytes += 1;
                    if b == b'\n' {
                        if !overflow {
                            if let Ok(row) = serde_json::from_slice::<Row>(&line) {
                                match row.r#type.as_str() {
                                    "result" | "failed" => ended.insert(row.agent),
                                    _ => ended.remove(&row.agent),
                                };
                            }
                        }
                        read += line_bytes;
                        line.clear();
                        overflow = false;
                        line_bytes = 0;
                    } else if !overflow {
                        if line.len() < FLOW_JOURNAL_LINE_MAX {
                            line.push(b);
                        } else {
                            line.clear();
                            overflow = true;
                        }
                    }
                }
            }
            keep(&mut self.flows, journal.clone(), (stamp, read, ended));
        }
        self.flows.get(&journal).is_some_and(|(.., ended)| ended.contains(id))
    }

    /// Cached earliest start time of any live harness holding `sess`: reuses the lookup within `k.shell_snapshot_s`,
    /// caches empty misses (`vec![]`) for `max(k.shell_snapshot_s, 15s)` backed by a single shared `/proc` `--resume`
    /// index across all sessions, and past that window verifies previously proven live PIDs via `/proc/<pid>/stat`
    /// field 19 (~150 B each) instead of re-walking every `/proc/*/cmdline`. `shell_snapshot_s <= 0` bypasses the cache.
    pub(super) fn cached_harness_started(&mut self, sess: &Path, proc: &Path, k: &Knobs) -> Option<f64> {
        let min_started = |live: &Option<Vec<HarnessEntry>>| {
            live.as_ref()?.iter().map(|(_, at, _)| *at).reduce(f64::min)
        };
        if k.shell_snapshot_s <= 0.0 {
            self.harness_walks += 1;
            return harness_started(sess, proc);
        }
        let resume_ttl_s = k.shell_snapshot_s.max(RESUME_INDEX_MIN_TTL_S);
        let key = (sess.to_path_buf(), proc.to_path_buf());
        if let Some(entry) = self.harnesses.get_mut(&key) {
            let elapsed = entry.at.elapsed().as_secs_f64();
            if elapsed < k.shell_snapshot_s {
                return min_started(&entry.live);
            }
            if let Some(live) = &entry.live {
                if live.is_empty() {
                    if elapsed < resume_ttl_s {
                        return None;
                    }
                } else if live
                    .iter()
                    .all(|(pid, _, ticks)| stat_field(proc, *pid, 19).as_deref() == Some(ticks.as_str()))
                {
                    entry.at = Instant::now();
                    return min_started(&entry.live);
                }
            }
        }
        self.harness_walks += 1;
        let live = self.live_harnesses_with_ticks_cached(sess, proc, resume_ttl_s);
        let ans = min_started(&live);
        keep(&mut self.harnesses, key, HarnessCache { at: Instant::now(), live });
        ans
    }

    pub(super) fn live_harnesses_with_ticks_cached(&mut self, sess: &Path, proc: &Path, resume_ttl_s: f64) -> Option<Vec<HarnessEntry>> {
        let projects = sess.parent()?.parent()?;
        if projects.file_name()? != "projects" {
            return None;
        }
        let sid = sess.file_name()?.to_string_lossy().into_owned();
        let out = registry_harnesses_with_ticks(&sid, proc, projects)?;
        if !out.is_empty() {
            return Some(out);
        }
        self.harnesses_from_resume_cached(&sid, proc, projects, resume_ttl_s)
    }

    pub(super) fn harnesses_from_resume_cached(
        &mut self,
        sid: &str,
        proc: &Path,
        projects: &Path,
        resume_ttl_s: f64,
    ) -> Option<Vec<HarnessEntry>> {
        let fresh = self
            .resume_index
            .as_ref()
            .is_some_and(|idx| idx.proc == proc && idx.at.elapsed().as_secs_f64() < resume_ttl_s);
        if !fresh {
            self.resume_proc_walks += 1;
            let mut prev_envs: HashMap<(i64, String), PathBuf> = HashMap::new();
            if let Some(prev) = self.resume_index.as_ref().filter(|idx| idx.proc == proc) {
                if let Some(map) = &prev.by_sid {
                    for procs in map.values() {
                        for rp in procs {
                            prev_envs.insert((rp.pid, rp.ticks.clone()), rp.config_dir.clone());
                        }
                    }
                }
            }
            let by_sid = scan_resume_index_with_prev(proc, current_effective_uid(), &prev_envs);
            self.resume_index = Some(ResumeIndex {
                proc: proc.to_path_buf(),
                at: Instant::now(),
                by_sid,
            });
        }
        let idx = self.resume_index.as_mut()?;
        let map = idx.by_sid.as_mut()?;
        let Some(entries) = map.get_mut(sid) else {
            return Some(Vec::new());
        };
        entries.retain(|rp| stat_field(proc, rp.pid, 19).as_deref() == Some(rp.ticks.as_str()));
        let matched = entries
            .iter()
            .filter(|rp| same_home(&rp.config_dir.join("projects"), projects))
            .map(|rp| (rp.pid, rp.started, rp.ticks.clone()))
            .collect();
        Some(matched)
    }

    pub(super) fn before_harness_cached(&mut self, sess: &Path, path: &Path, st: Option<&fs::Metadata>, k: &Knobs) -> Option<bool> {
        let started = self.cached_harness_started(sess, Path::new("/proc"), k)?;
        let m = match st {
            Some(s) => mtime(s),
            None => mtime(&fs::metadata(path).ok()?),
        };
        Some(m < started)
    }

    /// Did the parent record a stop of `agent` at or after `since`?
    #[cfg(test)]
    pub(super) fn notified(&mut self, main: &Path, agent: &str, since: Option<&str>, k: &Knobs) -> bool {
        self.notified_until(main, agent, since, k, None)
    }

    pub(super) fn notified_until(&mut self, main: &Path, agent: &str, since: Option<&str>, k: &Knobs, deadline: Option<Instant>) -> bool {
        let Some(since) = since.filter(|s| !s.is_empty()) else {
            return false;
        };
        self.stop_ts_since(main, agent, Some(since), k, deadline)
            .is_some_and(|found| found.as_str() >= since)
    }

    /// The newest stop envelope's stamp for `agent` in the parent transcript, from the parent's one stop index: the bytes
    /// the parent gained since the index last read are read and indexed, and nothing before them is read again.
    #[cfg(test)]
    pub(super) fn stop_ts(&mut self, main: &Path, agent: &str, k: &Knobs) -> Option<String> {
        self.stop_ts_since(main, agent, None, k, None)
    }

    pub(super) fn stop_ts_since(
        &mut self,
        main: &Path,
        agent: &str,
        since: Option<&str>,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<String> {
        let bound = since.map_or(StopSince::Any, StopSince::Timestamp);
        match lookup_parent_stop(
            main,
            agent,
            bound,
            &k.stop_statuses,
            &k.waiting_marker,
            k.notify_window_bytes,
            deadline,
        ) {
            StopLookup::Stopped(_, ts) => Some(ts),
            StopLookup::NotStopped | StopLookup::TimedOut => None,
        }
    }

    /// Did `path` start background shell `shell`, in its last `window` bytes when first read? None when it does not read.
    /// From the transcript's one start index (`BgStartStore`): what it gained since it was last read is read, nothing else.
    #[cfg(test)]
    pub(super) fn shell_started(&mut self, path: &Path, window: u64, shell: &str, max: usize) -> Option<bool> {
        self.shell_started_since(path, window, shell, None, max, None).ok().flatten()
    }

    pub(super) fn shell_started_since(
        &mut self,
        path: &Path,
        window: u64,
        shell: &str,
        started: Option<f64>,
        max: usize,
        deadline: Option<Instant>,
    ) -> Result<Option<bool>, Unread> {
        match self.starts.lock().shell_started(path, window, shell, started, OWNER_SLACK_S, max, deadline) {
            BgStartLookup::Found(yes) => Ok(Some(yes)),
            BgStartLookup::TimedOut => Err(Unread("budget".into())),
            BgStartLookup::Unread => Ok(None),
        }
    }

    /// Cached earliest head timestamp of `path` (up to `FIRST_TS_PROBE_BYTES`), returning `None` on unreadable files or
    /// missing timestamps (fail-open so callers never skip an unreadable or un-timestamped transcript).
    pub(super) fn transcript_head_ts(&mut self, path: &Path) -> Option<f64> {
        let (mut f, st) = open_regular(path).ok()?;
        let stamp = file_stamp(&st);
        if let Some(&(kept, ts)) = self.head_ts.get(path) {
            if kept == stamp {
                return ts;
            }
        }
        let end = st.len();
        let probe_len = end.min(FIRST_TS_PROBE_BYTES);
        let bytes = read_at(&mut f, 0, probe_len)?;
        let ts = first_head_ts(&bytes, probe_len < end).filter(|&ht| ht <= mtime(&st) + OWNER_SLACK_S);
        keep(&mut self.head_ts, path.to_path_buf(), (stamp, ts));
        ts
    }

    /// The session's live background shells from one pass over the process table, the pass reused by every count within `Knobs::shell_snapshot_s` of it.
    pub fn held_shells(&mut self, sid: &str, k: &Knobs) -> std::io::Result<BTreeMap<String, Shell>> {
        Ok(self.held_table(k)?.get(sid).cloned().unwrap_or_default())
    }

    /// Take a pass begun after this call, whatever the window holds: for a reader that ends a harness on the answer, where a
    /// shell started since the shared pass would be lost work. Every other reader answers from the window's pass.
    pub fn look_again(&mut self) -> std::io::Result<()> {
        self.walks += 1;
        self.procs = Some(shared_holders(0.0)?);
        Ok(())
    }

    /// Every session's live background shells, from the pass [`Census::held_shells`] shares.
    pub(super) fn held_table(&mut self, k: &Knobs) -> std::io::Result<&Holders> {
        let fresh = self.procs.as_ref().is_some_and(|(at, _)| at.elapsed().as_secs_f64() < k.shell_snapshot_s);
        if !fresh {
            self.walks += 1;
            self.procs = Some(shared_holders(k.shell_snapshot_s)?);
        }
        self.procs.as_ref().map(|(_, all)| all.as_ref()).ok_or_else(|| std::io::Error::other("no process-table pass"))
    }

    /// Whether the message `payload` sends wakes a finished helper of its session: the addressee (`tool_input.to`, else
    /// `recipient`) has a transcript there and is proven not running. An address that is no helper's, or a tail that does
    /// not read, wakes nothing we know of.
    pub fn resumes(&mut self, payload: &Value, k: &Knobs) -> bool {
        let input = &payload["tool_input"];
        // Devin's helper tool names the finished helper it wakes.
        if payload["tool_name"] == fleetd_seats::seathooks::DEVIN_SPAWN {
            return input["resume"].as_str().is_some_and(|id| !id.trim().is_empty());
        }
        let to = input["to"].as_str().or_else(|| input["recipient"].as_str()).filter(|t| !t.contains(['/', '\0']));
        session_dir(payload).is_some_and(|sess| self.agent_alive(&with_ext(&sess, "jsonl"), to, k) == Some(false))
    }

    /// What the helper the message `payload` sends goes to held at its last answer: the newest usage in the last
    /// `k.tail_bytes` of its transcript, input and output. None where the tail holds none or does not read.
    pub fn held_tokens(payload: &Value, k: &Knobs) -> Option<i64> {
        let to = payload["tool_input"]["to"].as_str().filter(|t| !t.is_empty() && !t.contains(['/', '\0']))?;
        let (path, _) = fleetd_infra::transcript::in_folder(&session_dir(payload)?.join("subagents"), &format!("agent-{to}"))?;
        let lines = tail(&path, k.tail_bytes)?;
        lines.iter().rev().filter(|l| l.contains("\"usage\"")).find_map(|line| {
            let row: Value = serde_json::from_str(line).ok()?;
            let usage = &row["message"]["usage"];
            let read: i64 = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().filter_map(|key| usage[*key].as_i64()).sum();
            // A row written while its answer still ran holds no input yet: the one before it says more.
            (row["type"] == "assistant" && read > 0).then(|| read + usage["output_tokens"].as_i64().unwrap_or(0))
        })
    }

    pub fn agent_alive(&mut self, transcript: &Path, agent: Option<&str>, k: &Knobs) -> Option<bool> {
        let plain = fleetd_infra::transcript::plain_name(transcript);
        let sess = plain.to_str()?.strip_suffix(".jsonl").map(PathBuf::from)?;
        let agent = agent.filter(|a| !a.is_empty())?;
        let (path, st) = fleetd_infra::transcript::in_folder(&sess.join("subagents"), &format!("agent-{agent}"))?;
        self.is_running_at(&sess, agent, &path, Some(&st), None, false, false, true, k, None).map(|r| r.0)
    }

    /// [`Census::agent_alive`] as a restart or a fold switch waits on it: a helper is also gone once it shows no sign
    /// of life. With no transcript left, its `agent-<id>.meta.json` says so by `finished`, or by standing unwritten for
    /// `DEFAULT_LIVE_MAX_AGE_S`. A transcript that stood that long reads as ended too, unless a call or background
    /// shell of it is open. None (UNKNOWN) with no file of the helper at all, or a fresh meta alone.
    pub fn helper_alive(&mut self, transcript: &Path, agent: Option<&str>, k: &Knobs) -> Option<bool> {
        let plain = fleetd_infra::transcript::plain_name(transcript);
        let sess = plain.to_str()?.strip_suffix(".jsonl").map(PathBuf::from)?;
        let agent = agent.filter(|a| !a.is_empty())?;
        let dir = sess.join("subagents");
        let now = fleetd_infra::time::UtcTimestamp::now()?.as_unix_f64();
        let silent = |st: &fs::Metadata| k.live_max_age_s > 0.0 && now - mtime(st) >= k.live_max_age_s;
        let Some((path, st)) = fleetd_infra::transcript::in_folder(&dir, &format!("agent-{agent}")) else {
            let meta = dir.join(format!("agent-{agent}.meta.json"));
            let st = fs::symlink_metadata(&meta).ok().filter(|m| m.file_type().is_file())?;
            let done = fleetd_infra::filecache::read_bounded(&meta, FINISHED_META_MAX_BYTES).ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|d| d.get("finished") == Some(&Value::Bool(true)));
            return (done || silent(&st)).then_some(false);
        };
        let (running, waiting, open) = self.is_running_at(&sess, agent, &path, Some(&st), Some(now), false, false, true, k, None)?;
        let parked = waiting || self.tails.get(&path).is_some_and(|m| !m.walk.shells.is_empty());
        Some(running && !(open.is_empty() && !parked && silent(&st)))
    }

    pub fn prefix_census(&mut self, transcript: &Path, sessions: &BTreeSet<String>, k: &Knobs, proc: &Path) -> Option<Vec<String>> {
        let folder = transcript.parent()?;
        let own = transcript.file_name()?.to_str().and_then(fleetd_infra::transcript::stem)?;
        let mut harnesses: BTreeMap<&str, Vec<(i64, f64)>> = BTreeMap::new();
        for sid in sessions {
            harnesses.insert(sid, live_harnesses(&folder.join(sid), proc)?);
        }
        if harnesses.get(own).is_none_or(Vec::is_empty) {
            return None;
        }
        let held = |sid: &str| harnesses.get(sid).is_some_and(|h| !h.is_empty());
        let pids: BTreeSet<i64> = harnesses.values().flatten().map(|(pid, _)| *pid).collect();
        let bound = harnesses.values().flatten().map(|(_, at)| *at).reduce(f64::min)?;
        let mut found = Vec::new();
        for (sid, shells) in self.held_table(k).ok()? {
            for (id, shell) in shells {
                let ours = held(sid) || shell.pids.iter().any(|p| descends(*p, &pids, proc));
                if ours && fleetd_tasks::laneboard::own_work_under(&shell.pids, proc) {
                    found.push(format!("shell {id} of session {sid} (pid {})", shell.pids.first().copied().unwrap_or_default()));
                }
            }
        }
        for sid in sessions {
            let sess = folder.join(sid);
            for (dir, flow) in transcript_folders(&sess).ok()? {
                let entries = match fs::read_dir(&dir) {
                    Ok(e) => e,
                    // The ordinary directory is optional; a discovered Workflow directory must read.
                    Err(e) if flow.is_empty() && e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return None,
                };
                let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
                for entry in entries {
                    let entry = entry.ok()?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let Some(id) = name.strip_prefix("agent-").and_then(fleetd_infra::transcript::stem) else { continue };
                    let path = entry.path();
                    if !fleetd_infra::transcript::is_packed(&path) || !by_id.contains_key(id) {
                        by_id.insert(id.to_owned(), path);
                    }
                }
                for (id, path) in by_id {
                    let st = fs::metadata(&path).ok()?;
                    if mtime(&st) < bound {
                        continue;
                    }
                    let stop = format!("{flow}{id}");
                    match self.is_running_at(&sess, &stop, &path, Some(&st), None, false, false, true, k, None).map(|r| r.0) {
                        Some(true) => found.push(format!("agent {stop} of session {sid}")),
                        Some(false) => {}
                        None => {
                            return None;
                        }
                    }
                }
            }
        }
        Some(found)
    }

    pub(super) fn holders(
        &mut self,
        sess: &Path,
        now: f64,
        running: &BTreeSet<PathBuf>,
        deadline: Option<Instant>,
        k: &Knobs,
        why: &mut Map<String, Value>,
    ) -> Result<Option<BTreeMap<PathBuf, Vec<String>>>, Unread> {
        self.holders_mode(sess, now, running, deadline, k, true, why)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn holders_mode(
        &mut self,
        sess: &Path,
        now: f64,
        running: &BTreeSet<PathBuf>,
        deadline: Option<Instant>,
        k: &Knobs,
        age_cap: bool,
        why: &mut Map<String, Value>,
    ) -> Result<Option<BTreeMap<PathBuf, Vec<String>>>, Unread> {
        let sid = sess.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut live = match self.held_shells(&sid, k) {
            Ok(live) => live,
            Err(e) => {
                set(why, "process-table", "the process table (/proc task-output holders)", &format!("did not list ({e})"));
                return Ok(None);
            }
        };
        if let Some(started) = self.cached_harness_started(sess, Path::new("/proc"), k) {
            live.retain(|_, s| s.started.is_none_or(|at| at >= started));
        }
        if live.is_empty() {
            return Ok(Some(BTreeMap::new()));
        }
        let found = self.shell_owners_for(sess, &live, now, deadline, k, Some(running))?;
        if !found.unproven.is_empty() {
            let how = if found.capped == 0 {
                format!("{} live shell(s) whose starting transcript did not read whole", found.unproven.len())
            } else if found.capped == found.unproven.len() {
                format!(
                    "{} live shell(s) cut by shell_search_max={} (more than {} overlapping transcripts)",
                    found.unproven.len(),
                    k.shell_search_max,
                    k.shell_search_max
                )
            } else {
                format!(
                    "{} live shell(s) whose starting transcript did not read whole ({} cut by shell_search_max={})",
                    found.unproven.len(),
                    found.capped,
                    k.shell_search_max
                )
            };
            set(why, "shell-owners", "the shell owner search", &how);
            return Ok(None);
        }
        let owners = found.owners;
        let mut out: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        let mut skip: BTreeSet<PathBuf> = running.clone();
        let base = sess.join("subagents");
        for (shell, owner) in owners {
            let Some(owner) = owner.filter(|o| !o.as_os_str().is_empty()) else { continue };
            if skip.contains(&owner) {
                continue;
            }
            if !out.contains_key(&owner) {
                let rel = owner.strip_prefix(&base).map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
                let rel = rel.strip_suffix(".zst").unwrap_or(&rel);
                let rel = rel.strip_suffix(".jsonl").unwrap_or(rel);
                let rel = rel.strip_prefix("workflows/").unwrap_or(rel);
                let stop = rel.replacen("agent-", "", 1);
                if self.is_running_at(sess, &stop, &owner, None, Some(now), age_cap, true, false, k, deadline).map(|r| r.0) != Some(false) {
                    skip.insert(owner);
                    continue;
                }
            }
            out.entry(owner).or_default().push(shell);
        }
        Ok(Some(out))
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn shell_owners(
        &mut self,
        sess: &Path,
        live: &BTreeMap<String, Shell>,
        now: f64,
        deadline: Option<Instant>,
        k: &Knobs,
    ) -> Result<(BTreeMap<String, Option<PathBuf>>, Vec<String>), Unread> {
        let out = self.shell_owners_for(sess, live, now, deadline, k, None)?;
        Ok((out.owners, out.unproven))
    }

    /// Shell-owner resolution with optional `skip_running`: when `Some(running)` (used by `holders()`), transcripts
    /// already counted in `running` are not scanned (and `owners` is not poisoned as parent-owned while a running
    /// candidate was skipped, so a running subagent that finishes later while its shell stays live is attributed on
    /// the next recount), and `parent_started` is skipped when the finished-agent search is complete.
    pub(super) fn shell_owners_for(
        &mut self,
        sess: &Path,
        live: &BTreeMap<String, Shell>,
        now: f64,
        deadline: Option<Instant>,
        k: &Knobs,
        skip_running: Option<&BTreeSet<PathBuf>>,
    ) -> Result<ShellOwnersOut, Unread> {
        let (mut owners, mut unproven, mut capped) = (BTreeMap::new(), Vec::new(), 0usize);
        let mut listing: Option<Option<Vec<(PathBuf, f64, u64)>>> = None;
        for (shell, got) in live {
            let key = (sess.to_path_buf(), shell.clone());
            let mut owner = self.owners.get(&key).cloned();
            if owner.is_none() {
                if let Some(running) = skip_running {
                    if let Some(p) = running.iter().find(|p| {
                        self.tails
                            .get(*p)
                            .is_some_and(|m| m.walk.shells.iter().any(|s| s == shell))
                    }) {
                        owner = Some(p.clone());
                        keep_within(&mut self.owners, k.shell_memo_max, key.clone(), p.clone());
                    }
                }
            }
            if owner.is_none() {
                let list = listing.get_or_insert_with(|| every_transcript(sess)).clone();
                let started = got.started;
                let mut skipped_running: Vec<(PathBuf, u64)> = Vec::new();
                let mut eligible: Vec<(PathBuf, f64, u64)> = Vec::new();
                let mut over_cap = false;
                for (path, m, len) in list.clone().unwrap_or_default() {
                    if m < started.unwrap_or(0.0) - OWNER_SLACK_S {
                        continue;
                    }
                    if skip_running.is_some_and(|r| r.contains(&path)) {
                        skipped_running.push((path, len));
                        continue;
                    }
                    if over_cap {
                        if skip_running.is_none() {
                            break;
                        }
                        continue;
                    }
                    if let Some(se) = started {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return Err(Unread("budget".into()));
                        }
                        if self.transcript_head_ts(&path).is_some_and(|ht| ht > se + OWNER_SLACK_S) {
                            continue;
                        }
                    }
                    if eligible.len() >= k.shell_search_max {
                        over_cap = true;
                        if skip_running.is_none() {
                            break;
                        }
                        continue;
                    }
                    eligible.push((path, m, len));
                }
                let aged = started.is_some_and(|s| now - s >= YOUNG_S);
                let candidate_bytes: u64 = eligible
                    .iter()
                    .map(|(_, _, len)| *len)
                    .chain(if aged { skipped_running.as_slice() } else { &[] }.iter().map(|(_, len)| *len))
                    .fold(0u64, u64::saturating_add);
                let mut checked_parent = false;
                if candidate_bytes > PARENT_WINDOW {
                    checked_parent = true;
                    if self.parent_started_since(sess, shell, started, k.shell_memo_max, deadline)? {
                        owner = Some(PathBuf::new());
                    }
                }
                let mut complete = list.is_some() && !over_cap;
                if owner.is_none() {
                    for (path, _, _) in &eligible {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return Err(Unread("budget".into()));
                        }
                        match self.shell_started_since(path, u64::MAX, shell, started, k.shell_memo_max, deadline)? {
                            None => complete = false,
                            Some(true) => {
                                owner = Some(path.clone());
                                break;
                            }
                            Some(false) => {}
                        }
                    }
                }
                let mut any_skipped = !skipped_running.is_empty();
                if owner.is_none() && complete && aged && any_skipped {
                    let mut running_complete = true;
                    for (path, _) in &skipped_running {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return Err(Unread("budget".into()));
                        }
                        if let Some(se) = started {
                            if self.transcript_head_ts(path).is_some_and(|ht| ht > se + OWNER_SLACK_S) {
                                continue;
                            }
                        }
                        match self.shell_started_since(path, u64::MAX, shell, started, k.shell_memo_max, deadline)? {
                            None => running_complete = false,
                            Some(true) => {
                                owner = Some(path.clone());
                                break;
                            }
                            Some(false) => {}
                        }
                    }
                    if running_complete {
                        any_skipped = false;
                    }
                }
                let age_settled = complete && aged;
                let need_parent = owner.is_none() && !checked_parent && (!complete || (skip_running.is_none() && !age_settled));
                if need_parent && self.parent_started_since(sess, shell, started, k.shell_memo_max, deadline)? {
                    owner = Some(PathBuf::new());
                }
                if let Some(o) = &owner {
                    keep_within(&mut self.owners, k.shell_memo_max, key, o.clone());
                } else if !any_skipped && age_settled {
                    owner = Some(PathBuf::new());
                    keep_within(&mut self.owners, k.shell_memo_max, key, PathBuf::new());
                } else if !complete {
                    unproven.push(shell.clone());
                    if over_cap {
                        capped += 1;
                    }
                }
            }
            owners.insert(shell.clone(), owner);
        }
        Ok(ShellOwnersOut { owners, unproven, capped })
    }

    /// Did the session's own transcript start this shell?
    pub(super) fn parent_started_since(
        &mut self,
        sess: &Path,
        shell: &str,
        started: Option<f64>,
        max: usize,
        deadline: Option<Instant>,
    ) -> Result<bool, Unread> {
        Ok(self.shell_started_since(&with_ext(sess, "jsonl"), PARENT_WINDOW, shell, started, max, deadline)? == Some(true))
    }
}
