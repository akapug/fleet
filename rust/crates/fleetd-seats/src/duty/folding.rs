use super::*;

pub(super) fn seat_fold(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    // The usage line names each keep flag beside the bounds its value is held to, read from the catalog under the name
    // of the setting that flag overrides: a caller refused for a value outside them is told what the right range is.
    let usage = || -> String {
        // Every keep flag is named, beside the bounds its value is held to: the accepted shape is the same whether the
        // caller named a flag or not, so a refusal never shows a usage that does not offer what it refuses.
        let bounds = crate::foldcarry::keep_bounds_lines();
        let mut shape = String::from("[--dry-run] [--switch] [--recipe <name>]");
        for flag in &crate::foldcarry::keep_flag_words() {
            let found = bounds.iter().find(|line| line.starts_with(&format!("{flag} ")));
            let line: String = match found {
                // Each one's line already names its flag and its range: "--keep-recent-s takes 0 to 86400 (…'s bounds)".
                Some(line) => format!("[{line}]"),
                None => format!("{flag} N"),
            };
            shape.push(' ');
            shape.push_str(&line);
        }
        format!(
            "usage: fleet seat fold <seat> {shape} [--json]   |   fleet seat fold <seat> --from-session [<id>] [--dry-run] \
             [--json]   |   fleet seat fold status <seat|job> [--json]   |   fleet seat fold undo <seat> [--json]"
        )
    };
    let (rest, keep) = match crate::foldcarry::take_keep_flags(rest) {
        Ok(taken) => taken,
        Err(why) => return CliAnswer::refuse(2, format!("fleet seat fold: {why}; {}", usage())),
    };
    let (rest, from) = crate::foldcarry::take_flag(&rest);
    let (rest, recipe, recipe_err) = take_recipe(&rest);
    if let Some(why) = recipe_err {
        return CliAnswer::refuse(2, format!("fleet seat fold: {why}; {}", usage()));
    }
    if let Some(name) = recipe.as_deref() {
        if let Err(why) = crate::fold::recipe_of(Some(&json!({"recipe": name}))) {
            return CliAnswer::refuse(2, format!("fleet seat fold: {why}; {}", usage()));
        }
    }
    let Scan::Words(words, flags) = parse(&rest, &["--dry-run", "--json", "--switch"]) else {
        // A flag this verb does not take (an unbuilt mode, a typo) is named back, so the caller sees the accepted form.
        return CliAnswer::refuse(2, format!("fleet seat fold: that flag is not taken; {}", usage()));
    };
    if (!keep.is_empty() || recipe.is_some()) && (from.is_some() || words.first().map(String::as_str) == Some("status")) {
        return CliAnswer::refuse(2, format!("fleet seat fold: a keep flag or --recipe shapes a fold, and neither --from-session nor status makes one; {}", usage()));
    }
    if !keep.is_empty() && recipe.is_some() {
        return CliAnswer::refuse(2, format!("fleet seat fold: --keep-* flags tune the legacy fold's windows; --recipe fresh keeps its own rule; {}", usage()));
    }
    let as_json = flags.contains("--json");
    if words.first().map(String::as_str) == Some("status") {
        return match words.get(1).filter(|_| words.len() == 2) {
            Some(key) => {
                let job = crate::foldjob::Jobs::at(&duty.global_dir).status(key, as_json);
                match crate::foldswitch::status_lines(&duty.global_dir, key).filter(|_| !as_json) {
                    Some(lines) if job.rc != 0 => CliAnswer::out(0, lines),
                    Some(lines) => CliAnswer { lines: job.lines.into_iter().chain(lines).collect(), ..job },
                    None => job,
                }
            }
            None => CliAnswer::refuse(2, usage()),
        };
    }
    let Some(seat) = words.first().filter(|_| words.len() == 1) else { return CliAnswer::refuse(2, usage()); };
    let dry = flags.contains("--dry-run");
    let switch = flags.contains("--switch");
    if !dry || switch {
        if let Err(denied) = require_manage(duty, call, "fold", Some(seat)) {
            return denied;
        }
    }
    if let Some(named) = from {
        if switch {
            return CliAnswer::refuse(2, format!("fleet seat fold: --from-session carries into the conversation it runs now, which --switch would leave; {}", usage()));
        }
        return seat_carry(duty, seat, named, dry, as_json);
    }
    if switch {
        if let Some(held) = crate::foldswitch::read(&duty.global_dir, seat).filter(|d| crate::foldswitch::active(Some(d))) {
            let word = |k: &str| held.get(k).and_then(Value::as_str).unwrap_or("None").to_owned();
            return CliAnswer::refuse(1, format!(
                "fleet seat fold --switch: refused - the keeper of {seat} is still running (session {}, since {}); \
                 `fleet seat fold status {seat}`. A seat has one keeper at a time.", word("keeper_session"), word("started")));
        }
    }
    let Some(record) = duty.register().get_map(seat).ok().flatten() else {
        return CliAnswer::refuse(1, format!("fleet seat fold: no seat record for {seat}"));
    };
    let Some(home) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
        return CliAnswer::refuse(1, format!("fleet seat fold: {seat} names no config home, so its session cannot be found"));
    };
    let Some(session) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        // A record a relaunch or a switch moved onto a fresh conversation keeps the one it replaced (crate::record).
        let carry = match record.get("session_prev").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(prev) => format!("; its earlier conversation {prev} carries into the one it runs now: `fleet seat fold {seat} --from-session`"),
            None => format!("; an earlier conversation carries into the one it runs now: `fleet seat fold {seat} --from-session <id>`"),
        };
        return CliAnswer::refuse(1, format!("fleet seat fold: {seat} names no session{carry}"));
    };
    let settings = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    // cv places the fold. Without it the seat keeps its session, asked before its transcript is touched or anything typed:
    // never a fresh session in the fold's place.
    let cv_exe = match (!dry).then(|| seat_cv(&settings, "fleet seat fold")).transpose() {
        Ok(found) => found.unwrap_or_default(),
        Err(refusal) => return refusal,
    };
    let placement = if dry {
        None
    } else {
        // A fold reads its source by its plain name; one a cold-file cleaner packed is put back first.
        if let Err(why) = fleetd_infra::transcript::restore(home, session) {
            return CliAnswer::refuse(1, format!("fleet seat fold: the packed transcript of session {session} could not be put back ({why}); nothing was placed"));
        }
        match placement_target(&record, home, session) {
            Ok(bound) => Some(bound),
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat fold: {why}; nothing was placed")),
        }
    };
    let path = match &placement {
        Some((target, _)) => PathBuf::from(&target.source),
        None => match crate::facts::newest_transcript(home, session) {
            Some(path) if fleetd_infra::transcript::is_packed(&path) => {
                return CliAnswer::refuse(1, format!("fleet seat fold: session {session}'s transcript is packed ({}); a fold puts the plain file back first, and a dry run writes nothing", path.display()));
            }
            Some(path) => path,
            None => return CliAnswer::refuse(1, format!("fleet seat fold: no transcript for session {session} under {home}")),
        },
    };
    let limits = match crate::foldjob::Limits::read(&settings) {
        Ok(limits) => limits,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: {err}; nothing ran")),
    };
    // THE FRONT'S GUARD: a source whose fold would need more than the child may hold is refused here, by name, before
    // any process starts.
    let source_bytes = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta.len(),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: {}: {err}", path.display())),
    };
    // An over-bound source folds from its tail window (`compaction.fold_source_tail_bytes`) when that window's fold fits
    // the bound; with no window or one that does not fit, the source is refused by name before anything runs.
    let read_window = match limits.window(source_bytes) {
        Ok(window) => window,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat fold: refused - {why}; nothing ran")),
    };
    let settings_map = match read_settings_map(&duty.global_dir) {
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: {err}")),
        Ok(map) => map,
    };
    let carried = match crate::seed::seed_for_home(&duty.global_dir, &duty.faces_state_dir(), seat, &|s| standing_card(duty.grants_card.as_ref(), &duty.global_dir, &settings_map, s)) {
        Ok(carried) => carried,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: the seed: {err}")),
    };
    let rows_block = duty
        .open_rows
        .get()
        .and_then(|f| f(seat).ok())
        .map(|rows| crate::openrows::p0_p1_block_within(&rows, seat, crate::openrows::DEFAULT_CARRY_MAX_BYTES))
        .unwrap_or_default();
    // What the seat measured as its best rides every fold (crate::best), as it rides every compaction.
    let best = crate::best::carried(&duty.global_dir, &duty.state_root, seat, settings_map.get(crate::best::SETTING));
    // What the seat settled with the owner rides every fold (crate::settled), as it rides every compaction.
    let settled = crate::settled::carried(&duty.global_dir, &duty.state_root, seat, settings_map.get(crate::settled::SETTING));
    // So does its keeper's REALM TURNINGS page, named in its record (crate::turnings): a fold starts from it.
    let user_home = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let turnings = crate::turnings::carried_from(&record, settings_map.get(crate::fold::JOURNAL_DIRS_SETTING), &user_home);
    let rows_block = [best, settled, turnings, rows_block].into_iter().filter(|b| !b.is_empty()).collect::<Vec<_>>().join("\n\n");
    let carried = match (carried, rows_block.is_empty()) {
        (Some(seed), false) => Some(format!("{seed}\n\n{rows_block}")),
        (None, false) => Some(rows_block),
        (seed, true) => seed,
    };
    let bound = match crate::host::Settings::get(&settings, crate::fold::BOUND_SETTING) {
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: {err}")),
        Ok(v) => match v.as_i64() {
            Some(n) => n,
            None => return CliAnswer::refuse(1, format!("fleet seat fold: {} is not a whole number: {v}", crate::fold::BOUND_SETTING)),
        },
    };
    let seat_role = record.get("role").and_then(Value::as_str);
    let seat_project = record.get("project").and_then(Value::as_str).or_else(|| record.get("room").and_then(Value::as_str));
    let setting_lookup = |key: &str| settings_map.get(key).cloned();
    let lean_options = crate::fold::lean_selection_options(&setting_lookup, seat_role, seat_project);
    let lookback_turns = lean_options.get("lookback_turns").and_then(Value::as_i64).unwrap_or(crate::fold::DEFAULT_LOOKBACK_TURNS);
    let expert_pack_max_bytes = crate::fold::expert_pack_max_bytes(&setting_lookup);

    let keep_recent_s = match crate::host::Settings::get(&settings, crate::fold::KEEP_RECENT_SETTING) {
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: {err}")),
        Ok(v) => match v.as_i64() {
            Some(n) => n,
            None => return CliAnswer::refuse(1, format!("fleet seat fold: {} is not a whole number: {v}", crate::fold::KEEP_RECENT_SETTING)),
        },
    };
    let whole = |key: &str| -> Result<i64, String> {
        match crate::host::Settings::get(&settings, key) {
            Err(err) => Err(format!("fleet seat fold: {err}")),
            Ok(v) => v.as_i64().ok_or_else(|| format!("fleet seat fold: {key} is not a whole number: {v}")),
        }
    };
    let (keep_recent_tokens, collapse_after_s) = match (whole(crate::fold::KEEP_RECENT_TOKENS_SETTING), whole(crate::fold::COLLAPSE_AFTER_SETTING)) {
        (Ok(t), Ok(c)) => (t, c),
        (Err(why), _) | (_, Err(why)) => return CliAnswer::refuse(1, why),
    };
    let (keep_recent_s, keep_recent_tokens, collapse_after_s) =
        keep.iter().fold((keep_recent_s, keep_recent_tokens, collapse_after_s), |(s, t, c), (flag, n)| {
            let n = *n;
            // Each flag's own name, from the one place that names it beside the setting it overrides: a knob is the
            // knob its flag names, never a knob chosen by the order the flags happen to sit in.
            let named = |i: usize| flag.as_str() == crate::foldcarry::KEEP_FLAGS[i].flag;
            if named(0) { (n, t, c) } else if named(1) { (s, n, c) } else if named(2) { (s, t, n) } else { (s, t, c) }
        });
    let beacon_patterns = match crate::host::Settings::words(&settings, crate::fold::BEACON_PATTERNS_SETTING) {
        Ok(words) => words,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: {err}")),
    };
    let journal_dir = match crate::host::Settings::words(&settings, crate::fold::JOURNAL_DIRS_SETTING) {
        Ok(dirs) => dirs.into_iter().next().map_or_else(String::new, |d| {
            crate::home::expand_tilde(&d, std::path::Path::new(&std::env::var("HOME").unwrap_or_default())).to_string_lossy().into_owned()
        }),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold: {err}")),
    };
    // The notice's own values come from the fold that runs (foldprocess overwrites what it is handed), so the job fields
    // here are the parts a fold cannot know: the fold's id and its clock.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let made_at = iso_utc(now as f64);
    let new_id = crate::fold::uuid4();
    let inputs = crate::foldnotice::Inputs {
        src: String::new(), cut: String::new(), new_id: new_id.clone(), made_at: made_at.clone(),
        stats: Default::default(), walk: Value::Null, est: 0, real: 0, src_chars: 0, fold_chars: 0,
        fold_signature_chars: 0, per_char: 0.0, per_signature_char: 0.0, requests: 0, dropped_payloads: 0,
        lean: None, expert: None, carried: None, reports: Vec::new(), beacon_wakes: 0, carried_crons: Vec::new(),
        source_window: None, fresh: false,
    };
    // The child's job (foldchild::answer_for reads exactly these; a placing job also crate::foldplace::Place::of's).
    let mut job = json!({"source": path.to_string_lossy(), "new_id": new_id, "made_at": made_at, "inputs": inputs,
                         "knobs": {
                             "bound": bound,
                             "lookback_turns": lookback_turns,
                             "keep_recent_s": keep_recent_s,
                             "keep_recent_tokens": keep_recent_tokens,
                             "collapse_after_s": collapse_after_s,
                             "beacon_patterns": beacon_patterns,
                             "journal_dir": journal_dir,
                             "lean_options": lean_options,
                             "expert_pack_max_bytes": expert_pack_max_bytes,
                             "recipe": recipe,
                         }, "carried": carried});
    let owner_record = fleetd_infra::ownerwords::record_path(
        &duty.global_dir,
        settings_map.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str),
        None,
    );
    job["withdrawn"] = json!({"global": duty.global_dir.to_string_lossy(), "owner_record": owner_record.to_string_lossy()});
    let work_dir = duty.faces_state_dir().join("folds").join(placement.as_ref().map_or(session, |(target, _)| target.session.as_str()))
        .join(format!("{}-{}", iso_utc(now as f64).replace(['-', ':'], ""), new_id.replace('-', "")));
    job["work_dir"] = json!(work_dir.to_string_lossy());
    if let crate::foldjob::ReadWindow::Tail(bytes) = read_window {
        job["knobs"]["source_tail_bytes"] = json!(bytes);
    }
    if let Some((target, stamp)) = &placement {
        job["place"] = json!(true);
        job["place_dir"] = json!(target.project);
        const FOLD_HANDOFF_MAX_BYTES: u64 = 8_388_608;
        job["source_stamp"] = json!([stamp.dev, stamp.ino, stamp.size]);
        job["handoff_cap"] = json!(FOLD_HANDOFF_MAX_BYTES);
        job["knobs"]["cv_exe"] = json!(cv_exe);
    }
    let (runner, seat_owned, job_limits, global) = (duty.fold_runner(), seat.clone(), limits.clone(), duty.global_dir.clone());
    let (source, old, work) = (path.clone(), session.to_owned(), work_dir.clone());
    let censuses = duty.background_census.clone();
    // The live switch moves the seat from its fold job, as the caller who was admitted here. A Claude seat moves by
    // `/resume` in its own pane (owner: "a live fold using /resume"); a family that folds through a cv port has no
    // `/resume`, and its placement is refused above (placement_target), so it never reaches the move.
    let resumes = crate::foldresume::fold_port(&record).is_none();
    let mover = (switch && !dry).then(|| (duty.sibling(), call.caller_text("name").unwrap_or("caller").to_owned()));
    let work = Box::new(move || {
        let running = switch.then(|| crate::foldswitch::running_background_of(&source, censuses.as_ref()));
        let isolated = if switch && resumes {
            match crate::foldswitch::live_isolated_of(&source, censuses.as_ref()) {
                Ok(list) => list,
                Err(err) => return CliAnswer::refuse(1, format!("fleet seat fold --switch: {err}; nothing was made")),
            }
        } else {
            Vec::new()
        };
        if switch && !dry && !isolated.is_empty() {
            return switch_deferred(&seat_owned, &old, &isolated, as_json);
        }
        let answer = runner(&job, &job_limits);
        match (&placement, running, &mover) {
            (Some((target, stamp)), Some(running), Some((duty, by))) => match fold_placed(&global, &seat_owned, target, stamp, &work, &answer, false) {
                placed if placed.rc != 0 => placed,
                placed => switch_resume(duty, by, &seat_owned, &old, &new_id, &running, placed, as_json),
            },
            (_, Some(running), _) => switch_plan(&seat_owned, &old, &new_id, &running, resumes, &isolated, &answer, as_json),
            (None, None, _) => fold_report(&seat_owned, &new_id, &made_at, carried.as_deref(), &answer, as_json),
            (Some((target, stamp)), None, _) => fold_placed(&global, &seat_owned, target, stamp, &work, &answer, as_json),
        }
    });
    let kind = if switch { "switch" } else if dry { "dry" } else { "fold" };
    fold_job(duty, seat, kind, &limits, work, as_json)
}

/// The cv a fold, a carry or a recover starts, or the refusal: none here, or a set path that does not run.
fn seat_cv(settings: &DutyHostSettings<'_>, verb: &str) -> Result<String, CliAnswer> {
    let set = crate::host::Settings::text(settings, "sessions.cv_exe").unwrap_or_default();
    match crate::sessions::cv_here(&set) {
        Ok(Ok(program)) => Ok(program),
        Ok(Err(why)) => Err(CliAnswer::refuse(1, format!("{verb}: {why}; nothing ran"))),
        Err(_) => Err(CliAnswer::refuse(1, format!("{verb}: {}, the seat stays on its session", crate::sessions::NO_CV_HERE))),
    }
}

/// Start one fold job for `seat` and answer as the fold verb does: its report when it ends inside
/// `compaction.fold_receipt_wait_s`, else the receipt `fleet seat fold status` reads; a seat with a job running, or jobs
/// holding the fold memory, is refused with nothing started.
fn fold_job(duty: &SeatsDuty, seat: &str, kind: &str, limits: &crate::foldjob::Limits, work: Box<dyn FnOnce() -> CliAnswer + Send>, as_json: bool) -> CliAnswer {
    let jobs = crate::foldjob::Jobs::at(&duty.global_dir);
    match jobs.start(seat, kind, None, limits, work) {
        Err(crate::foldjob::NotStarted::Busy(doc)) => {
            let mut lines = crate::foldjob::receipt_lines(&doc, "fleet seat fold");
            lines.insert(0, format!("fleet seat fold: refused - {seat} already has a fold job running; nothing new started"));
            CliAnswer { lines: Vec::new(), notes: lines, rc: 1 }
        }
        Err(crate::foldjob::NotStarted::MemoryHeld(running)) => {
            let mut notes = vec![format!(
                "fleet seat fold: refused - the fold jobs running now hold {} (what every fold child may hold together); nothing new started",
                crate::foldjob::MEMORY_KEY
            )];
            for doc in &running {
                notes.extend(crate::foldjob::receipt_lines(doc, "fleet seat fold"));
            }
            CliAnswer { lines: Vec::new(), notes, rc: 1 }
        }
        Err(crate::foldjob::NotStarted::Unwritten(why)) => CliAnswer::refuse(1, format!("fleet seat fold: the job did not start: {why}; nothing ran")),
        Ok(started) => match started.wait(limits.receipt_wait) {
            Some(answer) => answer,
            None if as_json => CliAnswer::out(0, vec![json!({
                "job": started.doc.get("id"), "state": "running", "seat": seat, "kind": kind,
                "started_at": started.doc.get("started_at"),
                "status": format!("fleet seat fold status {}", started.doc.get("id").and_then(Value::as_str).unwrap_or_default()),
            }).to_string()]),
            None => CliAnswer::out(0, crate::foldjob::receipt_lines(&started.doc, "fleet seat fold")),
        },
    }
}

/// `fleet seat fold <seat> --from-session [<id>]` (crate::foldcarry): an earlier conversation of the seat, the one named or
/// its record's `session_prev`, read through `cv distill` in a fold job and cut to a carry file, and the one line that names
/// it typed into the seat's pane (a dry run says the line and types nothing). The earlier conversation is never resumed.
/// Take `--recipe <name>` and `--recipe=<name>` out of the fold verb's words: `(rest, recipe, error)`.
/// `parse` knows flags, not values, so the pair is lifted first, the way `take_flag` lifts `--from-session`.
fn take_recipe(rest: &[String]) -> (Vec<String>, Option<String>, Option<String>) {
    let (mut words, mut recipe, mut i) = (Vec::new(), None, 0);
    while i < rest.len() {
        let word = rest[i].as_str();
        if let Some(name) = word.strip_prefix("--recipe=") {
            if name.is_empty() {
                return (words, recipe, Some("--recipe= needs a recipe name".to_owned()));
            }
            recipe = Some(name.to_owned());
        } else if word == "--recipe" {
            match rest.get(i + 1).filter(|next| !next.starts_with("--")) {
                Some(name) => {
                    recipe = Some(name.clone());
                    i += 1;
                }
                None => return (words, recipe, Some("--recipe needs a recipe name".to_owned())),
            }
        } else {
            words.push(rest[i].clone());
        }
        i += 1;
    }
    (words, recipe, None)
}

fn seat_carry(duty: &SeatsDuty, seat: &str, named: Option<String>, dry: bool, as_json: bool) -> CliAnswer {
    let verb = "fleet seat fold --from-session";
    let Some(record) = duty.register().get_map(seat).ok().flatten() else {
        return CliAnswer::refuse(1, format!("{verb}: no seat record for {seat}"));
    };
    let source = match crate::foldcarry::source(&record, named.as_deref()) {
        Ok(source) => source,
        Err(why) => return CliAnswer::refuse(1, format!("{verb}: {seat}: {why}; nothing ran")),
    };
    let settings = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let limits = match crate::foldjob::Limits::read(&settings) {
        Ok(limits) => limits,
        Err(err) => return CliAnswer::refuse(1, format!("{verb}: {err}; nothing ran")),
    };
    let cv_exe = match seat_cv(&settings, verb) {
        Ok(program) => program,
        Err(refusal) => return refusal,
    };
    let located = crate::foldcarry::locate(&record, &source, &crate::foldcarry::homes(&record));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let work_dir = duty.faces_state_dir().join("folds").join(&source)
        .join(format!("{}-carry-{}", iso_utc(now as f64).replace(['-', ':'], ""), crate::fold::uuid4().replace('-', "")));
    let (owner, seat_owned, timeout) = (duty.sibling(), seat.to_owned(), limits.timeout);
    let work = Box::new(move || {
        let made = match crate::foldcarry::make(&cv_exe, &located, &source, &work_dir, timeout) {
            Ok(made) => made,
            Err(why) => return CliAnswer::refuse(1, format!("{verb}: {seat_owned}: {why}; nothing was typed")),
        };
        let line = crate::foldcarry::line(&source, &made);
        let typed = if dry { None } else { Some(seat_type_line(&owner, &seat_owned, &line)) };
        let (rc, said) = match &typed {
            None => (0, "dry run: nothing typed".to_owned()),
            Some(TypeAs::Sent(said)) => (0, format!("typed: {said}")),
            Some(TypeAs::Held(why) | TypeAs::Refused(why)) => (1, format!("NOT typed: {why}; the carry stands, type the line by hand: fleet seat type {seat_owned} --text \"<line>\"")),
            Some(TypeAs::Usage) => (1, "NOT typed: the line is empty".to_owned()),
        };
        if as_json {
            let doc = json!({"seat": seat_owned, "from_session": source, "read": made.read, "carry": made.carry, "carry_bytes": made.carry_bytes,
                             "pack": made.pack, "pack_bytes": made.pack_bytes, "line": line, "typed": matches!(typed, Some(TypeAs::Sent(_))), "said": said});
            return CliAnswer { lines: vec![doc.to_string()], notes: Vec::new(), rc };
        }
        let lines = vec![
            format!("{verb}: {seat_owned}: carried {source} ({}) into {} ({} bytes of a {}-byte pack, {})", made.read, made.carry.display(), made.carry_bytes, made.pack_bytes, made.pack.display()),
            format!("  line: {line}"),
            format!("  {said}"),
        ];
        CliAnswer { lines, notes: Vec::new(), rc }
    });
    fold_job(duty, seat, if dry { "carry-dry" } else { "carry" }, &limits, work, as_json)
}

#[allow(clippy::too_many_arguments)]
fn switch_plan(seat: &str, old: &str, new: &str, running: &Result<Option<Vec<crate::foldswitch::Running>>, String>, resumes: bool, isolated: &[crate::foldswitch::LiveIsolated], answer: &Value, as_json: bool) -> CliAnswer {
    if let Some(why) = answer.get("why").and_then(Value::as_str) {
        let (why, next) = child_why(seat, why, answer);
        return CliAnswer::refuse(1, format!("fleet seat fold --switch: the fold: {why}; nothing was made{next}"));
    }
    let plan = crate::foldswitch::plan(seat, old, new, running, resumes, isolated, answer.get("report"));
    if as_json {
        return CliAnswer::out(0, vec![plan.to_string()]);
    }
    CliAnswer::out(0, crate::foldswitch::plan_lines(&plan))
}

fn switch_deferred(seat: &str, old: &str, isolated: &[crate::foldswitch::LiveIsolated], as_json: bool) -> CliAnswer {
    let why = crate::foldswitch::defer_reason(isolated);
    if as_json {
        let doc = json!({
            "seat": seat,
            "mode": "defer",
            "deferred": true,
            "old_session": old,
            "isolated": isolated,
            "why": why,
        });
        return CliAnswer { lines: vec![doc.to_string()], notes: Vec::new(), rc: 1 };
    }
    let mut notes = vec![format!(
        "fleet seat fold {seat} --switch: deferred - {why}. Nothing was placed, typed, or rewritten; session {old} stays active:"
    )];
    for item in isolated {
        notes.push(format!("  isolated agent {} {} ({}) -> {}", item.agent_id, item.what, item.id, item.worktree_path));
    }
    CliAnswer { lines: Vec::new(), notes, rc: 1 }
}

/// The fold is given the seat's name on disk first ([`title_fold`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn switch_resume(duty: &SeatsDuty, by: &str, seat: &str, old: &str, new: &str, running: &Result<Option<Vec<crate::foldswitch::Running>>, String>, placed: CliAnswer, as_json: bool) -> CliAnswer {
    let say = format!("fleet seat fold {seat} --switch");
    let host_name = duty.register().get_map(seat).ok().flatten().and_then(|r| r.get("pane_host").and_then(Value::as_str).map(str::to_owned));
    let untitled = title_fold(duty, seat, new).err();
    // Whether `/resume <new>` went into the pane: once it has, the seat moves at its turn end whatever follows, so the
    // switch record is owed even when the first turn after it could not be typed.
    let mut resumed = false;
    let typed = resolve_host(duty, host_name.as_deref(), "fold --switch").map_err(TypeAs::Refused).and_then(|host| {
        let origin = std::time::Instant::now();
        let mut sleep = |s: f64| if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)) };
        let mut now = || origin.elapsed().as_secs_f64();
        let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
        let first = format!(
            "[fleet switch] You were moved onto {new}, the folded copy of your session {old} (the [fleet fold] notice at the end of \
             your context says what was folded). Your process was not restarted, so your background agents and shells still \
             run and report here. Re-arm your waiter, then continue."
        );
        for (i, line) in [format!("/resume {new}"), first].into_iter().enumerate() {
            match type_line(duty, host.as_ref(), seat, &line, false, None, TYPE_BUDGET_S, &mut clock) {
                TypeAs::Sent(_) => resumed |= i == 0,
                other => return Err(other),
            }
        }
        Ok(())
    });
    let mut first_owed: Option<String> = None;
    if let Err(not) = typed {
        let why = match not { TypeAs::Held(w) | TypeAs::Refused(w) => w, TypeAs::Sent(_) | TypeAs::Usage => "nothing to type".to_owned() };
        if resumed {
            first_owed = Some(why);
        } else {
        let mut notes = vec![format!("{say}: the fold {new} is placed, but its resume was not typed: {why}. Nothing else changed; \
                                     `/resume {new}` in {seat}'s pane, or `{say}` again, moves it.")];
        notes.extend(placed.lines);
        return CliAnswer { lines: Vec::new(), notes, rc: 1 };
        }
    }
    let mut notes: Vec<String> = untitled.map(|why| format!("  the fold was not given the seat's name ({why}); its prompt box shows its first message until the seat's next start")).into_iter().collect();
    if let Some(why) = &first_owed {
        // Never "nothing else changed" here: the resume is typed, so a second `/resume` would move it twice.
        notes.push(format!("  `/resume {new}` was typed into {seat}'s pane, but the first turn after it was not ({why}); the seat \
             moves at its turn end, so do not resume again: tell it to re-arm its waiter and continue"));
    }
    let at = iso_utc(UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0));
    let doc = json!({"outcome": "in-place", "keeper_session": null, "lead_session": new, "started": at, "ended": at, "by": by,
                     "why": "switch: fold instead of compact", "resumed_by": "typed /resume"});
    let written = crate::foldswitch::fenced(&duty.global_dir, seat)
        .and_then(|_held| crate::foldswitch::write(&duty.global_dir, seat, doc.as_object().cloned().unwrap_or_default()));
    if let Err(err) = written {
        notes.push(format!("  the switch record was not written: {err}"));
    }
    let kept = match running { Ok(Some(work)) => format!("its {} background call(s) keep running", work.len()), _ => "whatever it runs keeps running".to_owned() };
    notes.push(format!("  check: `fleet seat where {seat}` names session {new} once the turn ends"));
    notes.push(format!("  way back: fleet seat fold undo {seat}"));
    if as_json {
        let plan = json!({"seat": seat, "mode": "resume", "old_session": old, "new_session": new, "typed": [format!("/resume {new}"), "first turn"], "notes": notes});
        return CliAnswer { lines: vec![plan.to_string()], notes: Vec::new(), rc: 0 };
    }
    let mut lines = vec![format!("{say}: `/resume {new}` and the first turn were typed into {seat}'s own pane; they run at its turn end. \
                                  The process is not restarted, so {kept} (in place).")];
    lines.extend(placed.lines);
    CliAnswer { lines, notes, rc: if first_owed.is_some() { 1 } else { 0 } }
}

/// Give the placed fold `new` the seat's name: the two rows Claude Code writes for `/rename`, at the end of a transcript no
/// process has opened yet. A `/rename` typed after the `/resume` cannot do it: mid-turn the resume waits and the rename runs
/// at once, on the conversation being left (measured on 2.1.348).
// writes: <the agent's claude home>/projects/*.jsonl; asked fleet seat fold
fn title_fold(duty: &SeatsDuty, seat: &str, new: &str) -> Result<(), String> {
    use std::io::Write as _;
    let record = duty.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?.ok_or("no seat record")?;
    let Some(title) = start::session_title(&duty.global_dir, seat, &record)? else { return Ok(()) };
    let home = record.get("config_home").and_then(Value::as_str).ok_or("its record names no config home")?;
    let home = std::fs::canonicalize(home).map_err(|e| format!("the seat's config home {home}: {e}"))?.to_string_lossy().into_owned();
    let (_, path) = crate::foldresume::session_transcript(&home, new, None, true).map_err(|e| crate::foldresume::words(&e))?;
    let rows = format!("{}\n{}\n", json!({"type": "custom-title", "customTitle": title, "sessionId": new}), json!({"type": "agent-name", "agentName": title, "sessionId": new}));
    fleetd_infra::fs::open_no_follow(Path::new(&path), std::fs::OpenOptions::new().append(true), true)
        .and_then(|mut file| file.write_all(rows.as_bytes())).map_err(|e| format!("{path}: {e}"))
}

fn placement_target(record: &Map<String, Value>, home: &str, session: &str) -> Result<(crate::foldresume::Target, crate::foldresume::Stamp), String> {
    use crate::foldresume::{self as fr, words};
    if let Some(port) = fr::fold_port(record) {
        return Err(format!("placing a {} fold (a family folded through a cv port) is not ported to this tree", port.cv.unwrap_or_default()));
    }
    let home = std::fs::canonicalize(home).map_err(|e| format!("the seat's config home {home}: {e}"))?.to_string_lossy().into_owned();
    let (project, source) = fr::session_transcript(&home, session, None, true).map_err(|e| words(&e))?;
    let stamp = fr::transcript_stamp(&source, None).map_err(|e| words(&e))?;
    let target = fr::Target { home, project, session: session.to_owned(), source, ..fr::Target::default() };
    Ok((target, stamp))
}

fn fold_placed(global: &Path, seat: &str, target: &crate::foldresume::Target, stamp: &crate::foldresume::Stamp, work: &Path, answer: &Value, as_json: bool) -> CliAnswer {
    let kept = if work.is_dir() { format!(" (work files: {})", work.display()) } else { String::new() };
    if let Some(why) = answer.get("why").and_then(Value::as_str) {
        let (why, next) = child_why(seat, why, answer);
        return CliAnswer::refuse(1, format!("fleet seat fold: {why}; no fold was certified or sent{kept}{next}"));
    }
    let Some(report) = answer.get("report").filter(|r| r.is_object()) else {
        return CliAnswer::refuse(1, format!("fleet seat fold: the fold's child answered no report: {answer}; no fold was certified or sent{kept}"));
    };
    if let Err(why) = crate::foldplace::certify(global, seat, target, stamp, report) {
        return CliAnswer::refuse(1, format!("fleet seat fold: {why}; the fold was not certified for recovery"));
    }
    if as_json {
        return CliAnswer::out(0, vec![report.to_string()]);
    }
    let (n, s, v) = (|k: &str| report.get(k).and_then(Value::as_i64).unwrap_or(0), |k: &str| report.get(k).and_then(Value::as_str).unwrap_or_default().to_owned(), &report["verbatim"]);
    let vn = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    let h = &report["history"];
    let window = crate::foldnotice::window_from_report(report).map(|w| format!("  {}", crate::foldnotice::window_line(&w)));
    let withdrawn = report.pointer("/withdrawn/count").and_then(Value::as_i64).unwrap_or(0);
    let withdrawn_line = (withdrawn > 0).then(|| {
        format!("  withdrawn: {withdrawn} statement(s) the withdrawal ledger names stand as [WITHDRAWN] tombstones; the source keeps the originals")
    });
    let audit_out = audit_lines(report.get("audit"));
    CliAnswer::out(0, [
        format!("fleet seat fold: PLACED from {}", s("source")),
        format!("  new session: {}", s("new_session")),
        format!("  read: {} lines, {} bytes", n("read_lines"), n("read_bytes")),
        format!("  size the harness will read: {} (estimate {}; threshold {}; bound {})", n("harness_size"), n("estimate"), n("threshold"), n("bound")),
        format!("  the source's last request read {}", n("source_real")),
        format!("  verbatim: {} human, {} mid-turn, {} assistant text, {} summaries and notices; violations {}", vn("human"), vn("midturn"), vn("assistant_text"), vn("notes"), n("violation_count")),
        format!("  history: {} records, {} compaction boundaries crossed", h.get("records").and_then(Value::as_i64).unwrap_or(0), h.get("boundaries_crossed").and_then(Value::as_i64).unwrap_or(0)),
        format!("  placed: {}", s("placed")),
        format!("  switch: fleet seat relaunch <seat> --session {} --why \"fold\"", s("new_session")),
        format!("  rollback: {}", s("rollback")),
    ].into_iter().chain(window).chain(withdrawn_line).chain(audit_out).collect())
}

/// The `audit.unverified` lines a fold report carries (crate::foldaudit), as display lines:
/// a count head then each `UNVERIFIED: <claim>` indented. Empty when the audit found none.
fn audit_lines(audit: Option<&Value>) -> Vec<String> {
    let unverified: Vec<&str> = audit
        .and_then(|a| a.get("unverified"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if unverified.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!(
        "  audit: {} said-vs-done claim(s) in the source's last turn went unverified (an observation, not a block):",
        unverified.len()
    )];
    out.extend(unverified.iter().take(8).map(|l| format!("    {l}")));
    if unverified.len() > 8 {
        out.push(format!("    … and {} more (the report's audit.unverified names them all)", unverified.len() - 8));
    }
    out
}

/// The child's refusal in the caller's words, and what follows the sentence saying nothing came of it.
fn child_why(seat: &str, why: &str, answer: &Value) -> (String, String) {
    let Some(over) = answer.get("over_bound") else { return (why.to_owned(), String::new()) };
    let n = |k: &str| over.get(k).and_then(Value::as_i64).unwrap_or(0);
    let parts: Vec<String> = over["fill"].as_array().into_iter().flatten()
        .map(|p| format!("{} {} tokens ({} records)", p[0].as_str().unwrap_or("?"), p[1], p[2]))
        .collect();
    let (size, bound) = (n("harness_size"), n("bound"));
    (
        format!(
            "REFUSED - over its bound: the folded conversation would still read as {size} tokens, {} over the bound of {bound}. \
             The words kept whole are {} of them. Largest parts: {}",
            size - bound, n("protected_tokens"), parts.join(", ")
        ),
        format!(". Next: fleet seat relaunch {seat} --fresh --now \"WHY\" (the old conversation stays saved)"),
    )
}

/// The dry run's answer from the child's: its report (`{report: {records, written}}`), or its refusal ([`child_why`]).
fn fold_report(seat: &str, new_id: &str, made_at: &str, carried: Option<&str>, answer: &Value, as_json: bool) -> CliAnswer {
    if let Some(why) = answer.get("why").and_then(Value::as_str) {
        let (why, next) = child_why(seat, why, answer);
        let made = if next.is_empty() { "" } else { "; nothing was made" };
        return CliAnswer::refuse(1, format!("fleet seat fold: {why}{made}{next}"));
    }
    let Some(written) = answer.pointer("/report/written").and_then(Value::as_array) else {
        return CliAnswer::refuse(1, format!("fleet seat fold: the fold's child answered no report: {answer}"));
    };
    let notice = written.last().and_then(|r| r["message"]["content"].as_str()).unwrap_or_default();
    let out = answer.pointer("/report/out").and_then(Value::as_str);
    let window = answer.get("report").and_then(crate::foldnotice::window_from_report);
    let withdrawn = answer.pointer("/report/withdrawn/count").and_then(Value::as_i64).unwrap_or(0);
    if as_json {
        let mut doc = json!({
            "seat": seat, "new_session": new_id, "out": out, "made_at": made_at, "placed": false,
            "records": written.len(), "carried": carried, "notice": notice,
            "withdrawn": {"count": withdrawn, "ids": answer.pointer("/report/withdrawn/ids").cloned().unwrap_or(json!([]))},
            "audit": answer.pointer("/report/audit").cloned().unwrap_or(Value::Null),
        });
        if let Some(w) = &window {
            doc["source_tail_bytes"] = json!(w.tail_bytes);
            doc["source_bytes"] = json!(w.source_bytes);
        }
        return CliAnswer::out(0, vec![doc.to_string()]);
    }
    let mut lines = vec![
        format!("fleet seat fold {seat}: made and checked, placed nothing (--dry-run)"),
        format!("  new session: {new_id}, {made_at}"),
        format!("  {} records, the notice carries the seat's seed", written.len()),
    ];
    lines.extend(window.map(|w| format!("  {}", crate::foldnotice::window_line(&w))));
    if withdrawn > 0 {
        lines.push(format!("  withdrawn: {withdrawn} statement(s) the withdrawal ledger names stand as [WITHDRAWN] tombstones; the source keeps the originals"));
    }
    lines.extend(audit_lines(answer.pointer("/report/audit")));
    lines.extend(out.map(|out| format!("  fold file: {out}")));
    CliAnswer::out(0, lines)
}

const FOLD_UNDO_USAGE: &str = "usage: fleet seat fold undo <seat> [--json]";

pub(super) fn seat_fold_undo(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let settings = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    seat_fold_undo_on(duty, call, rest, &|name| crate::host::host_of(&settings, name))
}

pub type HostOf<'a> = &'a dyn Fn(&str) -> Result<Box<dyn crate::host::PaneHost>, crate::host::HostError>;

/// [`seat_fold_undo`] over the pane hosts `hosts` builds, as [`seat_type_on`] is `fleet seat type` over a given host.
pub fn seat_fold_undo_on(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], hosts: HostOf<'_>) -> CliAnswer {
    let Scan::Words(words, flags) = parse(rest, &["--json"]) else { return CliAnswer::refuse(2, FOLD_UNDO_USAGE.into()) };
    let Some(seat) = words.first().filter(|_| words.len() == 1) else { return CliAnswer::refuse(2, FOLD_UNDO_USAGE.into()) };
    if let Err(denied) = require_manage(duty, call, "fold", Some(seat)) {
        return denied;
    }
    match fold_undo(duty, call, seat, hosts) {
        Err(why) => CliAnswer::refuse(1, format!("fleet seat fold undo: {why}")),
        Ok((fold, back)) if flags.contains("--json") => CliAnswer::out(0, vec![
            json!({"source": fold, "previous": back, "resume": {"requested": true}}).to_string(),
        ]),
        Ok((fold, back)) => CliAnswer::out(0, vec![
            format!("fleet seat fold undo: resume requested for {back}; the harness has not confirmed the switch."),
            format!("The fold {fold} remains in the store, including any work since the switch."),
        ]),
    }
}

fn fold_undo(duty: &SeatsDuty, call: &Call<'_>, seat: &str, hosts: HostOf<'_>) -> Result<(String, String), String> {
    use crate::foldresume::{self as fr, words};
    use crate::host::Settings;
    let verbs = FoldVerbs::new(duty, hosts)?;
    if let Some(port) = duty.register().get_map(seat).ok().flatten().as_ref().and_then(fr::fold_port) {
        return Err(format!("undo is not wired for a {} fold; its way back is recorded under the fold's id", port.cv.unwrap_or_default()));
    }
    let target = fr::live_target(&verbs, seat, true, None).map_err(|e| words(&e))?;
    if call.session_id().is_some_and(|own| own == target.session) {
        return Err("run the undo from outside the target's active session".to_owned());
    }
    let racy = verbs.settings.number("fleetd.stat_racy_s").map_err(|e| format!("fleetd.stat_racy_s did not read ({e})"))?;
    let stamp = fr::transcript_stamp(&target.source, Some((racy * 1e9) as i64)).map_err(|e| words(&e))?;
    // The fold's original may have been packed while idle; put the plain file back before way_back checks it.
    if let Ok(tr) = fr::read_transition(&duty.global_dir, seat, &target.session) {
        let same_home = tr.row.get("config_home").and_then(Value::as_str) == Some(target.home.as_str());
        let same_project = tr.row.get("project").and_then(Value::as_str) == Some(target.project.as_str());
        if same_home && same_project {
            if let Some(prev) = tr.row.get("previous").and_then(Value::as_str).filter(|s| fleetd_infra::transcript::session_id(s)) {
                fleetd_infra::transcript::restore(&target.home, prev)
                    .map_err(|why| format!("the packed original transcript of session {prev} could not be put back ({why})"))?;
            }
        }
    }
    let back = fr::way_back(&duty.global_dir, seat, &target).map_err(|e| words(&e))?;
    let destination = fr::project_transcript(&target.project, &target.home, &back).map_err(|e| words(&e))?;
    let dest_stamp = fr::transcript_stamp(&destination, None).map_err(|e| words(&e))?;
    if fr::transcript_mode(&destination, &back).map_err(|e| words(&e))? == Some(true) {
        return Err(fr::CODE_MODE_RESUME_REFUSAL.to_owned());
    }
    let same_receipt = || match fr::way_back(&duty.global_dir, seat, &target) {
        Ok(now) if now == back => Ok(()),
        _ => Err("the way back changed".to_owned()),
    };
    let admit = || require_manage(duty, call, "fold", Some(seat)).err().map(|denied| denied.notes.join("; "));
    let options = fr::Request { undo: true, before_send: Some(&same_receipt), checked_destination: Some(dest_stamp), ..fr::Request::default() };
    fr::request(&verbs, seat, &target, stamp, &back, &admit, options).map_err(|e| words(&e))?;
    Ok((target.session, back))
}

/// The production [`crate::foldresume::Verbs`]: each read is the owning module's, over this duty's home; the live
/// process's resolved window is the autocompact gauge's own reader ([`crate::autocompact::process_window`]). A gauge's
/// verbs hold the one census its call walked (`held`), so a non-fresh census read does not walk /proc again per seat.
/// The reads this port does not carry answer `None`, named here: a ported family's adapter proof
/// (foldport.live_target_record), and the lead's held-seat notice (holdtell.tell: the refusal reaches the caller).
struct FoldVerbs<'a> {
    duty: &'a SeatsDuty,
    hosts: HostOf<'a>,
    settings: DutyHostSettings<'a>,
    holds: FoldHolds<'a>,
    chat_dir: PathBuf,
    held: Option<crate::census::Census>,
}

/// The pane host a gauge's verbs build: none, since a gauge types nothing.
fn no_pane_host(_: &str) -> Result<Box<dyn crate::host::PaneHost>, crate::host::HostError> {
    Err(crate::host::HostError::Unreadable("a gauge reads; it builds no pane host".to_owned()))
}

impl<'a> FoldVerbs<'a> {
    fn new(duty: &'a SeatsDuty, hosts: HostOf<'a>) -> Result<Self, String> {
        let Some(chat_dir) = duty.chat_dir.clone() else {
            return Err("this front serves no chat store, so the seat custody fence cannot be taken".to_owned());
        };
        let settings = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
        Ok(FoldVerbs { duty, hosts, settings, holds: FoldHolds(duty), chat_dir, held: None })
    }

    /// The read-only verbs `fleet seat autocompact` asks the window rule through: `census` is the walk its call took, and
    /// no pane host or custody fence is ever reached.
    fn gauge(duty: &'a SeatsDuty, census: crate::census::Census) -> Self {
        let settings = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
        let chat_dir = duty.chat_dir.clone().unwrap_or_default();
        FoldVerbs { duty, hosts: &no_pane_host, settings, holds: FoldHolds(duty), chat_dir, held: Some(census) }
    }
}

/// The hold gate's read for the fold's typer: the seat's own record's freeze and its rest, as `fleet seat type` reads them.
struct FoldHolds<'a>(&'a SeatsDuty);

impl crate::host::Holds for FoldHolds<'_> {
    fn hold_episode(&self, seat: &str) -> Result<(Option<String>, Option<String>), crate::host::HostError> {
        // The one hold read the typers share (freeze through pane_freeze_hold, desired-down, rest, an open wall park).
        let register = self.0.register();
        DutyHolds { duty: self.0, register: &register, now: None, asking: None }.hold_episode(seat)
    }
}

impl crate::foldresume::Verbs for FoldVerbs<'_> {
    fn settings(&self) -> &dyn crate::host::Settings { &self.settings }
    fn global_dir(&self) -> PathBuf { self.duty.global_dir.clone() }
    fn chat_dir(&self) -> PathBuf { self.chat_dir.clone() }
    fn record(&self, seat: &str) -> Result<Option<Map<String, Value>>, crate::Error> {
        self.duty.register().get_map(seat).map_err(|e| crate::Error::unreadable(e.to_string()))
    }
    fn census(&self, _seat: &str, _record: &Map<String, Value>, fresh: bool) -> Result<crate::census::Census, crate::Error> {
        match &self.held {
            Some(held) if !fresh => Ok(held.clone()),
            _ => Ok(self.duty.walk_census()),
        }
    }
    fn hook_turn(&self, session: &str, config_home: &str) -> Option<String> {
        let bound = |key: &str| crate::host::Settings::number(&self.settings, key).ok();
        let record = Map::from_iter([("config_home".to_owned(), json!(config_home))]);
        let tail = bound("seats.transcript_tail_bytes")? as u64;
        let working = crate::working::WORKING_WRITE_DEFAULT_S;
        let (word, _) = crate::gather::session_hook_turn(&self.duty.global_dir, session, self.now(), &record, bound("seats.idle_owing_s")?, bound("seats.hook_recent_s")?, bound("seats.turn_stall_s")?, tail, working);
        word.map(str::to_owned)
    }
    fn host(&self, name: &str) -> Result<Box<dyn crate::host::PaneHost + '_>, crate::host::HostError> { (self.hosts)(name) }
    fn holds(&self) -> Option<&dyn crate::host::Holds> { Some(&self.holds) }
    fn tell_held(&self, _seat: &str, _why: &str, _episode: &str) {}
    fn process_window(&self, row: &crate::census::Row, config_home: Option<&str>) -> Option<i64> {
        crate::autocompact::process_window(&self.duty.proc_root, row, config_home)
    }
    fn observed_context(&self, record: &Map<String, Value>, session: &str) -> Option<i64> {
        let home = record.get("config_home").and_then(Value::as_str).filter(|home| !home.is_empty())?;
        let path = crate::facts::newest_transcript(home, session)?;
        crate::foldresume::context_tokens(&path.to_string_lossy(), crate::foldresume::OBSERVED_TAIL)
    }
    fn port_target(&self, _seat: &str, _record: &Map<String, Value>, port: &crate::recipe::FoldPort, _recovery: bool, _destination: Option<&str>) -> Result<crate::foldresume::Target, crate::Error> {
        Err(crate::Error::refused(format!("a {} seat's live pane requires a family adapter, which fleet 0.1 does not carry", port.cv.unwrap_or_default())))
    }
    fn now(&self) -> f64 { record::now_epoch() }
    fn sleep(&self, seconds: f64) {
        if seconds > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(seconds)); }
    }
}

/// `fleet seat autocompact --dry-run …` ([`crate::autocompact`]): the read-only context gauge over the register's Claude
/// seats, or the one `--seat` names, through the fold's own window rule. Its words are checked before /proc is walked.
pub(super) fn seat_autocompact(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let ask = match crate::autocompact::ask(rest) {
        Ok(ask) => ask,
        Err(refusal) => return refusal,
    };
    let names = if ask.seat.is_some() {
        BTreeSet::new()
    } else {
        match duty.register().names() {
            Ok(names) => names,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat autocompact: the seat register did not read: {err}")),
        }
    };
    let census = duty.walk_census_cached();
    let verbs = FoldVerbs::gauge(duty, census.clone());
    crate::autocompact::gauge(&ask, &verbs, &names, &census)
}

/// `%Y-%m-%dT%H:%M:%SZ` in UTC, the clock a fold notice prints.
/// The float is truncated toward zero here (`as i64`), not floored as gmtime does; only a pre-1970 instant tells them apart.
fn iso_utc(secs: f64) -> String {
    fleetd_infra::time::epoch_ts(secs as i64)
}

fn run_cv_show(global: &Path, cv_exe: &str, tmpdir: Option<&str>, timeout: std::time::Duration, argv: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = std::process::Command::new(cv_exe);
    cmd.args(argv);
    crate::sessions_catalog::apply_cv_env(&mut cmd, global, tmpdir.map_or("", str::trim));
    let got = fleetd_infra::child::capped(&mut cmd, None, timeout, crate::sessions::CV_MAX_OUTPUT_BYTES).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            crate::sessions::CV_CLAUSE.to_owned()
        } else {
            format!("cv exec failed: {e}")
        }
    })?;
    if !got.finished() {
        return Err("cv show timed out".to_owned());
    }
    if got.code() == Some(crate::sessions::CV_BUSY_EXIT) {
        return Err(crate::sessions::CV_BUSY.to_owned());
    }
    if !got.ok() {
        let stderr = String::from_utf8_lossy(&got.err);
        let detail = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        return Err(if detail.is_empty() {
            format!("cv exited {}", got.code().map_or("?".into(), |c| c.to_string()))
        } else {
            detail.to_owned()
        });
    }
    Ok(got.out)
}

fn handoff_recover_transcript(rest: &[String]) -> CliAnswer {
    let (mut transcript, mut ring, mut seat, mut git_exe, mut recover, mut budget_ms, mut i) = (None, None, None, None, false, crate::carry::GIT_BUDGET_MS, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--transcript" => { transcript = rest.get(i + 1).map(String::as_str); i += 2; }
            "--ring" => { ring = rest.get(i + 1).map(String::as_str); i += 2; }
            "--seat" => { seat = rest.get(i + 1).map(String::as_str); i += 2; }
            "--git-exe" => { git_exe = rest.get(i + 1).map(String::as_str); i += 2; }
            "--git-budget-ms" => { budget_ms = rest.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(crate::carry::GIT_BUDGET_MS); i += 2; }
            "--recover" | "--whole" => { recover |= rest[i] == "--recover"; i += 1; }
            _ => return CliAnswer::refuse(2, "usage: fleet handoff recover --transcript T [--ring R] [--seat X] [--recover]".into()),
        }
    }
    let Some(t) = transcript else { return CliAnswer::refuse(2, "fleet handoff recover: --transcript is required".into()); };
    match crate::carry::render_block(&crate::carry::CarryOptions { transcript: Path::new(t), ring: ring.map(Path::new), seat, recover, git_exe: git_exe.map(Path::new), git_budget_ms: budget_ms }) {
        Ok(text) => CliAnswer::out(0, text.lines().map(str::to_owned).collect()),
        Err(err) => CliAnswer::refuse(1, format!("fleet handoff recover: {err}")),
    }
}

pub(super) fn handoff_recover(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    if fleetd_infra::argv::asks_help(rest) {
        return CliAnswer::refuse(2, super::HANDOFF_USAGE.to_owned());
    }
    if rest.iter().any(|w| matches!(w.as_str(), "--transcript" | "--ring" | "--seat" | "--git-exe" | "--git-budget-ms" | "--recover" | "--whole")) {
        return handoff_recover_transcript(rest);
    }
    let (mut sid, mut seam, mut i) = (None::<&str>, None::<usize>, 0usize);
    while i < rest.len() {
        let word = rest[i].as_str();
        if word == "--seam" {
            let Some(raw) = rest.get(i + 1) else {
                return CliAnswer::refuse(2, "fleet handoff recover: --seam requires a positive integer".into());
            };
            let Some(n) = raw.parse::<usize>().ok().filter(|&n| n >= 1) else {
                return CliAnswer::refuse(2, format!("fleet handoff recover: --seam must be a positive integer, got {raw:?}"));
            };
            seam = Some(n);
            i += 2;
        } else if let Some(raw) = word.strip_prefix("--seam=") {
            let Some(n) = raw.parse::<usize>().ok().filter(|&n| n >= 1) else {
                return CliAnswer::refuse(2, format!("fleet handoff recover: --seam must be a positive integer, got {raw:?}"));
            };
            seam = Some(n);
            i += 1;
        } else if word.starts_with('-') || sid.is_some() {
            return CliAnswer::refuse(2, super::HANDOFF_USAGE.to_owned());
        } else {
            sid = Some(word);
            i += 1;
        }
    }
    let Some(sid) = sid else {
        return CliAnswer::refuse(2, super::HANDOFF_USAGE.to_owned());
    };
    let settings = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let cv_exe = match seat_cv(&settings, "fleet handoff recover") {
        Ok(program) => program,
        Err(refusal) => return refusal,
    };
    let tmpdir = crate::host::Settings::text(&settings, "sessions.cv_tmpdir")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let timeout = crate::host::Settings::get(&settings, "sessions.cv_timeout_s")
        .ok()
        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or(crate::sessions::CV_DEFAULT_TIMEOUT, fleetd_infra::time::safe_duration_secs);
    let chosen = match seam {
        Some(n) => n,
        None => {
            let raw = match run_cv_show(&duty.global_dir, &cv_exe, tmpdir.as_deref(), timeout, &["show", "--frozen", "--kind", "compaction_boundary,compaction_summary", "--json", sid]) {
                Ok(out) => out,
                Err(why) => return CliAnswer::refuse(1, format!("fleet handoff recover: {why}")),
            };
            let rows = match fleetd_infra::json::decode::<Value>(&raw) {
                Ok(Value::Array(rows)) => rows,
                Ok(_) => return CliAnswer::refuse(1, "fleet handoff recover: cv returned unexpected compaction boundary shape".into()),
                Err(e) => return CliAnswer::refuse(1, format!("fleet handoff recover: cv output did not parse: {e}")),
            };
            let newest = rows.iter().enumerate().rev().find_map(|(idx, row)| {
                let span = row.get("pre_compaction_span")?.as_array()?;
                let (a, b) = (span.first()?.as_u64()?, span.get(1)?.as_u64()?);
                (b > a).then_some(idx + 1)
            });
            let Some(n) = newest else {
                return CliAnswer::refuse(1, format!("fleet handoff recover: session {sid} has no compaction boundary to recover"));
            };
            n
        }
    };
    let seam_str = chosen.to_string();
    match run_cv_show(&duty.global_dir, &cv_exe, tmpdir.as_deref(), timeout, &["show", "--frozen", "--pre-compaction", &seam_str, sid]) {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out);
            CliAnswer::out(0, text.lines().map(str::to_owned).collect())
        }
        Err(why) => CliAnswer::refuse(1, format!("fleet handoff recover: {why}")),
    }
}

impl SeatsDuty {
    fn fold_runner(&self) -> crate::foldjob::Runner {
        self.fold_runner.clone().unwrap_or_else(|| crate::foldjob::child_runner(None))
    }
}
