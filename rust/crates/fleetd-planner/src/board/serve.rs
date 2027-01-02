use super::board::*;

pub fn serve(call: &Verb, rest: &[String]) -> CliAnswer {
    serve_in(call, rest, None)
}

pub(crate) fn serve_in(
    call: &Verb,
    rest: &[String],
    usage_slot: Option<UsageSlot>,
) -> CliAnswer {
    serve_held(call, rest, usage_slot, None, None)
}

pub(super) fn emit_board(got: &Value, stale: Option<&Value>, s: &Settings, json_out: bool, viewer: Option<&str>, seat: Option<&str>) -> CliAnswer {
    if json_out {
        return CliAnswer::out(0, vec![String::from_utf8_lossy(&fleetd_infra::json::encode(got).unwrap_or_default()).into()]);
    }
    let mut said = lines(got, s, seat.or(viewer));
    if let Some(seat) = seat {
        said = seat_lines(got, &said, seat, s);
    }
    if let Some(st) = stale {
        let note = format!(
            "  UNKNOWN NOW: this is the board completed {}s ago; {}",
            st["age_s"],
            st["why"].as_str().unwrap_or_default()
        );
        if said.is_empty() { said.push(note); } else { said.insert(1, note); }
    }
    CliAnswer::out(0, said)
}

pub(super) fn seat_lines(got: &Value, said: &[String], seat: &str, s: &Settings) -> Vec<String> {
    let col = seat_name(seat);
    // The seat's family and the pool its ceiling draws, off the read this call already made.
    let row = got["projects"]
        .as_object()
        .into_iter()
        .flatten()
        .find_map(|(_, group)| {
            group["seats"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["seat"].as_str() == Some(seat))
        });
    let raw_family = row.and_then(|r| r["family"].as_str());
    let canon_family = raw_family.map(|f| family_word(f, s));
    // The pool the seat's ceiling draws, by the room name the pool line prints (the pool's own `name`).
    let pool = row.and_then(|r| r["effective_cap_evidence"]["pool_id"].as_str().filter(|p| !p.is_empty()));
    let rooms = got["pools"]["rooms"].as_array().map(Vec::as_slice).unwrap_or_default();
    let room_quota_group = |name: &str| {
        rooms
            .iter()
            .find(|r| r["name"].as_str() == Some(name))
            .and_then(|r| r["quota_group"].as_str())
            .filter(|g| !g.is_empty())
            .map(str::to_lowercase)
            .or_else(|| {
                let base = name.strip_suffix(" weekly")?;
                rooms.iter().find_map(|r| {
                    r["quota_group"]
                        .as_str()
                        .filter(|g| g.eq_ignore_ascii_case(base))
                        .map(str::to_lowercase)
                })
            })
    };
    let quota_group = pool
        .and_then(room_quota_group)
        .or_else(|| row.and_then(|r| r["antigravity_group"].as_str()).filter(|g| !g.is_empty()).map(str::to_lowercase));
    let pool_head = (quota_group.is_none()).then(|| pool.map(|p| format!("  pool {p} "))).flatten();
    // A line begins with the seat when its first word is the seat's name (or its elided column form), whole: a longer
    // name sharing the prefix is another seat's line, never this seat's.
    let begins_with = |t: &str| {
        [seat, col.as_str()]
            .iter()
            .any(|p| t.strip_prefix(*p).is_some_and(|rest| rest.chars().next().is_none_or(char::is_whitespace)))
    };
    // The family/meter mode lines that belong to this seat: resolve the mode row by pool (handles `by_pool` meters
    // like `claude and gpt models pool`, homed `claude@project`, and `gemini-agy` -> `antigravity`), falling back to
    // canonical family word. On a non-binding meter pool (e.g. demobb-opus on Claude/GPT beside antigravity's Gemini
    // line), show only that pool's own `[pool]` mode line so another model's refill never leaks in.
    let mode_row = got["modes"].as_array().into_iter().flatten().find(|m| {
        pool.is_some_and(|p| m["pool"].as_str() == Some(p) || m["by_pool"].get(p).is_some())
    }).or_else(|| {
        got["modes"].as_array().into_iter().flatten().find(|m| {
            m["family"].as_str().is_some_and(|f| Some(f) == canon_family.as_deref() || Some(f) == raw_family)
        })
    });
    let mode_fam = mode_row
        .and_then(|m| m["family"].as_str())
        .or(canon_family.as_deref())
        .or(raw_family);
    let mode_lines: Vec<&str> = got["mode_lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let binding_pool = mode_row.and_then(|m| m["pool"].as_str());
    let binding_group = binding_pool.and_then(room_quota_group);
    let own_pool_prefix = mode_fam.zip(pool).map(|(f, p)| format!("mode {f} [{p}] "));
    let has_own_pool_mode = own_pool_prefix
        .as_deref()
        .is_some_and(|pref| mode_lines.iter().any(|l| l.trim_start().starts_with(pref)));
    let is_binding_pool = match (binding_pool, pool) {
        (Some(bp), Some(p)) => bp == p,
        _ => quota_group.as_deref().is_none_or(|g| binding_group.as_deref().is_none_or(|bg| bg.eq_ignore_ascii_case(g))),
    };
    let mode_of: Vec<&str> = match mode_fam {
        Some(fam) => mode_lines
            .into_iter()
            .filter(|l| {
                let t = l.trim_start();
                if let Some(pref) = own_pool_prefix.as_deref() {
                    if t.starts_with(pref) {
                        return true;
                    }
                    if has_own_pool_mode {
                        return is_binding_pool
                            && t.starts_with("loop ")
                            && t["loop ".len()..].split_whitespace().next() == Some(fam);
                    }
                }
                if !is_binding_pool {
                    return false;
                }
                // Never leak another pool's `[other]` sub-line into this seat's view.
                let is_sub_pool = t.strip_prefix(&format!("mode {fam} [")).is_some();
                if is_sub_pool {
                    return false;
                }
                ["mode ", "loop "]
                    .iter()
                    .any(|kw| t.starts_with(kw) && t[kw.len()..].split_whitespace().next() == Some(fam))
            })
            .collect(),
        None => Vec::new(),
    };
    let matches_quota_group = |l: &str| {
        quota_group.as_deref().is_some_and(|g| {
            l.strip_prefix("    ").is_some_and(|rest| {
                rest.len() >= g.len() + 2
                    && rest.is_char_boundary(g.len())
                    && rest[..g.len()].eq_ignore_ascii_case(g)
                    && (rest[g.len()..].starts_with(": ") || rest[g.len()..].starts_with(", "))
            })
        })
    };
    // A "needs a brief" row of this seat: the row's own shape, `    <id> -> <seat> (owed by ...`.
    let brief = format!("-> {seat} (owed by ");
    let mut in_waits: Option<bool> = None;
    said.iter()
        .filter(|l| {
            if let Some(rest) = l.strip_prefix("WAITS FOR YOU: ") {
                let mine = rest.rsplit_once(" owed by ").is_some_and(|(_, who)| who.eq_ignore_ascii_case(seat));
                in_waits = Some(mine);
                return mine;
            }
            if let Some(mine) = in_waits {
                if l.starts_with("    ") {
                    return mine;
                }
                in_waits = None;
            }
            let t = l.trim_start();
            begins_with(t)
                || mode_of.iter().any(|k| *l == k)
                || pool_head.as_ref().is_some_and(|h| l.starts_with(h.as_str()))
                || matches_quota_group(l)
                || l.contains(&brief)
        })
        .cloned()
        .collect()
}

pub(crate) fn serve_held(
    call: &Verb,
    rest: &[String],
    usage_slot: Option<UsageSlot>,
    go_slot: Option<GoSlot>,
    budget: Option<&Budget>,
) -> CliAnswer {
    if rest.iter().any(|a| a == "--help" || a == "-h" || a == "help") {
        return CliAnswer::out(0, vec!["usage: fleet capacity board [--seat NAME] [--mine] [--project P] [--all] [--json]".to_owned(),
                                             crate::capverbs::WIDTH_RULE.to_owned()]);
    }
    let flags = match crate::capverbs::guard("board", rest, &["--json", "--all", "--mine"], &["--project", "--seat"]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let seat = match (flags.get("--seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()), flags.contains_key("--mine")) {
        (Some(name), _) => Some(name.to_owned()),
        (None, true) => call.caller.seat.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
        (None, false) => None,
    };
    if flags.contains_key("--mine") && seat.is_none() {
        return crate::capverbs::refuse(2, "no_seat", "fleet capacity board --mine: the call proved no seat".to_owned(), flags.contains_key("--json"));
    }
    let json_out = flags.contains_key("--json");
    let (want, all) = (flags.get("--project").and_then(Value::as_str), flags.contains_key("--all"));
    // Settings first: an override that does not read is refused at once, before any worker starts.
    let s_caller = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => {
            if want.is_none() && !all {
                crate::usagefold::publish_seat_facts_error(call.state_root, &format!("settings unread ({why})"), call.now);
            }
            return crate::capverbs::refuse(1, "settings_unread", format!("fleet capacity board: UNKNOWN: settings unread ({why}); nothing read"), json_out);
        }
    };
    // A name the board does not know is said, never answered with a board that is silent about it.
    let answer = |got: &Value, stale: Option<&Value>| match unknown_name(call.state_root, call.sources.chat_dir.as_deref(), got, &s_caller, want, seat.as_deref(), call.now) {
        Some((code, why)) => crate::capverbs::refuse(1, code, format!("fleet capacity board: {why}"), json_out),
        None => emit_board(got, stale, &s_caller, json_out, call.caller.seat.as_deref(), seat.as_deref()),
    };
    let budget_s = budget.map_or(BOARD_BUDGET_S, Budget::budget_s);
    let fresh_s = budget.map_or(BOARD_FRESH_S, Budget::fresh_s);
    let want_owned = want.map(str::to_owned);
    let written = [crate::settings::OVERRIDES, crate::burn::DECLARED]
        .map(|name| std::fs::metadata(call.state_root.join(name)).ok().and_then(|m| Some((m.modified().ok()?, m.len()))));
    let shape = Shape { verb: "board", project: want_owned.clone(), all, written };
    let (root, caller, now, deadline) = (call.state_root.to_path_buf(), call.caller.clone(), call.now, call.deadline);
    let sources = call.sources.clone();
    let compute = move |stage: Stage<'_>| -> Result<Value, String> {
        stage("the estate reads (Inputs::load)");
        let (inputs, shared) = Inputs::load_with_shared(&root, now);
        let s = match &inputs.settings {
            Ok(s) => s,
            Err(why) => return Err(format!("settings unread ({why})")),
        };
        let verb = Verb { state_root: &root, caller, stdin: None, now, sources: &sources, deadline };
        stage("the board (the task fold and the seat reads)");
        board(&verb, &inputs, shared, s, (want_owned.as_deref(), all), usage_slot.as_deref(), go_slot.as_deref(), Some(stage))
    };
    let Some(budget) = budget else {
        return match compute(&|_| {}) {
            Ok(got) => answer(&got, None),
            Err(why) => {
                if want.is_none() && !all {
                    crate::usagefold::publish_seat_facts_error(call.state_root, &why, call.now);
                }
                crate::capverbs::refuse(1, "roster_unread", format!("fleet capacity board: UNKNOWN: {why}"), json_out)
            }
        };
    };
    match budget.run(shape, budget_s, fresh_s, now, deadline, compute) {
        Bounded::Done(Ok(got)) => answer(&got, None),
        Bounded::Done(Err(why)) => {
            if want.is_none() && !all {
                crate::usagefold::publish_seat_facts_error(call.state_root, &why, call.now);
            }
            crate::capverbs::refuse(1, "roster_unread", format!("fleet capacity board: UNKNOWN: {why}"), json_out)
        }
        Bounded::Stale { mut got, stale } => {
            got["stale"] = stale.clone();
            answer(&got, Some(&stale))
        }
        Bounded::Warming { cause, .. } => crate::capverbs::refuse(
            1,
            "board_warming",
            format!("fleet capacity board: UNKNOWN: the board is warming: {cause}"),
            json_out,
        ),
    }
}

/// Why `--project` or `--seat` names nothing this board can show: no such project, no such agent, an agent of another
/// project, or an agent the roster knows but the board does not hold. None for a name the board answers, and where the
/// roster does not read.
fn unknown_name(root: &std::path::Path, chat: Option<&std::path::Path>, got: &Value, s: &Settings, want: Option<&str>, seat: Option<&str>, now: f64) -> Option<(&'static str, String)> {
    let mut resolver = ProjectResolver::new(root);
    let groups = got["projects"].as_object();
    if let Some(want) = want.filter(|_| got["unknown_project"] == true) {
        return Some(("no_such_project", format!("{want}: no such project. Next: fleet projects list")));
    }
    let seat = seat?;
    if groups.into_iter().flatten().any(|(_, g)| g["seats"].as_array().into_iter().flatten().any(|r| r["seat"].as_str() == Some(seat))) {
        return None;
    }
    let roster = reading::roster_rows(&reading::chat_dir(chat, root), reading::roster_max(s)).ok()?;
    if !roster.contains_key(seat) {
        return Some(("no_such_seat", format!("{seat}: no such agent. Next: fleet capacity board lists them")));
    }
    // The roster knows this seat, but the board holds no group for it. Say what it is, never a silent board. An
    // unreadable rest record HOLDS the seat (a rest may stand): it is never read as "not at work now".
    let rest = fleetd_seats::lifecycle::read_rest(root, seat);
    let word = match rest {
        fleetd_seats::lifecycle::RestReading::Read(Some(rec)) if !fleetd_seats::wake::rest::over(&rec, now) => {
            let since = fleetd_seats::wake::rest::epoch_ts(rec.at);
            format!("{seat} is at rest since {since} and stands on no board. Next: fleet seat status {seat}")
        }
        fleetd_seats::lifecycle::RestReading::Unreadable(why) => {
            format!("{seat} is at rest but its rest record did not read ({why}); it stands on no board. Next: fleet seat status {seat}")
        }
        _ => format!("{seat} is not at work now. Next: fleet seat status {seat}"),
    };
    match (want, fleetd_seats::carryoptin::record_of(Some(root), root, seat)) {
        (None, _) => Some(("seat_not_shown", word)),
        (Some(want), Some(rec)) => {
            let theirs = rec.get("project").and_then(Value::as_str).map(|p| resolver.canonical(p));
            match theirs {
                Some(theirs) if theirs != want => Some(("seat_elsewhere", format!("{seat} is in project {theirs}, not {want}"))),
                _ => Some(("seat_not_shown", word)),
            }
        }
        (Some(_), None) => Some(("seat_not_shown", word)),
    }
}
