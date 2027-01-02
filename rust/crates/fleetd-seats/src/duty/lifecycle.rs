use super::*;

pub(super) const BEACONLESS_GRACE_DEFAULT_S: f64 = 180.0;

const STATE_USAGE: &str = "usage: fleet seat state <seat> [--json]\nSays what one agent does now, and what that was read from.\nexample: fleet seat state my-agent";

pub(super) fn seat_state(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json", "--claims", "--facts-card"]) {
        Scan::Help => return CliAnswer::refuse(2, STATE_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat state: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if flags.contains("--claims") {
        if !words.is_empty() { return CliAnswer::refuse(2, STATE_USAGE.into()); }
        let path = match fleetd_infra::claimsbook::path(&duty.global_dir) { Ok(path) => path, Err(why) => return CliAnswer::refuse(1, format!("fleet chat claims: {why}")) };
        let now = UtcTimestamp::now().map_or(f64::NEG_INFINITY, UtcTimestamp::as_unix_f64);
        let raw = match crate::wake::read::read_regular(&path) {
            Ok(Some(b)) => b,
            Ok(None) => return CliAnswer::out(0, vec![if flags.contains("--json") { json!({"claims": []}).to_string() } else { "fleet chat: no live claims".to_owned() }]),
            Err(why) => return CliAnswer::refuse(1, format!("fleet chat claims: {why}")),
        };
        let Some(obj) = fleetd_infra::json::decode::<Value>(&raw).ok().and_then(|v| v.as_object().cloned()) else {
            return CliAnswer::refuse(1, "fleet chat claims: claim state is unreadable".into());
        };
        let claims: Vec<(String, String, Option<String>)> = obj.iter().filter(|(r, row)| r.as_str() != "_fence" && fleetd_infra::claimsbook::live(row, now)).map(|(r, row)| (r.clone(), row.get("holder").and_then(Value::as_str).unwrap_or("").to_owned(), row.get("session").and_then(Value::as_str).map(str::to_owned))).collect();
        let rows = match duty.holder_liveness_board(&claims) { Ok(rows) => rows, Err(why) => return CliAnswer::refuse(1, format!("fleet chat claims: deferred ({why})")) };
        if flags.contains("--json") {
            let out: Vec<Value> = rows.iter().zip(claims.iter()).map(|((res, word, line), (_, holder, _))| json!({"resource": res, "holder": holder, "liveness": word, "line": line})).collect();
            return CliAnswer::out(0, vec![json!({"claims": out}).to_string()]);
        }
        return CliAnswer::out(0, if rows.is_empty() { vec!["fleet chat: no live claims".to_owned()] } else { rows.into_iter().map(|(_, _, line)| line).collect() });
    }
    if words.len() != 1 { return CliAnswer::refuse(2, STATE_USAGE.into()); }
    let seat = &words[0];
    if flags.contains("--facts-card") {
        let fp = duty.global_dir.join(".state/rulehost/seat-facts.json");
        let (doc, why) = match crate::wake::read::read_regular(&fp) {
            Ok(Some(b)) => match fleetd_infra::json::decode::<Value>(&b) { Ok(v) => (Some(v), None), Err(e) => (None, Some(format!("seat.facts not published: {e}"))) },
            Ok(None) => (None, Some("seat.facts not published: no front has written it (fleetd-rs seat_facts_publish)".into())),
            Err(e) => (None, Some(format!("seat.facts not published: {e}"))),
        };
        let smap = read_settings_map(&duty.global_dir).unwrap_or_default();
        let scope = crate::carry::FactsScope::parse(smap.get(crate::carry::FACTS_SCOPE_KEY).and_then(Value::as_str));
        let card = crate::carry::facts_card(doc.as_ref(), Some(seat), &fp.to_string_lossy(), why.as_deref(), scope);
        let _ = (scope.as_str(), crate::carry::FACTS_MAX_CHARS, crate::carry::FACTS_POINTER);
        return CliAnswer::out(0, card.split('\n').map(str::to_owned).collect());
    }
    let (bound, record) = match duty.resolve_now(&duty.register(), seat) {
        Ok(Some(found)) => found,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat state: no seat named {seat} (a roster row, a spawn register or an adopted pane would answer)")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat state: the register did not read: {err}")),
    };
    let verdict = named_seat_facts(duty, seat, &bound, &record).classify();
    if flags.contains("--json") {
        return CliAnswer::out(0, vec![json!({"seat": seat, "state": verdict.state, "reason": verdict.reason, "unresolved": verdict.unresolved, "seen": verdict.seen}).to_string()]);
    }
    let unresolved = verdict.unresolved.map(|n| format!(" (unresolved: {n})")).unwrap_or_default();
    CliAnswer::out(0, vec![format!("{seat}: {}{unresolved} - {}", super::roster::said(duty, &bound, verdict.state, &verdict.reason), verdict.reason)])
}

/// The RUNNING helpers of one seat: those its own conversation names, and those fleet started for it, which hold its lanes
/// too (`headless_helpers_of`) and which no conversation of its own names.
fn running_helpers(duty: &SeatsDuty, reader: &crate::atrest::HelperLines, name: &str, record: &Map<String, Value>) -> Result<Vec<Value>, String> {
    // The processes the helper count walks (`helpers_running`): a vendor CLI's conversations are found through them.
    let pids = if super::claude_harness(record) { Vec::new() } else { duty.live_seat_pids(record, name) };
    let mut lines = reader(record, &pids, duty.proc_dir())?;
    lines.extend(super::headless_helpers(&duty.global_dir, &duty.state_root, Some(name))?.into_iter()
        .map(|h| json!({"id": h.row, "label": "started by fleet", "act": null, "age_s": h.age_s, "state": "working"})));
    Ok(lines)
}

pub struct OwnReads {
    pub helpers: Result<Vec<Value>, String>,
    pub timers: Result<OwnTimers, String>,
}

/// The session timers of one seat: each with the Unix second it next fires (None: missed, or its cron names none), and
/// whether the transcript tail read may leave older ones out.
pub struct OwnTimers {
    pub armed: Vec<(crate::fold::ArmedTimer, Option<i64>)>,
    pub covered: bool,
}

impl SeatsDuty {
    pub fn own_reads(&self, seat: &str) -> OwnReads {
        let found = self.resolve_now(&self.register(), seat)
            .map_err(|err| format!("the register did not read: {err}"))
            .and_then(|found| found.ok_or_else(|| format!("no seat named {seat}")));
        let (name, record) = match found {
            Ok(found) => found,
            Err(why) => return OwnReads { helpers: Err(why.clone()), timers: Err(why) },
        };
        let helpers = match self.helper_lines() {
            Some(reader) => running_helpers(self, reader, &name, &record),
            None => Err("no running-helper reader is bound to this front".into()),
        };
        OwnReads { helpers, timers: super::relaunch::armed_now(&record) }
    }
}

const HELPERS_USAGE: &str = "usage: fleet seat helpers [<seat>] [--json]\nLists the helpers of one agent that run now, with their age and state; without a name, your own.\nexample: fleet seat helpers my-agent";

/// `fleet seat helpers [<seat>] [--json]`: one line per RUNNING helper of the seat, from the census's own walk
/// (`fleetd_planner::census::helpers_of`, bound by the front). PRIVACY: the caller's OWN seat shows each helper's last act
/// in its own words; ANOTHER seat's helpers show only their names and states, never their words (private messages and the
/// owner's words can stand in them). Does not run a new pass: it reads only when asked, and never touches the spawn
/// door's count, clock or budget.
pub(super) fn seat_helpers(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, HELPERS_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat helpers: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    let Some(reader) = duty.helper_lines() else {
        return CliAnswer::refuse(1, "fleet seat helpers: no running-helper reader is bound to this front".into());
    };
    let own = call.seat();
    let seat = match words.as_slice() {
        [] => own.map(str::to_owned),
        [one] if record::valid_name(one) => Some(one.to_owned()),
        _ => return CliAnswer::refuse(2, HELPERS_USAGE.into()),
    };
    let Some(seat) = seat else {
        return CliAnswer::refuse(2, format!("fleet seat helpers: name a seat\n{HELPERS_USAGE}"));
    };
    let (name, record) = match duty.resolve_now(&duty.register(), &seat) {
        Ok(Some(found)) => found,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat helpers: no seat named {seat}")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat helpers: the register did not read: {err}")),
    };
    let show_words = own.is_some_and(|o| o == seat);
    let lines = match running_helpers(duty, reader, &name, &record) {
        Ok(lines) => lines,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat helpers: {seat}'s helpers did not read ({why})")),
    };
    if flags.contains("--json") {
        let rows: Vec<Value> = lines.into_iter().map(|row| match row {
            Value::Object(mut row) => {
                row.remove("handoff"); // Private restart pointers, not part of the public helpers list.
                if !show_words { row.remove("act"); }
                Value::Object(row)
            }
            other => other,
        }).collect();
        return CliAnswer::out(0, vec![json!({"seat": seat, "helpers": rows}).to_string()]);
    }
    let mut out = Vec::new();
    for row in &lines {
        let name = match row["label"].as_str().filter(|l| !l.is_empty()) {
            Some(label) => format!("helper {} ({})", row["id"].as_str().unwrap_or("?"), label),
            None => format!("helper {}", row["id"].as_str().unwrap_or("?")),
        };
        let state = row["state"].as_str().unwrap_or("running");
        let age = row["age_s"].as_f64().map(|s| format!("{:.0}s ago", s));
        let act = show_words.then(|| row["act"].as_str().filter(|a| !a.is_empty())).flatten();
        out.push(match (act, age) {
            (Some(act), Some(age)) => format!("{name}: {act} - {age} - {state}"),
            (None, Some(age)) => format!("{name}: {age} - {state}"),
            (Some(act), None) => format!("{name}: {act} - {state}"),
            (None, None) => format!("{name}: {state}"),
        });
    }
    CliAnswer::out(0, out)
}

/// `fleet seat rest <seat> [because...] [--because TEXT] [--until T [--wall]] [--end] [--derived] [--reserve-check]` — live root for `wake::rest` and `wake::policy`.
fn freeze_words(rest: &[String], verb: &str) -> Result<(String, BTreeMap<String, String>), CliAnswer> {
    let usage = |why: &str| CliAnswer::refuse(2, format!("fleet seat {verb}: {why}\n{}", crate::freezer::USAGE));
    let (mut words, mut seen, mut i) = (Vec::new(), BTreeMap::new(), 0);
    while i < rest.len() {
        let word = rest[i].as_str();
        if HELP.contains(&word) { return Err(usage(&format!("{word} asks for usage"))); }
        if verb == "freeze" && matches!(word, "--until" | "--because") {
            if i + 1 >= rest.len() || seen.contains_key(word) { return Err(usage(&format!("{word} wants one value"))); }
            seen.insert(word.to_owned(), rest[i + 1].clone());
            i += 2;
        } else if word == "--json" {
            seen.insert(word.to_owned(), String::new());
            i += 1;
        } else if word.starts_with("--") {
            if let Some(h) = rest[i + 1..].iter().find(|w| HELP.contains(&w.as_str())) { return Err(usage(&format!("{h} asks for usage"))); }
            return Err(usage("unknown flag"));
        } else {
            words.push(word.to_owned());
            i += 1;
        }
    }
    match words.as_slice() {
        [seat] if record::valid_name(seat) => Ok((seat.clone(), seen)),
        _ => Err(usage("one seat")),
    }
}

pub(super) fn seat_freeze(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (seat, flags) = match freeze_words(rest, "freeze") { Ok(got) => got, Err(answer) => return answer };
    if let Some(denied) = may_act(duty, call, "freeze", &seat, false) { return denied; }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let Some(until_word) = flags.get("--until") else {
        return CliAnswer::refuse(2, format!("fleet seat freeze: --until T is required (an ISO-8601 UTC instant or NNs/NNm/NNh/NNd)\n{}", crate::freezer::USAGE));
    };
    let until = match crate::lifecycle::parse_until(until_word, now, &crate::lifecycle::owner_zone(&duty.global_dir)) { (Some(u), None) => u, (_, why) => return CliAnswer::refuse(2, format!("fleet seat freeze: {}", why.unwrap_or_default())) };
    let because = flags.get("--because").map(|b| b.trim()).filter(|b| !b.is_empty());
    let Some(because) = because else {
        return CliAnswer::refuse(2, format!("fleet seat freeze: --because \"<the words>\" is required: a freeze records WHY\n{}", crate::freezer::USAGE));
    };
    let Some(hand) = call.caller_text("name").map(str::trim).filter(|s| !s.is_empty()) else {
        return CliAnswer::refuse(2, "fleet seat freeze: refused - caller identity has no name".into());
    };
    if !duty.may_interrupt(&seat, hand) && !duty.owner_pause_freezes(&seat, hand, now) {
        let role = if hand.eq_ignore_ascii_case("owner") { "owner" } else if hand == seat { "seat" } else { "integrator" };
        // A seat that rests already is only given this date, by the one question a rest asks ([`add_end`]).
        let standing = match crate::wake::read::rest_record(&duty.global_dir, &seat) {
            crate::wake::Reader::Read(rest) if !crate::wake::rest::over(&rest, now) => Some(rest),
            _ => None,
        };
        let (rec, lines, notes) = match standing {
            Some(standing) => {
                let added = add_end(duty, "fleet seat freeze", &seat, &standing, Some(until), None, false, hand, now);
                if added.rc != 0 { return added; }
                let crate::wake::Reader::Read(rec) = crate::wake::read::rest_record(&duty.global_dir, &seat) else { return added };
                (rec, added.lines, added.notes)
            }
            None => {
                let rec = match duty.rest_mark(&seat, because, hand, role, Some(until), now) { Ok(rec) => rec, Err(err) => return CliAnswer::refuse(1, err) };
                let turn = duty.turn_by_census(&seat);
                let (lines, notes, _) = duty.rest_quiet(&seat, hand, &rec, turn, 5.0, || Err("a freeze's rest ends no turn".to_owned()), || crate::wake::rest::FreezeStep::Refused("this hand may not end the turn".to_owned()));
                (rec, lines, notes)
            }
        };
        let head = format!("fleet seat freeze: {hand} may not end {seat}'s turn (only the seat, its lead or the owner may), so NOTHING WAS FROZEN; it rests until the same instant from its turn end instead:");
        if flags.contains_key("--json") {
            return CliAnswer::out(0, vec![json!({"seat": seat, "frozen": false, "held_by": "rest", "rest": {"by": rec.by, "role": rec.role, "because": rec.because, "at": rec.at, "until": rec.until}, "said": std::iter::once(head).chain(lines).collect::<Vec<_>>()}).to_string()]);
        }
        return CliAnswer { rc: 0, lines: std::iter::once(head).chain(lines).collect(), notes };
    }
    let _fence = match duty.chat_dir.as_deref().map(|c| record::enter_custody(c, &seat)).transpose() { Ok(f) => f, Err(e) => return CliAnswer::refuse(1, format!("fleet seat freeze: {e}")) };
    let (by, asked, carry_on) = (format!("{hand}, through `fleet seat freeze`"), format!("to freeze you: {because}"), format!("Carry on with the work you had in hand; `fleet seat freeze {seat}` names no more than that."));
    let ask = crate::notes::Ask { by: &by, asked: &asked, carry_on: &carry_on, session: None, freeze_until: Some(until) };
    match duty.freeze_seat(&seat, until, because, Some(hand), &ask, true, now) {
        Ok(crate::freezer::Froze::Froze(rec)) if flags.contains_key("--json") => CliAnswer::out(0, vec![json!(rec).to_string()]),
        Ok(crate::freezer::Froze::Froze(rec)) => CliAnswer::out(0, vec![crate::freezer::froze_line(&seat, &rec)]),
        Ok(crate::freezer::Froze::NoTarget(why)) | Err(why) => CliAnswer::refuse(1, format!("fleet seat freeze: {why}")),
    }
}

pub(super) fn seat_thaw(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (seat, flags) = match freeze_words(rest, "thaw") { Ok(got) => got, Err(answer) => return answer };
    if let Some(denied) = may_act(duty, call, "thaw", &seat, false) { return denied; }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let _fence = match duty.chat_dir.as_deref().map(|c| record::enter_custody(c, &seat)).transpose() { Ok(f) => f, Err(e) => return CliAnswer::refuse(1, format!("fleet seat thaw: {e}")) };
    let (as_json, by) = (flags.contains_key("--json"), call.caller_text("name"));
    match crate::freezer::thaw(&duty.freezer_knobs(), &seat, by, now) {
        Ok(crate::freezer::Thawed::NotFrozen) if as_json => CliAnswer::out(0, vec![json!({"seat": seat, "thawed": false, "unchanged": "not frozen", "by": by, "at": now}).to_string()]),
        Ok(crate::freezer::Thawed::NotFrozen) => CliAnswer::out(0, vec![format!("fleet seat thaw {seat}: already not frozen: nothing was written and nobody was told")]),
        Ok(crate::freezer::Thawed::Thawed) if as_json => CliAnswer::out(0, vec![json!({"seat": seat, "thawed": true, "by": by, "at": now}).to_string()]),
        Ok(crate::freezer::Thawed::Thawed) => CliAnswer::out(0, vec![format!("fleet seat thaw: {seat} is THAWED; its process tree takes keystrokes and new work again")]),
        Ok(crate::freezer::Thawed::Unproven(why)) | Err(why) => CliAnswer::refuse(1, format!("fleet seat thaw: {why}")),
    }
}

const ARCHIVE_USAGE: &str = "usage: fleet seat archive <seat> --because \"<the owner's words>\"\n       fleet seat archive <seat> --unarchive [--because W]   (un-archive; --end is an alias for --unarchive)";

pub(super) fn seat_archive(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("fleet seat archive: {why}\n{ARCHIVE_USAGE}"));
    let (mut words, mut because, mut unarchive, mut end, mut i) = (Vec::new(), String::new(), false, false, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--because" => {
                let Some(value) = rest.get(i + 1) else { return usage("--because wants one value") };
                because = value.trim().to_owned();
                i += 1;
            }
            "--unarchive" => unarchive = true,
            "--end" => end = true,
            word if word.starts_with('-') => return usage(&format!("unknown flag {word}")),
            word => words.push(word.to_owned()),
        }
        i += 1;
    }
    let [seat] = words.as_slice() else { return usage("one seat") };
    if !record::valid_name(seat) {
        return usage("one seat");
    }
    let end_alias = end && !unarchive;
    let unarchive = unarchive || end;
    if !unarchive && because.is_empty() {
        return CliAnswer::refuse(2, format!("fleet seat archive: --because \"<the owner's words>\" is required: an archive records WHY the owner set the seat aside\n{ARCHIVE_USAGE}"));
    }
    if let Some(denied) = may_act(duty, call, "archive", seat, false) {
        return denied;
    }
    let by = call.caller_text("name").unwrap_or("owner");
    let role = if by == seat { "seat" } else { "integrator" };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let _guard = match record::archive_lock(&duty.global_dir) {
        Ok(guard) => guard,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat archive: {why}")),
    };
    if unarchive {
        let alias = if end_alias { "; --end is an alias for --unarchive" } else { "" };
        return match record::archive_end(&duty.global_dir, seat, by, role, Some(because.as_str()).filter(|b| !b.is_empty()), now) {
            Ok(None) => CliAnswer::out(0, vec![format!("fleet seat archive {seat} --unarchive: not archived{}", if end_alias { " (--end is an alias for --unarchive)" } else { "" })]),
            Ok(Some(_)) => CliAnswer::out(0, vec![format!("fleet seat archive: {seat} UNARCHIVED (archive ENDED by {by}{alias}). Its session and settings were not touched.")]),
            Err(err) => CliAnswer::refuse(1, format!("fleet seat archive: {err}")),
        };
    }
    if let Ok(Some(moved)) = record::renamed_to(&duty.global_dir, seat, &duty.roster_view()) {
        return CliAnswer::refuse(1, format!("fleet seat archive: {seat} was renamed to {moved}; nothing was written. Archive the seat by its new name."));
    }
    if let Ok(Some(held)) = record::archive_read(&duty.global_dir, seat) {
        if !record::archive_over(&held) && held.get("because").and_then(Value::as_str) == Some(crate::pytext::clip(&because, 400).as_str()) {
            return CliAnswer::out(0, vec![format!("fleet seat archive {seat}: {}", record::archive_phrase(&held))]);
        }
    }
    match record::archive_mark(&duty.global_dir, seat, &because, by, role, now) {
        Ok(rec) => {
            let mut lines = vec![format!(
                "fleet seat archive: {seat} is {}. Its session and settings stay, so a resume restores it. `fleet seat archive {seat} --unarchive` undoes it.",
                record::archive_phrase(&rec)
            )];
            let leftovers = setting_leftovers(duty, seat);
            if !leftovers.is_empty() {
                lines.push(format!("settings that still name {seat} (leftovers):"));
                lines.extend(leftovers);
            }
            CliAnswer::out(0, lines)
        }
        Err(err) => CliAnswer::refuse(1, format!("fleet seat archive: {err}")),
    }
}

fn setting_leftovers(duty: &SeatsDuty, seat: &str) -> Vec<String> {
    let families: BTreeSet<String> = duty
        .records()
        .map(|recs| {
            recs.values()
                .filter_map(|r| r.get("family").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if families.contains(seat) {
        return Vec::new();
    }
    let map = match read_settings_map(&duty.global_dir) {
        Ok(m) => m,
        Err(_) => return Vec::new(),
    };
    let mut keys: Vec<String> = map
        .iter()
        .filter(|(_, v)| value_names(v, seat))
        .map(|(k, _)| k.clone())
        .collect();
    keys.sort();
    keys.into_iter()
        .map(|k| format!(
            "{k} still names {seat}. Change it with `fleet settings set {k} VALUE --because \"why\"`, or restore its shipped default with `fleet settings revert {k} --default --because \"why\"`."
        ))
        .collect()
}

/// Whether a settings VALUE still names `seat`: each string is split on the characters outside the seat-name grammar
/// (`[A-Za-z0-9._-]`) into whole tokens, and a token exactly equal to the seat matches. A token match — never a
/// substring — so `seat-x` names a setting but `seat-x-next` does not, and `seat-x=4` names it on the `4` form.
fn value_names(value: &Value, seat: &str) -> bool {
    match value {
        Value::String(s) => s
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'))
            .any(|token| token == seat),
        Value::Array(items) => items.iter().any(|v| value_names(v, seat)),
        Value::Object(map) => map.values().any(|v| value_names(v, seat)),
        _ => false,
    }
}

/// Why ending `seat`'s rest now would let a wake type into its CLI's own question, or None when its pane shows none; Err is
/// why the pane was not read. An ended rest is what lets the next wake type there, and the screen read is the one every
/// typed send makes ([`crate::host::Typing`]), taken before the rest record is written. A pane its host lists as gone reads
/// as none: its last screen is no page a wake can answer.
fn pane_question(duty: &SeatsDuty, seat: &str) -> Result<Option<String>, String> {
    let record = duty.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?.unwrap_or_default();
    let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).ok_or("its record names no pane")?;
    let host = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "rest")?;
    let screen = host.tail(handle, crate::host::SUBMIT_TAIL_LINES).map_err(|e| format!("its pane {handle} did not read: {e}"))?;
    let questions = crate::cliprompt::guarding(&DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root });
    let Some(prompt) = crate::cliprompt::asking(&screen, &questions) else { return Ok(None) };
    if host.list(None).is_ok_and(|panes| !panes.iter().any(|p| p.handle == handle && p.live())) {
        return Err(format!("its host lists no live pane {handle}"));
    }
    Ok(Some(format!("fleet seat rest: {seat}'s pane is at its CLI's own question {:?} (seats.blocking_prompts), where the next wake's Enter would pick an option, \
so its rest was NOT ended and nothing was written. Answer the page in its pane and end the rest then, or start the seat past it: `fleet seat stop {seat}`, \
then `fleet seat rest {seat} --end`, then `fleet seat resume {seat}`", prompt.text)))
}

/// What ending a rest by hand left to say, after the record was written: the rest it ended (None when none stood), the
/// wall door's notice taken back and the seat told, and every step that could not be done, each in its own words.
pub struct RestEnded {
    pub was: Option<crate::wake::rest::RestRecord>,
    pub lines: Vec<String>,
    pub notes: Vec<String>,
}

/// The answer to ending a rest by hand ([`SeatsDuty::rest_end_by_hand`]).
pub enum RestEndOutcome {
    /// The seat's pane stands on its CLI's own question: nothing was read or written, and the words name it and the way on.
    Refused(String),
    /// The end ran (or no rest stood). Boxed: the done side carries the record and its lines, the refusal one string.
    Done(Box<RestEnded>),
}

/// THE WALL DOOR'S NOTICE IS TAKEN BACK WITH ITS REST. The door's entry for the rest `was` is released, and the
/// seat gets one row, keyed by that rest, saying the notice is over, who ended it and why. -> (lines, notes): a row
/// that does not post, or an entry that does not write, is said and the rest stays ended.
fn take_back_wall_door(duty: &SeatsDuty, seat: &str, was: &crate::wake::rest::RestRecord, by: &str, because: Option<&str>, now: f64) -> (Vec<String>, Vec<String>) {
    use crate::wake::rest::epoch_ts;
    let (mut lines, mut notes) = (Vec::new(), Vec::new());
    let why = because.map_or_else(|| "no reason was given".to_owned(), |words| format!("the reason given: {words}"));
    if let Err(err) = crate::walldoor::Door::new(&duty.global_dir).release(seat, was.at, &format!("{by} ended its rest early; {why}"), now) {
        notes.push(format!("fleet seat rest: the wall door still holds {seat} ({err}); its own tick releases it at its date"));
    }
    let until = was.until.map_or_else(|| "a later word".to_owned(), epoch_ts);
    let text = format!("[fleet wall door] @{seat}: your rest is over. {by} ended it at {}; {why}. The wall door's notice that you are RESTING until {until} no longer applies: do not rest again on it.", epoch_ts(now));
    let told = match &duty.seat_tell {
        Some(tell) => tell(seat, &text, &format!("bones/wall-door/{seat}@{}/ended", was.at as i64)),
        None => Err("no chat door is bound here".to_owned()),
    };
    match told {
        Ok(()) => lines.push(format!("{seat} is told that the wall door's notice no longer applies")),
        Err(err) => notes.push(format!("fleet seat rest: {seat} was NOT told that the wall door's notice no longer applies ({err}); its rest ended all the same")),
    }
    (lines, notes)
}

pub struct RestOverRow {
    pub text: String,
    pub key: String,
}

fn rest_over_row(duty: &SeatsDuty, seat: &str, was: &crate::wake::rest::RestRecord, by: &str, why: Option<&str>, now: f64) -> Option<RestOverRow> {
    let until = was.until?;
    if now >= until {
        return None; // ended at or after its written time: the agent already knows or is woken as today
    }
    if was.by == crate::walldoor::BY {
        return None; // the wall door's own rest: its notice is taken back by `take_back_wall_door`, no second row here
    }
    let owners = crate::wake::rest::owner_names(&duty.global_dir);
    if crate::wake::rest::is_owner_name(&was.by, &owners) && was.role.as_deref() == Some("owner") {
        return None; // an agent that rests on the owner's own word is not woken by this
    }
    let zone = crate::lifecycle::owner_zone(&duty.global_dir);
    let when = zone.clock_12h(now as i64);
    let abbr = zone.abbr_at(now as i64);
    let why = why.map(str::trim).filter(|w| !w.is_empty()).unwrap_or("no reason was given");
    let text = format!("[ACT] your rest is over since {when} {abbr} ({by}: {why}).");
    Some(RestOverRow { text, key: format!("bones/rest-over/{seat}@{}/ended", was.at as i64) })
}

/// WHO RELAYS THE OWNER'S WORD OVER HIS OWN PAUSE ([`crate::wake::rest::undo_refusal`], which asks for its record): the lead of
/// the project `seat`'s record names, a holder of seats.manage, or the seat itself. A call that names nobody is not his.
fn no_relay(duty: &SeatsDuty, call: &Call<'_>, seat: &str, now: f64) -> Option<CliAnswer> {
    use crate::wake::{read, rest, Reader};
    let Reader::Read(standing) = read::rest_record(&duty.global_dir, seat) else { return None };
    let owners = rest::owner_names(&duty.global_dir);
    let his = rest::owners_pause(&standing, &owners, now)?;
    let by = call.caller_text("name").map(str::trim).filter(|name| !name.is_empty());
    if by.is_some_and(|name| rest::is_owner_name(name, &owners) || require_manage(duty, call, "fleet seat rest", Some(seat)).is_ok()) {
        return None;
    }
    let project = duty.register().get_map(seat).ok().flatten().and_then(|record| teams::project_of(duty, &record).ok().flatten());
    let lead = project.and_then(|(project, _)| project_lead(&duty.global_dir, &project).ok().flatten());
    if by.is_some() && lead.as_deref() == by {
        return None;
    }
    Some(CliAnswer::refuse(2, format!("fleet seat rest: {seat} rests by {}'s own hand since {}, so {} does not end or replace that rest and nothing was written. {} ends it in the console or in a window of their own. On their word, {} relays it: `fleet seat rest {seat} --end --because \"WORDS (record ID)\"`",
        his.by, rest::epoch_ts(his.at), by.unwrap_or("a caller with no name"), his.by, lead.map_or_else(|| "a holder of seats.manage".to_owned(), |lead| format!("{lead}, the lead of its project,")))))
}

/// The rest grammar's usage.
const REST_USAGE: &str = "usage: fleet seat rest <seat> [because] [--because TEXT] [--until T [--wall]] [--end] [--derived] [--ends TEXT]\n  --wall: the seat walled; at T the wall door resumes it with a first line once its pool's meter no longer reads it spent (seats.wall_rest_resume)\n  --ends TEXT: what ends this rest, recorded in the same words on the rest's record; an open-ended rest that names no end is asked what ends it, e.g. fleet seat rest SEAT --ends \"when the review lands\"\n  On a seat that already rests, --ends or --until with no new reason adds only the end: its reason, setter and start stay.";

pub(super) fn seat_rest(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("fleet seat rest: {why}\n{REST_USAGE}"));
    let (mut cleaned, mut because_flag, mut until_word, mut ends_word, mut i) = (Vec::with_capacity(rest.len()), None, None, None, 0);
    while i < rest.len() {
        let slot = match rest[i].as_str() {
            "--because" => &mut because_flag,
            "--until" => &mut until_word,
            "--ends" => &mut ends_word,
            _ => { cleaned.push(rest[i].clone()); i += 1; continue; }
        };
        let Some(val) = rest.get(i + 1) else { return usage(&format!("{} wants one value", rest[i])) };
        *slot = Some(val.clone());
        i += 2;
    }
    let Scan::Words(words, flags) = parse(&cleaned, &["--end", "--derived", "--reserve-check", "--wall"]) else {
        return usage("unknown flag");
    };
    let Some(seat) = words.first().filter(|name| record::valid_name(name)) else { return usage("one seat") };
    // Check the user-supplied target here, not in the record helpers used by the rest policies.
    let register = duty.register();
    let unread = |err| CliAnswer::refuse(1, format!("fleet seat rest: the register did not read: {err}"));
    match register.has_seat(seat) {
        Ok(true) => {}
        Err(err) => return unread(err),
        Ok(false) => {
            let names = match register.names() {
                Ok(names) => names,
                Err(err) => return unread(err),
            };
            let names: Vec<_> = names.into_iter().filter(|name| name != seat && record::valid_name(name)).collect();
            let hint = fleetd_infra::argv::close_match(seat, &names, 0.0)
                .map(|name| format!(" — did you mean '{name}'?"))
                .unwrap_or_default();
            return CliAnswer::refuse(1, format!("fleet seat rest: unknown seat '{seat}'{hint}"));
        }
    }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let (by, role) = (call.caller_text("name").unwrap_or("owner"), if flags.contains("--derived") { "derived" } else { "owner" });
    if until_word.is_some() && flags.contains("--end") {
        return usage("--until sets a rest, --end ends one");
    }
    let mut wall = flags.contains("--wall");
    if wall && until_word.is_none() {
        return usage("--wall needs --until T: the wall door resumes a walled seat at its date, and an open-ended rest is an owner's pause");
    }
    let mut until = match &until_word {
        Some(word) => match crate::lifecycle::parse_until(word, now, &crate::lifecycle::owner_zone(&duty.global_dir)) {
            (Some(epoch), None) => Some(epoch),
            (_, why) => return CliAnswer::refuse(2, format!("fleet seat rest: {}", why.unwrap_or_default())),
        },
        None => None,
    };
    let given = because_flag.is_some() || words.len() > 1;
    let because = because_flag.unwrap_or_else(|| if words.len() > 1 { words[1..].join(" ") } else { crate::wake::rest::UNSAID.to_owned() });
    let ends = ends_word.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(|t| t.to_owned());
    if !given && flags.is_empty() && until_word.is_none() && ends_word.is_none() {
        let mut said = match crate::wake::read::rest_record(&duty.global_dir, seat) {
            crate::wake::Reader::Read(standing) if !crate::wake::rest::over(&standing, now) => {
                let until = standing.until.map_or_else(|| "no end named".to_owned(), |t| format!("until {}", crate::wake::rest::epoch_ts(t)));
                vec![format!("{seat} is resting since {}: {}, {until}", crate::wake::rest::epoch_ts(standing.at), standing.because)]
            }
            crate::wake::Reader::Unknown(why) => vec![format!("{seat}: its rest is UNKNOWN ({why})")],
            _ => std::iter::once(format!("{seat} is not resting")).chain(stopped_beside_no_rest(duty, seat, now)).collect(),
        };
        said.push(format!("`fleet seat rest {seat} --because TEXT` sets a rest; `fleet seat rest {seat} --end` ends one."));
        return CliAnswer::out(0, said);
    }
    if flags.contains("--reserve-check") {
        let (step, why) = duty.reserve_park_step(seat, words.get(1).map(String::as_str).unwrap_or("RESERVED"), false, false, now);
        return if step == "hold" { CliAnswer::refuse(1, format!("{step}: {why}")) } else { CliAnswer::out(0, vec![format!("{step}: {why}")]) };
    }
    if flags.contains("--end") || given || until.is_some() {
        if let Some(refused) = no_relay(duty, call, seat, now) { return refused; }
    }
    if flags.contains("--end") {
        // THE PANE IS READ BEFORE THE REST ENDS. The shared hand-ender does it, and the console's End rest/Unhold call the
        // same one.
        return match duty.rest_end_by_hand(seat, by, role, Some(&because), given.then_some(because.as_str()), now) {
            Ok(RestEndOutcome::Refused(asked)) => CliAnswer::refuse(1, asked),
            Ok(RestEndOutcome::Done(done)) => match *done {
                RestEnded { was: Some(_), lines, notes } => {
                    let mut said = vec![format!("{seat}: rest ended")];
                    said.extend(lines);
                    CliAnswer { rc: 0, lines: said, notes }
                }
                RestEnded { was: None, .. } => CliAnswer::out(0, std::iter::once(format!("{seat}: not resting")).chain(stopped_beside_no_rest(duty, seat, now)).collect()),
            },
            Err(err) => CliAnswer::refuse(1, err),
        };
    }
    if flags.contains("--derived") && duty.derived_rest_step(seat, now).action == crate::wake::policy::DerivedRestAction::Hold {
        return CliAnswer::refuse(1, format!("hold: {seat}'s rest record does not read"));
    }
    // A REST THAT STANDS AND IS GIVEN NO NEW REASON KEEPS ITS REASON, SETTER AND START: only its end is written.
    if !given {
        if let crate::wake::Reader::Read(standing) = crate::wake::read::rest_record(&duty.global_dir, seat) {
            if !crate::wake::rest::over(&standing, now) {
                return add_end(duty, "fleet seat rest", seat, &standing, until, ends.as_deref(), wall, by, now);
            }
        }
    }
    let mut walled = None;
    if !wall && until.is_none() && role == "owner" {
        if let Some((at, why)) = duty.wall_rest_for(seat, &because, now) {
            (until, wall) = (Some(at), true);
            walled = Some(format!("{seat} is walled ({why}), so this is a WALL rest until {}, never an owner's pause: the wall door brings it back by itself then ({})", crate::wake::rest::epoch_ts(at), super::wall::WALL_BACK_TIERS_KEY));
        }
    }
    let mut extra = serde_json::Map::new();
    if let Some(ends) = ends.as_deref() {
        extra.insert("ends".into(), serde_json::Value::from(ends));
    }
    if walled.is_none() && until.is_none() {
        extra.insert(crate::wake::rest::ENDED_AT_WRITE.into(), json!(now));
    }
    match crate::wake::rest::mark_with(&duty.global_dir, seat, &because, by, role, until, now, extra) {
        Ok(rec) => {
            let turn = duty.turn_by_census(seat);
            let (mut lines, mut notes, _) = duty.rest_quiet(seat, by, &rec, turn, 5.0, || Err("no pane host bound for interrupt".to_owned()), || duty.freeze_for_rest(seat, rec.until, &rec.because, by, now));
            match crate::notes::leave_rest(&duty.global_dir, seat, by, &rec.because, now) {
                Ok(_) => lines.push(format!("{seat} reads why on its next prompt, and its waiter does not re-arm while it rests.")),
                Err(why) => notes.push(format!("fleet seat rest: {seat} was NOT told it rests: its note did not write ({why})")),
            }
            if wall {
                lines.extend(walled);
                hand_wall_to_door(duty, "fleet seat rest", seat, &rec, &mut lines, &mut notes);
            }
            let handed = wall && read_setting(&duty.global_dir, crate::walldoor::HAND_KEY) != Some(json!(false))
                && crate::walldoor::Door::new(&duty.global_dir).held().is_some_and(|held| held.contains_key(seat));
            if let Some(at) = rec.until {
                let at = crate::wake::rest::epoch_ts(at);
                lines.push(if handed { format!("Fleet starts it at {at}.") } else { format!("nobody starts it at {at}: say it again with --wall, if a limit is the reason, and Fleet starts it then.") });
            }
            let owner_pause = crate::wake::rest::is_owner_name(by, &crate::wake::rest::owner_names(&duty.global_dir)) && role == "owner" && rec.kind.is_none();
            if until.is_none() && ends.is_none() && !owner_pause && !wall {
                lines.push(format!("fleet seat rest: {seat} rests with no end; what ends it? Say it in the same words: `fleet seat rest {seat} --ends TEXT` (or `--until T`)."));
            }
            CliAnswer { rc: 0, lines, notes }
        }
        Err(err) => CliAnswer::refuse(1, err),
    }
}

fn stopped_beside_no_rest(duty: &SeatsDuty, seat: &str, now: f64) -> Option<String> {
    let unknown = |why: &str| Some(format!("{seat}: whether it runs is UNKNOWN ({why})"));
    let (bound, record) = match duty.resolve_now(&duty.register(), seat) {
        Ok(Some(found)) => found,
        Ok(None) => return unknown("no record of it was found"),
        Err(err) => return unknown(&format!("the register did not read: {err}")),
    };
    let facts = named_seat_facts(duty, seat, &bound, &record);
    // A running agent's answer stays as it was, whatever else of its state does not read.
    if facts.program.as_word() == Some(crate::state::RUNNING) { return None; }
    let verdict = facts.classify();
    if verdict.state == crate::state::UNKNOWN { return unknown(&verdict.reason); }
    if !crate::state::proven_stopped(verdict.state) { return None; }
    let expert = crate::wake::rest::expert_ended(&record, now).and_then(|_| record[crate::wake::rest::EXPERT_MARK].get("topic").and_then(Value::as_str).map(str::trim).filter(|topic| !topic.is_empty()));
    let start = match expert {
        Some(topic) => format!("fleet expert open {topic} --goal TEXT --apply"),
        // Nothing saved: a resume is refused, since it never starts a fresh conversation in the old one's place.
        None if verdict.state == crate::state::GONE => format!("fleet seat spawn {seat}"),
        None => format!("fleet seat resume {seat}"),
    };
    Some(format!("{seat} is stopped: {} - {}. Start it: `{start}`", super::roster::said(duty, &bound, verdict.state, &verdict.reason), verdict.reason))
}

/// `fleet seat rest SEAT` with no new reason on a seat that rests: the date and the words of what ends it are added to the
/// standing record, with who added them and when (`end_added`). Nothing else is written, typed or told. A date another hand
/// adds to the owner's rest is refused, since it would end his rest by itself; words never end a rest.
#[allow(clippy::too_many_arguments)]
fn add_end(duty: &SeatsDuty, verb: &str, seat: &str, standing: &crate::wake::rest::RestRecord, until: Option<f64>, ends: Option<&str>, wall: bool, by: &str, now: f64) -> CliAnswer {
    use crate::wake::rest;
    let owners = rest::owner_names(&duty.global_dir);
    let phrase = rest::phrase_named(standing, &owners);
    if until.is_none() && ends.is_none() {
        return CliAnswer::out(0, vec![format!("{seat} already rests, so nothing was written: {phrase}. `--ends TEXT` or `--until T` adds its end; `--because TEXT` replaces the rest.")]);
    }
    if let Some(owner) = rest::owner_of(standing, &owners).filter(|_| until.is_some() && !rest::is_owner_name(by, &owners)) {
        return CliAnswer::refuse(1, format!("{verb}: {seat}'s rest is {owner}'s own, and a date added by {by} would end it by itself, so nothing was written: {phrase}. Say what ends it in words: `fleet seat rest {seat} --ends TEXT`"));
    }
    let mut fields = std::collections::BTreeMap::from([("end_added".to_owned(), json!({"by": by, "at": now}))]);
    if let Some(ends) = ends {
        fields.insert("ends".to_owned(), Value::from(ends));
    }
    let rec = match rest::date_over(&duty.global_dir, seat, standing, until, fields) {
        Ok(rec) => rec,
        Err(rest::Unwritten::Replaced(why) | rest::Unwritten::Failed(why)) => return CliAnswer::refuse(1, format!("{verb}: nothing was written: {why}")),
    };
    let said = ends.map_or_else(String::new, |words| format!("; ends: {words}"));
    let (mut lines, mut notes) = (vec![format!("{seat}: end written, its reason, setter and start stay: {}{said}", rest::phrase_named(&rec, &owners))], Vec::new());
    // A new date is a hand's: the wall door lets go of the old one, and takes the new one only when asked (--wall).
    if rec.until != standing.until {
        if let Err(err) = crate::walldoor::Door::new(&duty.global_dir).release(seat, standing.at, &format!("{by} set its end"), now) {
            notes.push(format!("{verb}: the wall door may still hold {seat} at its old date ({err})"));
        }
    }
    if wall {
        hand_wall_to_door(duty, verb, seat, &rec, &mut lines, &mut notes);
    }
    CliAnswer { rc: 0, lines, notes }
}

/// Where a walled seat's gone room is made again before the wall door resumes it ([`SeatsDuty::room_back`]): `FROM=TO` path
/// prefixes, first match wins, so a seat of a retired tree comes back under the tree its family lives in today. Empty (the
/// default): where its record names it.
pub(crate) const ROOM_REMAKE_KEY: &str = "seats.room_remake_map";

/// `old` under the first `FROM=TO` pair of `map` whose FROM is a path prefix of it, rewritten under TO; else `old`.
fn remade_at(old: &str, map: &[String]) -> String {
    let path = Path::new(old);
    map.iter()
        .filter_map(|pair| pair.split_once('='))
        .map(|(from, to)| (from.trim(), to.trim()))
        .filter(|(from, to)| Path::new(from).is_absolute() && Path::new(to).is_absolute())
        .find_map(|(from, to)| path.strip_prefix(from).ok().map(|rest| Path::new(to).join(rest).to_string_lossy().into_owned()))
        .unwrap_or_else(|| old.to_owned())
}

/// A hand's wall rest `rec` handed to the wall door ([`crate::walldoor::Door::adopt`]): `fleet seat rest --until T --wall`, and
/// a hand's open-ended rest or close of a walled seat ([`SeatsDuty::wall_rest_for`]). Its line, or the note why it was not.
fn hand_wall_to_door(duty: &SeatsDuty, verb: &str, seat: &str, rec: &crate::wake::rest::RestRecord, lines: &mut Vec<String>, notes: &mut Vec<String>) {
    let until = rec.until.map(crate::wake::rest::epoch_ts).unwrap_or_default();
    match crate::walldoor::Door::new(&duty.global_dir).adopt(seat, rec) {
        Ok(()) => lines.push(format!("{seat}'s wall rest is the wall door's: at {until} it is resumed with a first line once its pool's meter no longer reads it spent, else rested to the meter's reset.")),
        Err(why) => notes.push(format!("{verb}: {seat}'s wall rest was NOT handed to the wall door ({why}); it lapses at {until} and nothing resumes it")),
    }
    if read_setting(&duty.global_dir, crate::walldoor::HAND_KEY) == Some(json!(false)) {
        notes.push(format!("{verb}: {} is off, so the wall door leaves this rest alone and it lapses at {until} unresumed", crate::walldoor::HAND_KEY));
    }
}

const CLOSE_USAGE: &str = "usage: fleet seat close <seat> --because TEXT [--force]\n  Contracts the fleet by one seat: rests it with your reason (no wakes, no beacon nags; rows addressed to it reach its\n  lead while seats.rest_rows_to is lead), records its pane and session on that rest, then closes its pane through its\n  pane host. A seat mid-turn, or whose helpers run, is refused unless --force or the owner asks; its next start names each helper it cut. `fleet seat resume <seat>` brings\n  it back on the recorded session and ends the rest.";

/// `fleet seat close <seat> --because TEXT [--force]`: the fleet's contract verb. The seat is rested through the one rest
/// record (`wake::rest::mark_with`, the record `fleet seat rest` and the console's hold write), which already stops its
/// wakes and beacon nags and routes its rows (fleetd-chat deafwake.rs, `seats.rest_rows_to`); the rest carries the pane and
/// session it closed (`wake::rest::CLOSED`), so `fleet seat resume` comes back on that session. The pane is read before it
/// is closed, and ended by the same path `fleet seat stop` runs ([`end_seat_pane`]: relaunch's stop-first over the seat's
/// own pane host, `PaneHost::stop`, Orca's `terminal close`, its process waited out): Orca itself is never restarted. A seat whose turn is not between turns, or does not read, is refused unless `--force`, with nothing written.
pub(super) fn seat_close(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("fleet seat close: {why}\n{CLOSE_USAGE}"));
    if asks_help(rest) {
        return CliAnswer::refuse(2, CLOSE_USAGE.to_owned());
    }
    let (mut words, mut because, mut force, mut i) = (Vec::new(), String::new(), false, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--because" => {
                let Some(value) = rest.get(i + 1) else { return usage("--because wants one value") };
                because = value.trim().to_owned();
                i += 1;
            }
            "--force" => force = true,
            word if word.starts_with('-') => return usage(&format!("unknown flag {word}")),
            word => words.push(word.to_owned()),
        }
        i += 1;
    }
    let [seat] = words.as_slice() else { return usage("one seat") };
    if !record::valid_name(seat) {
        return usage("one seat");
    }
    if because.is_empty() {
        return usage("--because TEXT is required: a close records why the seat was set down");
    }
    if let Some(denied) = may_act(duty, call, "close", seat, false) {
        return denied;
    }
    let record = match duty.register().get_map(seat) {
        Ok(Some(record)) => record,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat close: unknown seat '{seat}'")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat close: the register did not read: {err}")),
    };
    let text = |key: &str| record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let (handle, host_name) = (text("handle"), text("pane_host"));
    // The session a resume comes back on: the record's, else the one its live Claude Code process names in <config
    // home>/sessions/<pid>.json, written onto the record past every refusal and before the pane closes, so every later
    // reader has it.
    let session = text("session").or_else(|| live_session_of(duty, seat, &record));
    let cuts = match helpers_at_end(duty, call, seat, &record, "close", force, &format!("fleet seat close {seat} --because {} --force", crate::recipe::quote(&because))) {
        Ok(cuts) => cuts,
        Err(refused) => return CliAnswer::refuse(1, refused),
    };
    if !force && !by_the_owner(duty, call) {
        let busy = match duty.verdict(seat) {
            Err(why) => Some(format!("its turn did not read ({why})")),
            // A program that did not read is no seat proven down: its turn may run.
            Ok((_, facts)) if facts.program.as_word().is_none() => Some(format!("whether it runs is UNKNOWN: {}", facts.details.get("program").map_or("its program did not read", String::as_str))),
            Ok((_, facts)) if facts.program.as_word() != Some(crate::state::RUNNING) => None,
            Ok((_, facts)) if facts.turn.as_word() == Some(crate::state::TURN_BETWEEN) => None,
            Ok((_, facts)) => Some(facts.details.get("turn").cloned().filter(|w| !w.is_empty()).unwrap_or_else(|| "mid-turn".to_owned())),
        };
        if let Some(why) = busy {
            return CliAnswer::refuse(1, format!("fleet seat close: {seat} is not between turns ({why}), so its tools or subagents may be running; nothing was written or closed. Wait for its turn to end, or --force closes it now."));
        }
    }
    if text("session").is_none() {
        if let Some(sid) = &session {
            let _ = duty.register().update_map(seat, |now| { now.insert("session".into(), json!(sid)); true });
        }
    }
    let by = call.caller_text("name").unwrap_or("owner");
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let mut closed = Map::new();
    closed.insert(crate::wake::rest::CLOSED.to_owned(), json!({"by": by, "at": now, "pane": handle, "pane_host": host_name, "session": session}));
    // THE REST A CLOSE REPLACES IS KEPT on the new one, reason, setter and start.
    let owners = crate::wake::rest::owner_names(&duty.global_dir);
    let before = match crate::wake::read::rest_record(&duty.global_dir, seat) {
        crate::wake::Reader::Read(rest) if !crate::wake::rest::over(&rest, now) => Some(rest),
        _ => None,
    };
    if let Some(before) = &before {
        closed.insert(crate::wake::rest::BEFORE.to_owned(), json!(before));
    }
    let owners_own = before.as_ref().is_some_and(|rest| crate::wake::rest::owner_of(rest, &owners).is_some());
    let walled = duty.wall_rest_for(seat, &because, now).filter(|_| !owners_own || crate::wake::rest::is_owner_name(by, &owners));
    let carried_ends = before.as_ref().and_then(|rest| rest.rest.get("ends").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned));
    let test_end = crate::record::is_test_seat(&record).then(|| "over, a test agent".to_owned());
    let ends = test_end.or(carried_ends);
    if let Some(ends) = &ends {
        closed.insert("ends".to_owned(), json!(ends));
    }
    if walled.is_none() {
        closed.insert(crate::wake::rest::ENDED_AT_WRITE.to_owned(), json!(now));
    }
    let rec = match crate::wake::rest::mark_with(&duty.global_dir, seat, &because, by, "owner", walled.as_ref().map(|(at, _)| *at), now, closed) {
        Ok(rec) => rec,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat close: {err}")),
    };
    let mut head = format!("fleet seat close: {seat} is {}.", crate::wake::rest::phrase_named(&rec, &crate::wake::rest::owner_names(&duty.global_dir)));
    if let Some((_, why)) = &walled {
        let (mut said, mut notes) = (vec![format!("{seat} is walled ({why}), so this close is a WALL rest, never an owner's pause")], Vec::new());
        hand_wall_to_door(duty, "fleet seat close", seat, &rec, &mut said, &mut notes);
        head = [head].into_iter().chain(said).chain(notes).collect::<Vec<_>>().join("\n  ");
    }
    let rows_to = read_setting(&duty.global_dir, ROWS_TO_KEY).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| ROWS_TO_DEFAULT.to_owned());
    let after = vec![if rows_to == "hold" {
        format!("  rows addressed to it wait for its resume ({ROWS_TO_KEY} is hold)")
    } else {
        format!("  rows addressed to it reach its lead while it is closed ({ROWS_TO_KEY} is {rows_to})")
    }, match session.as_deref() {
        Some(s) => format!("  `fleet seat resume {seat}` brings it back on session {s} and ends the rest"),
        None => format!("  its record names no session: `fleet seat spawn {seat}` starts it fresh; `fleet seat rest {seat} --end` ends the rest"),
    }];
    let kept = before.as_ref().map(|rest| format!("  it replaces the rest it stood in, kept on the record as rest_before: {}", crate::wake::rest::phrase_named(rest, &owners)));
    let after: Vec<String> = kept.into_iter().chain(after).collect();
    let after: Vec<String> = cuts.into_iter().map(|said| format!("  {said}")).chain(after).collect();
    // Its process is waited on up to the relaunch exit wait, past a request's deadline: answered by the deadline.
    let closing = format!("  its pane is closing and its process is waited on up to {}s; it was still running when this answer was due, so it runs on in fleetd, its outcome going to {}", duty.timings.relaunch_now_exit_s.unwrap_or(crate::relaunchstop::NOW_EXIT_DEFAULT_S) as i64, duty.state_root.join("seats").join(format!("{seat}.relaunch.log")).display());
    let pending = CliAnswer::out(0, [head.clone(), closing].into_iter().chain(after.iter().cloned()).collect());
    let seat_o = seat.clone();
    answer_by_deadline(duty, call.deadline, seat, "fleet seat close", pending, move |duty| {
        let (ended, rc) = match end_seat_pane(duty, &seat_o, &record, "close", &|| Ok(()), false) {
            Ok(Some(left)) => {
                let tabs = Some(duty.close_ended_tabs(&seat_o, &record)).filter(|said| !said.is_empty());
                ([format!("  its pane {} closed and its process ended", handle.as_deref().unwrap_or("(none recorded)"))].into_iter().chain(left.into_iter().chain(tabs).map(|said| format!("  {said}"))).collect::<Vec<_>>().join("\n"), 0)
            }
            Ok(None) => {
                let tabs = duty.close_ended_tabs(&seat_o, &record);
                (format!("  it had no live pane and no process, {}", if tabs.is_empty() { "so nothing was closed".to_owned() } else { format!("and {tabs}") }), 0)
            }
            Err(why) => (format!("  {why}; the rest stands"), 1),
        };
        let lines: Vec<String> = [head, ended].into_iter().chain(after).chain(close_projects(duty)).collect();
        if rc == 0 { CliAnswer::out(0, lines) } else { CliAnswer::refuse(rc, lines.join("\n")) }
    })
}

/// After a close, the pane host's projects whose folder is gone (`crate::hostprojects`, `seats.orca_prune_missing_projects`):
/// `on` removes them through the host's own remove call, `report` names them, `off` reads nothing. A close says
/// something only when a project's folder is gone; an unread list is the gc step's and the doctor's to report.
fn close_projects(duty: &SeatsDuty) -> Vec<String> {
    use crate::hostprojects::Mode;
    let (mode, _) = duty.host_projects_mode();
    if mode == Mode::Off {
        return Vec::new();
    }
    let got = duty.host_projects(mode == Mode::On);
    if got.missing.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = got.lines.iter().map(|l| format!("  {l}")).collect();
    if mode == Mode::Report {
        lines.push(format!("  {} is report: `fleet gc --step orca-projects --apply` removes them", crate::hostprojects::MODE_KEY));
    }
    lines
}

/// The session id a live Claude Code process of `seat` names in its config home's `sessions/<pid>.json` (Claude Code
/// writes one per process, `{"sessionId": ...}`), read for each of the seat's live pids; `None` when none names one.
fn live_session_of(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Option<String> {
    let home = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let census = duty.walk_census();
    let pids = census.by_seat.get(seat)?;
    pids.iter().find_map(|pid| {
        let bytes = fleetd_infra::fs::read_regular(&Path::new(home).join("sessions").join(format!("{pid}.json"))).ok()?;
        let doc: Value = serde_json::from_slice(&bytes).ok()?;
        doc.get("sessionId").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))).map(str::to_owned)
    })
}

/// What a held seat's waiting rows do (fleetd-chat deafwake.rs reads the same key): `lead` pages the seat's lead with
/// them, `hold` leaves them for its resume.
pub const ROWS_TO_KEY: &str = "seats.rest_rows_to";
/// [`ROWS_TO_KEY`]'s shipped value.
pub const ROWS_TO_DEFAULT: &str = "lead";

/// The pane host's panes, and each live one's lasting key by its handle ([`crate::host::Pane::pane_key`]), from one list.
pub(super) fn live_panes_from_host(global_dir: &Path, state_root: &Path) -> Result<super::KeyedPanes, String> {
    let Some((_name, host)) = crate::host::detect(&DutyHostSettings { global: global_dir, state_root }).map_err(|e| e.to_string())? else { return Ok(Default::default()); };
    let panes = host.list(Some(5.0)).map_err(|e| e.to_string())?;
    let keys = panes.iter().filter(|p| p.live()).filter_map(|p| Some((p.handle.clone(), p.pane_key.clone()?))).collect();
    let rows = panes.into_iter().map(|p| { let alive = p.live(); crate::wake::rebind::PaneInfo { handle: p.handle, alive, leader: p.leader.and_then(|l| i32::try_from(l).ok()), title: p.title } }).collect();
    Ok((rows, keys))
}

fn reattach_own(duty: &SeatsDuty, seat: &str, census: &crate::census::Census) -> Result<Option<String>, String> {
    let Some(record) = duty.register().get_map(seat).ok().flatten().filter(|r| !super::observations::is_remote_node(r)) else { return Ok(None) };
    let Some(own) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Ok(None) };
    let mains: Vec<_> = census.rows.iter().filter(|r| !r.child && !r.headless && r.session.as_deref() == Some(own)).collect();
    if mains.is_empty() || !boot_pass_reattach_orphans(&duty.global_dir) { return Ok(None); }
    let Ok(host) = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "rebind") else { return Ok(None) };
    let rows = host.list(None).map_err(|e| format!("the pane list did not read ({e})"))?;
    let runs_in = |p: &crate::host::Pane| mains.iter().any(|r| r.pane.as_deref() == Some(p.handle.as_str()) || r.leader.is_some_and(|l| p.leader == Some(i64::from(l))));
    let mine: Vec<_> = rows.iter().filter(|p| p.orphaned && !p.parked && runs_in(p)).collect();
    match mine.as_slice() {
        [] => Ok(None),
        [pane] => host.reattach(&pane.handle).map(|()| Some(format!("{seat}: its orphaned pane {} is back in a tab", pane.handle))).map_err(|e| format!("its orphaned pane {} was not put back ({e})", pane.handle)),
        _ => Err(format!("{} orphaned panes run its session, so none was put back", mine.len())),
    }
}

/// `fleet seat rebind <seat|--all> [--apply]` — live root for `wake::rebind::rebind_seat`.
pub(super) fn seat_rebind(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let Scan::Words(words, flags) = parse(rest, &["--apply", "--all"]) else {
        return CliAnswer::refuse(2, "usage: fleet seat rebind <seat|--all> [--apply]".into());
    };
    let targets: Vec<String> = if flags.contains("--all") {
        match duty.register().names() { Ok(names) => names.into_iter().collect(), Err(err) => return CliAnswer::refuse(1, format!("fleet seat rebind: the register did not read: {err}")) }
    } else { words };
    if targets.is_empty() { return CliAnswer::refuse(2, "usage: fleet seat rebind <seat|--all> [--apply]".into()); }
    let census = duty.walk_census();
    let (mut lines, mut rc) = (Vec::new(), 0);
    // Before the panes are read: the host names a terminal it puts back in a tab by a new handle.
    if let ([seat], true, false) = (targets.as_slice(), flags.contains("--apply"), flags.contains("--all")) {
        match reattach_own(duty, seat, &census) {
            Ok(line) => lines.extend(line),
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat rebind: {seat}: {why}; nothing was bound")),
        }
    }
    let panes = match duty.read_panes() {
        Ok(p) => p,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat rebind: pane list unreadable: {err}")),
    };
    for seat in &targets {
        use crate::wake::rebind::RebindOutcome as R;
        match duty.rebind_seat(seat, &census, &panes, &duty.proc_root, flags.contains("--apply"), || {}) {
            R::Current(l) | R::Rebound(l) | R::Adopted(l) => lines.push(l),
            R::Withheld(l) | R::Refused(l) => { rc = 1; lines.push(l); }
        }
    }
    if rc == 0 { CliAnswer::out(0, lines) } else { CliAnswer::refuse(rc, lines.join("\n")) }
}

/// `fleet seat supervise [--boot] [--apply] [--held] [--continue] [--rerender|--follow-proxies|--set-aside-homes|--render-settings|--render-roles|--render-guides|--render-harness-keys] [seats...]`
/// The hand boot pass's `reattach_orphans`: `seats.reattach_orphans` as the waker's pass reads it, default true as the
/// catalog ships it. The setting's own doc names "the boot pass" among what it gates.
pub(super) fn boot_pass_reattach_orphans(global: &Path) -> bool {
    read_settings_map(global)
        .map(|m| m.get("seats.reattach_orphans").and_then(Value::as_bool))
        .ok()
        .flatten()
        // Unread or absent: the catalog's own default (shipped_fleet.json ships seats.reattach_orphans true). An
        // unreadable map is no reason to reattach nothing while the waker's pass would reattach.
        .unwrap_or(true)
}

pub(super) fn skills_sync(duty: &SeatsDuty, label: &str, apply: bool) -> CliAnswer {
    if skills_hub_dir(&duty.global_dir).is_none() {
        return CliAnswer::refuse(1, format!("{label}: skills hub absent"));
    }
    match seat_homes(duty) {
        Ok(homes) => skills_sync_in(duty, &homes, label, apply),
        Err(err) => CliAnswer::refuse(1, format!("{label}: {err}")),
    }
}

/// The Claude config homes one seat-config pass renders (`seatconfig.claude_homes`, its words read as every start reads
/// them), the homes every seat naming them has set aside (Archived, Retired or Gone; skipped by name), the settings and the
/// user home the words expand against. One census walk serves every leg of the pass.
pub(super) struct SeatHomes {
    pub(super) claude: Vec<(String, PathBuf)>,
    pub(super) aside: BTreeMap<PathBuf, (String, String, Vec<String>)>,
    pub(super) settings: Map<String, Value>,
    pub(super) user_home: PathBuf,
    pub(super) census: crate::census::Census,
}

/// The homes and settings one seat-config pass reads. A fleet settings file that does not read refuses the pass by name:
/// read as empty it dropped shipped defaults, named no home, and answered rc 0 (matching `harness_homes`).
pub(super) fn seat_homes(duty: &SeatsDuty) -> Result<SeatHomes, String> {
    let settings = start_settings_map(&duty.global_dir).map_err(|e| format!("the fleet settings: {e}"))?;
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    let user_home = fleet_home.parent().unwrap_or(fleet_home).to_path_buf();
    let claude: Vec<(String, PathBuf)> = crate::home::config_homes(&setting_words(&settings, crate::home::CLAUDE_HOMES_KEY), fleet_home)
        .into_iter().map(|p| (p.display().to_string(), p)).collect();
    let census = duty.walk_census();
    let vfn = |s: &str| duty.verdict_with(s, &census, &duty.proc_root).ok().map(|(v, _)| (v.state.to_owned(), v.reason));
    let aside = crate::home::set_aside_homes(&duty.register(), &duty.global_dir, Some(&vfn))
        .map_err(|err| format!("set-aside homes: {err}"))?
        .into_iter().map(|(p, h)| (p, (h.state, h.why, h.seats))).collect();
    Ok(SeatHomes { claude, aside, settings, user_home, census })
}

/// Whether the seat register holds at least one enrolled Codex `vendor-cli` seat. Fails closed (false) when the register
/// cannot be read so Fleet never writes into a person's own `~/.codex` without an enrolled Codex seat.
pub(super) fn has_enrolled_codex_seat(duty: &SeatsDuty) -> bool {
    let register = duty.register();
    let Ok(names) = register.names() else { return false };
    names.into_iter().any(|seat| {
        register.get_map(&seat).ok().flatten().is_some_and(|rec| crate::home::vendor_cli_of(&rec) == Some("codex"))
    })
}

/// The skills leg over homes already read ([`skills_sync`], [`seat_homes`]).
pub(super) fn skills_sync_in(duty: &SeatsDuty, homes: &SeatHomes, label: &str, apply: bool) -> CliAnswer {
    let Some(hub) = skills_hub_dir(&duty.global_dir) else {
        return CliAnswer::refuse(1, format!("{label}: skills hub absent"));
    };
    let mut vwords = setting_words(&homes.settings, crate::home::VENDOR_SKILLS_KEY);
    if !has_enrolled_codex_seat(duty) {
        vwords.retain(|w| w.split_once('=').is_none_or(|(cli, _)| cli.trim() != "codex"));
    }
    match crate::home::sync_skills_homes(&homes.claude, &homes.aside, &vwords, &homes.user_home, &hub, duty.global_dir.parent().unwrap_or(&duty.global_dir), apply) {
        Ok(lines) => CliAnswer::out(0, lines),
        Err(err) => CliAnswer::refuse(1, format!("{label}: {err}")),
    }
}

pub(super) fn roles_sync(duty: &SeatsDuty, label: &str, apply: bool) -> CliAnswer {
    match seat_homes(duty) {
        Ok(homes) => roles_sync_in(duty, &homes, None, label, apply),
        Err(err) => CliAnswer::refuse(1, format!("{label}: {err}")),
    }
}

/// The helper recipes one culture renders into a Claude home's `agents/`, for one start ([`roles_for_launch`]) or for every
/// home of a release's pass ([`roles_sync_in`]).
struct RoleRender {
    render: crate::roles::Render,
    /// The same recipes with the fleet's own tool guide left out, for a home whose rules file holds it.
    lean: crate::roles::Render,
    /// That guide's words (`culture.tool_guide`).
    own: String,
    user_home: PathBuf,
    /// None is a dry run: a home's plan is answered and nothing is touched.
    backups: Option<PathBuf>,
}

impl RoleRender {
    /// Ok(None) when the culture carries no role catalog; Err when the catalog is refused or the backups do not resolve.
    fn read(duty: &SeatsDuty, culture: &Path, settings: &Map<String, Value>, apply: bool) -> Result<Option<RoleRender>, String> {
        let prepare = |route| crate::roles::prepare(culture, &duty.global_dir, settings, route);
        let (Some(render), Some(lean)) = (prepare(crate::roles::RECIPE_ROUTE)?, prepare(crate::roles::GUIDE_ROUTE)?) else { return Ok(None) };
        let own = settings.get(crate::guide::TOOL_GUIDE_KEY).and_then(Value::as_str).unwrap_or_default().trim().to_owned();
        let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
        let backups = if apply { Some(config_backups(duty).map_err(|err| format!("the config writer's backups: {err}"))?) } else { None };
        Ok(Some(RoleRender { render, lean, own, user_home: fleet_home.parent().unwrap_or(fleet_home).to_path_buf(), backups }))
    }

    /// One home's recipe folder and what changed (or would) in it, or why the home is refused.
    fn home(&self, cdir: &Path) -> Result<crate::roles::Plan, String> {
        let render = if self.told_by_its_rules(cdir) { &self.lean } else { &self.render };
        let (dir, changes) = crate::roles::plan(cdir, &render.roles, &render.values, &self.user_home)?;
        if let (Some(backups), false) = (&self.backups, changes.is_empty()) { crate::roles::apply(&dir, &changes, backups)?; }
        Ok((dir, changes))
    }

    /// Whether every helper that reads `cdir`'s recipes finds the tool guide in a rules file, read from the file itself. Homes
    /// that link their `agents` share the user's own `~/.claude/agents` (crate::roles::recipe_dir), and that home takes no
    /// guide, so its recipes always carry the words.
    fn told_by_its_rules(&self, cdir: &Path) -> bool {
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let shared = real(&self.user_home.join(".claude"));
        real(cdir) != shared && real(&cdir.join("agents")) != shared.join("agents") && crate::guide::home_says(cdir, &self.own)
    }
}

/// A Claude seat's start renders the helper recipes into its own config home beside its guide, so its first helper starts
/// with the selected culture's brief. A culture that does not resolve, or carries no roles, writes nothing.
pub(super) fn roles_for_launch(duty: &SeatsDuty, record: &Map<String, Value>) -> Result<(), String> {
    let settings = start_settings_map(&duty.global_dir)?;
    let reads = crate::guide::Reads::read(&settings, &duty.global_dir, None);
    let (Some(culture), Some(target)) = (&reads.culture, reads.target(record)?) else { return Ok(()) };
    let Some(render) = RoleRender::read(duty, culture, &settings, true)? else { return Ok(()) };
    render.home(&target.home).map(|_| ())
}

/// One Claude home the roles leg renders: its name in the lines, its folder, and the seats and state that set it aside.
struct RoleHome { name: String, cdir: PathBuf, aside: Option<(String, String, Vec<String>)> }

/// The config homes of the registered Claude seats, native or proxy, that `seatconfig.claude_homes` does not name (it leaves
/// out every proxy seat's home), once per real folder, and a line for each seat whose record or home does not read. A home is
/// set aside only when every seat on it is ([`crate::home::set_aside_of`]); one that is not on disk is left to a start, which
/// makes it.
fn registered_role_homes(duty: &SeatsDuty, homes: &SeatHomes) -> Result<(Vec<RoleHome>, Vec<String>), String> {
    let register = duty.register();
    let reads = crate::guide::Reads::read(&homes.settings, &duty.global_dir, None);
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let listed: std::collections::BTreeSet<PathBuf> = homes.claude.iter().map(|(_, cdir)| real(cdir)).collect();
    type SeatAside = (String, Option<(String, String)>);
    let (mut found, mut lines): (BTreeMap<PathBuf, Vec<SeatAside>>, Vec<String>) = Default::default();
    for seat in register.names().map_err(|err| format!("the seat register: {err}"))? {
        let record = match register.get_map(&seat) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(err) => { lines.push(format!("  REFUSED  {seat}: its seat record does not read: {err}")); continue; }
        };
        if !claude_harness(&record) { continue; }
        let home = match reads.target(&record) {
            Ok(Some(target)) => real(&target.home),
            Ok(None) => continue,
            Err(why) => { lines.push(format!("  REFUSED  {seat}: {why}")); continue; }
        };
        if listed.contains(&home) || !home.is_dir() { continue; }
        let verdict = duty.verdict_with(&seat, &homes.census, &duty.proc_root).ok().map(|(v, _)| (v.state, v.reason));
        let aside = crate::home::set_aside_of(&duty.global_dir, &seat, verdict.as_ref().map(|(s, r)| (*s, Some(r.as_str()))));
        found.entry(home).or_default().push((seat, aside));
    }
    let rows = found.into_iter().map(|(cdir, seats)| {
        let aside = if seats.iter().all(|(_, a)| a.is_some()) { seats[0].1.clone() } else { None };
        RoleHome { name: cdir.display().to_string(), aside: aside.map(|(state, why)| (state, why, seats.into_iter().map(|(s, _)| s).collect())), cdir }
    }).collect();
    Ok((rows, lines))
}

/// The roles leg over homes already read ([`roles_sync`]): each home `seatconfig.claude_homes` names, then every other
/// registered Claude seat's. `release_root` names the newly flipped release tree when called from release activation
/// (`converge_seat_config`), so shipped cultures resolve from that release's own tree.
pub(super) fn roles_sync_in(duty: &SeatsDuty, homes: &SeatHomes, release_root: Option<&Path>, label: &str, apply: bool) -> CliAnswer {
    let Some(culture) = crate::identity::culture_dir(&duty.global_dir, &homes.settings, release_root) else {
        return CliAnswer::refuse(1, format!("{label}: the selected culture does not resolve; no role recipe is rendered"));
    };
    let render = match RoleRender::read(duty, &culture, &homes.settings, apply) {
        Ok(Some(render)) => render,
        Ok(None) => return CliAnswer::out(0, vec![format!("roles: culture {} carries no role catalog", culture.display())]),
        Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")),
    };
    let (registered, unread) = match registered_role_homes(duty, homes) {
        Ok(found) => found,
        Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")),
    };
    let mut lines = vec![format!("roles: {} role(s) from {}", render.render.roles.len(), culture.display())];
    if !render.render.overlay_why.is_empty() {
        lines.push(format!("roles: the overlay's {} did not apply ({}); the catalog's defaults render", crate::roles::ROLE_SECTION, render.render.overlay_why));
    }
    let mut refused = unread.len();
    lines.extend(unread);
    let named = homes.claude.iter().map(|(name, cdir)| {
        let real = std::fs::canonicalize(cdir).unwrap_or_else(|_| cdir.clone());
        RoleHome { name: name.clone(), cdir: cdir.clone(), aside: homes.aside.get(&real).cloned() }
    });
    for RoleHome { name, cdir, aside } in named.chain(registered) {
        if let Some((state, why, seats)) = aside {
            lines.push(format!("  SKIP     {name}: set aside ({state}), not rendered: {why}; seat(s) {}", seats.join(", ")));
            continue;
        }
        match render.home(&cdir) {
            Ok((_, changes)) if changes.is_empty() => lines.push(format!("  OK       {name}")),
            Ok((dir, changes)) => {
                let what: Vec<String> = changes.iter().map(|(leaf, body)| if body.is_none() { format!("remove {leaf}") } else { leaf.clone() }).collect();
                lines.push(format!("  CHANGE   {name}: agents {}: {}", dir.display(), what.join(", ")));
            }
            Err(why) => {
                refused += 1;
                lines.push(format!("  REFUSED  {name}: {why}"));
            }
        }
    }
    CliAnswer::out(i32::from(refused > 0), lines)
}

/// One pass rendering every registered seat's family guide, dry unless `apply`: `fleet seat supervise --render-guides [--apply]` and every green flip ([`super::converge_seat_config`]), so a seat that runs across releases reads the guide of the one selected, not of the one it started under.
pub(super) fn guides_sync(duty: &SeatsDuty, label: &str, apply: bool) -> CliAnswer {
    match seat_homes(duty) {
        Ok(homes) => guides_sync_in(duty, &homes, None, label, apply),
        Err(err) => CliAnswer::refuse(1, format!("{label}: {err}")),
    }
}

/// One rules file the guides leg renders: the seats not set aside whose guide goes in it, each with its record and family,
/// the ones set aside (seat, state, why), and the program's folder a start makes (crate::guide::Target).
#[derive(Default)]
struct GuideFile {
    seats: Vec<(String, Map<String, Value>, String)>,
    aside: Vec<(String, String, String)>,
    home: PathBuf,
}

/// The guides leg over homes already read ([`guides_sync`]), one line per rules file: each register record's guide, rendered
/// by the function a start renders it with (start.rs `GuideRender`) from the culture `release_root` ships (see
/// [`roles_sync_in`]). A seat whose state is Archived, Retired or Gone (a vendor seat that is down reads Gone; its next start
/// renders it) has no say in its file; a file only such seats name is skipped by name. The seats on one file (two on one
/// home, or every seat of a CLI that reads one file on the host) are rendered once when they agree on the guide, and
/// refused, naming each family, when they do not. A culture that does not resolve or read refuses the leg: no guide is written and none is taken away.
///
/// THE GUIDE ONLY. A Claude home's CLAUDE.md loses the guide an older fleet left in it; the rules seed (crate::guide::Seed)
/// stays a start's write, so none is passed. Two files are left to a start: one whose config home is not on disk
/// (a start makes homes, a release does not), and the owner's own rules file (`@~/.claude/CLAUDE.md`), since
/// every seat loads it whatever its family.
pub(super) fn guides_sync_in(duty: &SeatsDuty, homes: &SeatHomes, release_root: Option<&Path>, label: &str, apply: bool) -> CliAnswer {
    let render = match super::start::GuideRender::read(duty, &homes.settings, release_root, apply) {
        Ok(render) => render,
        Err(why) => return CliAnswer::refuse(1, format!("{label}: {why}")),
    };
    let Some(culture) = render.reads.culture.as_deref() else {
        return CliAnswer::refuse(1, format!("{label}: the selected culture does not resolve; every guide is left as it stands"));
    };
    if crate::guide::guides_dir(Some(culture)).is_none() {
        return CliAnswer::refuse(1, format!("{label}: culture {} does not read; every guide is left as it stands", culture.display()));
    }
    let register = duty.register();
    let names = match register.names() {
        Ok(names) => names,
        Err(err) => return CliAnswer::refuse(1, format!("{label}: the seat register: {err}")),
    };
    let mut files: BTreeMap<PathBuf, GuideFile> = BTreeMap::new();
    let (mut lines, mut refused) = (Vec::new(), 0);
    for seat in names {
        let mut record = match register.get_map(&seat) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(err) => {
                refused += 1;
                lines.push(format!("  REFUSED  {seat}: its seat record does not read: {err}"));
                continue;
            }
        };
        record.entry("seat".to_owned()).or_insert_with(|| json!(seat));
        let target = render.reads.target(&record).map(|t| t.filter(|t| t.family.is_some()));
        if matches!(target, Ok(None)) { continue; }
        let verdict = duty.verdict_with(&seat, &homes.census, &duty.proc_root).ok().map(|(v, _)| (v.state, v.reason));
        let aside = crate::home::set_aside_of(&duty.global_dir, &seat, verdict.as_ref().map(|(s, r)| (*s, Some(r.as_str()))));
        match (target, aside) {
            (Ok(None), _) => {}
            (Ok(Some(crate::guide::Target { path, family, home, .. })), aside) => {
                // Two spellings of one home (an estate link and what it names) are one file.
                let file = files.entry(crate::guide::real_place(&path)).or_default();
                match aside {
                    Some((state, why)) => file.aside.push((seat, state, why)),
                    None => {
                        file.home = home;
                        file.seats.push((seat, record, family.unwrap_or_default()));
                    }
                }
            }
            (Err(why), Some((state, _))) => lines.push(format!("  SKIP     {seat}: set aside ({state}), not rendered: {why}")),
            (Err(why), None) => {
                refused += 1;
                lines.push(format!("  REFUSED  {seat}: {why}"));
            }
        }
    }
    for (path, file) in &files {
        let name = path.display();
        let Some((_, record, family)) = file.seats.first() else {
            let (_, state, why) = &file.aside[0];
            let seats: Vec<&str> = file.aside.iter().map(|(s, _, _)| s.as_str()).collect();
            lines.push(format!("  SKIP     {name}: set aside ({state}), not rendered: {why}; seat(s) {}", seats.join(", ")));
            continue;
        };
        let seats = file.seats.iter().map(|(s, _, _)| s.as_str()).collect::<Vec<_>>().join(", ");
        let guide = render.reads.guide_name(family);
        if file.seats.iter().any(|(_, _, f)| f != family && render.reads.guide_name(f) != guide) {
            let each: Vec<String> = file.seats.iter().map(|(s, _, f)| format!("{s} is {f}")).collect();
            refused += 1;
            lines.push(format!("  REFUSED  {name}: its seats do not agree on a family ({}); the file is left alone", each.join(", ")));
            continue;
        }
        if render.reads.owners_rules(path) {
            lines.push(format!("  SKIP     {name}: the owner's own rules file ({}), left to a start; seat(s) {seats}", crate::guide::RULES_IMPORT_DEFAULT));
            continue;
        }
        if !file.home.is_dir() {
            lines.push(format!("  SKIP     {name}: its config home is not on disk, left to a start; seat(s) {seats}"));
            continue;
        }
        match render.render(record, false) {
            Ok(None) => lines.push(format!("  OK       {name}")),
            Ok(Some(wrote)) => {
                let old = if wrote.file_name() == path.file_name() { String::new() } else { format!(", the old one in {} taken out", wrote.display()) };
                lines.push(format!("  CHANGE   {name}: {guide} guide{old}; seat(s) {seats}"));
            }
            Err(why) => {
                refused += 1;
                lines.push(format!("  REFUSED  {name}: {why}; seat(s) {seats}"));
            }
        }
    }
    let said = |key: &str| homes.settings.get(key).and_then(Value::as_str).unwrap_or("");
    let (guide, frame) = (said(crate::guide::TOOL_GUIDE_KEY), said(crate::guide::TOOL_GUIDE_FRAME_KEY));
    use crate::guide::ToolBlock;
    for own in crate::guide::tool_guide_files(&setting_words(&homes.settings, crate::guide::TOOL_GUIDE_FILES_KEY), &render.reads.user_home) {
        match render.keep_tool_guide(&own, guide, frame) {
            Ok(ToolBlock::Unmarked) => {}
            Ok(ToolBlock::Unframed) => lines.push(format!("  UNSET    {}: frame not set ({})", own.display(), crate::guide::TOOL_GUIDE_FRAME_KEY)),
            Ok(ToolBlock::Current) => lines.push(format!("  OK       {}", own.display())),
            Ok(ToolBlock::Changed) => lines.push(format!("  CHANGE   {}: the tool guide between its marks", own.display())),
            Err(why) => {
                refused += 1;
                lines.push(format!("  REFUSED  {}: {why}", own.display()));
            }
        }
    }
    lines.insert(0, format!("guides: {} rules file(s) from {}", files.len(), culture.display()));
    CliAnswer::out(i32::from(refused > 0), lines)
}

/// The harness-keys pass's inputs over this estate (crate::harnesskeys::Want::read): the settings read once and the
/// skills hub.
pub(super) fn harness_want(duty: &SeatsDuty, settings: &Map<String, Value>) -> crate::harnesskeys::Want {
    let mut want = crate::harnesskeys::Want::read(settings, skills_hub_dir(&duty.global_dir));
    if let Some(listing) = &mut want.listing {
        listing.rendered_dir = Some(duty.state_root.join("harness-rendered"));
    }
    if settings.get(crate::harnesskeys::ACCOUNT_COPY_KEY).and_then(Value::as_bool) == Some(true) {
        want.account_question = account_question(duty, settings);
    }
    want
}

/// The homes that keep Claude Code's account question while fleet may answer it (crate::harnesskeys::AccountQuestion): those on a
/// closed account (crate::accountpage::Closed), and those a seat lives on that is homed to a project or named by `autoswitch.account_copy_never`. None
/// while the register, or a list that keeps an account asking, does not read: no home's word changes on a guess.
fn account_question(duty: &SeatsDuty, settings: &Map<String, Value>) -> Option<crate::harnesskeys::AccountQuestion> {
    crate::accountpage::lists_read(|key| settings.get(key).cloned()).ok()?;
    let never = setting_words(settings, crate::accountpage::NEVER_KEY);
    let homed = crate::rehome::homed_projects(settings.get("capacity.homed_pools"));
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let pool_home = crate::rehome::fleet_home(settings.get("accounts.fleet_home_path"), &duty.global_dir).map(|f| real(&f));
    let mut kept = BTreeMap::new();
    for (seat, rec) in duty.records().ok()? {
        let Some(home) = rec.get("config_home").and_then(Value::as_str).filter(|h| !h.trim().is_empty()) else { continue };
        if pool_home.as_deref() == Some(real(Path::new(home)).as_path()) { continue; }
        if rec.get("retired") == Some(&Value::Bool(true)) || matches!(crate::record::archive_live(&duty.global_dir, &seat), Ok((Some(_), None))) { continue; }
        let project = rec.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
        let named = crate::accountpage::never_names(&seat, project, &never)
            .map(|w| format!("seat {seat} lives on it, and autoswitch.account_copy_never names {w}"));
        let why = named.or_else(|| project.and_then(|p| crate::rehome::homed_project(p, &homed))
            .map(|h| format!("seat {seat} lives on it, and its project {h} is homed (capacity.homed_pools)")));
        if let Some(why) = why { kept.insert(real(Path::new(home)), why); }
    }
    let pool_plan = "max".to_owned();
    Some(crate::harnesskeys::AccountQuestion { pool_plan, closed: crate::accountpage::Closed::read(|key| setting_words(settings, key)), kept })
}

pub(super) fn harness_sync(duty: &SeatsDuty, label: &str, apply: bool) -> CliAnswer {
    match harness_homes(duty) {
        Ok(homes) => harness_sync_in(duty, &homes, label, apply),
        Err(err) => CliAnswer::refuse(1, format!("{label}: {err}")),
    }
}

/// The Claude homes one harness-keys pass renders (`seatconfig.claude_homes`, its words read as every start reads them),
/// the homes every seat naming them has set aside (skipped by name), and the settings read once.
pub(super) struct HarnessHomes {
    claude: Vec<(String, PathBuf)>,
    /// Homes only `door.hook_homes` names, the other families' Claude Code: they get the skill listing alone.
    hooked: Vec<(String, PathBuf)>,
    aside: BTreeMap<PathBuf, (String, String, Vec<String>)>,
    settings: Map<String, Value>,
}

/// The homes and settings one pass reads.
fn harness_homes(duty: &SeatsDuty) -> Result<HarnessHomes, String> {
    let settings = start_settings_map(&duty.global_dir).map_err(|e| format!("the fleet settings: {e}"))?;
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    let homes = |key: &str| crate::home::config_homes(&setting_words(&settings, key), fleet_home).into_iter().map(|p| (p.display().to_string(), p));
    let claude: Vec<_> = homes(crate::home::CLAUDE_HOMES_KEY).collect();
    let hooked = homes(crate::seathooks::HOOK_HOMES_KEY).filter(|h| !claude.contains(h) && h.1.join("settings.json").is_file()).collect();
    let census = duty.walk_census();
    let vfn = |s: &str| duty.verdict_with(s, &census, &duty.proc_root).ok().map(|(v, _)| (v.state.to_owned(), v.reason));
    let aside = crate::home::set_aside_homes(&duty.register(), &duty.global_dir, Some(&vfn))
        .map_err(|err| format!("set-aside homes: {err}"))?
        .into_iter().map(|(p, h)| (p, (h.state, h.why, h.seats))).collect();
    Ok(HarnessHomes { claude, hooked, aside, settings })
}

/// The harness-keys leg over homes already read ([`harness_sync`]).
fn harness_sync_in(duty: &SeatsDuty, homes: &HarnessHomes, label: &str, apply: bool) -> CliAnswer {
    let want = harness_want(duty, &homes.settings);
    let backups = if apply {
        match config_backups(duty) {
            Ok(dir) => Some(dir),
            Err(err) => return CliAnswer::refuse(1, format!("{label}: the config writer's backups: {err}")),
        }
    } else {
        None
    };
    let mut lines: Vec<String> = want.notes.iter().map(|n| format!("  NOTE     {n}")).collect();
    let mut refused = 0;
    let listing = want.listing_only();
    for ((name, cdir), want) in homes.claude.iter().map(|h| (h, &want)).chain(homes.hooked.iter().map(|h| (h, &listing))) {
        let real = std::fs::canonicalize(cdir).unwrap_or_else(|_| cdir.clone());
        if let Some((state, why, seats)) = homes.aside.get(&real) {
            lines.push(format!("  SKIP     {name}: set aside ({state}), not rendered: {why}; seat(s) {}", seats.join(", ")));
            continue;
        }
        let done = crate::harnesskeys::plan(&real, want).and_then(|plan| {
            if let Some(backups) = &backups {
                crate::harnesskeys::apply(&plan, want, backups)?;
            }
            Ok(plan)
        });
        match done {
            Ok(plan) if plan.doc.is_none() => lines.push(format!("  OK       {name}")),
            Ok(plan) => lines.push(format!("  CHANGE   {name}: {}", plan.said.join("; "))),
            Err(why) => {
                refused += 1;
                lines.push(format!("  REFUSED  {name}: {why}"));
            }
        }
    }
    CliAnswer::out(i32::from(refused > 0), lines)
}

/// The config writer's backups dir (the one the vendor trust writes name).
pub(super) fn config_backups(duty: &SeatsDuty) -> Result<PathBuf, String> {
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    let rsettings = DutyRecipeSettings { global: &duty.global_dir };
    let vhome = crate::vendor_trust::VendorHome { settings: &rsettings, fleet_home, isolation_root: None };
    vhome.backups_dir().map_err(|e| e.to_string())
}

/// A Claude seat's launch renders the harness keys into its own config home when `seatconfig.claude_homes` names it, so a
/// fresh session starts with them (the skill listing alone in a home only `door.hook_homes` names); dry (`apply` false) it is the doctor's read of how far the home has drifted. Ok(None): the
/// home is one neither setting names; Ok(Some(said)): what was (or would be) written, empty when it already held fleet's keys.
pub(super) fn harness_for_home(duty: &SeatsDuty, cdir: &Path, apply: bool) -> Result<Option<Vec<String>>, String> {
    let settings = start_settings_map(&duty.global_dir)?;
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    let user_home = fleet_home.parent().unwrap_or(fleet_home);
    let expanded = match cdir.to_str() {
        Some("~") => user_home.to_path_buf(),
        Some(s) if s.starts_with("~/") => user_home.join(&s[2..]),
        _ => cdir.to_path_buf(),
    };
    let mut estate_patterns = setting_words(&settings, crate::seathooks::HOOK_HOMES_KEY);
    estate_patterns.extend(setting_words(&settings, crate::home::CLAUDE_HOMES_KEY));
    let estate = crate::home::estate_homes(&estate_patterns, fleet_home);
    let anchored = crate::home::config_dir(&expanded, &estate, user_home).map_err(|e| e.to_string())?;
    let real = std::fs::canonicalize(&anchored).unwrap_or(anchored);
    let named = |key: &str| crate::home::config_homes(&setting_words(&settings, key), fleet_home).contains(&real);
    let want = if named(crate::home::CLAUDE_HOMES_KEY) {
        harness_want(duty, &settings)
    } else if named(crate::seathooks::HOOK_HOMES_KEY) {
        harness_want(duty, &settings).listing_only()
    } else {
        return Ok(None);
    };
    let plan = crate::harnesskeys::plan(&real, &want)?;
    if apply && plan.doc.is_some() {
        crate::harnesskeys::apply(&plan, &want, &config_backups(duty)?)?;
    }
    Ok(Some(plan.said))
}

/// What a seat did when its rest ended ([`SeatsDuty::after_rest`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AfterRest {
    /// Its process was gone, and its relaunch was taken.
    Started,
    /// Its process was gone, and its relaunch was refused: why.
    Refused(String),
    /// It runs and goes on.
    Runs(String),
    /// Another rest stands, or the seat is archived or has no record: it is not this pass's to start.
    Left(String),
    /// Whether it runs, or may run, did not read: nothing was started, and the pass looks again.
    Unread(String),
}

impl AfterRest {
    /// What was found, for the pass's event.
    pub fn found(&self) -> String {
        match self {
            AfterRest::Started => "its process is gone: relaunched".to_owned(),
            AfterRest::Refused(why) => format!("its process is gone, and its relaunch was refused: {why}"),
            AfterRest::Runs(said) => said.clone(),
            AfterRest::Left(why) => format!("left alone: {why}"),
            AfterRest::Unread(why) => format!("not started: {why}"),
        }
    }
    /// What the pass must say: a seat that may be down and was not started.
    pub fn left_down(&self) -> Option<String> { matches!(self, AfterRest::Refused(_) | AfterRest::Unread(_)).then(|| self.found()) }
    pub fn unread(&self) -> bool { matches!(self, AfterRest::Unread(_)) }
}

impl SeatsDuty {
    pub fn render_harness_keys(&self, home: &str) -> Result<String, String> {
        let settings = start_settings_map(&self.global_dir)?;
        let mut full = harness_want(self, &settings);
        let cdir = std::fs::canonicalize(home).map_err(|e| format!("{home}: {e}"))?;
        // The switch's target is the fleet home once the link moves: judged by its account, never kept by a guest seat.
        if let Some(q) = full.account_question.as_mut() { q.kept.remove(&cdir); }
        let want = crate::harnesskeys::Want {
            compaction: full.compaction,
            subagent_ttl: full.subagent_ttl,
            account_question: full.account_question,
            listing: None,
            notes: full.notes.into_iter().filter(|n| !n.starts_with("skill listing ")).collect(),
        };
        let plan = crate::harnesskeys::plan(&cdir, &want)?;
        let notes = if want.notes.is_empty() { String::new() } else { format!(" (note: {})", want.notes.join("; ")) };
        if plan.doc.is_none() {
            return Ok(format!("harness keys: already fleet's on {home}{notes}"));
        }
        crate::harnesskeys::apply(&plan, &want, &config_backups(self)?)?;
        Ok(format!("harness keys: rendered onto {home} ({}){notes}", plan.said.join("; ")))
    }
}

const SKILLS_USAGE: &str = "usage: fleet skills [dupes | sync [--apply]]";

fn skills_census(duty: &SeatsDuty, dupes: bool) -> CliAnswer {
    let smap = start_settings_map(&duty.global_dir).unwrap_or_default();
    let patterns = setting_words(&smap, crate::home::RULES_HOMES_KEY);
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    let user_home = fleet_home.parent().unwrap_or(fleet_home);
    match crate::home::skills_census(user_home, Some((&patterns, fleet_home))) {
        Ok((skills, bad)) => CliAnswer::out(0, if dupes { crate::home::dupes_lines(&skills, &bad) } else { crate::home::census_lines(&skills, &bad) }),
        Err(err) => CliAnswer::refuse(1, format!("fleet skills: {err}")),
    }
}

pub(super) fn skills_verb(duty: &SeatsDuty, call: &Call<'_>, args: &[String]) -> CliAnswer {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return CliAnswer::out(0, vec![SKILLS_USAGE.to_owned()]);
    }
    match args.first().map(String::as_str) {
        Some("sync") => {
            let stray: Vec<&str> = args[1..].iter().map(String::as_str).filter(|a| *a != "--apply").collect();
            if !stray.is_empty() {
                return CliAnswer::refuse(2, format!("fleet skills sync: unexpected {}\n{SKILLS_USAGE}", stray.join(" ")));
            }
            let apply = args.len() > 1;
            if let (true, Err(denied)) = (apply, require_manage(duty, call, "fleet skills sync --apply", None)) {
                return denied;
            }
            skills_sync(duty, "fleet skills sync", apply)
        }
        Some(cut @ ("usage" | "triggers" | "restore")) => {
            CliAnswer::refuse(2, format!("fleet skills {cut}: removed subcommand\n{SKILLS_USAGE}"))
        }
        None | Some("dupes") if args.len() <= 1 => skills_census(duty, !args.is_empty()),
        _ => CliAnswer::refuse(2, format!("fleet skills: unknown verb '{}' ({})", args.join(" "), &SKILLS_USAGE["usage: ".len()..])),
    }
}

fn t3_thread_of(record: &Map<String, Value>) -> Option<&str> {
    if let Some(tid) = record.get("t3_thread_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(tid);
    }
    if record.get("pane_host").and_then(Value::as_str) == Some("t3") {
        return record.get("handle").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    }
    None
}

impl SeatsDuty {
    /// Arm the host-side waiter for one T3 seat. None when the record names no T3 thread.
    pub(crate) fn ensure_t3_waiter(&self, seat: &str, record: &Map<String, Value>) -> Option<Result<String, String>> {
        let tid = t3_thread_of(record)?;
        let Ok(mut map) = self.t3_waiters.lock() else {
            return Some(Err(format!("t3-waiter {seat}: lock poisoned")));
        };
        if map.get(seat).is_some_and(|h| h.thread_id() == tid && h.is_running()) {
            return Some(Ok(format!("t3-waiter {seat}: running for thread {tid}")));
        }
        let hs = crate::duty::settings::DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let cfg = match crate::host::t3_waiter::T3WaiterConfig::from_settings(&hs, seat, tid) {
            Ok(c) => c,
            Err(e) => return Some(Err(format!("t3-waiter {seat}: {e}"))),
        };
        match crate::host::t3_waiter::start_waiter(cfg) {
            Ok(handle) => {
                if let Some(old) = map.insert(seat.to_owned(), handle) {
                    old.stop();
                }
                Some(Ok(format!("t3-waiter {seat}: armed for thread {tid}")))
            }
            Err(e) => Some(Err(format!("t3-waiter {seat}: {e}"))),
        }
    }

    /// Arm waiters for the named seats and stop a named one that is archived, rested or no T3 seat any more, and any one whose
    /// seat is gone. A waiter of a seat not named here, or whose record does not read, runs on: neither says its seat went away.
    pub(crate) fn reconcile_t3_waiters(&self, seats: &[String]) -> Vec<String> {
        let reg = self.register();
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        let (mut stale, mut lines) = (BTreeSet::new(), Vec::new());
        for seat in seats {
            let Ok(Some(record)) = reg.get_map(seat) else { continue };
            let archived = matches!(crate::record::archive_live(&self.global_dir, seat), Ok((Some(_), _)));
            let rested = crate::wake::policy::rest_facts(&crate::wake::read::rest_record(&self.global_dir, seat), now, &crate::wake::rest::owner_names(&self.global_dir)).0.truthy();
            if archived || rested || t3_thread_of(&record).is_none() {
                stale.insert(seat.clone());
                continue;
            }
            if let Some(res) = self.ensure_t3_waiter(seat, &record) {
                match res {
                    Ok(line) | Err(line) => lines.push(line),
                }
            }
        }
        if let Ok(mut map) = self.t3_waiters.lock() {
            map.retain(|seat, waiter| {
                let keep = !stale.contains(seat) && !matches!(reg.get_map(seat), Ok(None));
                if !keep { waiter.stop(); }
                keep
            });
        }
        lines
    }
}

/// `fleet seat supervise --remove-hooks HOME... [--apply]`: fleet's hooks taken out of each named Claude home's
/// settings.json, the user's own kept; dry unless `apply`. A home `door.hook_homes` still names gets them back at the next
/// release or repair, so the answer says so.
fn remove_hooks(duty: &SeatsDuty, homes: &[String], apply: bool) -> CliAnswer {
    const VERB: &str = "fleet seat supervise --remove-hooks";
    if homes.is_empty() || homes.iter().any(|home| !Path::new(home).is_absolute()) {
        return CliAnswer::refuse(2, format!("usage: {VERB} HOME... [--apply]   (HOME: the full path of a Claude settings folder, such as ~/.claude)"));
    }
    let settings = match start_settings_map(&duty.global_dir) {
        Ok(settings) => settings,
        Err(err) => return CliAnswer::refuse(1, format!("{VERB}: the fleet settings: {err}")),
    };
    let backups = match apply.then(|| config_backups(duty)).transpose() {
        Ok(dir) => dir,
        Err(err) => return CliAnswer::refuse(1, format!("{VERB}: the config writer's backups: {err}")),
    };
    let kept = crate::home::config_homes(&setting_words(&settings, crate::seathooks::HOOK_HOMES_KEY), duty.global_dir.parent().unwrap_or(&duty.global_dir));
    let (mut lines, mut rc) = (Vec::new(), 0);
    for home in homes {
        match crate::seathooks::remove_hooks(Path::new(home), backups.as_deref()) {
            Ok(0) => lines.push(format!("  OK       {home}: holds no hook of fleet's")),
            Ok(n) if apply => lines.push(format!("  CHANGE   {home}: {n} hook(s) of fleet's taken out")),
            Ok(n) => lines.push(format!("  CHANGE   {home}: {n} hook(s) of fleet's would be taken out (--apply does it)")),
            Err(why) => { rc = 1; lines.push(format!("  REFUSED  {home}: {why}")); }
        }
        if std::fs::canonicalize(home).is_ok_and(|real| kept.contains(&real)) {
            lines.push(format!("  NOTE     {home}: {} names it, so fleet puts them back; take it out of that setting first", crate::seathooks::HOOK_HOMES_KEY));
        }
    }
    CliAnswer::out(rc, lines)
}

/// The `fleet seat supervise` flags that act on the seats it names and on no other.
const OWN_SEAT_FLAGS: [&str; 8] = ["--apply", "--held", "--json", "--no-verdict", "--continue", "--rerender", "--follow-proxies", "--render-settings"];

/// Every flag `fleet seat supervise` reads. One list, read by the parser and by the usage below, so a flag added here
/// cannot leave the usage behind: `seat_usage_lists_what_is_served.rs` checks each one is named there.
pub const SUPERVISE_FLAGS: [&str; 15] = [
    "--boot", "--apply", "--held", "--json", "--skills-sync", "--continue", "--rerender", "--follow-proxies", "--set-aside-homes",
    "--no-verdict", "--render-settings", "--render-roles", "--render-guides", "--render-harness-keys", "--remove-hooks",
];

const SUPERVISE_USAGE: &str = "usage: fleet seat supervise [FLAGS] [seats...]\n  FLAGS: --boot --apply --held --json --skills-sync --continue --rerender --follow-proxies --set-aside-homes --no-verdict --render-settings --render-roles --render-guides --render-harness-keys --remove-hooks";

pub(super) fn seat_supervise(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &SUPERVISE_FLAGS) {
        Scan::Words(words, flags) => (words, flags),
        Scan::Unknown(flag) => {
            return CliAnswer::refuse(2, format!("fleet seat supervise: {flag} is not a flag it takes\n{SUPERVISE_USAGE}"));
        }
        Scan::Help => return CliAnswer::refuse(2, SUPERVISE_USAGE.to_owned()),
    };
    let (held, apply) = (flags.contains("--held"), flags.contains("--apply"));
    // One gate for every flag: a call that writes a home, a proxy or a record, starts a seat or types into a pane needs
    // `seats.manage`. `--apply` makes any of them write; the four after it act without it (`--remove-hooks` reads any file
    // named to it). The rest only read. A seat that names only itself repairs its own pane, record and proxy without it,
    // under the flags that act on the named seats alone; any other flag reaches every seat or home, whoever is named.
    if ["--apply", "--continue", "--follow-proxies", "--render-settings", "--remove-hooks"].iter().any(|flag| flags.contains(*flag)) {
        let named_alone = flags.iter().all(|flag| OWN_SEAT_FLAGS.contains(&flag.as_str()));
        let own = call.caller_text("name").filter(|name| named_alone && !words.is_empty() && words.iter().all(|word| word == name));
        if let Err(mut denied) = require_manage(duty, call, "fleet seat supervise", own) {
            if let (2, true, Some(name), Some(note)) = (denied.rc, named_alone, call.caller_text("name"), denied.notes.last_mut()) {
                note.push_str(&format!("; naming only your own seat, {name}, needs none"));
            }
            return denied;
        }
    }
    if flags.contains("--skills-sync") {
        return skills_sync(duty, "fleet seat supervise --skills-sync", apply);
    }
    if flags.contains("--remove-hooks") {
        return remove_hooks(duty, &words, apply);
    }
    if flags.contains("--render-harness-keys") {
        return harness_sync(duty, "fleet seat supervise --render-harness-keys", apply);
    }
    if flags.contains("--render-roles") {
        return roles_sync(duty, "fleet seat supervise --render-roles", apply);
    }
    if flags.contains("--render-guides") {
        return guides_sync(duty, "fleet seat supervise --render-guides", apply);
    }
    let register = duty.register();
    let every = words.is_empty();
    let members: Vec<String> = if !every { words } else { match register.names() { Ok(names) => names.into_iter().collect(), Err(err) => return CliAnswer::refuse(1, format!("fleet seat supervise: the register did not read: {err}")) } };
    let census = duty.walk_census();
    if flags.contains("--set-aside-homes") {
        let vfn = |s: &str| duty.verdict_with(s, &census, &duty.proc_root).ok().map(|(v, _)| (v.state.to_owned(), v.reason));
        let lookup: Option<crate::home::VerdictFn<'_>> = (!flags.contains("--no-verdict")).then_some(&vfn as crate::home::VerdictFn<'_>);
        let homes = match crate::home::set_aside_homes(&register, &duty.global_dir, lookup) {
            Ok(h) => h,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat supervise --set-aside-homes: {err}")),
        };
        if flags.contains("--json") {
            let map: Map<String, Value> = homes.into_iter().map(|(p, crate::home::SetAsideHome { state, why, seats })| (p.to_string_lossy().into_owned(), json!({"state": state, "why": why, "seats": seats}))).collect();
            return CliAnswer::out(0, vec![json!({"homes": map}).to_string()]);
        }
        return CliAnswer::out(0, homes.into_iter().map(|(p, h)| format!("  SKIP     {}: set aside ({}), not rendered: {}; seat(s) {}", p.display(), h.state, crate::pytext::one_line(&h.why), h.seats.join(", "))).collect());
    }
    if flags.contains("--rerender") || flags.contains("--follow-proxies") || flags.contains("--render-settings") {
        let (mut rows_json, mut lines) = (Vec::new(), Vec::new());
        for seat in &members {
            let Ok(Some(mut rec)) = register.get_map(seat) else { continue };
            rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
            let v = duty.verdict_with(seat, &census, &duty.proc_root).ok().map(|(v, _)| (v.state, v.reason));
            let v_ref = v.as_ref().map(|(s, r)| (*s, Some(r.as_str())));
            let ensure = duty.proxy_ensure.as_deref();
            let (row, emitted) = if flags.contains("--follow-proxies") {
                let Ok(mut latch) = duty.proxy_aside.lock() else { return CliAnswer::refuse(1, "proxy follow latch poisoned".into()); };
                match latch.step(&rec, &duty.global_dir, ensure, duty.proxy_plan_ref(), v_ref) { Ok((r, e)) => (r, Some(e)), Err(err) => return CliAnswer::refuse(1, format!("fleet seat supervise --follow-proxies: {err}")) }
            } else if flags.contains("--rerender") {
                let row = if apply { crate::home::rerender_proxy(&rec, &duty.global_dir, v_ref, ensure) } else { Ok(crate::home::plan_proxy(&rec, &duty.global_dir, v_ref, duty.proxy_plan_ref(), None)) };
                match row { Ok(r) => (r, None), Err(err) => return CliAnswer::refuse(1, format!("fleet seat supervise --rerender: {err}")) }
            } else {
                match crate::home::render_seat(&rec, &duty.global_dir, v_ref, true) { Ok(r) => (r, None), Err(err) => return CliAnswer::refuse(1, format!("fleet seat supervise --render-settings: {err}")) }
            };
            lines.push(crate::home::render_line(&row));
            let mut obj = json!({"seat": row.seat, "action": row.action, "state": row.state, "why": row.why});
            if let Some(e) = emitted { obj["emitted"] = json!(e); }
            rows_json.push(obj);
        }
        return CliAnswer::out(0, if flags.contains("--json") { vec![json!({"apply": apply, "rows": rows_json}).to_string()] } else { lines });
    }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    if flags.contains("--continue") {
        let rsettings = DutyRecipeSettings { global: &duty.global_dir };
        let (mut watcher, mut lines) = (crate::health::WallWatcher::default(), Vec::new());
        for seat in &members {
            let Ok(Some(record)) = register.get_map(seat) else { continue };
            let Some(handle) = record.get("handle").and_then(Value::as_str) else { continue };
            // The pane is on the host its record names, which need not be this box's default.
            let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "supervise --continue") {
                Ok(host) => host,
                Err(why) => { lines.push(format!("{seat}: held - {why}")); continue; }
            };
            let host_name = host.name().to_owned();
            let Ok(tail) = host.tail(handle, 200) else { continue };
            let (word, why) = duty.own_wall(seat, &record, &rsettings, now).map_or_else(
                || crate::health::pane_line_state(&record, &rsettings, &tail, now), |wall| crate::health::own_wall_state(&wall));
            let meter = |window: &str| duty.meter_reset(seat, &record, window, now);
            let _ = watcher.observe(seat, &record, &rsettings, &tail, now, Some(&meter));
            if word == crate::state::LINE_REFUSING { lines.push(format!("{seat}: walled - {why}")); continue; }
            let (mut ledger, clock) = (crate::wake::panewake::Ledger::default(), std::cell::Cell::new(now));
            let holds = DutyHolds { duty, register: &register, now: None, asking: None };
            let outcome = crate::wake::panewake::continue_pane(
                seat, &record, &|| register.get_map(seat).ok().flatten(), &host_name, handle,
                &|r| r.get("handle").and_then(Value::as_str).map(|h| (host_name.clone(), h.to_owned())),
                &|_| {
                    let facts = duty.verdict_with_fresh_panes(seat)?.1;
                    let of = |key: &str| facts.details.get(key).cloned().unwrap_or_default();
                    // A pane whose CLI is gone, or did not read, takes no line: it may be a shell's.
                    if facts.program.as_word() != Some(crate::state::RUNNING) { return Ok(("not-running".to_owned(), of("program"))); }
                    Ok((facts.turn.as_word().unwrap_or("unknown").to_owned(), of("turn")))
                }, Some(&holds), host.as_ref(), &rsettings, &mut ledger,
                "Continue where you left off.", &format!("seat-health-continue/{seat}@{}", now as i64),
                &mut || clock.get(), &mut |dt| { clock.set(clock.get() + dt); std::thread::sleep(fleetd_infra::time::safe_duration_secs(dt)); },
                Some(duty.global()),
            );
            lines.push(format!("{seat}: {} - {}", outcome.status, outcome.why));
        }
        return CliAnswer::out(0, lines);
    }
    let boot_apply = apply && !held && flags.contains("--boot");
    let mut pre_lines = if every && apply && !held && !boot_apply { duty.lost_relaunches(call) } else { Vec::new() };
    if apply && !held {
        pre_lines.extend(duty.reconcile_t3_waiters(&members));
    }
    let boot = match crate::waketick::host_boot_id() {
        Some(id) => id,
        None if boot_apply => return CliAnswer::refuse(1, "fleet seat supervise: this boot id did not read; no seats started".into()),
        None => "unknown-boot".into(),
    };
    let btime = crate::waketick::host_btime();
    let panes = match duty.read_panes() {
        Ok(p) => p,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat supervise: pane list unreadable: {err}")),
    };
    let cfg = crate::wake::boot::PassConfig {
        btime,
        now,
        resume_tries_per_boot: duty.boot_resume_tries(),
        reattach_orphans: boot_pass_reattach_orphans(&duty.global_dir),
        held: held || (boot_apply && crate::waketick::held(&duty.global_dir, btime)),
        has_drain_manifest: false,
    };
    struct LiveHooks<'a, 'c> { duty: &'a SeatsDuty, call: &'a Call<'c>, census: crate::census::Census, panes: Vec<crate::wake::rebind::PaneInfo>, members: &'a [String], now: f64, apply: bool, rebind_notes: Vec<String>, adopted: BTreeSet<String> }
    impl crate::wake::boot::PassHooks for LiveHooks<'_, '_> {
        fn rebind(&mut self, _by: &str) {
            use crate::wake::rebind::RebindOutcome as R;
            let mut changed = false;
            for seat in self.members {
                match self.duty.rebind_seat(seat, &self.census, &self.panes, &self.duty.proc_root, self.apply, || {}) {
                    R::Adopted(msg) => { self.rebind_notes.push(msg); if self.apply { self.adopted.insert(seat.clone()); changed = true; } }
                    R::Rebound(msg) => { self.rebind_notes.push(msg); if self.apply { changed = true; } }
                    R::Withheld(msg) => self.rebind_notes.push(msg),
                    R::Current(_) | R::Refused(_) => {}
                }
            }
            if changed { self.census = self.duty.walk_census(); }
        }
        fn eval_seat(&mut self, seat: &str) -> crate::wake::boot::SeatEval {
            let rest_ref = crate::wake::boot::rest_gate(&crate::wake::read::rest_record(&self.duty.global_dir, seat), self.now, &crate::wake::rest::owner_names(&self.duty.global_dir));
            if self.adopted.contains(seat) {
                return crate::wake::boot::SeatEval { has_record: true, record_error: None, state: crate::state::WORKING.into(), state_reason: "adopted live process in this pass".into(), resume_refusal: rest_ref, drain_rest: None };
            }
            match self.duty.boot_eval(seat, &self.census) {
                Ok((state, why)) => crate::wake::boot::SeatEval { has_record: true, record_error: None, state, state_reason: why, resume_refusal: rest_ref, drain_rest: None },
                Err(e) => crate::wake::boot::SeatEval { has_record: false, record_error: Some(e), state: crate::state::UNKNOWN.into(), state_reason: String::new(), resume_refusal: rest_ref, drain_rest: None },
            }
        }
        /// The boot pass resumes a Crashed member through `fleet seat resume`: its saved session, its record's worktree and the default first turn, under resume's own rest and live checks.
        fn start_seat(&mut self, seat: &str) -> Result<String, String> {
            if !self.apply { return Err("refused: start_seat requires --apply".into()); }
            resume_for_boot(self.duty, self.call, seat)
        }
        fn prove_live(&mut self, seat: &str) -> Result<(), String> {
            let fresh = self.duty.walk_census();
            match self.duty.verdict_with(seat, &fresh, &self.duty.proc_root) {
                Ok((_, f)) if f.program == crate::Fact::word(crate::state::RUNNING) => Ok(()),
                _ => Err("no live process observed after start".into()),
            }
        }
    }
    let mut hooks = LiveHooks { duty, call, census, panes, members: &members, now, apply, rebind_notes: Vec::new(), adopted: BTreeSet::new() };
    let rows = if boot_apply {
        let orca = crate::waketick::orca_service_start_live();
        match crate::waketick::boot_acts(duty, &boot, orca.as_deref(), &cfg, &members, &mut hooks) {
            Ok(step) => { pre_lines.push(step.reading); step.rows }
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat supervise: the boot return could not advance ({why})")),
        }
    } else {
        crate::wake::boot::run_pass_with_mode(&duty.global_dir, &boot, if apply { "hand" } else { "boot" }, &cfg, apply, &members, &mut hooks)
    };
    pre_lines.extend(hooks.rebind_notes);
    pre_lines.extend(rows.iter().map(|r| format!("{}: {:?} - {}", r.seat, r.action, r.why)));
    CliAnswer::out(0, pre_lines)
}

const RERENDER_USAGE: &str = "usage: fleet seat rerender <seat>|--all [--hooks] [--apply] [--json]";

fn render_row_json(row: &crate::home::RenderRow) -> Value {
    let mut obj = json!({"seat": row.seat, "action": row.action, "why": row.why});
    if let Some(state) = &row.state {
        obj["state"] = json!(state);
    }
    obj
}

fn seat_rerender_hooks(duty: &SeatsDuty, register: &Register, words: &[String], every: bool, act: bool, as_json: bool) -> CliAnswer {
    let members: Vec<String> = if every {
        let own = match register.own_names() {
            Ok(names) => names,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat rerender --hooks: the register did not read: {err}")),
        };
        own.into_iter()
            .filter(|seat| {
                register.get_map(seat).ok().flatten()
                    .and_then(|rec| rec.get("harness").and_then(Value::as_str).map(str::to_owned))
                    .is_some_and(|h| matches!(h.as_str(), crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY | crate::recipe::VENDOR_CLI))
            })
            .collect()
    } else if !words.is_empty() {
        words.to_vec()
    } else {
        return CliAnswer::refuse(2, "fleet seat rerender --hooks: name a seat or --all".into());
    };
    let census = duty.walk_census();
    let settings = if !act { read_settings_map(&duty.global_dir).unwrap_or_default() } else { Map::new() };
    let (mut rows_json, mut lines) = (Vec::new(), Vec::new());
    let mut worst = 0;
    for seat in &members {
        let mut rec = match register.get_map(seat) {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                let row = crate::home::RenderRow { seat: seat.clone(), action: "unknown".into(), state: None, why: "no such seat".into() };
                worst = 1;
                lines.push(crate::home::render_line(&row));
                rows_json.push(render_row_json(&row));
                continue;
            }
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat rerender --hooks: the register did not read {seat}: {err}")),
        };
        rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
        let v = duty.verdict_with(seat, &census, &duty.proc_root).ok().map(|(v, _)| (v.state, v.reason));
        let v_ref = v.as_ref().map(|(s, r)| (*s, Some(r.as_str())));
        let mut row = match crate::home::render_seat(&rec, &duty.global_dir, v_ref, act) {
            Ok(row) => row,
            Err(err) => crate::home::RenderRow { seat: seat.clone(), action: "refused".into(), state: None, why: err.to_string() },
        };
        if row.action == "would-render" {
            row.why = format!("{}; dials {}", row.why, start::socket_for(&duty.state_root, &settings, seat));
        }
        if matches!(row.action.as_str(), "unknown" | "refused") {
            worst = 1;
        }
        lines.push(crate::home::render_line(&row));
        rows_json.push(render_row_json(&row));
    }
    if as_json {
        return CliAnswer::out(worst, vec![json!({"apply": act, "hooks": true, "rows": rows_json}).to_string()]);
    }
    let head = format!(
        "fleet seat rerender --hooks: {} seat(s){}",
        lines.len(),
        if act { "" } else { " (a plan; --apply renders each settings file)" }
    );
    let mut all = vec![head];
    all.append(&mut lines);
    CliAnswer::out(worst, all)
}

pub(super) fn seat_rerender(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--all", "--apply", "--json", "--dry-run", "--hooks"]) {
        Scan::Words(words, flags) => (words, flags),
        Scan::Help => return CliAnswer::refuse(2, RERENDER_USAGE.into()),
        Scan::Unknown(what) => return CliAnswer::refuse(2, format!("fleet seat rerender: unknown flag {what}; {RERENDER_USAGE}")),
    };
    if words.len() > 1 {
        return CliAnswer::refuse(2, RERENDER_USAGE.into());
    }
    let act = flags.contains("--apply") && !flags.contains("--dry-run");
    let register = duty.register();
    if flags.contains("--hooks") {
        return seat_rerender_hooks(duty, &register, &words, flags.contains("--all"), act, flags.contains("--json"));
    }
    let members: Vec<String> = if flags.contains("--all") {
        let own = match register.own_names() {
            Ok(names) => names,
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat rerender: the register did not read: {err}")),
        };
        own.into_iter()
            .filter(|seat| register.get_map(seat).ok().flatten()
                .and_then(|rec| rec.get("harness").and_then(Value::as_str).map(str::to_owned))
                .is_some_and(|harness| harness == crate::recipe::CLAUDE_PROXY))
            .collect()
    } else if !words.is_empty() {
        words
    } else {
        return CliAnswer::refuse(2, "fleet seat rerender: name a seat or --all".into());
    };
    let census = duty.walk_census();
    let (mut rows_json, mut lines) = (Vec::new(), Vec::new());
    let mut worst = 0;
    for seat in &members {
        let mut rec = match register.get_map(seat) {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                let row = crate::home::RenderRow { seat: seat.clone(), action: "unknown".into(), state: None, why: "no such seat".into() };
                worst = 1;
                lines.push(crate::home::render_line(&row));
                rows_json.push(render_row_json(&row));
                continue;
            }
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat rerender: the register did not read {seat}: {err}")),
        };
        rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
        let v = duty.verdict_with(seat, &census, &duty.proc_root).ok().map(|(v, _)| (v.state, v.reason));
        let v_ref = v.as_ref().map(|(s, r)| (*s, Some(r.as_str())));
        let row = if act {
            crate::home::rerender_proxy(&rec, &duty.global_dir, v_ref, duty.proxy_ensure.as_deref())
        } else {
            Ok(crate::home::plan_proxy(&rec, &duty.global_dir, v_ref, duty.proxy_plan_ref(), None))
        };
        match row {
            Ok(row) => {
                if crate::home::RERENDER_FAILED.contains(&row.action.as_str()) { worst = 1; }
                lines.push(crate::home::render_line(&row));
                rows_json.push(render_row_json(&row));
            }
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat rerender: {err}")),
        }
    }
    if flags.contains("--json") {
        return CliAnswer::out(worst, vec![json!({"apply": act, "rows": rows_json}).to_string()]);
    }
    let head = format!(
        "fleet seat rerender: {} seat(s){}",
        lines.len(),
        if act { "" } else { " (a plan; --apply renders each proxy's config)" }
    );
    let mut all = vec![head];
    all.append(&mut lines);
    CliAnswer::out(worst, all)
}

/// `seats.rearm_listening_s`'s shipped default (settings/shipped_fleet.json; this crate reads the host
/// overrides file directly, as `seats.beaconless_grace_s` does).
pub(super) const REARM_LISTENING_DEFAULT_S: f64 = 60.0;

const STOP_USAGE: &str = "usage: fleet seat stop <seat> [--reason R] [--force] [--dry-run]\n  Over running helpers it is refused once, naming them; --force cuts them, and its next start names each.";

const EARLY_SELF_STOP_S: f64 = 600.0;

// writes: fleet's own
pub(super) fn seat_stop(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match seatset::parse(rest, &["--reason"], &["--dry-run", "--force"]) {
        seatset::Parsed::Words(w, f) if w.len() == 1 => (w, f),
        seatset::Parsed::NotServed(note) => return seatset::not_served(note),
        _ => return CliAnswer::refuse(2, STOP_USAGE.into()),
    };
    let seat = words[0].as_str();
    let record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat stop: unknown seat '{seat}'")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat stop: the register did not read: {err}")),
    };
    if let Err(denied) = require_act(duty, call, "fleet seat stop", "stop", seat, &record, &Beyond::default()) { return denied; }
    let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
    let reason = flags.get("--reason").and_then(Option::as_deref).map(|why| format!(" --reason {}", crate::recipe::quote(why))).unwrap_or_default();
    let cuts = match helpers_at_end(duty, call, seat, &record, "stop", flags.contains_key("--force"), &format!("fleet seat stop {seat}{reason} --force")) {
        Ok(cuts) => cuts,
        Err(refused) => return CliAnswer::refuse(1, refused),
    };
    // Said first and never a refusal: what else ends with it, so that it can be taken up again.
    let ends: Vec<String> = ends_with(duty, seat, &record, &duty.walk_census()).map(|what| format!("fleet seat stop: {seat}: {what}")).into_iter().chain(cuts).collect();
    let told = move |line: String| CliAnswer::out(0, ends.iter().cloned().chain([line]).collect());
    if !flags.contains_key("--force") && call.caller.and_then(|c| c.get("name")).and_then(Value::as_str) == Some(seat) {
        if let Some(mark) = crate::record::test_mark(&record) {
            let now = crate::record::now_epoch();
            if mark.until - now > EARLY_SELF_STOP_S {
                let end = super::start::test_end_words(&super::settings::start_settings_map(&duty.global_dir).unwrap_or_default(), mark.until, now);
                return told(format!("fleet seat stop: {seat} was not stopped: your test ends {end}; done early? `fleet seat stop {seat} --reason WHY --force`"));
            }
        }
    }
    if flags.contains_key("--dry-run") {
        return told(format!("fleet seat stop {seat}: would end pane {}", handle.unwrap_or("None")));
    }
    // Hold the seat across pane shutdown and writing STOPPED so Tick::alone or a concurrent start cannot race in.
    let held = match duty.hold_start(seat, &format!("{}{}", super::start::STOPS, call.caller_text("name").unwrap_or("caller"))) {
        Ok(held) => held,
        Err(holder) => return CliAnswer::refuse(1, format!("fleet seat stop: refusing to stop {seat}: {}; nothing was stopped", super::start::held_by(seat, &holder))),
    };
    // Its process is waited on up to the relaunch exit wait, past a request's deadline: answered by the deadline.
    let pending = told(format!("fleet seat stop: {seat}: its stop started (its pane is closed and its process waited on up to {}s), and it was still running when this answer was due, so it runs on in fleetd. Its outcome goes to {}", duty.timings.relaunch_now_exit_s.unwrap_or(crate::relaunchstop::NOW_EXIT_DEFAULT_S) as i64, duty.state_root.join("seats").join(format!("{seat}.relaunch.log")).display()));
    let seat_o = seat.to_owned();
    let mut mark = json!({"by": call.caller_text("name").unwrap_or("an unnamed caller")});
    if let Some(why) = flags.get("--reason").and_then(Option::as_deref) { mark["reason"] = json!(why); }
    let sweep_files = call.caller_text("name") == Some("expert-expire")
        && flags.contains_key("--force")
        && flags.get("--reason").and_then(Option::as_deref) == Some("the expert's time ran out");
    answer_by_deadline(duty, call.deadline, seat, "fleet seat stop", pending, move |duty| {
        let _held = held;
        let (ended, left) = match end_seat_pane(duty, &seat_o, &record, "stop", &|| Ok(()), sweep_files) {
            Ok(ended) => (ended.is_some(), ended.unwrap_or_default()),
            Err(why) => return CliAnswer::refuse(1, why),
        };
        // What the state reads later: somebody meant this seat to be down (crate::wake::rest::STOPPED).
        let marked_before = crate::wake::rest::stop_words(&record).is_some();
        if !ended && marked_before {
            return seatset::unchanged(&format!("fleet seat stop {seat_o}"), "stopped (no pane and no process)");
        }
        let mut mark = mark.clone();
        mark["at"] = json!(crate::record::epoch_ts(crate::record::now_epoch()));
        if let Err(err) = duty.register().update_map(&seat_o, |current| { current.insert(crate::wake::rest::STOPPED.into(), mark); true }) {
            return CliAnswer::refuse(1, format!("fleet seat stop: {seat_o} is stopped, but that it was stopped on purpose could not be written ({err}), so its state may read Crashed; run it again"));
        }
        // A stopped seat never comes back through a relaunch queued before the stop — the down's own rule
        // (duty/downup.rs): the stop removes the queue here, and the waker's look drops one that outlives it
        // (duty/relaunch.rs `queued_step`).
        let queue_path = crate::relaunchqueue::path(&duty.state_root.join("seats"), &seat_o);
        let dropped = if queue_path.exists() { Some(std::fs::remove_file(&queue_path).map_err(|e| e.to_string())) } else { None };
        let mut answer = told(if ended { format!("fleet seat stop: {seat_o} stopped") } else { format!("fleet seat stop: {seat_o} had no pane and no process; it is marked stopped") });
        answer.lines.extend(left.into_iter().map(|said| format!("fleet seat stop: {seat_o}: {said}")));
        answer.lines.extend(dropped.map(|dropped| match dropped {
            Ok(()) => format!("fleet seat stop: {seat_o}: its queued relaunch was removed"),
            Err(e) => format!("fleet seat stop: {seat_o}: its queued relaunch would not remove ({e}), so the seat waker's look drops it, or remove {} by hand", queue_path.display()),
        }));
        answer
    })
}

/// What a stop of `seat` ends besides the seat ([`crate::seatmem::what_ends`] over the processes it would end): its open tool
/// calls and helpers, or that they did not read. None when nothing runs in it.
fn ends_with(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census) -> Option<String> {
    let pids = crate::relaunchstop::would_end(seat, record, census, &duty.proc_root);
    let what = if pids.is_empty() { Vec::new() } else { crate::seatmem::what_ends(duty, record, &pids) };
    (!what.is_empty()).then(|| format!("this ends with it: {}", what.join("; ")))
}

/// Whether the owner himself asks: his press goes on at once. A call that names nobody is not his.
pub(super) fn by_the_owner(duty: &SeatsDuty, call: &Call<'_>) -> bool { call.caller_text("name").is_some_and(|who| super::relaunch::is_the_owner(duty, who)) }

/// A STOP, CLOSE OR RELAUNCH (`--now` / `--no-drain`) OVER RUNNING HELPERS IS ASKED TWICE: refused once, naming each
/// and the command that goes on (`on`). The owner's press and `forced` go on at once, and a count that does not read
/// holds nothing. -> what its answer then says of them.
pub(super) fn helpers_at_end(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>, verb: &str, forced: bool, on: &str) -> Result<Vec<String>, String> {
    if crate::relaunchstop::would_end(seat, record, &duty.walk_census(), &duty.proc_root).is_empty() { return Ok(Vec::new()); }
    let (named, unknown) = super::relaunch::would_cut(duty, record);
    if let Some(named) = named.as_ref().filter(|_| !forced && !by_the_owner(duty, call)) {
        return Err(format!("fleet seat {verb}: {seat}: {named}. Its end cuts them, so nothing was written, closed or stopped. Wait for them, or go on all the same: `{on}`; its next start then names each with the call that continues it"));
    }
    let named = named.map(|named| format!("{named}; its end cuts them, and its next start names each with the call that continues it"));
    Ok(named.into_iter().chain(unknown).map(|said| format!("fleet seat {verb}: {seat}: {said}")).collect())
}

pub(super) fn end_seat_pane(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, verb: &str, still: &dyn Fn() -> Result<(), String>, sweep: bool) -> Result<Option<Vec<String>>, String> {
    let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
    let census = duty.walk_census();
    let liveness = crate::wake::relaunch::process_gone(seat, record, &census, &duty.proc_root);
    if liveness == crate::wake::relaunch::ProcessGone::Unknown {
        return Err(format!("fleet seat {verb}: the process set of {seat} is UNKNOWN: {}; nothing was stopped", crate::wake::relaunch::unknown_why(seat, record, &census, &duty.proc_root)));
    }
    let host = resolve_host(duty, record.get("pane_host").and_then(Value::as_str), verb)?;
    if liveness == crate::wake::relaunch::ProcessGone::Live {
        // Persist the live process's session id onto the seat record before ending it, so a `fleet seat stop`
        // followed right away by `fleet seat resume` (before the periodic rebind tick) knows the session to resume.
        let _ = crate::wake::rebind::refresh_process(&duty.register(), seat, &census, &duty.proc_root);
        let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
        if let Some(what) = ends_with(duty, seat, record, &census) {
            crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("fleet seat {verb}: {what}"));
        }
        let was = super::relaunch::door_ending(duty, seat, record, &format!("fleet seat {verb}"));
        let bounds = duty.relaunch_bounds(&hs).map_err(|e| format!("fleet seat {verb}: {seat}: {e}; nothing was typed, stopped or started"))?;
        // What its agent detached is under no process of its own: found by what it inherited, before anything is ended.
        let mut behind = crate::relaunchstop::Below::new(seat, &census, &duty.proc_root);
        let panes = census.rows.iter().filter(|r| r.seat.as_deref() == Some(seat)).filter_map(|r| r.pane.as_deref());
        for pane in panes.chain(handle).collect::<std::collections::BTreeSet<_>>() {
            behind.left_behind(pane, &duty.global_dir);
        }
        let typed = match crate::relaunchstop::stop_first_now(host.as_ref(), seat, record, &census, &duty.proc_root, &crate::relaunchstop::Stop::End, still, &bounds, &format!("fleet seat {verb}")) {
            Ok(typed) => typed,
            Err(why) => {
                super::relaunch::door_kept(duty, seat, was);
                return Err(why);
            }
        };
        // Nothing starts it here: the list stands, and the start that brings it back carries it (crate::helperdoor).
        if let Some(door) = super::relaunch::door_stopped(duty, seat, record, None).filter(crate::helperdoor::Door::speaks) {
            crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &crate::helperdoor::tally(&door));
        }
        let mut left: Vec<String> = typed.into_iter().filter(|said| said.starts_with(crate::relaunchstop::LEFT_RUNNING)).collect();
        left.extend(behind.end(&mut Vec::new()));
        super::cuts::owed_stop(duty, seat, record, verb, &format!("fleet seat {verb}"), &left, &format!("fleet seat relaunch {seat}"), sweep);
        if crate::record::test_mark(record).is_some() {
            left.push(close_test_seat_pane(duty, seat, record, handle, host.as_ref()));
        }
        return Ok(Some(left));
    }
    let live_pane = match host.list(None) {
        Ok(panes) => panes.into_iter().find(|p| Some(p.handle.as_str()) == handle && p.live()),
        Err(e) => return Err(format!("fleet seat {verb}: {seat}'s pane host did not answer ({e}); nothing was stopped")),
    };
    let Some(pane) = live_pane else { return Ok(None); };
    if let Some(why) = census.held_by_stranger(seat, &pane.handle, pane.leader) {
        return Err(format!("fleet seat {verb}: {seat} has no process of its own, and {why}; nothing was stopped"));
    }
    // Read before the close: the leader whose exit is waited on, and signalled if it outlives its pane, is the proven one.
    let leader_birth = crate::relaunchstop::proven_pane(host.as_ref(), seat, record, &census, &duty.proc_root, &pane)
        .map_err(|why| format!("fleet seat {verb}: {seat} has no process of its own, and {why}; nothing was closed or signalled"))?;
    let mut below = crate::relaunchstop::Below::new(seat, &census, &duty.proc_root);
    if let Some((leader, born)) = leader_birth {
        below.note(&std::collections::BTreeMap::from([(leader, Some(born))]));
    }
    let mut left = Vec::new();
    host.close_proven(&pane).map_err(|e| format!("fleet seat {verb}: the pane host refused to close {seat}'s pane {} ({e})", pane.handle))?;
    if let Some((leader, born)) = leader_birth {
        let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
        let bounds = duty.relaunch_bounds(&hs).map_err(|e| format!("fleet seat {verb}: {seat}: {e}; pane {} was closed but pid {leader} could not be waited on — check or `kill -9 {leader}`", pane.handle))?;
        let t0 = std::time::Instant::now();
        let (mut sleep, mut now) = (|s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0))), move || t0.elapsed().as_secs_f64());
        let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
        left.extend(crate::relaunchstop::wait_pane_leader_ended(seat, &pane.handle, leader, born, &duty.proc_root, &bounds, &format!("fleet seat {verb}"), &mut clock, below)?);
    }
    Ok(Some(left))
}

/// A test seat's pane, closed once its process has ended: the pane the record names, listed again and proven the seat's
/// ([`crate::relaunchstop::proven_pane`]) before it closes, and left when a stranger holds it since
/// ([`crate::census::Census::held_by_stranger`]) or the proof fails. Its process is ended and waited on already, so a close
/// that does not go says what stands, never refuses: the stop itself succeeded.
fn close_test_seat_pane(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, handle: Option<&str>, host: &dyn crate::host::PaneHost) -> String {
    let Some(handle) = handle else { return "it had no pane of its own to close".to_owned() };
    let panes = match host.list(None) {
        Ok(panes) => panes,
        Err(e) => return format!("its pane {handle} stands: its pane host did not answer ({e})"),
    };
    let Some(pane) = panes.into_iter().find(|p| p.handle == handle && p.live()) else {
        return format!("its pane {handle} is gone");
    };
    // A fresh walk: the census the stop acted on named the seat's own process, which has ended since.
    let census = duty.walk_census();
    if let Some(why) = census.held_by_stranger(seat, &pane.handle, pane.leader) {
        return format!("its pane {} stays: {why}", pane.handle);
    }
    if let Err(why) = crate::relaunchstop::proven_pane(host, seat, record, &census, &duty.proc_root, &pane) {
        return format!("its pane {} stays: {why}", pane.handle);
    }
    if let Err(e) = host.close_proven(&pane) {
        return format!("its pane {} stands: its pane host refused to close it ({e})", pane.handle);
    }
    format!("its pane {} closed with it", pane.handle)
}

impl SeatsDuty {
    /// The turn of `seat` as the census alone tells it: none in flight unless a process is the seat's or may be. None seen by a
    /// walk that did not read whole is said so, never plainly "no live process".
    fn turn_by_census(&self, seat: &str) -> crate::wake::rest::TurnState {
        use crate::wake::rest::TurnState;
        let census = self.walk_census();
        if census.by_seat.get(seat).is_some_and(|p| !p.is_empty()) || census.unproven(seat).is_some() { return TurnState::MidTurn; }
        TurnState::Idle(if census.complete() { "no live process" } else { "no live process was seen, but the process list did not read whole, so whether one still runs is UNKNOWN" }.to_owned())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn freeze_seat(&self, seat: &str, until: f64, because: &str, by: Option<&str>, ask: &crate::notes::Ask<'_>, required: bool, now: f64) -> Result<crate::freezer::Froze, String> {
        use crate::freezer::{freeze_noted, has_slice, Target, SWEEP_DEADMAN};
        let k = self.freezer_knobs();
        let census = self.walk_census();
        let foreign = census.untouchable();
        if has_slice(&k, seat) {
            return freeze_noted(&k, seat, until, because, by, SWEEP_DEADMAN, &Target::Slice { foreign: &foreign }, ask, required, now);
        }
        let mine: Vec<&crate::census::Row> = census.rows.iter().filter(|r| r.seat.as_deref() == Some(seat) && !r.headless).collect();
        let pids: Vec<i32> = mine.iter().map(|r| r.pid).collect();
        let handle = mine.iter().find_map(|r| r.pane.clone())
            .or_else(|| self.register().get_map(seat).ok().flatten().and_then(|r| r.get("handle").and_then(Value::as_str).map(str::to_owned)))
            .unwrap_or_default();
        if let (true, Some(why)) = (pids.is_empty(), census.unproven(seat)) {
            return Ok(crate::freezer::Froze::NoTarget(format!("no process is proven {seat}'s: {why}; nothing was frozen")));
        }
        let target = if pids.is_empty() { Target::Slice { foreign: &foreign } } else { Target::Pane { pids: &pids, handle: &handle, proc_root: &self.proc_root, foreign: &foreign } };
        freeze_noted(&k, seat, until, because, by, SWEEP_DEADMAN, &target, ask, required, now)
    }

    /// [`Self::freeze_for_rest`] over the rest record already written for `seat` (the owner door's rest, [`crate::atrest`]).
    pub fn freeze_at_rest(&self, seat: &str, by: &str) -> crate::wake::rest::FreezeStep {
        match crate::wake::read::rest_record(&self.global_dir, seat) {
            crate::wake::Reader::Read(rest) => self.freeze_for_rest(seat, rest.until, &rest.because, by, crate::record::now_epoch()),
            _ => crate::wake::rest::FreezeStep::Refused("its rest record does not read, so the freeze has no words or horizon to hold".into()),
        }
    }

    pub fn freeze_for_rest(&self, seat: &str, until: Option<f64>, because: &str, by: &str, now: f64) -> crate::wake::rest::FreezeStep {
        use crate::wake::rest::FreezeStep;
        let k = self.freezer_knobs();
        /// Default freeze horizon for an undated rest whose seat no key can stop (prior default of seats.rest_freeze_s).
        const REST_FREEZE_S: f64 = 21_600.0;
        let horizon = until.unwrap_or(now + REST_FREEZE_S);
        match crate::lifecycle::read_freeze(&k.global, &k.freeze_dir, seat) {
            (_, Some(why)) => return FreezeStep::Refused(format!("its freeze record will not read ({why}), so no second freeze is applied")),
            (Some(standing), None) if standing.reason.as_deref().unwrap_or("") != because.trim().chars().take(400).collect::<String>() => {
                return FreezeStep::AlreadyHeld(format!("{} stands until {}, written by another hand",
                    standing.reason.as_deref().unwrap_or("a freeze with no words on it"), standing.until.and_then(crate::lifecycle::epoch_ts).unwrap_or_default()));
            }
            _ => {}
        }
        let (asked, carry_on) = (format!("to rest you: {because}"), format!("You are RESTING now: start nothing new; the rest record says why, and the rest's end (`fleet seat rest {seat} --end`) wakes you."));
        let ask = crate::notes::Ask { by, asked: &asked, carry_on: &carry_on, session: None, freeze_until: Some(horizon) };
        match self.freeze_seat(seat, horizon, because, Some(by), &ask, true, now) {
            Ok(crate::freezer::Froze::Froze(_)) => FreezeStep::Frozen,
            Ok(crate::freezer::Froze::NoTarget(why)) | Err(why) => FreezeStep::Refused(why),
        }
    }

    pub fn may_interrupt(&self, seat: &str, by: &str) -> bool {
        by == seat || by.eq_ignore_ascii_case("owner")
            || self.register().get_map(seat).ok().flatten().and_then(|r| r.get("lead").and_then(Value::as_str).map(str::to_owned)).as_deref() == Some(by)
    }
/// THE OWNER'S PAUSE CARRIES HIS FREEZE TO ITS TURN END.
    pub fn owner_pause_freezes(&self, seat: &str, by: &str, now: f64) -> bool {
        let owner_pause = matches!(crate::wake::read::rest_record(&self.global_dir, seat),
            crate::wake::Reader::Read(r) if !crate::wake::rest::over(&r, now) && r.role.as_deref() == Some("owner") && r.kind.is_none() && r.by == by);
        if !owner_pause { return false; }
        let census = self.walk_census();
        if census.by_seat.get(seat).is_none_or(|p| p.is_empty()) { return census.absence(seat).is_ok(); }
        let Some(record) = self.register().get_map(seat).ok().flatten() else { return false };
        let Some(session) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return false };
        matches!(self.session_turn(session, now, &record).0, Some("IDLE" | "ERRORED"))
    }
    pub fn rest_mark(&self, seat: &str, because: &str, by: &str, role: &str, until: Option<f64>, now: f64) -> Result<crate::wake::rest::RestRecord, String> {
        crate::wake::rest::mark(&self.global_dir, seat, because, by, role, until, now)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn rest_quiet(&self, seat: &str, by: &str, rec: &crate::wake::rest::RestRecord, turn: crate::wake::rest::TurnState, quiet_s: f64, interrupt_pane: impl FnMut() -> Result<bool, String>, freeze_seat: impl FnMut() -> crate::wake::rest::FreezeStep) -> (Vec<String>, Vec<String>, crate::wake::rest::AtRest) {
        let record = self.register().get_map(seat).ok().flatten();
        let harness = record.as_ref().and_then(|r| r.get("harness")).and_then(Value::as_str);
        // A SEAT THAT RESTS ITSELF IS HELD FROM ITS TURN'S END: the asking command is one of its own processes, so a
        // freeze stops the client before it reads this answer and what follows never runs. It chose the rest; it needs no
        // force. Another hand's rest still types or freezes.
        let at_rest = if by == seat && matches!(turn, crate::wake::rest::TurnState::MidTurn) {
            crate::wake::rest::AtRest { sentence: Some("It asked for this itself, so nothing is typed or frozen: the rest holds from its turn's end.".to_owned()), notes: Vec::new(), outcome: "turn-end", not_ended: None }
        } else {
            crate::wake::rest::quiet(seat, harness, &self.relaunch_at_once(seat, record.as_ref()), "fleet seat rest", turn, self.may_interrupt(seat, by), quiet_s, interrupt_pane, freeze_seat)
        };
        let (lines, notes) = crate::wake::rest::format_rest_answer(seat, &crate::wake::rest::phrase_named(rec, &crate::wake::rest::owner_names(&self.global_dir)), &at_rest);
        (lines, notes, at_rest)
    }

    pub fn rest_end(&self, seat: &str, by: &str, role: &str, because: Option<&str>, now: f64) -> Result<Option<crate::wake::rest::RestRecord>, String> {
        crate::wake::rest::end(&self.global_dir, seat, by, role, because, now)
    }

    /// End `seat`'s rest as a hand at a door does: read the pane first ([`pane_question`]), then end the record, take back
    /// the seat's unread rest note and release a wall door's hold ([`take_back_wall_door`]). THE one function the CLI's
    /// `fleet seat rest <seat> --end` and the owner door's End rest/Unhold call, so the two doors cannot differ again.
    /// `because` is written on the ended record; `wall_why` is the reason the wall door's notice quotes, None when the
    /// hand gave none. `Ok(RestEndOutcome::Refused)` is a live pane standing on its CLI's own question: nothing was written.
    pub fn rest_end_by_hand(&self, seat: &str, by: &str, role: &str, because: Option<&str>, wall_why: Option<&str>, now: f64) -> Result<RestEndOutcome, String> {
        let stands = match crate::wake::read::rest_record(&self.global_dir, seat) {
            crate::wake::Reader::Absent => false,
            crate::wake::Reader::Read(r) => !crate::wake::rest::over(&r, now),
            crate::wake::Reader::Unknown(_) => true,
        };
        let unread = match if stands { pane_question(self, seat) } else { Ok(None) } {
            Ok(Some(asked)) => return Ok(RestEndOutcome::Refused(asked)),
            Ok(None) => None,
            Err(why) => Some(format!("fleet seat rest: {seat}'s pane was not read ({why}), so whether a page waits there is UNKNOWN; its rest ended all the same")),
        };
        let was = self.rest_end(seat, by, role, because, now)?;
        let (mut lines, mut notes) = (Vec::new(), unread.into_iter().collect::<Vec<String>>());
        if let Some(was) = &was {
            // A rest note the seat has not read yet is taken back: it never reads that it rests once it does not.
            notes.extend(crate::notes::forget_rest(&self.global_dir, seat).err().map(|why| format!("fleet seat rest: {seat}'s unread rest note was not taken back ({why})")));
            if was.by == crate::walldoor::BY {
                let (taken, not_done) = take_back_wall_door(self, seat, was, by, wall_why, now);
                lines.extend(taken);
                notes.extend(not_done);
            } else if let Err(err) = crate::walldoor::Door::new(&self.global_dir).release(seat, was.at, &format!("{by} ended its rest early"), now) {
                // A hand's wall rest ([`crate::walldoor::Door::adopt`]) is let go the moment a hand ends it, as the door's own is.
                notes.push(format!("fleet seat rest: the wall door may still hold {seat} ({err}); its own tick releases it at its date"));
            }
            if let Some(row) = rest_over_row(self, seat, was, by, wall_why, now) {
                match &self.seat_tell {
                    Some(tell) => match tell(seat, &row.text, &row.key) {
                        Ok(()) => lines.push(format!("{seat} is told its rest is over")),
                        Err(err) => notes.push(format!("fleet seat rest: {seat} was NOT told its rest is over ({err}); its rest ended all the same")),
                    },
                    None => notes.push(format!("fleet seat rest: no chat door is bound here, so {seat} was NOT told its rest is over; its rest ended all the same")),
                }
            }
        }
        Ok(RestEndOutcome::Done(Box::new(RestEnded { was, lines, notes })))
    }

    pub(crate) fn devin_census(&self) -> Option<&crate::atrest::DevinSubagents> { self.devin_subagents.as_ref() }

    /// THE SEAT ITS REST LETS GO: what every pass does once it has ended a rest it wrote (the hard reserve, a row's
    /// go-live, the family lanes). A seat whose process is gone is started by the pass's own `relaunch`; one that runs
    /// kept its process and its waiter through the rest and is let go on, never restarted; one that does not read is
    /// started by no guess, and the pass says so. A pass that looks again asks this again, so what may have changed
    /// meanwhile is read here each time: a seat another hand rests, one archived and one with no record are never
    /// started.
    pub fn after_rest(&self, seat: &str, now: f64, relaunch: &mut dyn FnMut() -> Result<(), String>) -> AfterRest {
        use crate::state::{NOT_RUNNING, RUNNING};
        use crate::wake::Reader;
        use crate::Fact;
        use crate::wake::relaunch::ProcessGone;
        let record = match self.register().get_map(seat) {
            Err(why) => return AfterRest::Unread(format!("its record does not read ({why})")),
            Ok(None) => return AfterRest::Left("it has no record".to_owned()),
            Ok(Some(record)) => record,
        };
        match crate::wake::read::rest_record(&self.global_dir, seat) {
            Reader::Unknown(why) => return AfterRest::Unread(format!("its rest record does not read ({why})")),
            Reader::Read(rest) if !crate::wake::rest::over(&rest, now) => return AfterRest::Left(format!("it rests ({})", crate::wake::rest::phrase_named(&rest, &crate::wake::rest::owner_names(&self.global_dir)))),
            _ => {}
        }
        let census = self.walk_census();
        let facts = match self.verdict_with(seat, &census, &self.proc_root) { Ok((_, facts)) => facts, Err(why) => return AfterRest::Unread(why) };
        for (word, fact) in [("archived", &facts.archived), ("retired", &facts.retired)] {
            match fact {
                Fact::Bool(false) => {}
                Fact::Bool(true) => return AfterRest::Left(format!("it is {word}")),
                _ => return AfterRest::Unread(facts.details.get(word).cloned().unwrap_or_else(|| format!("whether it is {word} is UNKNOWN"))),
            }
        }
        match facts.program.as_word() {
            // The seat's state reads "stopped" for a seat whose process still runs under a former name of it, when that name's
            // owner did not read. Only the reading a relaunch itself goes by proves the process gone.
            Some(NOT_RUNNING) => match self.process_gone(seat, &record, &census) {
                (ProcessGone::Gone, _) => relaunch().map_or_else(AfterRest::Refused, |()| AfterRest::Started),
                (ProcessGone::Live, _) => AfterRest::Runs("it runs: a process of it is live, though its state reads stopped".to_owned()),
                (ProcessGone::Unknown, why) => AfterRest::Unread(why),
            },
            Some(RUNNING) => AfterRest::Runs(format!("it runs, its waiter reads {}", facts.listener.as_word().unwrap_or("UNKNOWN"))),
            _ => AfterRest::Unread(facts.details.get("program").cloned().unwrap_or_else(|| "whether its process runs is UNKNOWN".to_owned())),
        }
    }

    pub(crate) fn rest_child_census(&self) -> Result<(&crate::atrest::LiveSubagents, f64), String> {
        /// Seconds budgeted for counting live subagent turns when resting a seat (prior default of seats.turn_count_budget_s).
        const TURN_COUNT_BUDGET_S: f64 = 30.0;
        let live = self.live_subagents.as_ref().ok_or("no live-subagent census is bound")?;
        Ok((live, TURN_COUNT_BUDGET_S))
    }

    pub fn at_rest_pressed(&self, seat: &str, interrupt: bool, label: &str) -> Value {
        let quiet_s = self.timings.rest_quiet_s.unwrap_or(crate::duty::model::REST_QUIET_DEFAULT_S);
        let named = self.register().get_map(seat).ok().flatten().and_then(|r| r.get("pane_host").and_then(Value::as_str).map(str::to_owned));
        let host = resolve_host(self, named.as_deref(), "rest").ok();
        let settle_s = read_setting(&self.global_dir, "seats.presence_settle_s").and_then(|v| v.as_f64()).unwrap_or_else(|| super::settings::shipped_num("seats.presence_settle_s"));
        let begun = std::time::Instant::now();
        let mut sleep = |s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0)));
        let mut now = || begun.elapsed().as_secs_f64();
        let mut door = crate::atrest::Door {
            label,
            host: host.as_deref(),
            bound: ("rest_quiet_s", quiet_s),
            settle_s,
            clock: crate::host::BoxClock { sleep: &mut sleep, now: &mut now },
        };
        crate::atrest::at_rest(self, seat, interrupt, &mut door)
    }
    pub fn derived_rest_step(&self, seat: &str, now: f64) -> crate::wake::policy::DerivedRest {
        crate::wake::policy::derived_rest_gate(&crate::wake::read::rest_record(&self.global_dir, seat), now)
    }
    pub fn reserve_park_step(&self, seat: &str, state: &str, tracked: bool, is_ours: bool, now: f64) -> (&'static str, String) {
        crate::wake::policy::reserve_park_step(&crate::wake::read::rest_record(&self.global_dir, seat), state, tracked, is_ours, now)
    }

    pub(super) fn boot_brief(&self, call: &Call<'_>, rest: &[String]) -> CliAnswer {
        use crate::seatwords::{boot_brief, BriefInputs, BOOT_BRIEF_USAGE};
        let flags = match parse(rest, &["--rearm"]) {
            Scan::Words(words, flags) if words.is_empty() => flags,
            _ => return CliAnswer::refuse(2, BOOT_BRIEF_USAGE.into()),
        };
        let Some(seat) = call.caller_text("name").filter(|s| !s.is_empty()) else {
            return CliAnswer::refuse(1, "fleet seat boot-brief: the call proves no seat, and a brief is the calling seat's own".into());
        };
        if self.fact_settings.is_none() {
            return CliAnswer::refuse(1, "fleet seat boot-brief: no settings fold is bound to this front's duty 2, so the brief's sentences (seats.brief_*) do not read".into());
        }
        let setting = |key: &str| self.fold_setting(key);
        let record = self.register().get_map(seat).ok().flatten().unwrap_or_default();
        let empty = Map::new();
        let env = call.request.get("env").and_then(Value::as_object).unwrap_or(&empty);
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
        // `--rearm` proves the waiter from the same census `fleet beacons` reads (pending). A seat with confirmed waiter
        // pids is re-armed; none, or only unproven ones, is not, and the brief says which. When `/proc` listing failed
        // (e.g. macOS), fall back to live incarnation-verified beacon registry rows under `<global>/.state/beacons`.
        let waiter = if flags.contains("--rearm") {
            let census = self.walk_census();
            let mut live = census.waiters.get(seat).map_or(0, |p| p.len());
            let listing_failed = matches!(
                census.sources.get(&crate::census::Source::ProcListing),
                Some(crate::census::SourceState::Unreadable(_) | crate::census::SourceState::NotApplicable(_))
            );
            if live == 0 && listing_failed {
                live = live_beacon_waiters(&self.global_dir, seat);
            }
            let verdict = if live > 0 { "LIVE" } else if census.waiters_unproven.contains_key(seat) { "UNPROVEN" } else { "DEAF" };
            Some(crate::seatwords::WaiterProof { live, verdict: verdict.to_owned() })
        } else {
            None
        };
        let last_turn = crate::seatwords::last_conversation_at(&self.global_dir, &record, now);
        let jobs = crate::seatwords::read_seat_jobs(seat, &self.global_dir, &setting, last_turn);
        let jobs_since_last_turn = last_turn.is_some();
        let inputs = BriefInputs { seat, record: &record, env, key_hex: call.caller_text("public_key_hex"), global: &self.global_dir, setting: &setting, now, waiter, jobs, jobs_since_last_turn };
        let mut answer = boot_brief(&inputs, flags.contains("--rearm"));
        if answer.rc == 0 {
            // Before the face ask, which stays the brief's last line.
            let at = answer.lines.iter().position(|l| l.starts_with("You wear no face")).unwrap_or(answer.lines.len());
            answer.lines.splice(at..at, super::cuts::newcomer(&self.global_dir, self.chat_dir.as_deref(), seat, &record, now));
        }
        answer
    }

    pub fn rest_until(&self, seat: &str, until: f64, because: &str, by: &str, answers: bool, now: f64) -> Result<String, String> {
        let extra = answers.then(|| (crate::wake::rest::ANSWERS_ONLY.to_owned(), json!(true))).into_iter().collect();
        crate::wake::rest::mark_with(&self.global_dir, seat, because, by, "derived", Some(until), now, extra).map(|rec| crate::wake::rest::phrase_named(&rec, &crate::wake::rest::owner_names(&self.global_dir)))
    }
}

/// Count live proven waiter beacon rows for `seat` in `<global>/.state/beacons` when `/proc`
/// directory listing failed (e.g. macOS). Fails closed: requires a regular JSON object row
/// `<seat>.<pid>.json`, not ended, not in `arming`/`deferring`, carrying a `starttime` that matches
/// the live kernel incarnation (`fleetd_infra::proc::process_starttime`).
fn live_beacon_waiters(global_dir: &Path, seat: &str) -> usize {
    let dir = global_dir.join(".state").join("beacons");
    let Ok(index) = crate::gather::index_beacons(&dir) else {
        return 0;
    };
    let mut live = 0usize;
    for (stem, paths) in &index {
        if !stem.eq_ignore_ascii_case(seat) {
            continue;
        }
        for path in paths {
            let Some(pid_u32) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| n.rsplit_once('.'))
                .and_then(|(_, pid)| pid.parse::<u32>().ok())
                .filter(|&p| p > 0)
            else {
                continue;
            };
            let bytes = match fleetd_infra::fs::read_regular(path) {
                Ok(b) => b,
                Err(_) => continue,
            };
            let Ok(row) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if !row.is_object() {
                continue;
            }
            if row
                .get("seat")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.eq_ignore_ascii_case(seat))
            {
                continue;
            }
            if row.get("ended").is_some_and(|v| !v.is_null()) {
                continue;
            }
            if matches!(
                row.get("phase").and_then(Value::as_str),
                Some("arming" | "deferring")
            ) {
                continue;
            }
            let Some(want_start) = row.get("starttime").and_then(Value::as_u64) else {
                continue;
            };
            let Some(live_start) = fleetd_infra::proc::process_starttime(pid_u32)
                .and_then(|s| u64::try_from(s).ok())
            else {
                continue;
            };
            if live_start == want_start {
                live += 1;
            }
        }
    }
    live
}

/// The boot pass's one start: `fleet seat resume <seat>` with its default first turn, as `call`'s caller. The first turn
/// is what re-arms the seat's waiter (`fleet seat boot-brief --rearm`); the tick's boot watch may type its boot line after.
fn resume_for_boot(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> Result<String, String> {
    said(&super::start::seat_resume_boot(duty, call, seat))
}

/// What a start answered: its lines when it started, its refusal when not.
pub(super) fn said(ans: &Value) -> Result<String, String> {
    let said = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
    if ans.get("rc").and_then(Value::as_i64) == Some(0) { Ok(said) } else { Err(said) }
}

impl SeatsDuty {
    /// The boot pass's judgement of one member -> (state word, why), shared by `fleet seat supervise --boot` and the seat
    /// waker's once-a-boot pass. One reading differs from `fleet seat state`'s, for a pass that only ever resumes: a chat
    /// beat is no proof of life once the record's own process is proven gone (`observations::recorded_process_gone`): its pid gone,
    /// or, for a vendor-cli seat whose record binds no pid, its start before this boot. A live-set member whose program is
    /// dead then reads Crashed whatever its harness (state.rs: expected and dead is Crashed before `saved` is asked), and
    /// a seat at rest or closed before the cut is held by the pass's own rest gate, never here. A member the live set only
    /// CARRIED, last live past `seats.live_set_carry_s`, is not expected and so never reads Crashed; its line says so.
    pub fn boot_eval(&self, seat: &str, census: &crate::census::Census) -> Result<(String, String), String> {
        let (bound, record) = self
            .resolve_record(&self.register(), seat)
            .map_err(|e| format!("the register did not read: {e}"))?
            .ok_or_else(|| "no seat record".to_owned())?;
        let mut pass = self.fact_pass();
        Ok(self.boot_eval_with_record(seat, &bound, &record, census, &mut pass))
    }

    /// [`resume_for_boot`] as the seat waker's own act holding seats.manage: the once-a-boot pass's start.
    pub fn boot_resume_as_kernel(&self, seat: &str) -> Result<String, String> {
        let out = super::as_kernel(crate::waketick::SENDER, |call| resume_for_boot(self, call, seat));
        self.invalidate_census_cache();
        out
    }

    /// Only an agent whose own window still stands is started: a program that died leaves its window ("exited" on
    /// Orca). A window that is gone was closed by a person, or the hub or its pane host came up anew, and then the boot
    /// pass rebinds what was restored and starts the rest; a start from here beside it would be a second copy.
    pub fn resume_as_seat_events(&self, seat: &str) -> Result<bool, String> {
        if !self.boot_auto() {
            return Err("bringing agents back by itself is switched off".into());
        }
        if crate::waketick::held(&self.global_dir, crate::waketick::host_btime()) {
            return Err("a hold on every automatic start stands".into());
        }
        let record = self.register().get_map(seat).map_err(|e| format!("its record does not read ({e})"))?;
        let handle = record.as_ref().and_then(|r| r.get("handle")).and_then(Value::as_str).filter(|h| !h.is_empty());
        let panes = self.read_panes().map_err(|why| format!("the windows do not read ({why})"))?;
        if !handle.is_some_and(|own| panes.iter().any(|p| p.handle == own)) {
            return Err("its window is gone: a person closed it, or the computer or its window program started anew".into());
        }
        let out = super::as_kernel(crate::waketick::SENDER, |call| {
            said(&super::start::seat_resume_no_restore(self, call, seat))
        });
        self.invalidate_census_cache();
        out.map(|_| true)
    }

    /// `fleet seat stop SEAT` as the wall door's own act (walldoor step 3), over the same stop-first ([`end_seat_pane`]). A
    /// walled seat's own timers and monitors start a turn into the wall each time they fire, so its process goes until the
    /// reset. Its live session is never cut: a turn, a tool call, a subagent or a background shell still running, a wall park
    /// or a freeze that holds it, and any of these that does not read, each stop nothing and are named, and the door asks
    /// again on its next tick. All of it is read once more right before the process is ended.
    pub fn wall_stop(&self, seat: &str) -> Result<crate::walldoor::Said, String> {
        self.wall_stop_inner(seat, true)
    }

    /// Explicit `fleet seat park <seat>` stop for a non-vendor seat proven between turns by `atrest::turn_state`:
    /// NEVER stops a vendor CLI, records the helper door list via `end_seat_pane`, and stops the pane.
    pub(super) fn park_stop(&self, seat: &str) -> Result<crate::walldoor::Said, String> {
        self.wall_stop_inner(seat, false)
    }

    fn wall_stop_inner(&self, seat: &str, check_bg: bool) -> Result<crate::walldoor::Said, String> {
        use crate::walldoor::Said;
        let kept = |why: String| Ok(Said { ok: false, words: format!("not stopped: {why}") });
        let record = match self.register().get_map(seat) {
            Ok(Some(record)) => record,
            Ok(None) => return kept("it has no seat record".into()),
            Err(err) => return kept(format!("its seat record does not read ({err})")),
        };
        if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
            return kept("a vendor CLI is never stopped by its wall, only watched (helpers inside its process survive)".into());
        }
        let now = crate::record::now_epoch();
        match crate::lifecycle::read_freeze(&self.global_dir, crate::lifecycle::FREEZE_RECORD_DIR, seat) {
            (_, Some(why)) => return kept(format!("its freeze record does not read ({why})")),
            (Some(f), None) if !f.until.is_some_and(|until| until <= now) => return kept("it is frozen".into()),
            _ => {}
        }
        // Ok(true): it runs, and nothing of it is at work. Ok(false): no process of it runs.
        let idle = || -> Result<bool, String> {
            match crate::atrest::turn_state(self, seat, crate::record::now_epoch()) {
                (Some("stopped"), _) => return Ok(false),
                (Some("IDLE" | "ERRORED"), _) => {}
                (Some(_), why) => return Err(format!("a turn, tool call or helper of it still runs ({why})")),
                (None, why) => {
                    let between = !check_bg && self.verdict_with(seat, &self.walk_census(), &self.proc_root)
                        .is_ok_and(|(_, facts)| facts.turn == crate::Fact::word(crate::state::TURN_BETWEEN));
                    if !between {
                        return Err(format!("whether it is at work does not read ({why})"));
                    }
                }
            }
            if check_bg {
                let own: Vec<i64> = self.walk_census().by_seat.get(seat).into_iter().flatten().map(|pid| i64::from(*pid)).collect();
                super::relaunch::background_work(self, &record, None, &own)?;
            }
            Ok(true)
        };
        match idle() {
            Err(why) => return kept(why),
            Ok(true) => {}
            Ok(false) => {
                let census = self.walk_census();
                return match crate::wake::relaunch::process_gone(seat, &record, &census, &self.proc_root) {
                    crate::wake::relaunch::ProcessGone::Gone => Ok(Said { ok: true, words: "stopped: no process of it runs".into() }),
                    _ => kept(format!("whether a process of it runs is UNKNOWN ({})", crate::wake::relaunch::unknown_why(seat, &record, &census, &self.proc_root))),
                };
            }
        }
        let out = end_seat_pane(self, seat, &record, "stop", &|| idle().map(|_| ()), false);
        self.invalidate_census_cache();
        out.map(|left| Said { ok: true, words: ["stopped".to_owned()].into_iter().chain(left.into_iter().flatten()).collect::<Vec<_>>().join("; ") })
    }

    /// Whether `seat`'s model answered after `since` (the wall door's proof that a resumed seat is back,
    /// [`crate::walldoor::Door::with_answered`]): its transcript's newest reply that is no API error ([`Self::seat_progress`]),
    /// else, for a CLI with no transcript of ours, a tool call its hooks saw, or a turn end they saw over a pane that shows no
    /// wall. A turn that ended in an API error is no answer.
    pub fn wall_answer(&self, seat: &str, since: f64, now: f64) -> crate::walldoor::Answer {
        use crate::walldoor::Answer;
        let record = match self.register().get_map(seat) {
            Ok(Some(record)) => record,
            Ok(None) => return Answer::Unread("it has no seat record".into()),
            Err(err) => return Answer::Unread(format!("its seat record does not read ({err})")),
        };
        if let Some((_, how)) = self.seat_progress(seat, &record, since) { return Answer::Answered(how); }
        let Some(session) = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
            return Answer::Unread("its record names no session".into());
        };
        if let Some(failed) = crate::health_read::recorded_failure(&self.global_dir, session, now) {
            if failed.get("at").and_then(Value::as_f64).is_some_and(|at| at > since) {
                return Answer::Not(format!("its turn ended in an API error: {}", crate::pytext::clip(failed.get("text").and_then(Value::as_str).unwrap_or(""), 160)));
            }
        }
        let Some((call, _, ended)) = crate::gather::hook_edges(&self.global_dir, session, now) else {
            return Answer::Unread("no hook record of its session reads".into());
        };
        let own_transcript = crate::served::own_transcript(&record);
        // A Claude Code seat's proof is its transcript's: a hook call says a tool ran, never that a model answered.
        if let Some(at) = call.filter(|at| *at > since && !own_transcript) {
            return Answer::Answered(format!("its hooks saw it call a tool at {}", crate::pytext::epoch_ts(at)));
        }
        match ended.filter(|at| *at > since && !own_transcript) {
            None => Answer::Not("no reply of its model since then reads".into()),
            Some(at) => match self.pane_wall(seat, now) {
                Ok(None) => Answer::Answered(format!("its hooks saw its turn end at {} and its pane shows no wall", crate::pytext::epoch_ts(at))),
                Ok(Some(banner)) => Answer::Not(format!("its pane still shows its wall ({})", crate::pytext::clip(&banner, 160))),
                Err(why) => Answer::Unread(format!("its turn ended, but its pane does not read ({why})")),
            },
        }
    }

    /// `fleet seat resume SEAT --first-turn LINE` as the wall door's own act holding seats.manage: a hand's wall rest whose
    /// seat stopped is brought back at its date on the door's first line ([`crate::walldoor::Door::tick`]).
    pub(crate) fn wall_resume_as_kernel(&self, seat: &str, line: &str) -> Result<crate::walldoor::Said, String> {
        let made = match self.room_back(seat) {
            Ok(made) => made,
            Err(why) => return Ok(crate::walldoor::Said { ok: false, words: why }),
        };
        let record = self.register().get_map(seat).ok().flatten().unwrap_or_default();
        let (line, helpers_told) = self.with_helpers(seat, &record, line);
        let vendor_no_session = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI)
            && record.get("session").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty());
        let (verb, mode) = if vendor_no_session { ("start", super::start::StartMode::Start) } else { ("resume", super::start::StartMode::Resume) };
        let full: Vec<String> = ["seat", verb, seat, "--first-turn", line.as_str()].iter().map(|w| (*w).to_owned()).collect();
        let ans = super::as_kernel(crate::walldoor::BY, |call| super::start::seat_start_verb(self, call, &full, &full[2..], mode));
        self.invalidate_census_cache();
        let said = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten().filter_map(Value::as_str).map(str::to_owned);
        let words = made.into_iter().chain(said).collect::<Vec<_>>().join(" ");
        let ok = ans.get("rc").and_then(Value::as_i64) == Some(0);
        if ok { helpers_told(); }
        Ok(crate::walldoor::Said { ok, words })
    }

    fn room_back(&self, seat: &str) -> Result<Option<String>, String> {
        let Ok(Some(record)) = self.register().get_map(seat) else { return Ok(None) };
        if super::observations::is_remote_node(&record) {
            return Ok(None);
        }
        let Some(old) = record.get("worktree").and_then(Value::as_str).filter(|w| !w.is_empty()) else { return Ok(None) };
        if super::start::folder_gone(seat, Path::new(old)).is_none() {
            return Ok(None);
        }
        let map: Vec<String> = match read_setting(&self.global_dir, ROOM_REMAKE_KEY) {
            Some(Value::Array(pairs)) => pairs.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        let new = remade_at(old, &map);
        let words: Vec<String> = [seat, "--cwd", new.as_str(), "--move"].iter().map(|w| (*w).to_owned()).collect();
        let ans = super::as_kernel(crate::walldoor::BY, |call| super::seatset::serve(self, call, &words));
        let said = ans.lines.iter().chain(&ans.notes).cloned().collect::<Vec<_>>().join(" ");
        if ans.rc == 0 {
            Ok(Some(said))
        } else {
            Err(format!("its folder {old} is gone and was not made again at {new} ({ROOM_REMAKE_KEY}): {said}"))
        }
    }

    /// Resume a seat for `fleet fleet wake`: ordinary resume (`boot_resume_as_kernel`) when `!idle`, or an up-and-idle
    /// resume (`--no-first-turn`, keeping a standing owner rest intact) when `idle`.
    pub(crate) fn wake_resume_as_kernel(&self, seat: &str, idle: bool) -> Result<String, String> {
        if !idle {
            return self.boot_resume_as_kernel(seat);
        }
        let out = super::as_kernel(crate::waketick::SENDER, |call| {
            let ans = super::start::seat_resume_idle(self, call, seat);
            let said = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
            if ans.get("rc").and_then(Value::as_i64) == Some(0) { Ok(said) } else { Err(said) }
        });
        self.invalidate_census_cache();
        out
    }

    /// Request a live seat's exit through its proved custody pane (`relaunchstop::custody_pane`): types the family's
    /// exit text when configured, else closes the pane. The caller verifies disappearance over the exit wait bound.
    pub(crate) fn send_seat_exit(&self, seat: &str, record: &Map<String, Value>) -> Result<(), String> {
        let census = self.walk_census();
        let host = resolve_host(self, record.get("pane_host").and_then(Value::as_str), "drain")?;
        let (pane, _) = crate::relaunchstop::custody_target(host.as_ref(), seat, record, &census, &self.proc_root, "fleet fleet drain")?;
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        // A drain must end: listed on purpose, never waited for; the start that brings the seat back names them.
        let was = super::relaunch::door_ending(self, seat, record, "fleet fleet drain");
        let sent = if let Some(exit) = crate::relaunchstop::exit_text(record, &hs) {
            host.send(&pane.handle, &exit, true).map_err(|e| format!("pane host refused exit for {seat}: {e}"))
        } else {
            host.close_proven(&pane).map_err(|e| format!("pane host refused stop for {seat}: {e}"))
        };
        if sent.is_err() { super::relaunch::door_kept(self, seat, was); }
        sent
    }

    /// Confirm a live seat's exit dialog ("Exit and stop tasks", [`crate::relaunchstop::RELAUNCH_NOW_DIALOG`]) through its proved
    /// custody pane using relaunch's own [`crate::relaunchstop::confirm_exit_dialog`]. Returns true once confirmed.
    pub(crate) fn confirm_seat_exit_dialog(&self, seat: &str, record: &Map<String, Value>, step_s: f64) -> bool {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        if crate::relaunchstop::exit_text(record, &hs).is_none() {
            return false;
        }
        let Ok(bounds) = self.relaunch_bounds(&hs) else { return false };
        if bounds.dialog.is_empty() {
            return false;
        }
        let census = self.walk_census();
        let Ok(host) = resolve_host(self, record.get("pane_host").and_then(Value::as_str), "drain") else { return false };
        let Ok((handle, _)) = crate::relaunchstop::custody_pane(host.as_ref(), seat, record, &census, &self.proc_root, "fleet fleet drain") else { return false };
        let t0 = std::time::Instant::now();
        let (mut sleep, mut now) = (|s: f64| std::thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0))), move || t0.elapsed().as_secs_f64());
        let mut clock = crate::host::BoxClock { sleep: &mut sleep, now: &mut now };
        let look_s = if bounds.look_s.is_finite() { bounds.look_s.max(0.01) } else { 0.01 };
        crate::relaunchstop::confirm_exit_dialog(host.as_ref(), &handle, &bounds, step_s.min(look_s).max(0.001), &mut clock)
    }
}

#[cfg(test)]
mod help_pages {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_state_and_helpers_says_what_each_answers() {
        for (page, first, example) in [
            (STATE_USAGE, "usage: fleet seat state <seat> [--json]", "example: fleet seat state "),
            (HELPERS_USAGE, "usage: fleet seat helpers [<seat>] [--json]", "example: fleet seat helpers "),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}

#[cfg(test)]
mod resume_switch {
    use super::*;

    #[test]
    fn the_seat_events_resume_refuses_while_the_boot_switch_is_off() {
        let root = std::env::temp_dir().join(format!("g5-resume-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
        let write = |body: &str| std::fs::write(root.join("settings.json"), body).unwrap();
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None);
        write(r#"{"seats.seat_wake":true,"seats.boot_resume_mode":"auto"}"#);
        assert!(duty.boot_auto(), "auto: the switch reads on");
        write(r#"{"seats.seat_wake":true,"seats.boot_resume_mode":"manual"}"#);
        assert!(!duty.boot_auto(), "manual: the switch reads off");
        assert_eq!(duty.resume_as_seat_events("nobody").unwrap_err(), "bringing agents back by itself is switched off");
        write(r#"{"seats.seat_wake":false,"seats.boot_resume_mode":"auto"}"#);
        assert!(!duty.boot_auto(), "waking off: the switch reads off");
        assert_eq!(duty.resume_as_seat_events("nobody").unwrap_err(), "bringing agents back by itself is switched off");
        let _ = std::fs::remove_dir_all(&root);
    }
}
