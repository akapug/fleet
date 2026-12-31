use super::board::*;

pub(super) fn totals(rows: &[Value]) -> Value {
    let uncapped = rows.iter().filter(|r| r["authorized_uncapped"] == true).count();
    let mut out = Map::new();
    let mut coverage = Map::new();
    for (key, field) in [("running", "running"), ("authorized_cap", "cap"), ("effective_cap", "effective_cap"),
                         ("available", "available"), ("overcommitted", "overcommitted")] {
        let values: Vec<i64> = rows.iter().filter_map(|r| r[field].as_i64()).collect();
        let less = if key == "authorized_cap" { uncapped } else { 0 };
        coverage.insert(key.into(), json!({"measured": values.len(), "unknown": rows.len() - values.len() - less}));
        out.insert(key.into(), if values.is_empty() { Value::Null } else { json!(values.iter().sum::<i64>()) });
    }
    out.insert("coverage".into(), Value::Object(coverage));
    out.insert("unknown".into(), json!(rows.iter().filter(|r| r["available"].is_null()).count()));
    out.insert("authorized_uncapped".into(), json!(uncapped));
    Value::Object(out)
}

pub(super) fn priorities(rows: &[&Value], totals: &Value, _s: &Settings) -> Value {
    const PRIORITY_RANKS: [&str; 2] = ["P0", "P1"];
    let ranks: Vec<String> = PRIORITY_RANKS.iter().map(|r| (*r).to_owned()).collect();
    let Some(first) = ranks.first() else { return Value::Null };
    let asked = |r: &Value| r["origin"] == "owner";
    let prio = |r: &Value| py_or(&r["priority"], "");
    let mut picked: Vec<&Value> = rows.iter().copied().filter(|r| asked(r) || ranks.contains(&prio(r))).collect();
    picked.sort_by_key(|r| (!asked(r), ranks.iter().position(|p| *p == prio(r)).unwrap_or(ranks.len()), py(&r["id"])));
    let budget = totals["effective_cap"].as_i64();
    let (mut shown, mut more) = (Vec::new(), BTreeMap::<String, i64>::new());
    for r in picked {
        let p = Some(prio(r)).filter(|p| !p.is_empty()).unwrap_or_else(|| "unprioritized".into());
        if asked(r) || p == *first || budget.is_some_and(|b| (shown.len() as i64) < b) {
            shown.push(json!({"id": py(&r["id"]), "priority": p, "title": py_or(&r["title"], "?"), "owner": r["owner"],
                              "asked": asked(r)}));
        } else {
            *more.entry(p).or_default() += 1;
        }
    }
    json!({"budget": budget, "rows": shown, "more": more, "ranks": ranks})
}

/// Python's `str()` of a JSON value.
pub(super) fn py(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// Python's `str(v or default)`.
pub(super) fn py_or(v: &Value, default: &str) -> String {
    match v {
        Value::Null | Value::Bool(false) => default.into(),
        Value::String(s) if s.is_empty() => default.into(),
        other => py(other),
    }
}

pub(super) fn n(v: &Value) -> String {
    if v.is_null() { "UNKNOWN".into() } else { py(v) }
}

fn title(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars { text.into() } else { text.chars().take(chars.saturating_sub(1)).collect::<String>() + "…" }
}

pub(crate) fn seat_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= SEAT_COL {
        return name.into();
    }
    let tail = (SEAT_COL - 1) / 2 + 1;
    chars[..SEAT_COL - 1 - tail].iter().chain(['…'].iter()).chain(chars[chars.len() - tail..].iter()).collect()
}

fn sum_text(totals: &Value, key: &str) -> String {
    let unknown = totals["coverage"][key]["unknown"].as_i64().unwrap_or(0) > 0;
    match totals[key].as_i64() {
        None if unknown => "UNKNOWN".into(),
        None => "none".into(),
        Some(v) if unknown => format!("{v} measured"),
        Some(v) => v.to_string(),
    }
}

fn total_text(totals: &Value, key: &str) -> String {
    let c = &totals["coverage"][key];
    if c["unknown"].as_i64().unwrap_or(0) > 0 {
        format!("{} ({} measured, {} unknown)", n(&totals[key]), c["measured"], c["unknown"])
    } else {
        n(&totals[key])
    }
}

pub(super) fn key429_read(state_root: &std::path::Path) -> Value {
    let mut out = Map::new();
    match crate::key429::read_memo(state_root) {
        Ok(memo) => {
            out.extend(memo);
            out.insert("why".to_owned(), Value::Null);
        }
        Err(why) => {
            out.insert("keys".to_owned(), Value::Null);
            out.insert("why".to_owned(), Value::from(why));
        }
    }
    Value::Object(out)
}

pub(super) fn go_limits_read(state_root: &std::path::Path, s: &Settings, now: f64) -> Value {
    if matches!(crate::golimits::record_path(state_root).try_exists(), Ok(false))
        && !crate::vendorread::go_account(&crate::vendorread::credentials(state_root, s))
    {
        return Value::Null;
    }
    let (rec, why) = crate::golimits::read(state_root, s, now);
    json!({ "record": rec, "why": why })
}

fn key429_memo(read: &Value) -> Result<&Map<String, Value>, &str> {
    match read["why"].as_str() {
        Some(why) => Err(why),
        None => read.as_object().filter(|m| m.get("keys").is_some_and(Value::is_array)).ok_or("the key 429 record did not read"),
    }
}

fn owed_split<'a>(briefs: &'a [Value], viewer: Option<&str>) -> (Vec<&'a Value>, Vec<&'a Value>) {
    let me = viewer.map(str::trim).filter(|v| !v.is_empty());
    briefs.iter().partition(|b| me.is_some_and(|m| b["owed_by"].as_str().is_some_and(|o| o.eq_ignore_ascii_case(m))))
}

/// One row of the "needs a brief" list, in the shape both its readers print.
fn brief_line(b: &Value) -> String {
    let age = fleetd_tasks::brief::format_age(b["age_s"].as_f64().unwrap_or(0.0));
    let missing: Vec<&str> = b["missing"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    format!("    {} -> {} (owed by {}, {}; missing: {})", py(&b["id"]), py(&b["seat"]), py(&b["owed_by"]), age, missing.join(", "))
}

fn waits_for_you_lines(got: &Value, viewer: Option<&str>) -> Vec<String> {
    let Some(viewer) = viewer.map(str::trim).filter(|v| !v.is_empty()) else { return Vec::new() };
    let mut rows: Vec<&Value> = Vec::new();
    for (_, group) in got["projects"].as_object().into_iter().flatten() {
        let Some(briefs) = group["needs_brief"].as_array() else { continue };
        rows.extend(owed_split(briefs, Some(viewer)).0.into_iter());
    }
    if rows.is_empty() {
        return Vec::new();
    }
    // Oldest first, then by id: the board's own ordering of its `needs_brief` rows, across the projects too.
    rows.sort_by(|a, b| b["age_s"].as_i64().unwrap_or(0).cmp(&a["age_s"].as_i64().unwrap_or(0))
        .then_with(|| a["id"].as_str().cmp(&b["id"].as_str())));
    let mut out = vec![format!("WAITS FOR YOU: {} row{} owed by {}", rows.len(), if rows.len() == 1 { "" } else { "s" }, viewer)];
    out.extend(rows.iter().map(|b| brief_line(b)));
    out
}

pub(super) fn lines(got: &Value, s: &Settings, viewer: Option<&str>) -> Vec<String> {
    let strs = |v: &Value| v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
    let mut out = vec![HEAD.to_owned()];
    out.extend(waits_for_you_lines(got, viewer));
    match got["mode_lines"].as_array() {
        Some(_) => out.extend(strs(&got["mode_lines"])),
        None => out.push("  modes UNKNOWN: the pool publication did not read".into()),
    }
    out.extend(got["hub_roof"]["line"].as_str().map(str::to_owned));
    out.extend(strs(&got["pool_lines"]));
    out.extend(strs(&got["spend_notes"]).into_iter().map(|n| format!("  key spend {n}")));
    if !got["go_usage"].is_null() {
        out.extend(crate::goallowance::lines_of_board(&got["go_usage"]));
    }
    out.extend(crate::keybudget::lines(&got["budgets"]));
    out.extend(crate::key429::lines(key429_memo(&got["key429"]), got["at"].as_f64().unwrap_or(0.0), s.number("bones.key429.stale_s").unwrap_or(300.0)));
    // The usage fold's own counts, in words: how many request rows it read and how many it excluded, by class, so no
    // reader takes a bare total for a measured one. An all-invalid window says it measured nothing rather than 0.
    let uf = &got["usage_fold"];
    if !uf.is_null() {
        let said = |k: &str| uf[k].as_i64().unwrap_or(0);
        if uf["measured"].as_bool() == Some(false) {
            out.push(format!("  usage fold: UNKNOWN, {} — {} read, {} excluded", uf["why"].as_str().unwrap_or("no row carried a usable measurement"), said("request_rows_read"), said("request_rows_excluded")));
        } else {
            let classes: Vec<String> = uf["excluded"].as_object().into_iter().flatten().map(|(k, n)| format!("{n} {k}")).collect();
            out.push(format!("  usage fold: {} request row{} counted, {} excluded{}", said("request_rows_counted"),
                             if said("request_rows_counted") == 1 { "" } else { "s" }, said("request_rows_excluded"),
                             if classes.is_empty() { String::new() } else { format!(" ({})", classes.join(", ")) }));
        }
    }
    out.extend(strs(&got["declared"]));
    out.extend(strs(&got["api_credit"]["lines"]));
    if let Ok(sum) = serde_json::from_value::<fleetd_tasks::brief::DailySummary>(got["tier_briefs"].clone()) {
        out.push(fleetd_tasks::brief::daily_line(&sum));
    }
    out.extend(crate::familyboard::lines(got["family_lanes"].as_array().map(Vec::as_slice).unwrap_or_default()));
    let go_limits = &got["go_limits"];
    if !go_limits.is_null() {
        out.extend(crate::golimits::lines(
            go_limits.get("record").filter(|r| !r.is_null()),
            go_limits["why"].as_str(),
        ));
    }
    let projects = got["projects"].as_object().cloned().unwrap_or_default();
    if projects.is_empty() {
        out.push("  no seats to show".into());
    }
    let mut keys: Vec<&String> = projects.keys().collect();
    keys.sort_by_key(|k| (k.as_str() == UNPLACED, k.as_str()));
    const BURST_TITLE_CHARS: usize = 64;
    let title_chars = BURST_TITLE_CHARS;
    for key in keys {
        let group = &projects[key.as_str()];
        let (seats, totals) = (group["seats"].as_array().map(Vec::as_slice).unwrap_or_default(), &group["totals"]);
        let seat = |r: &Value| py(&r["seat"]);
        let unknowns: Vec<String> = seats.iter().filter(|r| r["running"].is_null()).map(|r| format!("{} running unread", seat(r)))
            .chain(seats.iter().filter(|r| !r["cap_why"].is_null()).map(|r| format!("{} cap unread", seat(r))))
            .chain(seats.iter().filter(|r| r["authorized_uncapped"] == true).map(|r| format!("{} uncapped", seat(r)))).collect();
        let cap = sum_text(totals, "authorized_cap");
        let borrow_clause = crate::lend::ProjectBorrow::line_clause(&group["borrowing"])
            .map_or_else(String::new, |c| format!("; {c}"));
        out.push(format!("{key}  ({} seat{}, {} running {}{}{borrow_clause})", seats.len(), if seats.len() == 1 { "" } else { "s" },
                         sum_text(totals, "running"),
                         if cap != "none" { format!("of {cap} authorized") } else { "and no authorized cap".into() },
                         if unknowns.is_empty() { String::new() } else { format!("; {}", unknowns.join(", ")) }));
        out.push(format!("  measured totals: effective {}, AVAILABLE {}, overcommitted {}; {} unknown", total_text(totals, "effective_cap"),
                         total_text(totals, "available"), total_text(totals, "overcommitted"), totals["unknown"]));
        let counts: Vec<String> = LOAD_WORDS.iter().filter_map(|w| {
            let c = group["counts"][*w].as_i64().unwrap_or(0);
            (c > 0 || !matches!(*w, "UNKNOWN" | ANSWERS)).then(|| format!("{c} {w}"))
        }).collect();
        out.push(format!("  load: {}", counts.join(", ")));
        let needs: Vec<String> = group["needs_work"].as_array().into_iter().flatten().map(|x| format!("{} +{}", py(&x["seat"]), x["more"])).collect();
        out.push(format!("  NEEDS WORK: {}", if needs.is_empty() { "no seat".into() } else { needs.join(", ") }));
        if let Some(l) = group["ledger"].as_i64() {
            out.push(format!("  ledger: {l} open"));
        }
        if let Some(briefs) = group["needs_brief"].as_array().filter(|a| !a.is_empty()) {
            const BRIEF_CAP: usize = 12;
            let (mine, others) = owed_split(briefs, viewer);
            let fmt_brief = |b: &Value| {
                let state = match b["grace_remaining_s"].as_f64() {
                    Some(rem) => format!(" [grace {} left]", fleetd_tasks::brief::format_age(rem)),
                    None => " [stopped]".to_owned(),
                };
                let self_note = if b["self_brief_ignored"] == true {
                    " (self-written brief lines ignored until a stronger seat answers)"
                } else {
                    ""
                };
                format!("{}{self_note}{state}", brief_line(b))
            };
            if mine.is_empty() {
                out.push(format!("  needs a brief ({} row{}):", briefs.len(), if briefs.len() == 1 { "" } else { "s" }));
                out.extend(others.iter().take(BRIEF_CAP).map(|b| fmt_brief(b)));
                if others.len() > BRIEF_CAP {
                    out.push(format!("    +{} more needing a brief", others.len() - BRIEF_CAP));
                }
            } else {
                out.push(format!(
                    "  needs a brief ({} row{}; {} owed by {}, shown whole):",
                    briefs.len(),
                    if briefs.len() == 1 { "" } else { "s" },
                    mine.len(),
                    viewer.map(str::trim).filter(|v| !v.is_empty()).unwrap_or("you"),
                ));
                out.extend(mine.iter().map(|b| fmt_brief(b)));
                out.extend(others.iter().take(BRIEF_CAP).map(|b| fmt_brief(b)));
                if others.len() > BRIEF_CAP {
                    out.push(format!("    +{} more needing a brief (owed by others)", others.len() - BRIEF_CAP));
                }
            }
        }
        if let Some(looks) = group["look_and_close"].as_array().filter(|a| !a.is_empty()) {
            const LOOK_CAP: usize = 12;
            out.push(format!("  look and close ({} row{}):", looks.len(), if looks.len() == 1 { "" } else { "s" }));
            for l in looks.iter().take(LOOK_CAP) {
                let sha = l.get("live").and_then(Value::as_str).unwrap_or("");
                let short = sha.chars().take(10).collect::<String>();
                let owner = l.get("owner").and_then(Value::as_str).unwrap_or("");
                let id = l.get("id").and_then(Value::as_str).unwrap_or("");
                out.push(format!("    {id} -> {owner} (look and close, live {short})"));
            }
            if looks.len() > LOOK_CAP {
                out.push(format!("    +{} more to look and close", looks.len() - LOOK_CAP));
            }
        }
        let pri = &group["priorities"];
        if pri.is_null() {
            out.push("  priorities: UNKNOWN (task fold not read)".into());
        } else {
            let ranks = strs(&pri["ranks"]);
            let rows = pri["rows"].as_array().map(Vec::as_slice).unwrap_or_default();
            out.push(format!("  priorities (owner-asked, then {}; every {}, the rest up to {} lanes):{}", ranks.join(", then "),
                             ranks.first().map_or("", String::as_str), sum_text(totals, "effective_cap"),
                             if rows.is_empty() { " none open" } else { "" }));
            for it in rows {
                let owner = it["owner"].as_str().filter(|o| !o.is_empty()).map_or_else(|| "no owner".into(), |o| format!("held by {o}"));
                out.push(format!("    {}{} {}: {} — {owner}", if it["asked"] == true { "[owner-asked] " } else { "" }, py(&it["id"]),
                                 py(&it["priority"]), title(&py(&it["title"]), title_chars)));
            }
            for (p, c) in pri["more"].as_object().into_iter().flatten() {
                out.push(format!("    +{c} more {p}"));
            }
        }
        out.push(format!("  {:<24} {:<10} {:<13} {:>8} {:<34} {:>10} {:>9} {:>9}  {:<12} {}", "seat", "class", "live", "cap", "cap source",
                         "running", "effective", "AVAILABLE", "held", "load"));
        for r in seats {
            let name = seat(r);
            let cap = if !r["cap_why"].is_null() { "UNKNOWN".into() } else if r["cap"].is_null() { "uncapped".into() } else { py(&r["cap"]) };
            let source = title(&py_or(if r["cap_why"].is_null() { &r["cap_source"] } else { &r["cap_why"] }, "UNKNOWN"), SOURCE_COL);
            let run = match (r["running"].as_i64(), r["parked"].as_i64()) {
                (None, _) => "UNKNOWN".into(),
                (Some(c), Some(p)) if p > 0 => fleetd_bones::lane_passes::lanes_text(Some(c), r["effective_cap"].as_i64(), Some(p), r["alive_limit"].as_i64()),
                (Some(c), _) => format!("{c} observed"),
            };
            let held = match r["held_rows"].as_i64() {
                None => "UNKNOWN rows".into(),
                Some(0) => "-".into(),
                Some(h) => format!("{h} row{}", if h == 1 { "" } else { "s" }),
            };
            let klass = r["klass"].as_str().unwrap_or("UNKNOWN");
            let word = py_or(&r["live"], "UNKNOWN");
            let walled = r["free_places"]["held"]["why"] == "walled" && word != fleetd_seats::state::WORKING;
            let live: String = if walled { "Walled" } else { fleetd_seats::state::shown(&word) }.chars().take(13).collect();
            out.push(format!("  {:<24} {:<10} {:<13} {:>8} {:<34} {:>10} {:>9} {:>9}  {:<12} {}: {}", seat_name(&name), klass, live, cap,
                             source, run, n(&r["effective_cap"]), n(&r["available"]), held, py(&r["load"]), py(&r["load_why"])));
            out.push(format!("    {name} family {}, role {}", py_or(&r["family"], "UNKNOWN"), py_or(&r["role"], "-")));
            let ev = &r["effective_cap_evidence"];
            let from = match ev["source"].as_str() {
                Some(src) if ev["fallback"] != true => format!(" from {src}, pool {}", n(&ev["pool_id"])),
                _ => format!(" ({})", py_or(&r["effective_why"], "UNKNOWN")),
            };
            // Each binding width word with its age and its because (capacity.rs width_door), so a stale word reads stale.
            let words = r["qualification"]["words"].as_array().map(|w| w.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .filter(|w| !w.is_empty()).map_or_else(String::new, |w| format!(" [{}]", w.join("; ")));
            let would = r["planner_would_give"].as_i64().map_or_else(String::new, |w| format!("; planner would give {w}"));
            let planned = r["plan_cap"].as_i64().map_or_else(String::new, |p| format!("; the plan's split gives {p}"));
            out.push(format!("    {name} qualified {}{words}; measured ceiling {}{would}{planned}{from}", n(&r["qualification"]["count"]), n(&r["effective_cap"])));
            let reached = &r["reached_429"];
            let saw = match reached["state"].as_str() {
                Some("measured") => format!("{} / {} requests over the last {} min", n(&reached["reached"]), n(&reached["requests"]), n(&reached["window_min"])),
                Some("no_traffic") => format!("no traffic (0 requests over the last {} min)", n(&reached["window_min"])),
                Some("no_proxy") => format!("no proxy ({})", py_or(&reached["why"], "the seat runs no proxy")),
                _ => format!("UNKNOWN ({})", py_or(&reached["why"], "no reading")),
            };
            out.push(format!("    {name} authorized subagent_cap {cap}; reached-seat 429s {saw} — this seat's own line, the one \
                              it reads for its own width"));
            if let Some(tools) = r["tools_words"].as_str() {
                let mood = if r["mood_asks"].is_null() { "mood: UNKNOWN (no seat token)".to_owned() } else { fleetd_seats::mood::ask_words(&r["mood_asks"]) };
                out.push(format!("    {name} {tools}; {mood}"));
            }
            if let Some(src) = r["cap_source"].as_str().filter(|x| !x.is_empty()) {
                out.push(format!("    {name} cap: {src}"));
            }
            if let Some(ended) = r["cap_expired"].as_str() {
                out.push(format!("    {name} cap expired: {ended}"));
            }
            for line in strs(&r["exemptions"]) {
                out.push(format!("    {name} exemption: {line}"));
            }
            for line in strs(&r["timed_words"]) {
                out.push(format!("    {name} timed word: {line}"));
            }
            for field in ["cap", "running", "beacon", "live"] {
                if let Some(why) = r[format!("{field}_why")].as_str().filter(|x| !x.is_empty()) {
                    out.push(format!("    {name} {field}: {why}"));
                }
            }
        }
    }
    if let Some(lines) = got["seat_tools_fold"]["lines"].as_array() {
        out.extend(lines.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let hidden = got["hidden"].as_object().cloned().unwrap_or_default();
    let total: i64 = hidden.values().filter_map(Value::as_i64).fold(0i64, i64::saturating_add);
    if total > 0 {
        let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
        for (w, c) in &hidden {
            let slot = counts.entry(fleetd_seats::state::shown(w)).or_default();
            *slot = slot.saturating_add(c.as_i64().unwrap_or(0));
        }
        let said: Vec<String> = counts.iter().map(|(w, c)| format!("{w} {c}")).collect();
        out.push(format!("  hidden: {total} down or at rest seat record{} ({}); --all lists them", if total == 1 { "" } else { "s" },
                         said.join(", ")));
    }
    out.extend(strs(&got["exemptions_elsewhere"]).into_iter().map(|w| format!("  seat word on no board seat: {w}")));
    out.extend(got["dated_words"].as_array().into_iter().flatten().filter_map(|r| r["line"].as_str()).map(str::to_owned)
        .map(|w| format!("  dated word: {w}")));
    out.extend(strs(&got["unread"]).into_iter().map(|w| format!("  unread: {w}")));
    out
}

/// The seat-exemption review over the register this board read (fleetd_seats::exemptions::read_estate), under the
/// board's settings; the user manager's units are read only when a reason names a unit or a mechanism.
/// None when the register did not read (the board already says so).
pub(super) fn exemptions_of(call: &Verb, inputs: &Inputs, s: &Settings) -> Option<Result<fleetd_seats::exemptions::Reading, String>> {
    let recorded: Vec<String> = inputs.register.as_ref().ok()?.keys().cloned().collect();
    let rules = fleetd_seats::exemptions::Review::read(&|key| s.get(key));
    Some(fleetd_seats::exemptions::read_estate(call.state_root, recorded, &rules, &fleetd_infra::unit_census::user_units, call.now))
}
