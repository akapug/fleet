use super::board::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn board(
    call: &Verb,
    inputs: &Inputs,
    shared: Option<crate::capacity::SharedRoundReads>,
    s: &Settings,
    (want, all): (Option<&str>, bool),
    usage_slot: Option<&std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::usagefold::MinutesFold)>>>,
    go_slot: Option<&crate::goallowance::FoldSlot>,
    stage: Option<Stage<'_>>,
) -> Result<Value, String> {
    let now = call.now;
    if let Some(st) = stage { st("the seat roster (chat roster read)"); }
    let chat_roster = reading::roster_rows(&reading::chat_dir(call.sources.chat_dir.as_deref(), call.state_root), reading::roster_max(s))
        .map_err(|why| format!("the seat roster did not read ({why})"))?;
    // The merged room can read from another layer when the publication is missing. Keep the latter's status
    // for the no-meter fallback, from the same snapshot the door and modes use.
    let publication_why = shared.as_ref().and_then(|r| r.publication_fresh_until.as_ref().err()).cloned();
    let mut room = Room::load_with_shared(call.state_root, &inputs.settings, now, shared);
    // A negative count is unread, not spare capacity. Normalize once before modes, key headroom and project totals.
    if let Ok(memos) = &mut room.memos {
        for memo in memos {
            memo.running = memo.running.filter(|n| *n >= 0);
        }
    }
    if let Some(gone) = proven_gone_of(call.sources.program.as_ref(), inputs, &room, chat_roster.keys().cloned(), s) {
        room.gone = gone;
        let _ = inputs.gone.set(room.gone.clone());
    }
    let mut unread: Vec<String> = [inputs.register.as_ref().err(), inputs.catalog.as_ref().err()].into_iter().flatten().cloned().collect();
    unread.extend(inputs.clock.zone_note.clone());
    if let Some(why) = &inputs.pace_unread { unread.push(format!("pace lane cuts: {why}")); }
    unread.extend(room.unread.iter().cloned());
    let fresh = room.fresh(s, now);
    if let Err((_, why)) = &fresh {
        unread.push(format!("free-slots memos: {why}"));
    }
    let memos: Vec<&reading::Memo> = fresh.as_ref().map_or_else(|_| vec![], Clone::clone);
    if let Some(st) = stage { st("the task fold (Sources::tasks)"); }
    let open = call.sources.tasks.as_ref().map_or_else(|| Err(NOT_BOUND.to_owned()), |read| read(&|pick| pick(&open_status)));
    if let Err(why) = &open {
        unread.push(format!("task fold: {why}"));
    }
    // The modes and the pools, over the round's one read.
    let refused: Vec<Option<String>> = memos.iter().map(|m| reading::refused_of(&room, &m.name)).collect();
    let spenders = reading::spenders(&memos, &refused, s);
    let pools: &[crate::pools::Pool] = room.pools.as_deref().unwrap_or_default();
    let roster = fresh.is_ok().then(|| reading::spend_roster(inputs, &room, s)).flatten();
    let modes = modes::modes_with_lanes(call.state_root, pools, &spenders, roster.as_deref(), room.prev.as_ref().map_err(String::as_str), &inputs.budgets, Some(room.lane_samples.as_ref()), s, now);
    let mut resolver = ProjectResolver::new(call.state_root);
    let finished = fleetd_tasks::finished::Finished::of(call.state_root,
        open.as_ref().ok().into_iter().flatten().filter_map(Value::as_object), now,
        std::time::Duration::from_secs(30), None);
    let want_key = want.map(|p| resolver.canonical(p));
    let register = inputs.register.as_ref().ok();
    if let Some(reg) = register {
        resolver.brief_cache.seed_families(
            reg.iter().filter_map(|(name, s)| s.family.as_deref().ok().map(|f| (name.as_str(), f))),
        );
    }
    resolver.brief_cache.seed_families(
        memos.iter().filter_map(|m| m.family.as_deref().map(|f| (m.name.as_str(), f))),
    );
    let unrecorded: Vec<crate::capacity::Seat> = chat_roster.keys().filter(|n| register.is_none_or(|r| !r.contains_key(*n)))
        .map(|n| crate::capacity::Seat::unrecorded(n)).collect();
    let seats: Vec<&crate::capacity::Seat> = chat_roster.keys()
        .filter_map(|n| register.and_then(|r| r.get(n)).or_else(|| unrecorded.iter().find(|x| &x.name == n)))
        .filter(|x| all || x.gone.is_none())
        .filter(|x| want_key.as_deref().is_none_or(|p| resolver.place(x, &memos) == p)).collect();
    // A project is one the registry knows or one a recorded agent works in, listed on this board or not.
    let unknown_project = want.zip(want_key.as_deref()).is_some_and(|(word, key)| {
        resolver.resolve(word).is_none() && register.is_some_and(|r| !r.values().any(|x| resolver.place(x, &memos) == key))
    });
    let names: Vec<String> = seats.iter().map(|x| x.name.clone()).collect();
    if let Some(st) = stage { st("the seat verdicts (Sources::live)"); }
    let live = call.sources.live.as_ref().map(|read| read(&names));
    if let Some(st) = stage { st("the beacon verdicts (Sources::beacons)"); }
    let beacons = call.sources.beacons.as_ref().map(|read| read(&names, now));
    // The seat-exemption review the seat doctor reads too (fleetd_seats::exemptions): each seat's off-words and its
    // lapsed or expiring timed words on its own lines, and a RED or lapsed one whose seat the board does not show.
    // A register that did not read is already an unread line above; the review over it is not said twice.
    let exemptions = match exemptions_of(call, inputs, s) {
        Some(read) => read,
        None => Ok(Default::default()),
    };
    if let Err(why) = &exemptions {
        unread.push(format!("seat exemptions: {why}"));
    }
    let exemptions_elsewhere: Vec<String> = match (&exemptions, want) {
        (Ok(r), None) => {
            let off_board = |seat: &str| !names.iter().any(|n| n.eq_ignore_ascii_case(seat));
            let red = r.exemptions.iter().filter(|e| e.is_red() && off_board(&e.seat)).map(|e| e.line());
            red.chain(r.timed.iter().filter(|t| t.lapsed && off_board(&t.seat)).map(|t| t.line())).collect()
        }
        _ => Vec::new(),
    };
    let dated_words: Vec<Value> = match &exemptions {
        Ok(r) => r.dated.iter().map(|t| {
            let mut row = t.to_json();
            row.as_object_mut().map(|o| o.insert("line".into(), json!(t.line())));
            row
        }).collect(),
        Err(_) => Vec::new(),
    };
    let (th, burst_th) = (thresholds(s), burst_thresholds(s));
    let trait_rows = fleetd_seats::duty::role_trait_rows(call.state_root);
    // Each seat's tool mix and mood clause (fleetd_seats::toolmix, mood::ask_reads): over the seat-tools window, read
    // once per board, the mood history in one read for every seat.
    let tool_knobs = fleetd_seats::toolmix::Knobs::new(None, None, None);
    // The configured assistant call the hooks count a pa call against (settle/record.rs mix), read once per board through
    // the layered settings the hooks' own engine reads: this duty's flat overrides do not carry the culture layer, where
    // `assistant.command` is answered for the cultures that name one. A zero the board prints says which of the two it is.
    let assistant = assistant_call(call.state_root);
    let (mood_asks, mood_why) = fleetd_seats::mood::ask_reads(&call.state_root.join(".state"), &names, now - tool_knobs.window_s, now);
    if let Some(why) = mood_why {
        unread.push(format!("mood history: {why}"));
    }
    let (mut projects, mut hidden, mut visible) = (BTreeMap::<String, Vec<Value>>::new(), BTreeMap::<String, i64>::new(), Vec::new());
    for seat in seats {
        let (word, live_why) = match live.as_ref().map(|l| l.get(seat.name.as_str()).cloned()) {
            Some(Some(Ok(w))) if w.eq_ignore_ascii_case(fleetd_seats::state::ELSEWHERE) => {
                let node = call.sources.live_node.as_ref()
                    .and_then(|read| read(std::slice::from_ref(&seat.name)).remove(seat.name.as_str()));
                let why = match node {
                    Some(Ok(Some(node))) => Some(format!("it runs on {node}")),
                    Some(Ok(None)) | None => None,
                    Some(Err(why)) => Some(format!("its gate file would not say which computer: {why}")),
                };
                (Some(w), why)
            }
            Some(Some(Ok(w))) => (Some(w), None),
            Some(Some(Err(why))) => (None, Some(why)),
            Some(None) | None => (None, Some(NOT_BOUND.to_owned())),
        };
        if !all && word.as_deref().is_some_and(|w| HIDDEN.contains(&w.trim().to_lowercase().as_str())) {
            *hidden.entry(word.unwrap_or_default()).or_default() += 1;
            continue;
        }
        visible.push((seat, word, live_why));
    }
    let window_min = crate::proxy429::DEFAULT_WINDOW_MIN;
    let proxy_status: BTreeMap<&str, Result<Option<String>, String>> = visible.iter().map(|(x, _, _)| (x.name.as_str(), no_proxy(x))).collect();
    let proxy_names: Vec<String> = proxy_status.iter().filter(|(_, r)| matches!(r, Ok(None))).map(|(n, _)| (*n).to_owned()).collect();
    let (reached_map, widths_map) = if proxy_names.is_empty() {
        (BTreeMap::new(), BTreeMap::new())
    } else {
        crate::proxy429::read_many_and_widths(call.state_root, s, &proxy_names, now, window_min)
    };
    let budget_seats: Vec<(String, Option<Value>)> = visible.iter().map(|(x, _, _)| (x.name.clone(), x.record.clone())).collect();
    let usage_fold = match usage_slot {
        Some(m) => crate::usagefold::fold_minutes(call.state_root, s, now, &mut m.lock().unwrap_or_else(|p| p.into_inner())),
        None => crate::usagefold::fold_minutes(call.state_root, s, now, &mut None),
    };
    let budgets = crate::keybudget::read(call.state_root, s, &budget_seats, usage_fold.as_ref(), now);
    // Each seat's door, read once: the rows print it and the ceilings bound each seat's share of its pool by it.
    let mut doors: BTreeMap<String, Door> = BTreeMap::new();
    let spenders: Vec<&crate::capacity::Seat> = chat_roster.keys()
        .filter_map(|n| register.and_then(|r| r.get(n)).or_else(|| unrecorded.iter().find(|x| &x.name == n)))
        .filter(|x| x.gone.is_none() && !room.gone.contains(&x.name)).collect();
    // What each seat's work asks for: the helpers it ran over the last hour (the lane-capacity ledger the modes are paced
    // by) and the ready rows it holds. Either one unread leaves the need unread.
    let ready_words = width_ready_statuses();
    let lenders = crate::lend::move_seats(call.state_root, None, register, s, now, false).0;
    // The share each seat was last given, and the one a step is measured from, held for one dwell.
    let given = crate::usagefold::published_shares(call.state_root, now);
    let dwell = crate::modes::MODE_MIN_DWELL_S;
    let lane_step = Some(crate::modes::LANE_STEP_MAX);
    let mut steps: BTreeMap<String, (i64, f64)> = BTreeMap::new();
    let mut owned = Vec::with_capacity(spenders.len());
    for x in &spenders {
        let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&x.name));
        let limit = doors.entry(x.name.clone()).or_insert_with(|| door_of(inputs, &x.name)).0.limit.clone();
        // A seat keeps no constant lane while at rest, refused, or its live word reads it stopped (crate::ceilings `parked`).
        let rested = matches!(fleetd_seats::wake::read::rest_record(call.state_root, &x.name),
                              fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now));
        let stopped = live.as_ref().and_then(|l| l.get(x.name.as_str())).and_then(|w| w.as_ref().ok())
            .is_some_and(|w| HIDDEN.contains(&w.trim().to_lowercase().as_str()));
        let parked = rested || stopped || reading::refused_of(&room, &x.name).is_some();
        let ran = room.seat_helpers.get(&x.name).and_then(|points| {
            let hour: Vec<f64> = points.iter().filter(|(at, _)| *at >= now - 3600.0).map(|(_, n)| *n).collect();
            (!hour.is_empty()).then(|| (hour.iter().sum::<f64>() / hour.len() as f64).ceil() as i64)
        });
        // Local cards need only current runners and startable rows; paid pools also need history.
        let asks = !parked && memo.and_then(|m| m.running).is_some();
        let ready = open.as_ref().ok().filter(|_| asks).map(|rows| {
            let project = resolver.place(x, &memos);
            let fam = memo.and_then(|m| m.family.as_deref()).or_else(|| x.family.as_deref().ok());
            startable_rows_for(rows, &x.name, &project, fam, x.record.as_ref(), &mut resolver, &ready_words, &lenders, s, now, &finished)
        });
        let need = ran.zip(ready).map(|(ran, (rows, ..))| ran + rows);
        // Match width's `could`: exclude carried work, the seat's own rows and live helpers.
        let waiting = ready.and_then(|(_, free, held)| Some(could_start(free, held, th.own?, memo?.running?)));
        let word = inputs.own_word(&x.name).is_some() || inputs.login_budget(&x.name).is_some();
        let step = given.get(&x.name).filter(|_| need.is_some() && !word)
            .map(|(had, from)| step_anchor(*had, *from, dwell, now));
        if let Some(step) = step {
            steps.insert(x.name.clone(), step);
        }
        owned.push((x.name.clone(), memo.and_then(|m| m.family.clone()).or_else(|| x.family.clone().ok()),
                    memo.and_then(|m| m.project.clone()).or_else(|| x.project.clone()),
                    x.record.as_ref().and_then(|r| r["role"].as_str().map(str::to_owned)), limit, memo.and_then(|m| m.running), parked,
                    need, word, waiting));
    }
    let mut ceiling_seats: Vec<crate::ceilings::Seat<'_>> = owned.iter().map(|(name, family, project, role, limit, running, parked, need, word, _)| crate::ceilings::Seat {
        name: name.as_str(), family: family.as_deref(), project: project.as_deref(), role: role.as_deref(),
        cap: match limit { Limit::Lanes(n) => i64::try_from(*n).ok(), _ => None }, uncapped: matches!(limit, Limit::Uncapped), running: *running,
        parked: *parked, need: *need, word: *word, step_from: steps.get(name).map(|(from, _)| *from),
    }).collect();
    let publication = room.pools.as_ref().err().or(publication_why.as_ref()).map_or(Ok(()), |why| Err(why.as_str()));
    // A local seat's ceiling follows its engine's per-lane speed (crate::localmeter) where its meter file names it. The
    // meter file lives under HOME; the previous ceiling steps from `<state root>/.state` (crate::localmeter read_prev).
    let ceilings = crate::ceilings::seat_caps(&ceiling_seats, publication, &modes, &budgets, s);
    // The local meter counts current runners itself. Do not carry the paid pool's past hour into its queue.
    for (seat, (.., waiting)) in ceiling_seats.iter_mut().zip(&owned) {
        seat.need = *waiting;
    }
    let ceilings = crate::localmeter::apply(ceilings,
                                            &ceiling_seats, call.state_root,
                                            &std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default(), now, s);
    let publish_facts = want.is_none() && !all;
    let model_tail = publish_facts.then_some(fleetd_seats::gather::TRANSCRIPT_TAIL_BYTES_DEFAULT as usize);
    let mut seat_models: BTreeMap<String, String> = BTreeMap::new();
    let mut seat_taken: BTreeMap<String, i64> = BTreeMap::new();
    let mut living_seats: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut startable_rows: Vec<Value> = Vec::new();
    let hookless = std::cell::OnceCell::new();
    let front_seats = s.path(call.state_root, "planner.front_seats_dir");
    let drain_h = fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H;
    for (seat, word, live_why) in visible {
        let name = seat.name.as_str();
        let is_hidden = word.as_deref().is_some_and(|w| HIDDEN.contains(&w.trim().to_lowercase().as_str()));
        if seat.gone.is_none() && !is_hidden && !room.gone.contains(name) {
            living_seats.insert(name.to_owned());
        }
        let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(name));
        if let Some(model) = model_tail.and_then(|tail| fleetd_seats::facts::seat_model(seat.record.as_ref(), tail)) {
            seat_models.insert(name.to_owned(), model);
        }
        let (cap, cap_share, qualification, width_evidence) = doors.remove(name).unwrap_or_else(|| door_of(inputs, name));
        // The proxy-log width follower over the seat's own proxy answers, when the seat runs a proxy: the board's cap
        // provenance reads the window's own request and 429 counts, never the door's unmeasured width placeholder.
        let width_evidence = match (proxy_status.get(name), widths_map.get(name)) {
            (Some(Ok(None)), Some(w)) => crate::proxy429::width_evidence(w),
            _ => width_evidence,
        };
        let (lanes, cap_source, cap_why) = match cap.limit {
            Limit::Lanes(n) => (Some(n), Some(cap.source), None),
            Limit::Uncapped => (None, Some(cap.source), None),
            Limit::Unknown => (None, None, Some(cap.source)),
        };
        // The column is the number the start door holds this seat to: where the measured ceiling (or B's own number) bounds
        // its authorization there, that bound, with the allowance in the words behind it. What the seat's family allows
        // (`lanes`) still says its class and its free places.
        let (limit, limit_source) = match inputs.spawn_limit_bound(name) {
            Ok((bound, true)) => match bound.limit {
                Limit::Lanes(n) => (Some(n), Some(lanes.map_or_else(|| bound.source.clone(), |a| format!("{}; its allowance is {a}", bound.source)))),
                _ => (lanes, cap_source),
            },
            _ => (lanes, cap_source),
        };
        // The slots memo measures running work. It cannot rename a registered seat or undo a refused family.
        let family = seat.family.clone().ok();
        // The capacity class may come from the launcher (e.g. agy -> antigravity).
        // Display only a recorded identity that passed the register's checks.
        let registered_family = seat.record.as_ref().and_then(Value::as_object)
            .and_then(|record| fleetd_seats::seatwords::registered_family(name, record))
            .filter(|word| Some(*word) == family.as_deref());
        let running = memo.and_then(|m| m.running);
        let (running, stale, running_why) = match (running, call.sources.dispatch.as_ref()) {
            (None, Some(flights)) => {
                let (count, sources, hwhy, hstale) = hookless_running(call, seat, now, s, flights, &hookless);
                match count {
                    Some(count) => {
                        let note = hwhy.as_deref().map_or_else(String::new, |w| format!("; {w}"));
                        let stale_note = hstale.filter(|n| *n > 0).map_or_else(String::new, |n| format!(", {n} stale past the age bound"));
                        (Some(count), hstale, Some(format!("hookless seat, {count} in flight ({}){stale_note}{note}", sources.unwrap_or_default())))
                    }
                    None => (None, None, hwhy),
                }
            }
            _ => (running, None, None),
        };
        let (mine, finished_mine): (Option<Vec<String>>, Option<Vec<String>>) = match open.as_ref() {
            Ok(open) => {
                let (mut ids, mut fin): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
                for r in open.iter().filter(|r| r["owner"].as_str() == Some(name)) {
                    let id = py(&r["id"]);
                    if r.as_object().is_some_and(|m| finished.row(m)) { fin.push(id); } else { ids.push(id); }
                }
                ids.sort(); fin.sort();
                (Some(ids), Some(fin))
            }
            Err(_) => (None, None),
        };
        let held = mine.as_ref().map(|m| m.len() as i64);
        let rested = match fleetd_seats::wake::read::rest_record(call.state_root, name) {
            fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now) => Some(rec),
            _ => None,
        };
        let plan = ceilings.get(name).cloned()
            .unwrap_or_else(|| crate::ceilings::Ceiling { why: Some(no_ceiling(word.as_deref())), ..Default::default() });
        let planned = plan.cap;
        // The plan's split of its family's lanes is not this seat's number when its own word stands over it: the door
        // admits the word's width, and `Inputs::width_over_plan` is the one reading the mode messages ask
        // (modetell.rs seat_text) and the one the mode lines below already print as "in force by a word". A WALLED, EMPTY
        // or RESERVED family admits no lane whatever the word says; a key pool, an unmetered seat and a reading with no
        // number keep theirs. The plan's own number stays in `plan_cap`; a binding spawn roof names its source.
        let ceiling = match plan.mode.as_deref().filter(|m| !crate::modes::LOUD.contains(m))
            .and_then(|_| inputs.word_over_plan(name, plan.cap)) {
            Some(PlanOverride::Roof(roof)) => {
                let mut shown = plan;
                shown.cap = Some(roof.lanes as i64);
                shown.source = Some(format!("door_b {}", roof.source));
                shown
            }
            Some(PlanOverride::Word(n, until)) => {
                let mut shown = plan;
                shown.cap = Some(n as i64);
                shown.source = Some(match until {
                    Some(until) => format!("in force by a word: {n} until {until}"),
                    None => format!("in force by a word: {n}"),
                });
                shown
            }
            None => plan,
        };
        // Where a word's width stands over the plan's split, the split stays on the row beside the door's number: the two
        // are different questions, and a reader that asks for the plan's arithmetic must not be handed the door's. Only
        // when they differ, so a seat with no word, and a seat whose plan already is its number, gets no such field.
        let plan_cap = planned.filter(|p| ceiling.cap != Some(*p));
        // The `cap` column holds the start door to the ceiling the LAST board published; where this run reads another
        // number, the source says both and how old the first is.
        let limit_source = limit_source.map(|src| match (limit, ceiling.cap) {
            (Some(held), Some(read)) if !ceiling.fallback && i64::try_from(held) != Ok(read) && src.contains(&format!("ceiling {held} (from ")) => {
                let age = crate::usagefold::published_at(call.state_root).map_or_else(String::new, |at| format!(" {:.0}s before", (now - at).max(0.0)));
                format!("published{age} this board: {src}; this board reads {read}")
            }
            _ => src,
        });
        let parked = memo.and_then(|m| m.waiting);
        let parked_x = crate::ceilings::parked_x(s, Some(name), family.as_deref());
        if let Some(taken) = memo.and_then(|m| m.taken(s)).or(running) {
            seat_taken.insert(name.to_owned(), taken);
        }
        let available = crate::ceilings::free_of(ceiling.cap, running, parked, parked_x);
        let uncapped = ceiling.fallback && lanes.is_none() && cap_why.is_none();
        let stalled: Option<String> = match &rested {
            Some(_) => None,
            None => match beacons.as_ref().and_then(|b| b.get(name)) {
                Some(Some((verdict, _))) if fleetd_seats::wake::beacon::unreachable(verdict, true) => Some("its beacon is down".to_owned()),
                _ => None,
            },
        };
        let seat_project = resolver.place(seat, &memos);
        let mut held_why = HeldCounts::default();
        let ready: ReadyRows = open.as_ref().ok().map(|rows| {
            let mask = startable_mask(rows, name, &seat_project, family.as_deref(), seat.record.as_ref(), &mut resolver, &width_ready_statuses(), &lenders, s, now, &finished);
            let mut count = 0i64;
            for (row, (begin, held)) in rows.iter().zip(mask) {
                if begin != Begin::No {
                    count += 1;
                    startable_rows.push(row.clone());
                } else if let Some(held) = held {
                    held_why.add(held);
                } else if let Some(row) = row.as_object() {
                    // Owned by this seat, yet not read as startable and not read by the starter's own reasons either:
                    // the project is another's or the row's status is not ready. Held, and by what none of the three
                    // classes names.
                    if row.get("owner").and_then(Value::as_str).is_some_and(|o| o.eq_ignore_ascii_case(name)) {
                        held_why.add(Held::Other);
                    }
                }
            }
            count
        });
        let answer = |fill: &fleetd_tasks::resident::lanefill::Read| starter_ready(call.state_root, ready, &fill(name, now));
        let board_counted = ready.is_some_and(|n| n > 0);
        let (ready, waits_said) = match call.sources.fill.as_ref().filter(|_| board_counted) {
            Some(fill) => crate::census::with_count_budget(crate::census::HOURLY_COUNT_BUDGET_S, || answer(fill)),
            None => (ready, String::new()),
        };
        let starter_unread = board_counted && ready.is_none() && call.sources.fill.is_some();
        let fresh_drain = fleetd_seats::relaunchqueue::fresh_start_drain(&front_seats, name, now, drain_h);
        // Why every place it has free is held, whatever its pool gives: a rest, no way to wake it, a fresh start, its waits.
        let mut hold = match (&rested, &stalled, &fresh_drain) {
            (Some(rest), ..) => Some(rest_hold(rest)),
            _ if reading::refused_of(&room, name).is_some() => Some(("walled", None)),
            (None, Some(_), _) => Some(("unreachable", None)),
            (None, None, Some(fleetd_seats::relaunchqueue::FreshStartDrain::Draining { .. })) => Some(("fresh-start", None)),
            _ => None,
        };
        let rested = rested.map(|rest| fleetd_seats::wake::rest::phrase_named(&rest, &fleetd_seats::wake::rest::owner_names(call.state_root)));
        let (load, load_why, load_more) = match &rested {
            Some(r) => (if fleetd_seats::wake::rest::says_answers(r) { ANSWERS } else { "PARKED" }.to_owned(), r.clone(), None),
            None if stalled.is_some() => ("STALLED".to_owned(), stalled.clone().unwrap_or_default(), None),
            None => match &fresh_drain {
                Some(fleetd_seats::relaunchqueue::FreshStartDrain::Draining { why, .. }) => ("OK".to_owned(), why.clone(), None),
                other => {
                    let finish = finish_first(running, parked, s);
                    if finish.is_some() { hold = Some(("machine", None)); }
                    let (word, mut why, more) = match finish {
                        Some(why) => ("OK".to_owned(), why, None),
                        None => {
                            let role = seat.record.as_ref().and_then(|r| r["role"].as_str());
                            let th = if bursts(family.as_deref(), role, s) { &burst_th } else { &th };
                            load_verdict_ready(running, available, held, th, uncapped, ceiling.cap, ready,
                                               load_posture(&trait_rows, name, role), starter_unread, held_why)
                        }
                    };
                    why.push_str(&waits_said);
                    if let Some(fleetd_seats::relaunchqueue::FreshStartDrain::Expired { why: expired, .. }) = other {
                        why = format!("{why}; {expired}");
                    }
                    (word, why, more)
                }
            },
        };
        let reached_429 = match proxy_status.get(name) {
            Some(Ok(Some(why))) => crate::proxy429::no_proxy_value(name, why.as_str(), window_min),
            Some(Err(why)) => crate::proxy429::unknown_value(Some(name), why.as_str(), window_min),
            _ => reached_map.get(name).cloned().unwrap_or_else(|| crate::proxy429::unknown_value(Some(name), "no reached-429 reading", window_min)),
        };
        let mut row = json!({
            "seat": name, "project": &seat_project, "family": family, "registered_family": registered_family,
            "role": seat.record.as_ref().map(|r| r["role"].clone()),
            "upstream_model": seat.record.as_ref().map(|r| r["upstream_model"].clone()),
            "live": word, "live_why": live_why, "klass": klass(family.as_deref(), lanes, cap_why.is_some(), inputs, &modes, s),
            "running": running, "parked": parked, "alive_limit": ceiling.cap.map(|c| crate::ceilings::alive_limit(c, parked_x)), "cap": limit, "cap_source": limit_source, "cap_share": cap_share, "cap_why": cap_why,
            "qualification": qualification, "width_evidence": width_evidence,
            "authorized_uncapped": limit.is_none() && cap_why.is_none(), "effective_cap": ceiling.cap, "effective_why": ceiling.why,
            "effective_cap_evidence": ceiling.to_json(running), "available": available,
            "overcommitted": crate::ceilings::over_of(ceiling.cap, running, parked, parked_x), "reached_429": reached_429,
            "held_rows": held, "held_ids": mine,
            "finished_rows": finished_mine.as_ref().map(|m| m.len() as i64), "finished_ids": finished_mine,
            "memo_age_s": memo.map(|m| ((now - m.at) * 10.0).round() / 10.0),
            "load": load, "load_why": load_why, "load_more": load_more,
        });
        row["cap_provenance"] = json!(cap_provenance(&row));
        if let Some(group) = reading::antigravity_group_of(seat.record.as_ref(), family.as_deref(), s) {
            row["antigravity_group"] = json!(group);
        }
        // Not for a seat that does not run here: no place of it stands free, and nothing holds one.
        let away = rested.is_none() && word.as_deref().map(str::trim).is_some_and(|w| w == fleetd_seats::state::ELSEWHERE || HIDDEN.contains(&w.to_lowercase().as_str()));
        if let Some(places) = free_places(&row, lanes.and_then(|n| i64::try_from(n).ok()), &ceiling, parked_x, ready, th.own, hold).filter(|_| !away) {
            row["free_places"] = places;
        }
        if let Some(drain) = &fresh_drain {
            row["fresh_start_drain"] = match drain {
                fleetd_seats::relaunchqueue::FreshStartDrain::Draining { why, since, bound_h } => {
                    json!({"state": "draining", "why": why, "since": since, "bound_h": bound_h})
                }
                fleetd_seats::relaunchqueue::FreshStartDrain::Expired { why, since, bound_h } => {
                    json!({"state": "expired", "why": why, "since": since, "bound_h": bound_h})
                }
            };
        }
        if let Some(would) = ceiling.would {
            row["planner_would_give"] = json!(would);
        }
        if let Some(planned) = plan_cap {
            row["plan_cap"] = json!(planned);
        }
        if let Some((from, at)) = steps.get(name).and_then(|anchor| persist_step(ceiling.cap, *anchor, lane_step)) {
            (row["step_from"], row["step_at"]) = (json!(from), json!(at));
        }
        // A cap that fell because a time-bounded word ended says which word and when (capexpiry.rs); the cap itself is
        // the one the door enforces now, so this is a note beside it, never an unread cap (cap_why).
        // Present only when a word ended, so a board with no ended word answers byte for byte as before.
        if let Some(ended) = crate::capexpiry::expired_word(inputs, name, family.as_deref()) {
            row["cap_expired"] = json!(ended);
        }
        if let Some(st) = stale {
            row["stale"] = json!(st);
        }
        match running_why {
            Some(why) => row["running_why"] = json!(why),
            None if running.is_none() => {
                let last = room.memos.as_ref().ok().and_then(|all| all.iter().find(|m| m.name.eq_ignore_ascii_case(name))?.last_said(now));
                row["running_why"] = json!(format!("no fresh free-slots memo (the hook host writes one at the seat's next event{})", last.map_or_else(String::new, |last| format!("; {last}"))));
            }
            None => {}
        }
        match rested {
            Some(r) => row["rested"] = json!(r),
            None => match beacons.as_ref().and_then(|b| b.get(name)) {
                Some(Some((verdict, why))) => {
                    row["beacon"] = json!(verdict);
                    if let Some(st) = &stalled {
                        row["stalled"] = json!(st);
                    } else {
                        row["beacon_why"] = json!(why);
                    }
                }
                _ => {
                    row["beacon"] = json!(Value::Null);
                    row["beacon_why"] = json!(BEACON_UNREAD);
                }
            },
        }
        // Present only when an off-word names the seat, so a board with none answers byte for byte as before.
        if let Ok(r) = &exemptions {
            let mine: Vec<String> = r.exemptions.iter().filter(|e| e.seat.eq_ignore_ascii_case(name)).map(|e| e.line()).collect();
            if !mine.is_empty() {
                row["exemptions"] = json!(mine);
            }
            let timed: Vec<String> = r.timed.iter().filter(|t| t.seat.eq_ignore_ascii_case(name)).map(|t| t.line()).collect();
            if !timed.is_empty() {
                row["timed_words"] = json!(timed);
            }
        }
        row["tools"] = fleetd_seats::toolmix::read(call.state_root, &tool_knobs, name, now);
        row["tools_words"] = json!(fleetd_seats::toolmix::words(&tool_knobs, &row["tools"], &assistant));
        row["mood_asks"] = mood_asks.get(name).cloned().unwrap_or(Value::Null);
        projects.entry(seat_project).or_default().push(row);
    }
    let lend_rules = crate::lend::parse_rules(call.state_root, s);
    let borrowing = if lend_rules.is_empty() {
        BTreeMap::new()
    } else {
        let mut seat_lend_info: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        for x in &spenders {
            let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&x.name));
            let proj = resolver.place(x, &memos);
            let fam = memo.and_then(|m| m.family.clone()).or_else(|| x.family.clone().ok());
            seat_lend_info.insert(x.name.clone(), (proj, fam));
        }
        let loan_lenders = crate::lend::loan_seats(register, s);
        let borrowing = crate::lend::project_borrowing(call.state_root, &lend_rules, open.as_deref().ok(), &seat_lend_info, call.sources.carried.as_ref(), &loan_lenders, s);
        for proj in borrowing.keys() {
            if want_key.as_deref().is_none_or(|p| p == proj) {
                projects.entry(proj.clone()).or_default();
            }
        }
        borrowing
    };
    let mut by_project: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for r in open.as_ref().map_or(&[][..], Vec::as_slice) {
        let key = r["project"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map_or_else(|| UNPLACED.to_owned(), |p| resolver.canonical(p));
        by_project.entry(key).or_default().push(r);
    }
    let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
    let grace_h = fleetd_tasks::brief::DEFAULT_GRACE_H;
    let mut seat_families: BTreeMap<String, String> = BTreeMap::new();
    for group_rows in projects.values() {
        for r in group_rows {
            if let (Some(seat), Some(fam)) = (r["seat"].as_str(), r["family"].as_str()) {
                seat_families.insert(seat.to_ascii_lowercase(), fam.to_owned());
            }
        }
    }
    if let Some(reg) = register {
        for (name, seat) in reg {
            if let Ok(fam) = seat.family.as_deref() {
                seat_families.entry(name.to_ascii_lowercase()).or_insert_with(|| fam.to_owned());
            }
        }
    }
    let brief_candidate_ids: Vec<String> = open
        .as_ref()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|r| !r.as_object().is_some_and(|m| finished.row(m)) && r["kind"].as_str().is_none_or(|k| k.is_empty() || k == "task"))
        .filter(|r| {
            r["owner"]
                .as_str()
                .and_then(|o| seat_families.get(&o.to_ascii_lowercase()))
                .is_some_and(|fam| fleetd_tasks::brief::policy_for_family(Some(fam), &tier_words) == fleetd_tasks::brief::Policy::Brief)
        })
        .filter_map(|r| r["id"].as_str().map(str::to_owned))
        .collect();
    let makers_map: BTreeMap<String, String> = if brief_candidate_ids.is_empty() {
        BTreeMap::new()
    } else {
        call.sources.makers.as_ref().map(|f| f(&brief_candidate_ids)).unwrap_or_default()
    };
    let mut groups = Map::new();
    for (key, mut rows) in projects {
        rows.sort_by(|a, b| a["seat"].as_str().cmp(&b["seat"].as_str()));
        let totals = totals(&rows);
        let counts: Map<String, Value> =
            LOAD_WORDS.iter().map(|w| ((*w).to_owned(), rows.iter().filter(|r| r["load"] == *w).count()))
                // Counted only where one stands, so a board with none answers as before.
                .filter(|(w, n)| *n > 0 || w != ANSWERS).map(|(w, n)| (w, json!(n))).collect();
        let needs: Vec<Value> = rows.iter().filter(|r| r["load"] == "NEEDS WORK" && !r["load_more"].is_null())
            .map(|r| json!({"seat": r["seat"], "more": r["load_more"]})).collect();
        let mine = by_project.get(&key).map_or(&[][..], Vec::as_slice);
        let (ledger, priorities) = match &open {
            Ok(_) => (json!(mine.len()), priorities(mine, &totals, s)),
            Err(_) => (Value::Null, Value::Null),
        };
        let proj_lead = call.sources.lead_of.as_ref().and_then(|f| f(&key).ok());
        let mut needs_brief: Vec<Value> = Vec::new();
        if open.is_ok() && !tier_words.is_empty() {
            for r in mine {
                let Some(map) = r.as_object() else { continue };
                if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
                    continue;
                }
                let Some(owner) = map.get("owner").and_then(Value::as_str).map(str::trim).filter(|o| !o.is_empty()) else {
                    continue;
                };
                let Some(fam) = seat_families.get(&owner.to_ascii_lowercase()) else { continue };
                if fleetd_tasks::brief::policy_for_family(Some(fam), &tier_words) != fleetd_tasks::brief::Policy::Brief {
                    continue;
                }
                let (check, verdict) = fleetd_tasks::brief::gate_row_cached(
                    call.state_root,
                    map,
                    Some(fam),
                    &tier_words,
                    grace_h,
                    now,
                    &finished,
                    &mut resolver.brief_cache,
                );
                let (missing, age_s, enforced, grace_rem) = match verdict {
                    fleetd_tasks::brief::GateVerdict::Allow => continue,
                    fleetd_tasks::brief::GateVerdict::Stop { missing, age_s } => (missing, age_s, true, None),
                    fleetd_tasks::brief::GateVerdict::Grace { missing, remaining_s, age_s } => (missing, age_s, false, Some(remaining_s)),
                };
                if age_s < fleetd_tasks::brief::BRIEF_LIST_MIN_AGE_S {
                    continue;
                }
                let id = map.get("id").and_then(Value::as_str).unwrap_or("");
                let maker = makers_map.get(id).map(String::as_str).or_else(|| {
                    (map.get("ev").and_then(Value::as_str) == Some("add"))
                        .then(|| map.get("by").and_then(Value::as_str))
                        .flatten()
                });
                let maker_fam = maker.and_then(|m| seat_families.get(&m.to_ascii_lowercase())).map(String::as_str);
                let owed = fleetd_tasks::brief::owed_by(maker, proj_lead.as_deref(), maker_fam, &tier_words, owner);
                needs_brief.push(json!({
                    "id": id,
                    "seat": owner,
                    "family": fam,
                    "owed_by": owed,
                    "age_s": age_s.round() as i64,
                    "missing": missing,
                    "self_brief_ignored": check.self_brief_ignored,
                    "enforced": enforced,
                    "grace_remaining_s": grace_rem.map(|r| r.round() as i64),
                }));
            }
            needs_brief.sort_by(|a, b| {
                b["age_s"].as_i64().unwrap_or(0).cmp(&a["age_s"].as_i64().unwrap_or(0))
                    .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
            });
        }
        let mut look_and_close: Vec<Value> = Vec::new();
        if open.is_ok() {
            for r in mine {
                let Some(map) = r.as_object() else { continue };
                if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
                    continue;
                }
                if let Some(sha) = fleetd_tasks::brief::live_look_sha(call.state_root, map) {
                    let id = map.get("id").and_then(Value::as_str).unwrap_or("");
                    let owner = map.get("owner").and_then(Value::as_str).unwrap_or("");
                    look_and_close.push(json!({"id": id, "owner": owner, "live": sha}));
                }
            }
            look_and_close.sort_by(|a, b| {
                let aid = a.get("id").and_then(Value::as_str).unwrap_or("");
                let bid = b.get("id").and_then(Value::as_str).unwrap_or("");
                aid.cmp(bid)
            });
        }
        let mut group_doc = json!({"seats": rows, "totals": totals, "counts": counts, "needs_work": needs, "ledger": ledger,
                                   "priorities": priorities});
        if !needs_brief.is_empty() {
            group_doc["needs_brief"] = Value::Array(needs_brief);
        }
        if !look_and_close.is_empty() {
            group_doc["look_and_close"] = Value::Array(look_and_close);
        }
        if let Some(pb) = borrowing.get(&key) {
            group_doc["borrowing"] = pb.to_json();
        }
        groups.insert(key, group_doc);
    }
    let antigravity = modes.get("antigravity").filter(|m| m.weekly_group.is_some());
    let PoolPiece { lines: pool_lines, shown, folded, folded_modes, unread: unread_pools } =
        pool_piece(pools, &modes, register, &room.gone, all, s, now, |p| {
            let mut events = modes::sense(p, s, now);
            // A family whose mode counts promised room also says this pool's overspend on that room: the break-even the mode
            // reads and the mode's own verdict, BESIDE the raw forecast's. The raw verdict stays: the promised room counts
            // each earned reset as a whole pool's weekly (+100) though a credit held by a small member restores only that
            // member's share, so dropping the raw OVERSPEND would hide a real overspend until earned resets are sized by their
            // holder.
            let all: &[crate::pools::Pool] = room.pools.as_deref().unwrap_or_default();
            let raw = events.iter().any(|(kind, _)| kind == "overspend");
            let counted = modes.values().find_map(|m| modes::counted(p, m, all, s, now).map(|c| (m, c)))
                .filter(|(_, (_, over))| raw || over.is_some());
            if let Some((m, (even, over))) = counted {
                let even = even.map_or_else(|| "UNKNOWN (the adjusted walk did not run)".to_owned(), |e| format!("{e:.2}%/h"));
                events.push(("counted".to_owned(), format!("the {} mode counts +{}% promised room beside this reading; on it the \
break-even is {even} (the raw reading's verdict stays beside it)", m.family, crate::rooms::g(m.promised_pct))));
                events.extend(over.map(|w| ("overspend".to_owned(), w)));
            }
            if let Some(group) = antigravity.and_then(|m| m.weekly_group.as_deref()) {
                let same = |k| p.room.get(k).and_then(Value::as_str).is_some_and(|g| g.eq_ignore_ascii_case(group));
                if (same("quota_group") && p.room.contains_key("account") && !p.homed) || (same("burst_of") && p.room.contains_key("weekly_view")) {
                    events.retain(|(kind, _)| kind != "overspend");
                }
            }
            events
        });
    let extra_rooms = meters::keyspend_allowance_rooms(call.state_root, s, now);
    let pools_val = match &room.pools {
        Ok(_) => {
            // The seats the planner places on each pool by family (crate::ceilings::declared_seats), beside the room's own
            // proven draw, which the pacing keeps reading alone; a family with seats and no meter gets its own unmetered room.
            let declared = crate::ceilings::declared_seats(&ceiling_seats, publication, &modes, &budgets, s);
            let mut r: Vec<Value> = shown.iter().map(|p| {
                let mut room = p.room.clone();
                room.insert("declared_seats".into(), json!(declared.by_pool.get(&p.name).map_or(&[][..], Vec::as_slice)));
                Value::Object(room)
            }).collect();
            r.extend(declared.unmetered.iter().map(|(family, names)| crate::ceilings::unmetered_room(family, names)));
            r.extend(extra_rooms);
            json!({"rooms": r, "unread": unread_pools, "why": null})
        }
        Err(why) if !extra_rooms.is_empty() => json!({"rooms": extra_rooms, "unread": 0, "why": why}),
        Err(why) => json!({"rooms": null, "unread": 0, "why": why}),
    };
    // Each family's lines, its first naming the live seats of the family whose own word stands over the plan's number.
    let mode_lines = room.pools.as_ref().ok().map(|_| modes.values()
        .filter(|m| !folded_modes.iter().any(|f| f.family == m.family))
        .flat_map(|m| {
            let base = m.family.split('@').next().unwrap_or(&m.family);
            let by_word: Vec<String> = groups.values().filter_map(|g| g["seats"].as_array()).flatten()
                .filter(|r| modes::spends_parts(r["family"].as_str(), r["project"].as_str(), base, &m.members, m.project.as_deref(),
                                                &m.not_projects, s, false))
                .filter_map(|r| r["seat"].as_str().filter(|name| living_seats.contains(*name)))
                .filter_map(|name| inputs.width_over_plan(name, m.lanes).map(|(n, _)| format!("{name} {n}")))
                .collect();
            let mut lines = m.lines();
            if let Some(first) = lines.first_mut().filter(|_| !by_word.is_empty()) {
                first.push_str(&format!(", in force by a word: {}", by_word.join(", ")));
            }
            lines
        })
        .collect::<Vec<_>>());
    let mut doc = json!({
        "at": now, "basic": true, "projects": groups, "unread": unread, "hidden": hidden,
        "pools": pools_val,
        "modes": modes.values().map(modes::Mode::to_json).collect::<Vec<_>>(),
        "mode_lines": mode_lines,
        "pool_lines": match &room.pools {
            // The piece's lines (each lined pool with its sensors, the weekly group's OVERSPEND lines, the fold's one line),
            // then the accounts set aside, which are no pool.
            Ok(_) => pool_lines.into_iter()
                .chain(crate::offboard::offboarded_line(&room.offboarded))
                .chain(crate::offboard::unused_line(&room.unused_accounts))
                .collect(),
            Err(why) => vec![format!("  pools UNKNOWN: {why}")],
        },
        "budgets": budgets,
        "key429": key429_read(call.state_root),
        "go_limits": go_limits_read(call.state_root, s, now),
        "family_lanes": family_rows(call, inputs, s, &groups, room.pools.as_deref().ok()),
        "spend_notes": meters::keyspend_notes(call.state_root, s, now),
        "go_usage": go_usage(call.state_root, s, now, go_slot),
    });
    // The API-credit accounts the door gates by (crate::apicredit), read once with the inputs; a board with no budget word
    // carries no block, as it carried none before the setting.
    if !inputs.credit.accounts.is_empty() || !inputs.credit.unread_words.is_empty() {
        doc["api_credit"] = inputs.credit.json();
    }
    // The owner's declared colours (Capacity, "Declare a budget"), in the words `fleet burn` says them.
    let declared = crate::burn::declared_lines(call.state_root, s, now);
    if !declared.is_empty() {
        doc["declared"] = json!(declared);
    }
    if !folded.is_empty() {
        doc["folded"] = json!(folded.iter().map(|(p, why)| json!({"pool": p.name, "family": p.family, "why": why})).collect::<Vec<_>>());
    }
    if !room.offboarded.is_empty() {
        doc["offboarded"] = json!(room.offboarded.iter().map(crate::offboard::Dropped::to_json).collect::<Vec<_>>());
    }
    if !room.unused_accounts.is_empty() {
        doc["accounts_seen"] = json!(room.unused_accounts);
    }
    if let Some(read) = &call.sources.hub_roof {
        doc["hub_roof"] = crate::hubroof::judge(read(), &modes.values().collect::<Vec<_>>(), s, now);
    }
    if let Some(uf) = usage_fold { doc["usage_fold"] = uf; }
    let fold = fleetd_seats::toolmix::fold(call.state_root, &tool_knobs, &names, &assistant, now);
    let fold_lines: Vec<Value> = fold["off_board"].as_array().map_or_else(Vec::new, |rows| rows.iter()
        .filter_map(|r| (r["seat"].as_str().zip(r["words"].as_str())).map(|(seat, w)| (seat.to_owned(), w.to_owned())))
        .map(|(seat, w)| json!(format!("  seat tools, counted but not listed here: {seat} {w}"))).collect());
    if !fold_lines.is_empty() {
        let mut o = fold.as_object().cloned().unwrap_or_default();
        o.insert("lines".into(), json!(fold_lines));
        doc["seat_tools_fold"] = Value::Object(o);
    }
    // Present only when a RED or lapsed seat word names a seat the board does not show: a board with none answers as before.
    if !exemptions_elsewhere.is_empty() {
        doc["exemptions_elsewhere"] = json!(exemptions_elsewhere);
    }
    // Present only when a dated word naming no seat ends soon or lapsed lately: a board with none answers as before.
    if !dated_words.is_empty() {
        doc["dated_words"] = json!(dated_words);
    }
    // Item (5): surface any malformed standing Door B words on the board even when capacity.door_b.mode is "off".
    let bad_door_b = crate::doorb::bad_setting_words(s);
    if !bad_door_b.is_empty() {
        doc["door_b_unread_words"] = json!(bad_door_b);
    }
    if !tier_words.is_empty() {
        let min_pct = fleetd_tasks::brief::DEFAULT_MIN_PCT;
        let lands_res = call.sources.lands.as_ref().map(|f| f());
        let mut summary = match &lands_res {
            Some(Ok(outcomes)) => fleetd_tasks::brief::daily_summary(call.state_root, now, min_pct, Some(outcomes)),
            Some(Err(why)) => {
                let mut sum = fleetd_tasks::brief::daily_summary(call.state_root, now, min_pct, None);
                sum.unread = Some(why.clone());
                sum
            }
            None => fleetd_tasks::brief::daily_summary(call.state_root, now, min_pct, None),
        };
        if summary.begun > 0 || summary.unread.is_some() {
            if let Ok(v) = serde_json::to_value(&summary) {
                doc["tier_briefs"] = v;
            }
        } else {
            summary.unread = None;
            if let Ok(v) = serde_json::to_value(&summary) {
                doc["tier_briefs"] = v;
            }
        }
    }
    let startable_slice = open.is_ok().then_some(startable_rows.as_slice());
    if unknown_project {
        doc["unknown_project"] = json!(true);
    }
    if let Some(door_b) = crate::doorb::board_shadow_summary(call.state_root, inputs, Some(&room), Some(&ceilings), &seat_taken, Some(&living_seats), startable_slice, now, s) {
        doc["door_b"] = door_b;
    }
    if want.is_none() && !all {
        crate::usagefold::publish_seat_facts(call.state_root, &doc, now, s, &|name| seat_models.get(name).cloned(), call.sources.accounts.as_ref());
    }
    Ok(doc)
}
