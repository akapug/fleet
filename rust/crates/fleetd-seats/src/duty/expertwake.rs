//! `fleet expert open TOPIC --goal TEXT [--apply]`: the expert's own session started for ONE goal, as an ordinary seat (`fleet seat add` and `fleet seat start --resume`), so fleet sees it in its list and every new word lands in the transcript the next ask forks.

use super::*;
use crate::experts;

const USAGE: &str = "usage: fleet expert open <topic> --goal TEXT [--cwd DIR] [--model M] [--allow-compact] [--apply] [--dry-run] [--thin WHY]";
/// The record's mark of a seat that is an expert awake: `{topic, sid, until, at, by, goal}`.
pub(super) use crate::wake::rest::EXPERT_MARK as MARK;
/// The registry row's word for the seat its session is awake in.
const AWAKE: &str = "awake";
/// The registry row's name of the pack its conversation began from.
const BORN_OF: &str = "built_from";
const BY: &str = "expert-expire";
/// The longest a wake goes on while the expert still works past its end (seconds; 8 hours).
const AWAKE_HARD_MAX_S: f64 = 28_800.0;
const GOES_ON_S: f64 = 900.0;
const EXPERT_WIDTH: i64 = 2;
const CAP_BY_FAMILY_KEY: &str = "subagent_cap.by_family";
/// Context fullness threshold (percent) at or above which resuming an expert session risks compacting before reading the goal.
const COMPACT_WARN_PCT: i64 = 80;
/// Fallback auto-compact window when neither `seat.model_windows` nor `seatconfig.auto_compact_window` specifies one.
const DEFAULT_COMPACT_WINDOW: i64 = 1_000_000;

/// Owner-zone calendar day (`YYYY-MM-DD`) containing `until`: a `subagent_cap.by_family` word with `:valid_until=DAY`
/// stands through the end of that day in `clock.zone` (so past `until`).
fn expert_width_day(settings: &Map<String, Value>, until: f64) -> String {
    let zone_name = settings.get("clock.zone").and_then(Value::as_str).filter(|z| !z.is_empty()).unwrap_or("America/Los_Angeles");
    let zone = fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), zone_name).unwrap_or_else(|_| fleetd_infra::time::Zone::utc());
    let (y, m, d) = zone.date_at(until.floor() as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

fn set_expert_width(duty: &SeatsDuty, who: &str, seat: &str, day: &str) -> Result<(), String> {
    let Some(write) = &duty.seat_word else {
        return Err("no settings writer is bound to this front's duty 2".into());
    };
    let word = format!("{seat}={EXPERT_WIDTH}:valid_until={day}");
    let edit = |held: &[String]| {
        let mut next: Vec<String> = held
            .iter()
            .filter(|w| w.contains('=') && w.split_once('=').map(|(h, _)| h) != Some(seat))
            .cloned()
            .collect();
        next.push(word.clone());
        next
    };
    write(who, CAP_BY_FAMILY_KEY, &format!("fleet expert open: cap {seat} at width {EXPERT_WIDTH} until {day}"), &edit)
}

/// Takes out the word [`set_expert_width`] wrote for `seat`; a word somebody set since stays.
fn clear_expert_width(duty: &SeatsDuty, who: &str, seat: &str) -> Result<(), String> {
    let Some(write) = &duty.seat_word else { return Ok(()) };
    let own = format!("{seat}={EXPERT_WIDTH}:valid_until=");
    let edit = |held: &[String]| held.iter().filter(|w| !w.starts_with(&own)).cloned().collect();
    write(who, CAP_BY_FAMILY_KEY, &format!("clear the expert's width word of {seat}"), &edit)
}

/// A width word is by seat name, so a rename takes it along. -> whether one moved.
pub(super) fn move_width_word(duty: &SeatsDuty, who: &str, old: &str, new: &str) -> Result<bool, String> {
    let settings = read_settings_map(&duty.global_dir)?;
    let (from, to) = (format!("{old}="), format!("{new}="));
    let has = settings.get(CAP_BY_FAMILY_KEY).and_then(Value::as_array).is_some_and(|words| words.iter().filter_map(Value::as_str).any(|w| w.starts_with(&from)));
    if !has { return Ok(false); }
    let Some(write) = &duty.seat_word else { return Err("no settings writer is bound to this front's duty 2".into()) };
    let edit = |held: &[String]| {
        held.iter()
            .filter(|w| !w.starts_with(&to))
            .map(|w| w.strip_prefix(&from).map_or_else(|| w.clone(), |rest| format!("{to}{rest}")))
            .collect()
    };
    write(who, CAP_BY_FAMILY_KEY, &format!("fleet seat rename: {old}'s width word follows it to {new}"), &edit)?;
    Ok(true)
}

pub(super) fn stays(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> CliAnswer {
    if let Some(no) = super::may_act(duty, call, "set", seat, false) { return no; }
    let failed = |why: String| CliAnswer::refuse(1, format!("fleet seat set: {why}; run it again"));
    let record = match duty.register().get_map(seat) {
        Ok(Some(record)) => record,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat set: unknown seat '{seat}'; nothing was written")),
        Err(why) => return failed(format!("{seat}'s record does not read ({why})")),
    };
    let k = match expert_knobs(&duty.global_dir, &duty.state_root) { Ok(k) => k, Err(why) => return failed(format!("its settings did not read: {why}")) };
    let rows = experts::with_table(&duty.global_dir, k.expiry.lock_wait_s, |table| {
        let mut taken = false;
        for row in table.values_mut().filter_map(Value::as_object_mut) {
            if row.get(AWAKE).and_then(Value::as_str) == Some(seat) { taken |= row.remove(AWAKE).is_some(); }
        }
        Ok((taken, taken))
    });
    let awake = match rows { Ok(taken) => taken, Err(why) => return failed(why.to_string()) };
    if !awake && !record.contains_key(MARK) { return super::seatset::unchanged(&format!("fleet seat set {seat}"), "no expert"); }
    let who = call.caller_text("name").filter(|n| !n.is_empty()).unwrap_or("owner");
    // The mark goes last: a call that fails before it is finished by running it again.
    if let Err(why) = clear_expert_width(duty, who, seat) { return failed(format!("{seat}'s width word of {EXPERT_WIDTH} did not come off ({why})")); }
    if let Err(why) = duty.register().update_map(seat, |m| m.remove(MARK).is_some()) { return failed(format!("{seat}'s record did not take it: {why}")); }
    crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("expert mark taken off by {who}: it stays"));
    CliAnswer::out(0, vec![format!("fleet seat set: {seat} stays: no clock stops it, and the end its first turn named no longer holds (tell it); its topic is still asked by `fleet expert ask`")])
}

/// Effective compaction window for `model` in `home`: `seat.model_windows` for `model` (else `seatconfig.auto_compact_window`),
/// bounded above by any positive `CLAUDE_CODE_AUTO_COMPACT_WINDOW` or `CLAUDE_CODE_MAX_CONTEXT_TOKENS` in `home/settings.json`.
fn compact_window(settings: &Map<String, Value>, home: &Path, model: &str) -> Result<i64, String> {
    let from_models = settings
        .get(crate::foldresume::MODEL_WINDOWS_KEY)
        .and_then(Value::as_array)
        .and_then(|words| {
            words.iter().filter_map(Value::as_str).filter_map(|w| w.rsplit_once('=')).filter(|(m, _)| *m == model)
                .filter_map(|(_, n)| n.parse::<i64>().ok().filter(|v| *v > 0))
                .next_back()
        });
    let mut win = from_models
        .or_else(|| settings.get(crate::foldresume::AUTO_COMPACT_WINDOW_KEY).and_then(Value::as_i64).filter(|v| *v > 0))
        .unwrap_or(DEFAULT_COMPACT_WINDOW);
    let path = home.join("settings.json");
    match fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) {
        Ok((bytes, _)) => {
            let doc: Value = fleetd_infra::json::decode(&bytes)
                .map_err(|e| format!("{} did not parse: {e}", path.display()))?;
            if let Some(env) = doc.get("env").and_then(Value::as_object) {
                for key in ["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CLAUDE_CODE_MAX_CONTEXT_TOKENS"] {
                    let parsed = env.get(key).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok())));
                    if let Some(bound) = parsed.filter(|v| *v > 0) {
                        win = win.min(bound);
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{} did not read: {e}", path.display())),
    }
    Ok(win)
}

fn memory_summary(tokens: i64, window: i64) -> (String, i64) {
    if tokens <= 0 {
        return (format!("memory 0k/{}k (0% full)", (window + 500) / 1000), 0);
    }
    let pct = ((tokens as f64 / window as f64) * 100.0).round() as i64;
    (format!("memory {}k/{}k ({pct}% full)", (tokens + 500) / 1000, (window + 500) / 1000), pct)
}

/// The end of `record`'s expert window when it has passed: no start of that seat goes on.
pub(super) fn ended(record: &Map<String, Value>, now: f64) -> Option<String> {
    crate::wake::rest::expert_ended(record, now)
}

/// The project most of the agents standing in `folder`'s checkout or its rooms name, experts aside.
fn standing_project(duty: &SeatsDuty, folder: &str, seat: &str) -> Option<String> {
    let (_, main) = super::addfill::checkout(folder)?;
    let rooms = PathBuf::from(format!("{}-wt", main.display()));
    let mut named: std::collections::BTreeMap<String, usize> = Default::default();
    for (name, rec) in duty.records_shared().ok()? {
        if name == seat || rec.contains_key(MARK) { continue; }
        let Some(at) = rec.get("worktree").and_then(Value::as_str).and_then(|w| std::fs::canonicalize(w).ok()) else { continue };
        if at != main && !at.starts_with(&rooms) { continue; }
        if let Some(project) = rec.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()) {
            *named.entry(project.to_owned()).or_default() += 1;
        }
    }
    named.into_iter().rev().max_by_key(|(_, n)| *n).map(|(project, _)| project)
}

fn seat_of(topic: &str) -> String {
    format!("expert-{}", crate::expert_demovb::slug(topic))
}

fn renamed_expert_seat(duty: &SeatsDuty, topic: &str, sid: &str) -> Option<String> {
    let want = experts::norm_topic(topic);
    duty.register().names().ok()?.into_iter().find(|seat| {
        duty.register().get_map(seat).ok().flatten().is_some_and(|rec| {
            rec.get(MARK).and_then(Value::as_object).is_some_and(|mark| {
                mark.get("topic").and_then(Value::as_str).map(experts::norm_topic) == Some(want.clone())
                    && mark.get("sid").and_then(Value::as_str) == Some(sid)
            })
        })
    })
}

fn living_area(duty: &SeatsDuty, settings: &Map<String, Value>, topic: &str, row: &Map<String, Value>, today: &Path) -> Option<String> {
    let want = experts::norm_topic(topic);
    let existing_rel = |raw: &str| -> Option<String> {
        let rel = raw.trim().trim_start_matches("./").trim_end_matches('/');
        if rel.is_empty() || rel.starts_with('/') || rel.contains("..") { return None; }
        let full = today.join(rel);
        if full.is_dir() {
            return Some(rel.to_owned());
        }
        full.is_file().then(|| Path::new(rel).parent().and_then(|p| p.to_str()).filter(|p| !p.is_empty()).map(str::to_owned)).flatten()
    };
    let area_paths = |area: &str| -> Vec<String> {
        area.split('|').next().unwrap_or("")
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter_map(existing_rel)
            .collect()
    };
    // 1. experts.alarm_open (`TOPIC=AREA`).
    if let Some(words) = settings.get(ALARM_OPEN).and_then(Value::as_array) {
        for word in words.iter().filter_map(Value::as_str) {
            if let Some((t, area)) = word.split_once('=') {
                if experts::norm_topic(t) == want {
                    if let Some(found) = area_paths(area).into_iter().next() { return Some(found); }
                }
            }
        }
    }
    // 2. Seat record's `area` field (either the seat named on the expert row or `expert-<topic>`).
    for candidate in [row.get("seat").and_then(Value::as_str).map(str::to_owned), Some(seat_of(topic))].into_iter().flatten() {
        if let Ok(Some(rec)) = duty.register().get_map(&candidate) {
            if let Some(area) = rec.get("area").and_then(Value::as_str) {
                if let Some(found) = area_paths(area).into_iter().next() { return Some(found); }
            }
        }
    }
    // 3. Any file on the expert row that already exists in `today`.
    if let Some(files) = row.get("files").and_then(Value::as_array) {
        for f in files.iter().filter_map(Value::as_str) {
            if let Some(found) = existing_rel(f) { return Some(found); }
        }
    }
    // 4. Crate or top-level folder slug matching the topic (`fleetd front` -> `rust/crates/fleetd-front`, `seats` -> `rust/crates/fleetd-seats`).
    let slug: String = want.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let slug = slug.split('-').filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-");
    if !slug.is_empty() {
        for cand in [format!("rust/crates/{slug}"), format!("rust/crates/fleetd-{slug}"), slug] {
            if today.join(&cand).is_dir() { return Some(cand); }
        }
    }
    None
}

fn living_code_note(duty: &SeatsDuty, settings: &Map<String, Value>, topic: &str, row: &Map<String, Value>, cwd: &str, seat: &str) -> Option<String> {
    let get = |key: &str| settings.get(key).cloned();
    let known = crate::oldcopy::Known::read(&get);
    let mut clean = std::collections::HashSet::new();
    let old = [Some(cwd), row.get("repo").and_then(Value::as_str)]
        .into_iter()
        .flatten()
        .filter(|d| !d.is_empty())
        .find_map(|dir| {
            let real = std::fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir));
            known.at(&real, &mut clean)
        })?;
    let dated = old.date.as_deref().map(|d| format!(" of {d}")).unwrap_or_default();
    let Some(today) = crate::oldcopy::measured_repo(&get, crate::identity::running_release_root().as_deref()) else {
        return Some(format!(
            "Living code: your resume folder {} is an old, read-only copy{dated} kept only so Claude Code finds this conversation — do NOT read code or run `git fetch` there.",
            old.root.display()
        ));
    };
    let area = living_area(duty, settings, topic, row, Path::new(&today));
    let area_words = match &area {
        Some(rel) => format!(" (your area folder: `{rel}`, at `{today}/{rel}` or `<room>/{rel}`)"),
        None => String::new(),
    };
    Some(format!(
        "Living code: your resume folder {} is an old, read-only copy{dated} kept only so Claude Code finds this conversation — do NOT read code or run `git fetch` there. Today's living code is `{today}`{area_words}. Open a fresh room of `{today}` (`fab work claim {seat} --repo {today}`) and read from there.",
        old.root.display()
    ))
}

/// What a start says of an expert it opened again, before its new end. The owner's page reads the end behind it.
pub const OPEN_UNTIL: &str = "is open again until ";

/// The owner's Resume press on an expert whose time ended: the same seat, conversation, topic and goal with a new
/// end, by its own record. [`open`] names a seat after its topic, so for an expert renamed since it would begin a
/// second one. Where no session started the old end is put back, so his press opens the seat to nobody else.
pub(super) fn reopen(duty: &SeatsDuty, call: &Call<'_>, seat: &str, record: &Map<String, Value>) -> Value {
    let old = &record[MARK];
    let refuse = |why: String| CliAnswer::refuse(1, format!("fleet seat resume: {seat} was not opened again: {why}. No session was started")).to_value();
    let now = record::now_epoch();
    let read = expert_knobs(&duty.global_dir, &duty.state_root).and_then(|k| Ok((k, super::settings::start_settings_map(&duty.global_dir)?)));
    let (k, settings) = match read { Ok(read) => read, Err(why) => return refuse(format!("its settings did not read: {why}")) };
    let (until, owner) = (now + k.awake_max_s, call.caller_text("name").unwrap_or("owner"));
    let ends = record::epoch_ts(until).unwrap_or_else(|| until.to_string());
    let mut mark = old.clone();
    (mark["until"], mark["at"]) = (json!(until), json!(now));
    if let Some(mark) = mark.as_object_mut() { mark.remove("unread_said"); }
    let word = |key: &str| old.get(key).and_then(Value::as_str);
    let goal = word("goal").unwrap_or("the one you were last woken for, which stands in this conversation");
    let turn = format!("The owner opened you again on his page, until {ends}. You are the expert on {}, and your goal is as before: {goal}\n\nGo on with it, or, if it is answered already, say so here in one line and wait for his words. At {ends} fleet stops you once you are quiet.", word("topic").unwrap_or("your topic"));
    let put = |mark: &Value| duty.register().update_map(seat, |m| { m.insert(MARK.into(), mark.clone()); true });
    if let Err(why) = set_expert_width(duty, owner, seat, &expert_width_day(&settings, now + AWAKE_HARD_MAX_S)) { return refuse(why); }
    if let Err(why) = put(&mark) { return refuse(format!("its record did not take the new end: {why}")); }
    // Filed before the start, as an opening is, so its new end stops it however the start goes: the pass that ends experts
    // finds them by this row, so one the register dropped is filed again.
    let filed = experts::with_table(&duty.global_dir, k.expiry.lock_wait_s, |table| {
        let sid = word("sid").or_else(|| record.get("session").and_then(Value::as_str)).unwrap_or(seat);
        let row = table.entry(sid.to_owned()).or_insert_with(|| json!({"domain": word("topic").unwrap_or(seat), "topic": word("topic").unwrap_or(seat)}));
        (row[AWAKE], row["state"], row["last_used"]) = (json!(seat), json!("warm"), json!(record::epoch_ts(now)));
        Ok(((), true))
    });
    let mut answer = match filed {
        Ok(()) => {
            let full: Vec<String> = ["seat", "resume", seat, "--first-turn", &turn].map(str::to_owned).into();
            super::start::seat_start_verb(duty, call, &full, &full[2..], StartMode::Resume)
        }
        Err(why) => refuse(why.to_string()),
    };
    if answer["rc"] == json!(0) {
        if let Some(lines) = answer["lines"].as_array_mut() { lines.insert(0, json!(format!("fleet seat resume: {seat} {OPEN_UNTIL}{ends}"))); }
    } else if !answer["notes"].to_string().contains("IS RUNNING in ") {
        if let Err(why) = put(old) { return refuse(format!("its start failed ({}) and its old end was not put back: {why}", answer["notes"])); }
    }
    answer
}

fn refuse(why: impl std::fmt::Display) -> Value { CliAnswer::refuse(1, format!("fleet expert open: {why}; nothing was started")).to_value() }

#[allow(clippy::too_many_arguments)]
fn open_agent(
    duty: &SeatsDuty, call: &Call<'_>, k: &experts::Knobs, topic: &str, sid: &str,
    seat: &str, seat_rec: &Map<String, Value>, goal: &str, resume_sid: Option<&str>, apply: bool, dry: bool, now: f64,
) -> Value {
    let Ok(asker) = experts::caller_name(call.caller_text("name")) else {
        return CliAnswer::refuse(1, experts::UNNAMED_CALLER.into()).to_value();
    };
    let gone = crate::wake::relaunch::process_gone(seat, seat_rec, &duty.walk_census(), &duty.proc_root);
    let held = experts::seat_hold_notice(&duty.global_dir, seat, seat_rec, now);
    if dry || !apply {
        let state = match gone {
            crate::wake::relaunch::ProcessGone::Live => "live (no start needed)".to_owned(),
            crate::wake::relaunch::ProcessGone::Gone => match resume_sid {
                Some(s) => format!("down (would start via `fleet seat start {seat} --resume {s}` -> `agy --conversation {s}`)"),
                None => "down (would start via ordinary `fleet seat start`)".to_owned(),
            },
            crate::wake::relaunch::ProcessGone::Unknown => "process state unknown (no start)".to_owned(),
        };
        let mut lines = vec![format!("fleet expert open {topic}: sends [ACT] goal row to @{seat}; {state}")];
        if let Some((why, _)) = &held { lines.push(format!("  row would wait: {why}; start refused while held")); }
        lines.push("  nothing was started; --apply starts it".into());
        return CliAnswer::out(0, lines).to_value();
    }
    let Some((post, _)) = duty.expert_chat() else { return refuse("no chat post door is bound to this front"); };
    let posted = match experts::post_agent_ask(&duty.global_dir, post, now, k.ask_timeout_s, Some(topic), sid, seat, seat_rec, asker, goal, true) {
        Ok(p) => p,
        Err(why) => return refuse(why),
    };
    let field = |key| posted.get(key).and_then(Value::as_str).unwrap_or("");
    let row_line = format!("fleet expert open {topic}: sent [ACT] goal row {} in {} to @{seat} as {}", field("row_id"), field("room"), field("ask_id"));
    let status_line = format!("  `fleet expert ask --status {}` reads its reply (`--wait` waits for it)", field("ask_id"));
    if let Some((why, _)) = &held {
        return CliAnswer::out(0, vec![row_line, format!("  row waits (start held): {why}"), status_line]).to_value();
    }
    match gone {
        crate::wake::relaunch::ProcessGone::Live => CliAnswer::out(0, vec![row_line, format!("  {seat} is already live; row wakes it"), status_line]).to_value(),
        crate::wake::relaunch::ProcessGone::Unknown => CliAnswer::out(0, vec![row_line, format!("  {seat}'s process state is unknown; no duplicate start ran"), status_line]).to_value(),
        crate::wake::relaunch::ProcessGone::Gone => {
            let mut full: Vec<String> = ["seat", "start", seat].iter().map(|w| (*w).to_owned()).collect();
            if let Some(s) = resume_sid {
                full.push("--resume".to_owned());
                full.push(s.to_owned());
            }
            let mut answer = super::start::seat_start_verb(duty, call, &full, &full[2..], StartMode::Start);
            if let Some(lines) = answer.get_mut("lines").and_then(Value::as_array_mut) {
                lines.insert(0, json!(status_line));
                lines.insert(0, json!(row_line));
            }
            answer
        }
    }
}

/// Wake an unbound `agy` expert row (`harness == "antigravity"`, no seat record named) as `expert-<topic>` resuming
/// its registered conversation id (`agy --conversation <sid>`).
#[allow(clippy::too_many_arguments)]
fn open_agy_expert(
    duty: &SeatsDuty, call: &Call<'_>, k: &experts::Knobs, topic: &str, sid: &str, row: &Map<String, Value>,
    goal: &str, asked_cwd: Option<String>, apply: bool, dry: bool, now: f64,
) -> Value {
    let said = |key: &str| row.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let Some(cwd) = asked_cwd.or_else(|| said("session_cwd").or_else(|| said("repo")).map(str::to_owned)).filter(|d| Path::new(d).is_dir()) else {
        return refuse(format!("the folder agy conversation {sid} ran in is not there"));
    };
    let seat = seat_of(topic);
    if let Some(why) = record::owner_name_refusal(&duty.global_dir, &seat) { return refuse(why); }
    let held = match duty.register().get_map(&seat) { Ok(r) => r, Err(why) => return refuse(format!("the register did not read: {why}")) };
    if let Some(rec) = &held {
        if !rec.contains_key(MARK) { return refuse(format!("a seat named {seat} is there and is no expert")); }
        if crate::wake::relaunch::process_gone(&seat, rec, &duty.walk_census(), &duty.proc_root) != crate::wake::relaunch::ProcessGone::Gone {
            return refuse(format!("{seat} is awake, or whether it is does not read"));
        }
    }
    let asker = call.caller_text("name").filter(|n| !n.is_empty()).unwrap_or("owner").to_owned();
    let until = now + k.awake_max_s;
    let ends = record::epoch_ts(until).unwrap_or_else(|| until.to_string());
    let plan = format!("fleet expert open {topic}: {seat} resumes agy conversation {sid} in {cwd} (agy --conversation {sid}) until {ends}");
    if dry || !apply {
        return CliAnswer::out(0, vec![plan, "  nothing was started; --apply starts it".to_owned()]).to_value();
    }
    if held.is_none() {
        let mut add: Vec<String> = [seat.as_str(), "--harness", crate::recipe::VENDOR_CLI, "--family", "gemini-agy", "--cli", "agy", "--cwd", &cwd].iter().map(|w| (*w).to_owned()).collect();
        if let Some(home) = said("config_home") {
            add.extend(["--agent-cmd".to_owned(), format!("env HOME={} agy", crate::recipe::quote(home))]);
        }
        let added = super::enrolment::seat_add(duty, call, &add);
        if added.rc != 0 { return added.to_value(); }
    }
    let mark = json!({"topic": topic, "sid": sid, "until": until, "at": now, "by": asker, "goal": goal});
    if let Err(why) = duty.register().update_map(&seat, |m| {
        m.insert(MARK.into(), mark.clone());
        m.insert("worktree".into(), json!(cwd));
        true
    }) { return refuse(format!("{seat}'s record did not take the goal's end: {why}")); }
    let _ = experts::with_table(&duty.global_dir, k.expiry.lock_wait_s, |table| {
        if let Some(r) = table.get_mut(sid).and_then(Value::as_object_mut) {
            r.insert(AWAKE.into(), json!(seat));
            r.insert("state".into(), json!("warm"));
            r.insert("last_used".into(), json!(record::epoch_ts(now)));
            return Ok(((), true));
        }
        Ok(((), false))
    });
    let turn = format!("You are the expert on {topic}, woken for ONE goal: {goal}\n\nWhen the goal is answered, post the answer as one row to {asker} (`fleet dm {asker} -- ...`), then end with `fleet seat stop {seat}`. At {ends} your time ends.");
    let full: Vec<String> = ["seat", "start", &seat, "--first-turn", &turn, "--resume", sid].iter().map(|w| (*w).to_owned()).collect();
    let mut answer = super::start::seat_start_verb(duty, call, &full, &full[2..], StartMode::Start);
    if let Some(lines) = answer.get_mut("lines").and_then(Value::as_array_mut) { lines.insert(0, json!(plan)); }
    answer
}

pub(super) fn open(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> Value {
    let (mut words, mut goal, mut apply, mut dry, mut allow_compact, mut at) = (Vec::new(), None, false, false, false, rest.iter());
    let (mut asked, mut asked_cwd, mut thin) = (None, None, None);
    while let Some(word) = at.next() {
        match word.as_str() {
            "--goal" => goal = at.next().map(|g| g.trim().to_owned()).filter(|g| !g.is_empty()),
            "--model" => match at.next().map(|m| m.trim()).filter(|m| !m.is_empty() && !m.starts_with('-')) {
                Some(model) => asked = Some(model.to_owned()),
                None => return CliAnswer::refuse(2, USAGE.to_owned()).to_value(),
            },
            "--cwd" => match at.next().map(|d| d.trim()).filter(|d| !d.is_empty() && !d.starts_with('-')) {
                Some(dir) => asked_cwd = Some(dir.to_owned()),
                None => return CliAnswer::refuse(2, USAGE.to_owned()).to_value(),
            },
            "--thin" => match at.next().map(|w| w.trim()).filter(|w| !w.is_empty() && !w.starts_with('-')) {
                Some(why) => thin = Some(why.to_owned()),
                None => return CliAnswer::refuse(2, USAGE.to_owned()).to_value(),
            },
            "--allow-compact" => allow_compact = true,
            "--apply" => apply = true,
            "--dry-run" => dry = true,
            w if w.starts_with('-') => return CliAnswer::refuse(2, USAGE.to_owned()).to_value(),
            w => words.push(w.to_owned()),
        }
    }
    let (Some(topic), Some(goal), 1) = (words.first().cloned(), goal, words.len()) else { return CliAnswer::refuse(2, USAGE.to_owned()).to_value() };
    let k = match expert_knobs(&duty.global_dir, &duty.state_root) { Ok(k) => k, Err(why) => return refuse(format!("its settings did not read: {why}")) };
    let now = record::now_epoch();
    let table = match experts::read(&duty.global_dir) { Ok(t) => t, Err(why) => return refuse(why) };
    let (sid, row) = match experts::find_expert(&table, &topic) {
        Some(found) => found,
        None => {
            if let Some((seat, seat_rec)) = experts::direct_non_claude_seat(Some(&duty.state_root), &topic) {
                let sid = seat_rec.get("session").and_then(Value::as_str).unwrap_or(&seat).to_owned();
                return open_agent(duty, call, &k, &topic, &sid, &seat, &seat_rec, &goal, None, apply, dry, now);
            }
            return refuse(format!("no expert session is registered for {topic} (`fleet expert build {topic}` makes one)"));
        }
    };
    let said = |key: &str| row.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let agent = experts::resolve_agent_record(Some(&duty.state_root), &table, &sid, Some(&row));
    if experts::row_is_non_claude(&row) || agent.as_ref().is_some_and(|(_, rec)| experts::seat_is_non_claude(rec)) {
        let agy_resume = experts::is_agy_row(&row).then_some(sid.as_str()).filter(|s| crate::census::valid_session_id(s));
        return match agent {
            Some((seat, seat_rec)) => open_agent(duty, call, &k, &topic, &sid, &seat, &seat_rec, &goal, agy_resume, apply, dry, now),
            None if experts::is_agy_row(&row) => open_agy_expert(duty, call, &k, &topic, &sid, &row, &goal, asked_cwd, apply, dry, now),
            None => refuse(format!("without a bound seat, Fleet cannot verify this session is in the native store for {}", said("harness").unwrap_or("this program"))),
        };
    }
    let mut homes = crate::home::config_homes(&k.hook_homes, duty.global_dir.parent().unwrap_or(&duty.global_dir));
    // A conversation begun here is filed under its own login home, whatever homes the hooks read.
    homes.extend(said("config_home").map(PathBuf::from));
    // Two processes on one session write over each other's conversation.
    let census = duty.walk_census();
    let check_live = |check_sid: &str| -> Result<(), Value> {
        match experts::live_holders(&census, check_sid, &|pid| experts::proc_argv(&duty.proc_root, pid)) {
            Err(why) => Err(refuse(format!("whether a live process holds session {check_sid} is unknown ({why})"))),
            Ok(held) if !held.is_empty() => Err(refuse(format!("session {check_sid} runs in a live process (pid {}); `fleet expert ask` asks it where it is", held.iter().map(|h| h.pid.to_string()).collect::<Vec<_>>().join(", ")))),
            Ok(_) => Ok(()),
        }
    };
    if let Err(ans) = check_live(&sid) { return ans; }
    let (transcript, pack_sid) = match crate::expert_fork::locate(&homes, &sid).or_else(|why| said("transcript").map(PathBuf::from).filter(|p| p.is_file()).ok_or(why)) {
        Ok(t) => (t, sid.clone()),
        Err(why) => {
            // If a born conversation's first run died before Claude wrote its transcript, recover from the pack it came from.
            let Some(from_pack) = said(BORN_OF) else { return refuse(why) };
            if let Err(ans) = check_live(from_pack) { return ans; }
            match crate::expert_fork::locate(&homes, from_pack) {
                Ok(t) => (t, from_pack.to_owned()),
                Err(_) => return refuse(why),
            }
        }
    };
    let warmth = match crate::expert_fork::read_warmth(&transcript, now, k.ask_warm_ttl_s, false) { Ok(w) => w, Err(why) => return refuse(why) };
    let seat = renamed_expert_seat(duty, &topic, &sid).unwrap_or_else(|| seat_of(&topic));
    // Claude Code finds a session by the folder it is resumed from: explicit --cwd, else the conversation's own, else the
    // folder the seat record names (where a moved seat's record points), else session_cwd or repo — but only where
    // warmth.cwd is None, never in place of a folder the conversation itself names.
    let record_worktree = duty.register().get_map(&seat).ok().flatten()
        .and_then(|rec| rec.get("worktree").and_then(Value::as_str).filter(|d| !d.is_empty()).map(str::to_owned))
        .filter(|d| Path::new(d).is_dir());
    let mut cwd = match asked_cwd.clone()
        .or_else(|| warmth.cwd.clone().filter(|d| Path::new(d).is_dir()))
        .or(record_worktree)
        .or_else(|| warmth.cwd.is_none().then(|| said("session_cwd").or_else(|| said("repo")).map(str::to_owned)).flatten())
        .filter(|d| Path::new(d).is_dir())
    {
        Some(d) => d,
        None => return refuse(format!("the folder session {sid} ran in is not there")),
    };
    // A pack nobody has asked yet begins a conversation of its own under a new id: Claude Code keeps a resumed one on
    // the tools its transcript began with, and a pack began with none of today's.
    let born = if warmth.last_request.is_none() { match experts::pack_text(&transcript) { Ok(text) => text, Err(why) => return refuse(why) } } else { None };
    // A pack a build recorded must read as one: else its size is unread, and no --thin stands for that.
    let built = row.get("recall").is_some() || said("source_session").is_some();
    let fresh_pack = warmth.last_request.is_none() && built && (said(BORN_OF).is_none() || pack_sid != sid);
    if born.is_none() && fresh_pack { return refuse(format!("{} holds no pack, so what its memory holds is unknown", transcript.display())); }
    // A thin memory is no expert: refused before anything starts. Where cv was found to hold nothing, there is nothing to fill.
    let born_tokens = born.as_ref().map(|text| (text.len() / 4) as i64);
    let holds_nothing = row.get("recall").and_then(|r| r.get("found")).and_then(Value::as_i64) == Some(0);
    let of_subject = row.get("recall").and_then(|r| r.get("subject")).and_then(Value::as_bool) == Some(true);
    let thin_memory = born_tokens.filter(|t| *t < k.seed_floor_tokens && !holds_nothing && !of_subject).map(|tokens| {
        let words: Vec<&str> = row.get("recall").and_then(|r| r.get("words")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let words = if words.is_empty() { "W1,W2".to_owned() } else { format!("{},MORE", words.join(",")) };
        let repo = said("repo").map(|r| format!(" --repo {r}")).unwrap_or_default();
        format!("its memory holds {tokens} tokens, under the floor of {}. Fill it first: `fleet expert build {topic} --words {words}{repo}` (better: --tasks T1,T2, the rows of its area; add --files F1,F2 for code it must know), or open it as it is with `--thin \"WHY\"`", k.seed_floor_tokens)
    });
    if let (Some(why), None, true) = (&thin_memory, &thin, apply && !dry) { return refuse(why); }
    // A conversation begun from a pack gets a folder of its own, never the one its builder or opener stands in.
    let own_room = if born.is_some() && asked_cwd.is_none() {
        said("repo").filter(|d| Path::new(d).is_dir()).or(Some(cwd.as_str())).and_then(super::addfill::checkout)
            .map(|(_, main)| (format!("{}-wt/seats/{seat}", main.display()), main.display().to_string()))
    } else {
        None
    };
    let mut trust_at = None;
    if let Some((room, main)) = &own_room {
        if !Path::new(room).is_dir() { trust_at = Some(main.clone()); }
        cwd = room.clone();
    }
    let asker_info = duty.expert_asker(call);
    let pays = experts::held_out(&duty.global_dir, asker_info.project.as_deref());
    let (home, via) = match experts::ask_home(Ok(Vec::new()), Some(&transcript), said("config_home"), &asker_info, &pays) { Ok(found) => found, Err(why) => return refuse(why) };
    // Start in a folder the login home trusts, else refuse BEFORE adding a seat or opening a pane and name one.
    let home_path = Path::new(&home);
    let trust_dir = trust_at.clone().unwrap_or_else(|| cwd.clone());
    match crate::home::start_trust(home_path, Path::new(&trust_dir), None) {
        Ok(crate::home::StartTrust::Held | crate::home::StartTrust::Owed) => {}
        Ok(_) => {
            // If no explicit --cwd was given and the expert's repository itself is trusted, start there.
            let repo_trusted = (asked_cwd.is_none() && own_room.is_none())
                .then(|| said("repo").filter(|r| *r != cwd && Path::new(r).is_dir()))
                .flatten()
                .filter(|r| matches!(crate::home::start_trust(home_path, Path::new(r), None), Ok(crate::home::StartTrust::Held | crate::home::StartTrust::Owed)));
            if let Some(repo) = repo_trusted {
                cwd = repo.to_owned();
            } else {
                match duty.pane_trust_refusal(home_path, Path::new(&trust_dir), None, None) {
                    Ok(Some(why)) => return refuse(why),
                    Err(err) => return refuse(format!("its folder trust did not read: {err}")),
                    Ok(None) => {}
                }
            }
        }
        Err(err) => return refuse(format!("its folder trust did not read: {err}")),
    }
    // A held expert skips seat add and enrols its key before seat start checks the name.
    if let Some(why) = record::owner_name_refusal(&duty.global_dir, &seat) { return refuse(why); }
    let held = match duty.register().get_map(&seat) { Ok(r) => r, Err(why) => return refuse(format!("the register did not read: {why}")) };
    // The project its own record names (`fleet seat set`) stands over every later waking; a first one takes that of the
    // agents already standing in that checkout, else of the repository itself (shared with `fleet seat add` autofill).
    let filed = held.as_ref().and_then(|r| r.get("project")).and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned);
    let project = filed.or_else(|| standing_project(duty, said("repo").filter(|d| Path::new(d).is_dir()).unwrap_or(&cwd), &seat)).or_else(|| [said("repo").filter(|d| Path::new(d).is_dir()), Some(cwd.as_str())]
        .into_iter()
        .flatten()
        .find_map(|dir| super::addfill::project_of_folder(&duty.global_dir, dir).ok().flatten()))
        .or_else(|| said("project").map(str::to_owned))
        .or_else(|| asker_info.project.clone());
    if let Some(rec) = &held {
        if !rec.contains_key(MARK) { return refuse(format!("a seat named {seat} is there and is no expert")); }
        let census = duty.walk_census();
        if crate::wake::relaunch::process_gone(&seat, rec, &census, &duty.proc_root) != crate::wake::relaunch::ProcessGone::Gone {
            return refuse(format!("{seat} is awake, or whether it is does not read"));
        }
    }
    let settings = match super::settings::start_settings_map(&duty.global_dir) { Ok(map) => map, Err(why) => return refuse(why) };
    // The model an ordinary seat starts on, never the one the old conversation ran nor the one an earlier wake left on
    // the record.
    let model = match asked {
        Some(model) => model,
        None => {
            let mut record = held.clone().unwrap_or_else(|| [("harness".to_owned(), json!(crate::recipe::CLAUDE_NATIVE))].into_iter().collect());
            record.insert("seat".into(), json!(seat));
            record.remove("model");
            record.remove("model_source");
            match super::start_args::chosen_model(None, &record, &settings) { Some(model) => model, None => return refuse("no seat default model is set (seat.start_model); name one with --model") }
        }
    };
    let window = match compact_window(&settings, home_path, &model) { Ok(w) => w, Err(why) => return refuse(why) };
    let held_tokens = born_tokens.unwrap_or(warmth.context_tokens);
    let (memory, mem_pct) = memory_summary(held_tokens, window);
    let near_full = held_tokens > 0 && mem_pct >= COMPACT_WARN_PCT;
    let asker = call.caller_text("name").filter(|n| !n.is_empty()).unwrap_or("owner").to_owned();
    let whose = format!("it runs {}", experts::payer_words(&home, via));
    let awake_s = k.awake_max_s;
    let until = now + awake_s;
    let ends = record::epoch_ts(until).unwrap_or_else(|| until.to_string());
    let living = living_code_note(duty, &settings, &topic, &row, &cwd, &seat);
    let mut turn = format!("You are the expert on {topic}, woken for ONE goal: {goal}\n\nOrchestrate: keep your own context small and give legwork to subagents, one or two at a time, never more. Stay quiet: speak only by rows, and only when you have something to say. When the goal is answered, post the answer as one row to {asker} (`fleet dm {asker} -- ...`), then end with `fleet seat stop {seat}`. At {ends} your time ends: fleet then stops you as soon as no turn of yours runs and no helper of yours works, and at the latest after {}s. Do nothing outside this goal.", AWAKE_HARD_MAX_S as u64);
    if let Some(note) = &living {
        turn.push_str("\n\n");
        turn.push_str(note);
    }
    let run_sid = if born.is_some() { crate::fold::uuid4() } else { sid.clone() };
    let memory_file = crate::expert_demovb::path(&duty.global_dir, &topic);
    if born.is_some() {
        turn = format!("FIRST read {} whole, in parts small enough that nothing is cut: it is your memory, and this conversation holds it from then on.\n\n{turn}", memory_file.display());
    }
    // Its width holds as long as it can be awake: to the hard bound, where that lies past its end.
    let width_day = expert_width_day(&settings, hard_max_s(duty, &settings).map_or(until, |max| until.max(now + max)));
    let proj_words = project.as_deref().map(|p| format!(", project {p}")).unwrap_or_default();
    let begins = if born.is_some() { format!("begins a conversation of its own from the pack {pack_sid}") } else { format!("resumes session {sid}") };
    let plan = format!("fleet expert open {topic}: {seat} {begins} in {cwd} (model {model}{proj_words}, width {EXPERT_WIDTH}, {memory}) until {ends}; {whose}");
    if dry || !apply {
        let mut lines = vec![plan];
        if let Some(note) = &living {
            lines.push(format!("  {note}"));
        }
        if near_full {
            lines.push(format!("  WARNING {memory}: resuming will compact before reading the goal (run `fleet expert rebuild {topic}`, pick a wider --model, or pass --allow-compact with --apply)"));
        }
        if let (Some(why), None) = (&thin_memory, &thin) {
            lines.push(format!("  --apply would refuse: {why}"));
        }
        lines.push("  nothing was started; --apply starts it".to_owned());
        return CliAnswer::out(0, lines).to_value();
    }
    if near_full && !allow_compact {
        return refuse(format!("session {sid} has {memory}, so the first turn would compact before reading the goal; run `fleet expert rebuild {topic}`, pick a wider --model, or pass --allow-compact"));
    }
    if let (Some((room, _)), true) = (&own_room, trust_at.is_some()) {
        let made = crate::seattree::plan_room_make(room).and_then(|plan| crate::seattree::make_room(&plan));
        if let Err(why) = made { return refuse(format!("its own folder {room} could not be made ({why}); name one with --cwd")); }
        match duty.pane_trust_refusal(home_path, Path::new(room), None, None) {
            Ok(None) => {}
            Ok(Some(why)) => return refuse(why),
            Err(err) => return refuse(format!("its folder trust did not read: {err}")),
        }
    }
    if held.is_none() {
        let add: Vec<String> = [seat.as_str(), "--harness", crate::recipe::CLAUDE_NATIVE, "--family", "claude", "--cwd", &cwd, "--config-home", &home, "--model", &model].iter().map(|w| (*w).to_owned()).collect();
        let added = super::enrolment::seat_add(duty, call, &add);
        if added.rc != 0 { return added.to_value(); }
    }
    let mut mark = json!({"topic": topic, "sid": run_sid, "until": until, "at": now, "by": asker, "goal": goal});
    if let (Some(why), true) = (&thin, thin_memory.is_some()) { mark["thin"] = json!(why); }
    if let Err(why) = duty.register().update_map(&seat, |m| {
        for (key, value) in [(MARK, mark.clone()), ("worktree", json!(cwd)), ("config_home", json!(home)), ("model", json!(model))] { m.insert(key.into(), value); }
        if let Some(proj) = &project { m.insert("project".into(), json!(proj)); }
        // Its role says what it is and brings its key no right: whoever wants it to hold one gives it by name.
        if crate::keycheck::role_word(m).is_none() {
            m.insert("role".into(), json!("expert"));
            m.insert(crate::keycheck::ROLE_RIGHTS.into(), json!([]));
        }
        true
    }) { return refuse(format!("{seat}'s record did not take the goal's end: {why}")); }
    let seat_rec = match duty.register().get_map(&seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return refuse(format!("{seat}'s record disappeared after add")),
        Err(why) => return refuse(format!("{seat}'s record did not read: {why}")),
    };
    let default_grants = duty
        .default_grants
        .as_ref()
        .and_then(|read| crate::identity::enrolment_grants(read()).ok())
        .map(|set| set.into_iter().collect::<Vec<String>>());
    if let Err(why) = crate::keycheck::ensure_local_seat_key(
        &duty.global_dir,
        &duty.state_root,
        &settings,
        default_grants.as_deref(),
        &duty.proc_root,
        &seat,
        &seat_rec,
    ) {
        return refuse(why);
    }
    if let Err(why) = set_expert_width(duty, &asker, &seat, &width_day) {
        return refuse(format!("could not cap {seat} at width {EXPERT_WIDTH}: {why}"));
    }
    if let Some(text) = &born {
        if let Err(why) = crate::expert_demovb::keep(&duty.global_dir, &topic, text) { return refuse(why); }
    }
    let (prev_config_home, prev_state, prev_transcript, prev_born_of) = (
        row.get("config_home").cloned(),
        row.get("state").cloned(),
        row.get("transcript").cloned(),
        row.get(BORN_OF).cloned(),
    );
    // Filed before the start, so a start that half succeeds is still stopped at its end.
    if let Err(why) = experts::with_table(&duty.global_dir, k.expiry.lock_wait_s, |table| {
        let Some(mut filed) = table.remove(&sid) else { return Ok(((), false)) };
        if let Some(row) = filed.as_object_mut() {
            row.insert(AWAKE.into(), json!(seat));
            if let (Some(why), true) = (&thin, thin_memory.is_some()) { row.insert("thin".into(), json!(why)); }
            row.insert("state".into(), json!("warm"));
            row.insert("last_used".into(), json!(record::epoch_ts(now)));
            if born.is_some() {
                // The new conversation is found by its id under its paying login home; the pack stays on disk, named here.
                row.remove("transcript");
                row.insert("config_home".into(), json!(home));
                row.insert(BORN_OF.into(), json!(pack_sid));
            }
        }
        table.insert(run_sid.clone(), filed);
        Ok(((), true))
    }) {
        return refuse(why);
    }
    let which = if born.is_some() { ["--", "--session-id"] } else { ["--resume", ""] };
    let mut full: Vec<String> = ["seat", "start", &seat, "--first-turn", &turn, "--model", &model].iter().map(|w| (*w).to_owned()).collect();
    full.extend(which.iter().filter(|w| !w.is_empty()).map(|w| (*w).to_owned()));
    full.push(run_sid.clone());
    let mut answer = super::start::seat_start_verb(duty, call, &full, &full[2..], StartMode::Start);
    let started_in_pane = answer.get("notes").and_then(Value::as_array)
        .is_some_and(|n| n.iter().filter_map(Value::as_str).any(|s| s.contains("IS RUNNING in ")));
    if born.is_some() && answer.get("rc") != Some(&json!(0)) && !started_in_pane {
        // Nothing began under the new id, so the pack is the expert again and the next opening finds it.
        let back = experts::with_table(&duty.global_dir, k.expiry.lock_wait_s, |table| {
            if let Some(mut filed) = table.remove(&run_sid) {
                if let Some(row) = filed.as_object_mut() {
                    row.remove(AWAKE);
                    match &prev_born_of {
                        Some(v) => { row.insert(BORN_OF.into(), v.clone()); }
                        None => { row.remove(BORN_OF); }
                    }
                    row.insert("state".into(), prev_state.clone().unwrap_or_else(|| json!("archived")));
                    match &prev_transcript {
                        Some(v) => { row.insert("transcript".into(), v.clone()); }
                        None if prev_born_of.is_none() => { row.insert("transcript".into(), json!(transcript)); }
                        None => { row.remove("transcript"); }
                    }
                    match &prev_config_home {
                        Some(v) => { row.insert("config_home".into(), v.clone()); }
                        None => { row.remove("config_home"); }
                    }
                }
                table.insert(sid.clone(), filed);
            }
            Ok(((), true))
        });
        if let Err(why) = back { return refuse(format!("the start failed and the pack {sid} did not go back to the registry: {why}")); }
    }
    if let Some(lines) = answer.get_mut("lines").and_then(Value::as_array_mut) { lines.insert(0, json!(plan)); }
    answer
}

fn hard_max_s(_duty: &SeatsDuty, _settings: &Map<String, Value>) -> Option<f64> {
    Some(AWAKE_HARD_MAX_S)
}

/// What still works in an expert past its end, and what of it did not read. Empty of all three: it is quiet.
#[derive(Default)]
struct Left { turn: bool, helpers: Vec<crate::helperdoor::Helper>, unread: Vec<String> }

impl Left {
    fn quiet(&self) -> bool { !self.turn && self.helpers.is_empty() && self.unread.is_empty() }
}

/// Read by the readers a restart waits on: the turn as its hooks date it, the helpers its restart door counts. One whose
/// process is gone has neither.
fn left_in(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, now: f64) -> Left {
    let mut left = Left::default();
    if crate::wake::relaunch::process_gone(seat, record, &duty.walk_census(), &duty.proc_root) == crate::wake::relaunch::ProcessGone::Gone {
        return left;
    }
    if super::relaunch::turn_runs(duty, record, now) {
        left.turn = true;
    } else if !super::relaunch::turn_over(duty, record, now) {
        left.unread.push("whether a turn of it runs did not read from its hooks".to_owned());
    }
    match super::relaunch::door_of(duty, record, None) {
        Some(at) => {
            let found = match &at.source {
                // With each helper's folder and job, which the row names.
                super::relaunch::DoorSource::Claude { dirs, census } => crate::helperdoor::living_brief_with(dirs, at.since, census.as_ref(), &Default::default()),
                super::relaunch::DoorSource::Counted { .. } => at.reading_summary(),
            };
            left.unread.extend(found.unknown());
            left.helpers = found.helpers;
        }
        None => left.unread.push("its helpers could not be listed: no transcript of its session is found".to_owned()),
    }
    left
}

/// The one row whoever opened an expert gets when it was ended with work left.
fn cut_row(by: &str, seat: &str, topic: &str, left: &Left) -> String {
    let mut lost: Vec<String> = left.helpers.iter().map(|h| {
        let said = |v: &Option<String>| v.clone().unwrap_or_else(|| "none named".to_owned());
        format!("helper \"{}\" ({}), folder {}, job {}", h.what, h.id, said(&h.folder), said(&h.job))
    }).collect();
    if left.turn { lost.push("its turn was running".to_owned()); }
    lost.extend(left.unread.iter().cloned());
    format!("[ACT] @{by} expert {seat} was stopped at its hard bound ({}s) with work left: {}. Wake it again: `fleet expert open {} --goal \"...\" --apply`", AWAKE_HARD_MAX_S as u64, lost.join("; "), crate::recipe::quote(topic))
}

/// Each expert seat whose window has passed is stopped by the ordinary `fleet seat stop`, once it is quiet or past its
/// hard bound. -> one line per seat acted on. `tell` posts the row of one ended with work left.
pub fn sleep_ended_experts(global: &Path, state_root: &Path, now: f64, tell: fleetd_bones::bnw::Tell) -> Result<Vec<String>, String> {
    if state_root == global && global.join("fleetd-front/seats").is_dir() {
        return Err(format!(
            "sleep_ended_experts: state_root is global dir {}, but seat records live in fleetd-front/seats; awake experts left untouched",
            global.display()
        ));
    }
    sleep_on(&SeatsDuty::new(global, state_root, None).with_seat_tell(tell), now)
}

fn sleep_on(duty: &SeatsDuty, now: f64) -> Result<Vec<String>, String> {
    let table = experts::read(&duty.global_dir)?;
    let owed_dir = super::cuts::dir(&duty.state_root);
    let mut owed = !super::cuts::read(&owed_dir).is_empty();
    let awake: Vec<(String, String)> = table.iter()
        .filter_map(|(sid, row)| row.get(AWAKE).and_then(Value::as_str).map(|seat| (sid.clone(), seat.to_owned())))
        .collect();
    if awake.is_empty() && !owed { return Ok(Vec::new()); }
    let k = expert_knobs(&duty.global_dir, &duty.state_root)?;
    let settings = read_settings_map(&duty.global_dir)?;
    let hard_max = hard_max_s(duty, &settings);
    let mut said = Vec::new();
    for (sid, seat) in awake {
        let record = duty.register().get_map(&seat).map_err(|e| format!("{seat}: {e}"))?;
        if let Some(record) = record {
            let records_dir = duty.state_root.join("seats");
            // What a stop at the hard bound cuts, told once it has stopped.
            let mut cut = None;
            let (reason, force) = match record.get(MARK).and_then(|m| m.get("sid")).and_then(Value::as_str) {
                Some(marked_sid) if marked_sid == sid.as_str() => {
                    if ended(&record, now).is_none() { continue; }
                    let mark = &record[MARK];
                    let word = |key: &str| mark.get(key).and_then(Value::as_str).unwrap_or("");
                    let left = left_in(duty, &seat, &record, now);
                    let opened = mark.get("at").and_then(Value::as_f64)
                        .or_else(|| mark.get("until").and_then(Value::as_f64).map(|until| until - k.awake_max_s));
                    let hard = hard_max.zip(opened).is_some_and(|(max, at)| now >= at + max);
                    if !left.quiet() && !hard {
                        if !left.unread.is_empty() && mark.get("unread_said").is_none() {
                            let line = format!("{seat}: past its end and not stopped, because it may still work: {}", left.unread.join("; "));
                            crate::wake::relaunch::append_log(&records_dir, &seat, &line);
                            duty.register().update_map(&seat, |m| { m.get_mut(MARK).map(|mark| mark["unread_said"] = json!(true)).is_some() })
                                .map_err(|e| format!("{seat}: {e}"))?;
                            said.push(line);
                        }
                        let bound = hard_max.zip(opened).map_or(f64::INFINITY, |(max, at)| at + max);
                        let fresh = (now + GOES_ON_S).min(bound);
                        duty.register().update_map(&seat, |m| m.get_mut(MARK).map(|mark| {
                            if mark.get("at").is_none() {
                                if let Some(at) = opened { mark["at"] = json!(at); }
                            }
                            mark["until"] = json!(fresh);
                            true
                        }).is_some()).map_err(|e| format!("{seat}: {e}"))?;
                        continue;
                    }
                    if !left.quiet() {
                        let by = word("by").to_owned();
                        cut = Some((cut_row(&by, &seat, word("topic"), &left), by));
                    }
                    ("the expert's time ran out", !left.quiet())
                }
                _ => ("the expert's mark was missing", true),
            };
            let mut words: Vec<String> = [seat.as_str(), "--reason", reason].iter().map(|w| (*w).to_owned()).collect();
            if force { words.push("--force".to_owned()); }
            // `--stays` may have taken this one out since the table was read.
            if experts::read(&duty.global_dir)?.get(&sid).and_then(|r| r.get(AWAKE)).and_then(Value::as_str) != Some(seat.as_str()) { continue; }
            let stopped = super::as_kernel(BY, |call| super::lifecycle::seat_stop(duty, call, &words));
            said.extend(stopped.lines.iter().chain(&stopped.notes).cloned());
            if stopped.rc != 0 { continue; }
            let _ = clear_expert_width(duty, BY, &seat);
            if let Some((row, by)) = cut {
                crate::wake::relaunch::append_log(&records_dir, &seat, &row);
                if by.is_empty() {
                    crate::wake::relaunch::append_log(&records_dir, &seat, "that row was not sent: its mark names nobody who opened it");
                } else {
                    let key = format!("expert-cut-{sid}-{}", record[MARK]["until"]);
                    match super::cuts::file(&owed_dir, &key, &json!({"to": by, "by": by, "seat": seat, "body": row})) {
                        Ok(_) => owed = true,
                        Err(why) => crate::wake::relaunch::append_log(&records_dir, &seat, &format!("that row was not filed ({why})")),
                    }
                }
                said.push(row);
            }
        }
        // Retire this opening, once its row is already owed.
        experts::with_table(&duty.global_dir, k.expiry.lock_wait_s, |current| {
            let Some(row) = current.get_mut(&sid).and_then(Value::as_object_mut) else { return Ok(((), false)) };
            let same = row.get(AWAKE) == table[&sid].get(AWAKE) && row.get("last_used") == table[&sid].get("last_used");
            if same { row.remove(AWAKE); }
            Ok(((), same))
        }).map_err(|e| e.to_string())?;
    }
    if owed { super::cuts::deliver(&owed_dir, &duty.state_root.join("seats"), duty.seat_tell.as_ref())?; }
    Ok(said)
}

/// The setting that names the experts an alarm may open: each word `TOPIC=AREA`, the area written as a seat's is.
const ALARM_OPEN: &str = "experts.alarm_open";
/// The registry row's list of when an alarm opened its expert.
const OPENED: &str = "alarm_opened";
const ALARM_DAY_S: f64 = 86_400.0;
/// Openings by alarm in one day, over all areas.
const ALARMS_A_DAY: usize = 2;

/// An alarm that names `asks` (its program, then the paths its row names) was told to `to`. Where the area it falls in has
/// no keeper awake and `experts.alarm_open` names an expert for it, that expert is opened once through `fleet expert open
/// --goal`, to answer `to`. One open expert per area, two openings a day; a rest on the expert's seat stands.
pub fn open_for_alarm(duty: &SeatsDuty, asks: &[String], to: &str, alarm: &str, now: f64) -> Option<String> {
    let settings = read_settings_map(&duty.global_dir).unwrap_or_default();
    let setting = |key: &str| super::settings::fleet_setting(&settings, key, &duty.state_root).ok();
    let named: Vec<crate::realms::Claim> = setting(ALARM_OPEN)?.as_array()?.iter().filter_map(Value::as_str)
        .filter_map(|w| w.split_once('=')).map(|(topic, area)| crate::realms::Claim::of(topic.trim(), area)).collect();
    if named.is_empty() { return None; }
    let realms = crate::realms::Realms { global: &duty.global_dir, state_root: &duty.state_root, chat_dir: duty.chat_dir.as_deref(), setting: &setting, now };
    let claims = realms.claims();
    // An awake keeper takes its own alarm. A record that does not read is no proof that its seat sleeps.
    let awake = |seat: &str| crate::lead::reached(&duty.global_dir, duty.chat_dir.as_deref(), seat, now)
        .is_some_and(|live| duty.register().get_map(&live).ok().flatten().is_none_or(|r| crate::wake::rest::stop_words(&r).is_none()));
    if asks.iter().any(|ask| matches!(realms.alarm_keeper(&claims, ask, None), crate::realms::Keeper::One { seat, .. } if awake(&seat))) { return None; }
    let topic = asks.iter().find_map(|ask| match realms.alarm_keeper(&named, ask, None) { crate::realms::Keeper::One { seat, .. } => Some(seat), _ => None })?;
    if crate::lifecycle::read_rest(&duty.global_dir, &seat_of(&topic)).standing(now).is_some() { return None; }
    let k = expert_knobs(&duty.global_dir, &duty.state_root).ok()?;
    // Counted before the start, under the registry's lock: a start that fails is not tried again for the next alarm.
    let taken = experts::with_table(&duty.global_dir, k.expiry.lock_wait_s, |table| {
        let at = |row: &Value| row.get(OPENED).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).filter(|t| now - t < ALARM_DAY_S).collect::<Vec<_>>()).unwrap_or_default();
        if table.values().map(|row| at(row).len()).sum::<usize>() >= ALARMS_A_DAY { return Ok((false, false)); }
        let Some((sid, row)) = experts::find_expert(table, &topic) else { return Ok((false, false)) };
        if row.contains_key(AWAKE) { return Ok((false, false)); }
        let Some(row) = table.get_mut(&sid) else { return Ok((false, false)) };
        let mut opened = at(row);
        opened.push(now);
        row[OPENED] = json!(opened);
        Ok((true, true))
    });
    if !matches!(taken, Ok(true)) { return None; }
    let goal = format!("an alarm in your area came in and no seat awake keeps it. Answer it, or hand it on by a row to whoever must act. The alarm: {alarm}");
    let words: Vec<String> = [topic.as_str(), "--goal", &goal, "--apply"].iter().map(|w| (*w).to_owned()).collect();
    let answer = super::as_kernel(to, |call| open(duty, call, &words));
    Some(format!("alarm open of {topic}: {answer}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::census::{Census, Kind, Row};

    const SID: &str = "0b7c1a52-6f1e-4f55-9a51-2f6d0c9a1e11";

    /// A registry row for topic `land` with its transcript, and the duty over them with `census`.
    fn duty_over(tag: &str, awake: bool, census: Census) -> (PathBuf, SeatsDuty) {
        let root = std::env::temp_dir().join(format!("expertwake-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, work) = (root.join("_global"), root.join("repo"));
        for dir in [&global.join("fleetd-front/seats"), &work] { std::fs::create_dir_all(dir).unwrap(); }
        let transcript = root.join(format!("{SID}.jsonl"));
        std::fs::write(&transcript, format!("{}\n", json!({"type": "user", "cwd": work}))).unwrap();
        let mut row = json!({"domain": "land", "topic": "land", "state": "archived", "harness": "claude", "transcript": transcript, "session_cwd": work});
        if awake { row["awake"] = json!("expert-land"); }
        std::fs::write(global.join(experts::FILE), json!({SID: row}).to_string()).unwrap();
        let mut duty = SeatsDuty::new(&global, &global.join("fleetd-front"), None);
        bootstrap_front_admin(&duty.state_root);
        duty.census_fn = Some(Arc::new(move |_| census.clone()));
        duty = bind_test_seat_word(duty, global);
        (root, duty)
    }

    #[test]
    fn an_awake_expert_is_stopped_once_its_window_has_passed() {
        let (root, duty) = duty_over("sleep", true, Census::default());
        let mut woken = json!({"seat": "expert-land", "harness": "claude-native", "pane_host": "headless", "expert": {"topic": "land", "sid": SID, "until": 2000.0}}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "expert-land", &mut woken).unwrap();
        let record = || duty.register().get_map("expert-land").unwrap().unwrap();
        assert_eq!(sleep_on(&duty, 1999.0).unwrap(), Vec::<String>::new(), "inside its window it is left alone");
        assert!(experts::read(&duty.global_dir).unwrap()[SID].get(AWAKE).is_some());
        let said = sleep_on(&duty, 2000.0).unwrap();
        assert!(crate::wake::rest::stop_words(&record()).is_some(), "it is marked stopped, so no waker brings it back: {said:?}");
        assert!(experts::read(&duty.global_dir).unwrap()[SID].get(AWAKE).is_none(), "{said:?}");
        assert!(ended(&record(), 2000.0).is_some(), "and no start of it goes on");
        let _ = std::fs::remove_dir_all(root);

        let (root, duty) = duty_over("stays", true, Census::default());
        let mut woken = json!({"seat": "expert-land", "harness": "claude-native", "pane_host": "headless", "session": SID, "expert": {"topic": "land", "sid": SID, "until": 2000.0}}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "expert-land", &mut woken).unwrap();
        let settings = duty.global_dir.join("settings.json");
        let widths = || serde_json::from_str::<Value>(&std::fs::read_to_string(&settings).unwrap()).unwrap()[CAP_BY_FAMILY_KEY].clone();
        let width = |words: Value| std::fs::write(&settings, json!({(CAP_BY_FAMILY_KEY): words}).to_string()).unwrap();
        let run = |words: &[&str]| {
            let words: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
            super::super::as_kernel("tester", |call| if words[0] == "--rename" { super::super::rehome::seat_rename(&duty, call, &words[1..]) } else { super::super::seatset::serve(&duty, call, &words) })
        };
        width(json!(["claude=16", "expert-land=2:valid_until=2026-12-30"]));
        let done = run(&["expert-land", "--stays"]);
        assert_eq!(done.rc, 0, "{:?} {:?}", done.lines, done.notes);
        assert!(sleep_on(&duty, 100_000.0).unwrap().is_empty(), "it stays");
        let held = duty.register().get_map("expert-land").unwrap().unwrap();
        assert!(!held.contains_key(MARK) && crate::wake::rest::stop_words(&held).is_none(), "{held:?}");
        let row = experts::read(&duty.global_dir).unwrap()[SID].clone();
        assert!(row.get(AWAKE).is_none() && row["topic"] == json!("land"), "the topic stays registered: {row}");
        assert_eq!(widths(), json!(["claude=16"]));
        let again = run(&["expert-land", "--stays"]);
        assert!(again.rc == 0 && again.lines.join(" ").contains("no expert"), "{:?}", again.lines);
        width(json!(["claude=16", "expert-land=8"]));
        let renamed = run(&["--rename", "expert-land", "fleet-demomc-expert", "--apply"]);
        assert_eq!(renamed.rc, 0, "{:?}", renamed.lines);
        assert_eq!(duty.register().get_map("fleet-demomc-expert").unwrap().unwrap()["session"], json!(SID));
        assert_eq!(widths(), json!(["claude=16", "fleet-demomc-expert=8"]), "{:?}", renamed.lines);
        let _ = std::fs::remove_dir_all(root);

    }

    const HELPER: &str = "a1111111111111111";
    type Told = Arc<std::sync::Mutex<Vec<(String, String)>>>;

    /// An awake expert with a live process in a pane, its end 10 s past `now`, opened `age_s` ago by `tester`: its turn
    /// as its hooks date it (`turn`: Some(true) runs, Some(false) over, None no record) and one helper that runs or
    /// none.
    fn past_end(tag: &str, turn: Option<bool>, helper: bool, age_s: f64, aged: bool) -> (PathBuf, SeatsDuty, Told) {
        const PID: i32 = 888;
        const LEADER: i32 = 100;
        let now = record::now_epoch();
        let mut c = Census::default();
        c.rows.push(Row {
            pid: PID, ppid: LEADER, starttime: 50, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("expert-land".into()), home: None, session: Some(SID.into()), session_via: None,
            attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: Some("pane-1".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false,
        });
        c.by_seat.insert("expert-land".into(), vec![PID]);
        let (root, mut duty) = duty_over(tag, true, Census::default());
        let proc_root = root.join("proc");
        let old_proc = proc_root.join(PID.to_string());
        std::fs::create_dir_all(&old_proc).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["50".to_owned(), "0".to_owned(), "0".to_owned()]);
        std::fs::write(old_proc.join("stat"), format!("{PID} (claude) {}", stat.join(" "))).unwrap();
        let cfg = root.join("cfg");
        let proj = cfg.join("projects/-w");
        let sub = proj.join(SID).join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(proj.join(format!("{SID}.jsonl")), format!("{}\n", json!({"type": "user", "cwd": root.join("repo")}))).unwrap();
        if helper {
            std::fs::write(sub.join(format!("agent-{HELPER}.meta.json")), json!({"description": "check the queue", "model": "m-1"}).to_string()).unwrap();
            std::fs::write(sub.join(format!("agent-{HELPER}.jsonl")), format!("{}\n", json!({"type": "user", "timestamp": record::epoch_ts(now).unwrap(), "message": {"role": "user", "content": "BRIEF"}}))).unwrap();
        }
        if let Some(runs) = turn {
            let hooks = duty.global_dir.join(".state/reflex-state").join(SID);
            std::fs::create_dir_all(&hooks).unwrap();
            let mut counters = json!({"turn-opened-at": now - 30.0});
            if !runs { counters["turn-ended-at"] = json!(now - 20.0); }
            std::fs::write(hooks.join("counters.json"), counters.to_string()).unwrap();
        }
        std::fs::write(duty.global_dir.join("settings.json"), json!({
            "seats.relaunch_now_settle_s": 0.0
        }).to_string()).unwrap();
        duty.timings.relaunch_now_exit_s = Some(1.0);
        duty.timings.relaunch_now_look_s = Some(0.05);
        let live_census = Arc::new(std::sync::Mutex::new(c));
        let read_c = Arc::clone(&live_census);
        duty.proc_root = proc_root;
        duty.census_fn = Some(Arc::new(move |_| read_c.lock().unwrap().clone()));
        struct StopHost { old_proc: PathBuf, census: Arc<std::sync::Mutex<Census>> }
        impl crate::host::PaneHost for StopHost {
            fn name(&self) -> &str { "orca" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<crate::host::Pane>, crate::host::HostError> {
                Ok(vec![crate::host::Pane { handle: "pane-1".into(), alive: true, leader: Some(i64::from(LEADER)), ..Default::default() }])
            }
            fn start(&self, _: &crate::host::Start) -> Result<String, crate::host::HostError> { Ok("pane-2".into()) }
            fn tail(&self, _: &str, _: usize) -> Result<String, crate::host::HostError> { Ok(String::new()) }
            fn stop(&self, _: &str) -> Result<(), crate::host::HostError> {
                let _ = std::fs::remove_dir_all(&self.old_proc);
                *self.census.lock().unwrap() = Census::default();
                Ok(())
            }
            fn send(&self, _: &str, _: &str, _: bool) -> Result<(), crate::host::HostError> { Ok(()) }
        }
        duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(StopHost { old_proc: old_proc.clone(), census: Arc::clone(&live_census) }) as Box<dyn crate::host::PaneHost>)));
        let told: Told = Arc::default();
        let into = Arc::clone(&told);
        duty = duty.with_seat_tell(Arc::new(move |to: &str, body: &str, _: &str| { into.lock().unwrap().push((to.to_owned(), body.to_owned())); Ok(()) }));
        let mut mark = json!({"topic": "land", "sid": SID, "until": now - 10.0, "by": "tester"});
        if aged { mark["at"] = json!(now - age_s); }
        let mut woken = json!({
            "seat": "expert-land", "harness": "claude-native", "pane_host": "orca", "handle": "pane-1",
            "config_home": cfg, "session": SID, "started_at": now - 60.0,
            "expert": mark
        }).as_object().unwrap().clone();
        record::put_map(&duty.register(), "expert-land", &mut woken).unwrap();
        (root, duty, told)
    }

    fn stopped(duty: &SeatsDuty) -> bool {
        let stopped = crate::wake::rest::stop_words(&duty.register().get_map("expert-land").unwrap().unwrap()).is_some();
        assert_eq!(experts::read(&duty.global_dir).unwrap()[SID].get(AWAKE).is_none(), stopped, "awake goes with the stop, and only with it");
        stopped
    }

    // danger: lost-data: a clock ends an expert in the middle of its turn.
    #[test]
    fn an_expert_past_its_end_with_a_running_turn_goes_on() {
        let (root, duty, told) = past_end("turn-runs", Some(true), false, 3600.0, true);
        let said = sleep_on(&duty, record::now_epoch()).unwrap();
        assert!(!stopped(&duty), "{said:?}");
        // The turn ends: now it is quiet, and stopped with no row, nothing being left. The look is past the window the
        // first pass renewed it to.
        std::fs::write(duty.global_dir.join(".state/reflex-state").join(SID).join("counters.json"), json!({"turn-opened-at": record::now_epoch() - 9.0, "turn-ended-at": record::now_epoch() - 1.0}).to_string()).unwrap();
        let said = sleep_on(&duty, record::now_epoch() + GOES_ON_S + 1.0).unwrap();
        assert!(stopped(&duty) && told.lock().unwrap().is_empty(), "{said:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: a clock cuts the helper of an expert, however long past its end it works.
    #[test]
    fn an_expert_past_its_end_with_a_working_helper_goes_on() {
        let (root, duty, told) = past_end("helper-works", Some(false), true, 3600.0, true);
        let said = sleep_on(&duty, record::now_epoch() + 3600.0).unwrap();
        assert!(!stopped(&duty), "{said:?}");
        assert!(told.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_expert_that_goes_on_carries_a_window_the_readers_do_not_end() {
        let (root, duty, told) = past_end("helper-window", Some(false), true, 3600.0, true);
        let now = record::now_epoch();
        let record = || duty.register().get_map("expert-land").unwrap().unwrap();
        assert!(ended(&record(), now).is_some(), "its window has passed to begin with");
        let said = sleep_on(&duty, now).unwrap();
        assert!(!stopped(&duty) && told.lock().unwrap().is_empty(), "{said:?}");
        let until = record()[MARK]["until"].as_f64().unwrap();
        assert!(until > now && until <= now + GOES_ON_S + 1.0, "renewed a little at a time, never past the hard bound: {until}");
        assert!(ended(&record(), now).is_none(), "no start of it, and no relaunch of it, is refused");
        // The helper ends: the next look past the renewed window stops it, quiet, with no row.
        std::fs::write(duty.global_dir.join(".state/reflex-state").join(SID).join("counters.json"), json!({"turn-opened-at": now - 30.0, "turn-ended-at": now - 20.0}).to_string()).unwrap();
        std::fs::remove_dir_all(root.join("cfg/projects/-w").join(SID).join("subagents")).unwrap();
        let said = sleep_on(&duty, until + 1.0).unwrap();
        assert!(stopped(&duty) && told.lock().unwrap().is_empty(), "{said:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    // A renewed window must not carry its hard bound with it, or an expert that keeps working is never stopped.
    #[test]
    fn a_renewed_window_does_not_move_the_hard_bound_of_a_mark_without_at() {
        let (root, duty, told) = past_end("no-at", Some(false), true, 0.0, false);
        let now = record::now_epoch();
        let record = || duty.register().get_map("expert-land").unwrap().unwrap();
        // No `at`: the opening is read as its old window less 3600 s, so 3590 s back.
        let said = sleep_on(&duty, now).unwrap();
        assert!(!stopped(&duty), "{said:?}");
        assert!(record()[MARK].get("at").is_some(), "the opening is written with the window, in the same write");
        let until = record()[MARK]["until"].as_f64().unwrap();
        assert!(until > now && ended(&record(), now).is_none(), "{until}");
        let said = sleep_on(&duty, until).unwrap();
        assert!(!stopped(&duty), "{said:?}");
        let later = record()[MARK]["until"].as_f64().unwrap();
        assert!(later > until, "and it is renewed again: {later}");
        let said = sleep_on(&duty, now + 28_800.0).unwrap();
        assert!(stopped(&duty) && told.lock().unwrap().len() == 1, "{said:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: a helper cut at the hard bound and told to nobody is found by accident.
    #[test]
    fn past_the_hard_bound_a_working_helper_is_cut_and_the_opener_told_once() {
        let (root, duty, told) = past_end("hard-bound", Some(false), true, 30_000.0, true);
        let said = sleep_on(&duty, record::now_epoch()).unwrap();
        assert!(stopped(&duty), "{said:?}");
        assert_eq!(sleep_on(&duty, record::now_epoch()).unwrap(), Vec::<String>::new());
        let told = told.lock().unwrap();
        assert_eq!(told.len(), 1, "one row: {told:?}");
        let (to, row) = &told[0];
        assert!(to == "tester" && row.contains("expert-land") && row.contains(HELPER) && row.contains("check the queue") && row.contains("fleet expert open land --goal"), "{to}: {row}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_mark_missing_expert_stopped_with_work_left_is_told_once() {
        let (root, mut duty, told) = past_end("mark-missing", Some(false), true, 30_000.0, true);
        // An opener to tell: the integrator seat is tester, and no rest or archive stands for it.
        std::fs::write(duty.global_dir.join("settings.json"), json!({
            "seats.relaunch_now_settle_s": 0.0,
            "seats.integrator_seat": "tester"
        }).to_string()).unwrap();
        duty.timings.relaunch_now_exit_s = Some(1.0);
        duty.timings.relaunch_now_look_s = Some(0.05);
        // Work left: a helper cut by the stop, read by duty::cuts::left_under.
        let door = json!({
            "seat": "expert-land", "session": SID, "by": "tester", "phase": "cut",
            "asked_at": record::now_epoch(), "until": record::now_epoch(), "since": 0.0,
            "helpers": [{"id": HELPER, "what": "check the queue", "kind": "subagent", "model": "m-1", "brief": "BRIEF", "fate": "cut"}]
        });
        std::fs::write(duty.state_root.join("seats").join(format!("expert-land{}", crate::helperdoor::FILE)), door.to_string()).unwrap();
        // Remove the expert mark: the sweep takes its "mark was missing" arm, force-stops, files no row.
        duty.register().update_map("expert-land", |m| { m.remove(MARK); true }).unwrap();
        let said = sleep_on(&duty, record::now_epoch()).unwrap();
        assert!(stopped(&duty), "{said:?}");
        let told = told.lock().unwrap();
        assert_eq!(told.len(), 1, "one row for the mark-missing stop: {told:?}");
        let (to, row) = &told[0];
        assert!(to == "tester" && row.contains("expert-land") && row.contains(HELPER), "{to}: {row}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_quiet_expert_past_its_end_holding_an_open_lane_is_told_once() {
        // turn over, no helpers: left.quiet() is true, so the sweep sets no cut and passes no --force.
        let (root, mut duty, told) = past_end("quiet-lane", Some(false), false, 30_000.0, true);
        // An opener to tell: the integrator seat is tester, and no rest or archive stands for it.
        std::fs::write(duty.global_dir.join("settings.json"), json!({
            "seats.relaunch_now_settle_s": 0.0,
            "seats.integrator_seat": "tester"
        }).to_string()).unwrap();
        duty.timings.relaunch_now_exit_s = Some(1.0);
        duty.timings.relaunch_now_look_s = Some(0.05);
        // An open lane held by the seat: duty::cuts::lanes reads it, so left_under is not empty.
        let book = duty.global_dir.join("chat/.claims.json");
        std::fs::create_dir_all(book.parent().unwrap()).unwrap();
        std::fs::write(&book, json!({"worktree:fleet:open-lane": {"holder": "expert-land", "exp_wall": record::now_epoch() + 3600.0}}).to_string()).unwrap();
        let said = sleep_on(&duty, record::now_epoch()).unwrap();
        assert!(stopped(&duty), "{said:?}");
        let told = told.lock().unwrap();
        assert_eq!(told.len(), 1, "one row for the quiet stop with an open lane: {told:?}");
        let (to, row) = &told[0];
        assert!(to == "tester" && row.contains("expert-land") && row.contains("open-lane"), "{to}: {row}");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: a failed tell outlives the stop, even when no expert is awake.
    #[test]
    fn past_the_hard_bound_retries_the_same_cut() {
        let (root, duty, _) = past_end("cut-retry", Some(false), true, 30_000.0, true);
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent = Arc::clone(&attempts);
        let duty = duty.with_seat_tell(Arc::new(move |to, body, key| {
            let mut sent = sent.lock().unwrap();
            sent.push((to.to_owned(), body.to_owned(), key.to_owned()));
            if sent.len() == 1 { Err("chat unavailable".into()) } else { Ok(()) }
        }));
        let said = sleep_on(&duty, record::now_epoch()).unwrap();
        assert!(stopped(&duty));
        assert_eq!(attempts.lock().unwrap().len(), 1);
        assert!(sleep_on(&duty, record::now_epoch()).unwrap().is_empty());
        assert_eq!(attempts.lock().unwrap().len(), 2, "retry on the very next sweep");
        assert!(sleep_on(&duty, record::now_epoch()).unwrap().is_empty());
        let sent = attempts.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1]);
        assert!(sent[0].0 == "tester" && said.contains(&sent[0].1) && sent[0].2.starts_with(&format!("expert-cut-{SID}-")));
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: settling a cut must not retire another opening or forget its predecessor. The owed rows now live
    // in the one place of every stop (duty::cuts), so an older row that the chat refused stays there beside the new one.
    #[test]
    fn past_the_hard_bound_settles_only_the_delivered_cut() {
        let (root, duty, _) = past_end("cut-reopen", Some(false), true, 30_000.0, true);
        let global = duty.global_dir.clone();
        let owed_dir = super::cuts::dir(&duty.state_root);
        super::cuts::file(&owed_dir, "older", &json!({"to": "first", "by": "first", "body": "old", "seat": "expert-land"})).unwrap();
        let duty = duty.with_seat_tell(Arc::new(move |to, _, _| {
            if to == "first" { return Err("still unavailable".into()); }
            experts::with_table(&global, 1.0, |table| {
                let row = table.get_mut(SID).unwrap();
                assert!(row.get(AWAKE).is_none());
                row[AWAKE] = json!("expert-land");
                Ok(((), true))
            }).unwrap();
            Ok(())
        }));
        sleep_on(&duty, record::now_epoch()).unwrap();
        let row = &experts::read(&duty.global_dir).unwrap()[SID];
        assert_eq!(row[AWAKE], "expert-land");
        let owed = super::cuts::read(&owed_dir);
        assert_eq!(owed.len(), 1, "the delivered cut is gone, the refused one stands: {owed:?}");
        assert_eq!(owed["older"]["body"], "old");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: a state that does not read is no proof of quiet; it is said once, not on every pass.
    #[test]
    fn an_expert_whose_state_does_not_read_goes_on_and_it_is_said_once() {
        let (root, duty, _told) = past_end("unread", None, false, 3600.0, true);
        let said = sleep_on(&duty, record::now_epoch()).unwrap();
        assert!(!stopped(&duty) && said.iter().any(|l| l.contains("did not read")), "{said:?}");
        assert_eq!(sleep_on(&duty, record::now_epoch()).unwrap(), Vec::<String>::new());
        assert!(!stopped(&duty));
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: money: a wake starts turns on an account and a model, both the asker's to choose, not the old conversation's.
    #[test]
    fn a_wake_runs_on_the_askers_account_and_the_seat_default_model() {
        let (root, duty) = duty_over("pays", false, Census::default());
        for (name, email) in [("held", "team@example.org"), ("mine", "me@example.org")] {
            std::fs::create_dir_all(root.join(name).join("projects/-w")).unwrap();
            std::fs::write(root.join(name).join(".claude.json"), json!({"oauthAccount": {"emailAddress": email}, "projects": {root.join("repo").to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        }
        let transcript = root.join("held/projects/-w").join(format!("{SID}.jsonl"));
        std::fs::rename(root.join(format!("{SID}.jsonl")), &transcript).unwrap();
        std::fs::write(&transcript, format!("{}\n{}\n", json!({"type": "user", "cwd": root.join("repo")}),
            json!({"type": "assistant", "timestamp": "2026-12-18T09:00:00Z", "message": {"model": "claude-old-1", "usage": {"input_tokens": 1}}}))).unwrap();
        std::fs::remove_dir(root.join("mine/projects/-w")).unwrap();
        std::fs::remove_dir(root.join("mine/projects")).unwrap();
        std::os::unix::fs::symlink(root.join("held/projects"), root.join("mine/projects")).unwrap();
        std::fs::write(duty.global_dir.join("settings.json"), json!({"switchrule.excluded_homes": ["team@example.org"], "seat.start_model": "claude-default-9"}).to_string()).unwrap();
        std::fs::write(duty.global_dir.join(experts::FILE), json!({SID: {"domain": "land", "topic": "land", "harness": "claude", "transcript": transcript, "config_home": root.join("held")}}).to_string()).unwrap();
        let mut asker = json!({"seat": "tester", "harness": "claude-native", "config_home": root.join("mine")}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "tester", &mut asker).unwrap();
        let words: Vec<String> = ["land", "--goal", "g", "--dry-run"].iter().map(|w| (*w).to_owned()).collect();
        let said = super::super::as_kernel("tester", |call| open(&duty, call, &words)).to_string();
        assert!(said.contains("me@example.org): yours") && !said.contains("team@example.org") && said.contains("model claude-default-9"), "{said}");
        let mut renamed = json!({"seat": "demoqb-expert-claude", "harness": "claude-native", "pane_host": "headless", "expert": {"topic": "land", "sid": SID, "until": 1.0}}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "demoqb-expert-claude", &mut renamed).unwrap();
        let renamed_said = super::super::as_kernel("tester", |call| open(&duty, call, &words)).to_string();
        assert!(renamed_said.contains("demoqb-expert-claude resumes session") && !renamed_said.contains("expert-land"), "the renamed expert wakes its own seat: {renamed_said}");
        // The record an earlier wake left says its model was launched and chosen: the next wake still takes the default.
        let mut woken = json!({"seat": "expert-land", "harness": "claude-native", "pane_host": "headless", "expert": {"topic": "land", "sid": SID, "until": 1.0},
            "model": "claude-old-2", "model_source": "launch", "model_chosen_at": 1.0}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "expert-land", &mut woken).unwrap();
        let again = super::super::as_kernel("tester", |call| open(&duty, call, &words)).to_string();
        assert!(again.contains("model claude-default-9"), "{again}");
        for bad in [&["--model"][..], &["--model", " "], &["--model", "--apply"]] {
            let words: Vec<String> = ["land", "--goal", "g"].iter().chain(bad).map(|w| (*w).to_owned()).collect();
            let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
            assert!(answer["rc"] == json!(2) && answer.to_string().contains("usage: fleet expert open"), "{bad:?}: {answer}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: a wake whose own `seat add` is refused wakes nobody, ever.
    #[test]
    fn a_wake_records_its_seat_through_the_ordinary_add() {
        let (root, duty) = duty_over("adds", false, Census::default());
        let mine = root.join("mine");
        std::fs::create_dir_all(mine.join("projects/-w")).unwrap();
        std::fs::write(mine.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "me@example.org"}, "projects": {root.join("repo").to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        std::fs::rename(root.join(format!("{SID}.jsonl")), mine.join("projects/-w").join(format!("{SID}.jsonl"))).unwrap();
        std::fs::write(duty.global_dir.join(experts::FILE), json!({SID: {"domain": "land", "topic": "land", "harness": "claude", "transcript": mine.join("projects/-w").join(format!("{SID}.jsonl")), "session_cwd": root.join("repo"), "config_home": mine}}).to_string()).unwrap();
        let mut asker = json!({"seat": "tester", "harness": "claude-native", "config_home": mine}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "tester", &mut asker).unwrap();
        // A rest stands on the name, so the start refuses after the add and no program is launched; and a rest is never broken.
        crate::wake::rest::mark(&duty.global_dir, "expert-land", "trial", "owner", "owner", None, record::now_epoch()).unwrap();
        let words: Vec<String> = ["land", "--goal", "say what stops the queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        let seat = duty.register().get_map("expert-land").unwrap().unwrap_or_else(|| panic!("no record: {answer}"));
        assert_eq!(seat.get("family"), Some(&json!("claude")), "{answer}");
        assert!(answer["rc"] != json!(0) && answer.to_string().to_lowercase().contains("rest"), "a resting name is not started: {answer}");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: money: an alarm that opens experts without a bound spends an account all day.
    #[test]
    fn an_alarm_opens_a_named_expert_only_where_no_keeper_is_awake_and_twice_a_day() {
        let (root, duty) = duty_over("alarm", false, Census::default());
        let settings = duty.global_dir.join("settings.json");
        let asks = ["prog".to_owned(), "crates/app-land/src/x.rs".to_owned()];
        // A rest on the expert's name keeps the start from launching anything here; a second name is left free of it below.
        let call = |now: f64| open_for_alarm(&duty, &asks, "tester", "red", now);
        let opened = || experts::read(&duty.global_dir).unwrap()[SID].get(OPENED).and_then(Value::as_array).map_or(0, Vec::len);
        assert_eq!((call(10.0), opened()), (None, 0), "the setting is empty by default");
        std::fs::write(&settings, json!({"experts.alarm_open": ["land=crates/app-land"]}).to_string()).unwrap();
        let mut keeper = json!({"seat": "lander", "harness": "claude-native", "area": "crates/app-land | landing"}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "lander", &mut keeper).unwrap();
        assert_eq!((call(10.0), opened()), (None, 0), "an awake keeper takes its own alarm");
        keeper.insert("stopped".into(), json!(true));
        record::put_map(&duty.register(), "lander", &mut keeper).unwrap();
        crate::wake::rest::mark(&duty.global_dir, "expert-land", "trial", "owner", "owner", None, record::now_epoch()).unwrap();
        assert_eq!((call(record::now_epoch()), opened()), (None, 0), "a rest is never broken");
        std::fs::remove_file(crate::lifecycle::rest_path(&duty.global_dir, "expert-land")).unwrap();
        assert!(call(10.0).is_some_and(|s| s.starts_with("alarm open of land")), "its keeper sleeps");
        assert!(call(11.0).is_some() && opened() == 2, "a second the same day");
        assert_eq!((call(12.0), opened()), (None, 2), "and no third");
        assert!(call(12.0 + ALARM_DAY_S).is_some(), "the next day again");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: a second process on a session that runs writes over its conversation.
    #[test]
    fn a_session_that_runs_is_not_started_again() {
        let mut census = Census::default();
        census.rows.push(Row {
            pid: 4242, ppid: 1, starttime: 7, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some("other".into()), home: None, session: Some(SID.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
            cwd: None, pane: None, leader: None, parent_pid: None, headless: false, child: false,
        });
        let (root, duty) = duty_over("beside", false, census);
        let words: Vec<String> = ["land", "--goal", "say what stops the queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert!(answer["rc"] == json!(1) && answer.to_string().contains("pid 4242"), "{answer}");
        assert!(duty.register().get_map("expert-land").unwrap().is_none(), "nothing was recorded");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: opening a never-opened expert must record the repository's project so pane placement never fails
    #[test]
    fn an_open_on_a_never_opened_topic_names_its_repository_project() {
        let (root, duty) = duty_over("repo-proj", false, Census::default());
        let repo = root.join("repo");
        let mine = root.join("mine");
        std::fs::create_dir_all(mine.join("projects/-w")).unwrap();
        std::fs::write(
            mine.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "me@example.org"}, "projects": {repo.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
        ).unwrap();
        let transcript = mine.join("projects/-w").join(format!("{SID}.jsonl"));
        std::fs::rename(root.join(format!("{SID}.jsonl")), &transcript).unwrap();
        std::fs::write(
            duty.global_dir.join("registry.json"),
            json!({"projects": {"fleet-demo": {"name": "fleet-demo", "path": repo}}}).to_string(),
        ).unwrap();
        std::fs::write(
            duty.global_dir.join("settings.json"),
            json!({"seats.pane_project_folders": ["*"], "seat.start_model": "claude-default-9"}).to_string(),
        ).unwrap();
        std::fs::write(
            duty.global_dir.join(experts::FILE),
            json!({SID: {"domain": "land", "topic": "land", "harness": "claude", "transcript": transcript, "session_cwd": repo, "repo": repo, "config_home": mine}}).to_string(),
        ).unwrap();
        let mut asker = json!({"seat": "tester", "harness": "claude-native", "config_home": mine}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "tester", &mut asker).unwrap();
        crate::wake::rest::mark(&duty.global_dir, "expert-land", "trial", "owner", "owner", None, record::now_epoch()).unwrap();
        // The agents already standing in that checkout say its project, over the name the folder would give.
        std::fs::create_dir_all(&repo).unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&repo).status().unwrap().success());
        let mut standing = json!({"seat": "standing", "harness": "claude-native", "worktree": repo, "project": "fleet-team"}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "standing", &mut standing).unwrap();
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        let seat = duty.register().get_map("expert-land").unwrap().unwrap_or_else(|| panic!("no record: {answer}"));
        assert_eq!(seat.get("project"), Some(&json!("fleet-team")), "record must name the standing agents' project: {seat:?}; {answer}");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: login: opening an expert in a folder its login home does not trust strands the pane on Claude Code's trust page
    #[test]
    fn an_open_in_an_untrusted_folder_refuses_before_opening_a_pane_and_names_a_trusted_one() {
        let (root, duty) = duty_over("untrusted-open", false, Census::default());
        let parent = root.join("dev-root");
        let untrusted_repo = parent.join("archive-repo");
        std::fs::create_dir_all(untrusted_repo.join(".git")).unwrap();
        let mine = root.join("mine");
        std::fs::create_dir_all(mine.join("projects/-w")).unwrap();
        std::fs::write(
            mine.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "me@example.org"}, "projects": {parent.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
        ).unwrap();
        let transcript = mine.join("projects/-w").join(format!("{SID}.jsonl"));
        std::fs::write(&transcript, format!("{}\n", json!({"type": "user", "cwd": untrusted_repo}))).unwrap();
        std::fs::write(
            duty.global_dir.join("settings.json"),
            json!({"seat.start_model": "claude-default-9"}).to_string(),
        ).unwrap();
        std::fs::write(
            duty.global_dir.join(experts::FILE),
            json!({SID: {"domain": "land", "topic": "land", "harness": "claude", "transcript": transcript, "session_cwd": untrusted_repo, "config_home": mine}}).to_string(),
        ).unwrap();
        let mut asker = json!({"seat": "tester", "harness": "claude-native", "config_home": mine}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "tester", &mut asker).unwrap();
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        let text = answer.to_string();
        assert_eq!(answer["rc"], json!(1), "untrusted folder must refuse before opening a pane: {text}");
        assert!(duty.register().get_map("expert-land").unwrap().is_none(), "no seat record added before trust refusal: {text}");
        assert!(text.contains(parent.to_str().unwrap()), "refusal must name a folder the home trusts: {text}");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: lost-data: resuming a near-full expert compacts before reading its goal unless memory fullness is reported before starting
    #[test]
    fn an_open_of_a_near_full_session_says_how_full_the_memory_is_before_compacting() {
        let (root, duty) = duty_over("near-full", false, Census::default());
        let repo = root.join("repo");
        let mine = root.join("mine");
        std::fs::create_dir_all(mine.join("projects/-w")).unwrap();
        std::fs::write(
            mine.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "me@example.org"}, "projects": {repo.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
        ).unwrap();
        let transcript = mine.join("projects/-w").join(format!("{SID}.jsonl"));
        std::fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                json!({"type": "user", "cwd": repo}),
                json!({"type": "assistant", "timestamp": "2026-12-25T09:00:00Z", "message": {"model": "claude-default-9", "usage": {"input_tokens": 180_000}}})
            ),
        ).unwrap();
        std::fs::write(
            duty.global_dir.join("settings.json"),
            json!({"seat.start_model": "claude-default-9", "seat.model_windows": ["claude-default-9=200000"]}).to_string(),
        ).unwrap();
        std::fs::write(
            duty.global_dir.join(experts::FILE),
            json!({SID: {"domain": "land", "topic": "land", "harness": "claude", "transcript": transcript, "session_cwd": repo, "config_home": mine}}).to_string(),
        ).unwrap();
        let mut asker = json!({"seat": "tester", "harness": "claude-native", "config_home": mine}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "tester", &mut asker).unwrap();
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        let text = answer.to_string();
        assert_eq!(answer["rc"], json!(1), "near-full session must refuse before compacting away the first turn: {text}");
        assert!(text.contains("180k/200k") && text.contains("90%"), "must report exact memory fullness: {text}");
        assert!(duty.register().get_map("expert-land").unwrap().is_none(), "no seat opened before reporting fullness: {text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[derive(Clone, Default)]
    struct TestPaneHost {
        starts: Arc<std::sync::Mutex<Vec<crate::host::Start>>>,
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl crate::host::PaneHost for TestPaneHost {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<crate::host::Pane>, crate::host::HostError> { Ok(vec![]) }
        fn place(&self, _: &crate::host::Start, _: Option<&str>, _: Option<&str>) -> Result<Option<String>, crate::host::HostError> { Ok(None) }
        fn start(&self, start: &crate::host::Start) -> Result<String, crate::host::HostError> {
            let mut all = self.starts.lock().unwrap();
            all.push(start.clone());
            Ok(format!("term_{}", all.len()))
        }
        fn start_saying_all(&self, start: &crate::host::Start, said: &[&str]) -> Result<String, crate::host::HostError> {
            self.prompts.lock().unwrap().extend(said.iter().map(|s| (*s).to_owned()));
            self.start(start)
        }
        fn tail(&self, _: &str, _: usize) -> Result<String, crate::host::HostError> { Ok(String::new()) }
        fn stop(&self, _: &str) -> Result<(), crate::host::HostError> { Ok(()) }
        fn draft(&self, _: &str) -> Option<crate::host::Draft> { None }
        fn send(&self, _: &str, _: &str, _: bool) -> Result<(), crate::host::HostError> { Ok(()) }
    }

    fn bootstrap_front_admin(state_root: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let master = [7u8; 64];
        let pub_hex = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_public_key(
            &fleetd_infra::crypto::dregg_seed_key(&master, fleetd_infra::crypto::SDK_KEY_PATH),
        ));
        let admin_path = state_root.join("admin-key.json");
        std::fs::write(
            &admin_path,
            json!({
                "seed_hex": fleetd_infra::crypto::hex_encode(&master),
                "public_key_hex": pub_hex,
                "created_at": 1700000000.0
            })
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&admin_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let store = crate::identity::store::shared::at(state_root).unwrap();
        store
            .write(|s| crate::identity::store::bootstrap::bootstrap(s, crate::identity::CAPABILITIES, &pub_hex, "admin"))
            .unwrap();
    }

    fn bind_test_seat_word(duty: SeatsDuty, global: PathBuf) -> SeatsDuty {
        duty.with_seat_word(Arc::new(move |_who, key, _because, edit| {
            let path = global.join("settings.json");
            let mut doc: Map<String, Value> = std::fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            let held: Vec<String> = doc
                .get(key)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_else(|| vec!["none".to_owned()]);
            let next = edit(&held);
            doc.insert(key.to_owned(), json!(next));
            std::fs::write(&path, Value::Object(doc).to_string()).map_err(|e| e.to_string())
        }))
    }

    /// Set up a launchable expert estate with a bootstrapped identity store, recording PaneHost, stub claude, and seat_word writer.
    fn launchable_expert_estate(tag: &str) -> (PathBuf, SeatsDuty, TestPaneHost) {
        use std::os::unix::fs::PermissionsExt;
        let (root, mut duty) = duty_over(tag, false, Census::default());
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let claude = bin_dir.join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        let repo = root.join("repo");
        let mine = root.join("mine");
        std::fs::create_dir_all(mine.join("projects/-w")).unwrap();
        std::fs::write(
            mine.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "me@example.org"}, "projects": {repo.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
        ).unwrap();
        let transcript = mine.join("projects/-w").join(format!("{SID}.jsonl"));
        std::fs::rename(root.join(format!("{SID}.jsonl")), &transcript).unwrap();
        let cultures = duty.global_dir.join("cultures/plain");
        std::fs::create_dir_all(&cultures).unwrap();
        std::fs::write(cultures.join("rules.md"), "# plain\n").unwrap();
        std::fs::write(
            duty.global_dir.join("registry.json"),
            json!({"projects": {"fleet-demo": {"name": "fleet-demo", "path": repo}}}).to_string(),
        ).unwrap();
        std::fs::write(
            duty.global_dir.join("settings.json"),
            json!({
                "fleet.culture": "plain",
                "seat.start_model": "claude-default-9",
                "ram.work_tmp": "",
                "clock.zone": "America/Los_Angeles",
                "subagent_cap.by_family": ["claude=16:valid_until=2026-12-29"]
            })
            .to_string(),
        ).unwrap();
        std::fs::write(
            duty.global_dir.join(experts::FILE),
            json!({SID: {"domain": "land", "topic": "land", "harness": "claude", "transcript": transcript, "session_cwd": repo, "repo": repo, "config_home": mine}}).to_string(),
        ).unwrap();
        let mut asker = json!({"seat": "tester", "harness": "claude-native", "config_home": mine}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "tester", &mut asker).unwrap();
        let host = TestPaneHost::default();
        let built = host.clone();
        duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn crate::host::PaneHost>)));
        duty = duty.with_program_path(Some(bin_dir.into_os_string()));
        duty.timings.start_confirm_s = Some(0.0);
        duty.timings.blocking_prompt_watch_s = Some(0.0);
        (root, duty, host)
    }

    // danger: login: a held expert skips seat add and could enrol a key under the owner's name before start refuses.
    #[test]
    fn a_held_expert_with_an_owner_name_keeps_its_record_and_gets_no_key() {
        let (root, duty, host) = launchable_expert_estate("owner-name");
        let mut held = json!({"seat": "expert-land", "harness": "claude-native", "pane_host": "headless",
            "expert": {"topic": "land", "sid": SID, "until": 1.0}});
        record::put_map(&duty.register(), "expert-land", held.as_object_mut().unwrap()).unwrap();
        let before = duty.register().get_map("expert-land").unwrap().unwrap();
        let settings = duty.global_dir.join("settings.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
        doc["chat.owner_names"] = json!(["Expert-Land"]);
        std::fs::write(settings, doc.to_string()).unwrap();

        for mode in ["--apply", "--dry-run"] {
            let request = json!({"op": WORDS_OP, "words": ["expert", "open", "land", "--goal", "check queue", mode]});
            let answer = super::super::as_kernel("tester", |call| duty.call(&Call {
                op: WORDS_OP, request: request.as_object().unwrap(), caller: call.caller, roster: call.roster, deadline: call.deadline,
            })).unwrap();
            assert_eq!(duty.register().get_map("expert-land").unwrap().unwrap(), before, "{mode}: {answer}");
            assert!(!duty.global_dir.join("keys/expert-land.json").exists(), "{mode}: {answer}");
            assert!(host.starts.lock().unwrap().is_empty());
            assert_eq!(answer["rc"], json!(1), "{mode}: {answer}");
            assert!(answer.to_string().contains("fleet expert open: expert-land is a name of the owner, no agent can carry it; take another name"), "{mode}: {answer}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: opening an expert without minting and enrolling its seat key leaves it with no FLEETD_KEY_FILE so its beacon and first DM are refused
    #[test]
    fn an_open_mints_and_enrols_the_experts_seat_key_and_sets_fleetd_key_file() {
        let (root, duty, host) = launchable_expert_estate("seat-key");
        let key_path = duty.global_dir.join("keys/expert-land.json");
        assert!(!key_path.exists());
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(answer["rc"], json!(0), "open must succeed: {answer}");
        assert!(key_path.is_file(), "seat key file must be minted before start: {answer}");
        let seat_key = crate::identity::SeatKey::load(&key_path).expect("minted seat key must load");
        let store = crate::identity::store::shared::at(&duty.state_root).unwrap();
        let enrolled = store
            .read(|s| crate::identity::identities_from_store(s, &crate::identity::Deny::Words(BTreeSet::new())).map_err(|e| crate::identity::store::StoreError::new("READ", e.to_string())))
            .unwrap();
        let row = enrolled.get(seat_key.public_hex()).unwrap_or_else(|| panic!("expert-land key must be enrolled in identity store; keys={:?}", enrolled.keys().collect::<Vec<_>>()));
        assert_eq!(row.name.as_deref(), Some("expert-land"));
        let record = duty.register().get_map("expert-land").unwrap().unwrap();
        assert_eq!((&record["role"], &record["role_rights"]), (&json!("expert"), &json!([])), "its role is recorded, without rights");
        assert!(!row.capabilities.iter().any(|c| c == "seats.manage" || c == "settings.set"), "an opening gave a right: {:?}", row.capabilities);
        assert!(row.seat_id.is_some(), "enrolled as seat: {row:?}");
        let starts = host.starts.lock().unwrap();
        assert_eq!(starts.len(), 1, "one pane start recorded");
        assert!(
            starts[0].line.contains(&format!("FLEETD_KEY_FILE={}", key_path.display())),
            "launch line must export FLEETD_KEY_FILE for the expert seat: {}",
            starts[0].line
        );
        drop(starts);
        // Re-opening after the first run ended keeps the exact same key file and stays enrolled.
        let key_bytes_before = std::fs::read(&key_path).unwrap();
        let again = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(again["rc"], json!(0), "second open must succeed idempotently: {again}");
        assert_eq!(std::fs::read(&key_path).unwrap(), key_bytes_before, "existing key file must not be replaced");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: a pack resumed as a conversation keeps the tools of the day it was written, and an opening put
    // a record back into the project of its folder
    #[test]
    fn a_pack_nobody_has_asked_begins_a_conversation_of_its_own_and_the_record_keeps_its_project() {
        let (root, duty, host) = launchable_expert_estate("born-new");
        let transcript = root.join("mine/projects/-w").join(format!("{SID}.jsonl"));
        std::fs::write(&transcript, format!("{}\n{}\n",
            json!({"type": "attachment", "cwd": root.join("repo"), "attachment": {"type": "injected_context"}, "rendered": [{"content": "what the pack recalled"}]}),
            json!({"type": "user", "cwd": root.join("repo"), "message": {"role": "user", "content": "the seeds"}}))).unwrap();
        // A pack whose own line is cut off is an unread size, refused whatever --thin says.
        let whole = std::fs::read(&transcript).unwrap();
        std::fs::write(&transcript, &whole[20..]).unwrap();
        let thin: Vec<String> = ["land", "--goal", "check queue", "--apply", "--thin", "x"].iter().map(|w| (*w).to_owned()).collect();
        let cut = super::super::as_kernel("tester", |call| open(&duty, call, &thin));
        assert!(cut["rc"] == json!(1) && cut.to_string().contains("unknown") && host.starts.lock().unwrap().is_empty(), "{cut}");
        // The user seeds cannot stand in for a blank render, even with --thin.
        std::fs::write(&transcript, std::str::from_utf8(&whole).unwrap().replace("what the pack recalled", "   ")).unwrap();
        let blank = super::super::as_kernel("tester", |call| open(&duty, call, &thin));
        assert!(blank["rc"] == json!(1) && blank.to_string().contains("unknown") && host.starts.lock().unwrap().is_empty(), "{blank}");
        std::fs::write(&transcript, whole).unwrap();
        // A memory under the floor starts nothing and names the command that fills it; --thin goes on, its reason kept.
        let bare: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let refused = super::super::as_kernel("tester", |call| open(&duty, call, &bare));
        assert_eq!(refused["rc"], json!(1), "{refused}");
        assert!(refused.to_string().contains("fleet expert build land --words") && refused.to_string().contains("40000"), "{refused}");
        assert!(duty.register().get_map("expert-land").unwrap().is_none() && host.starts.lock().unwrap().is_empty());
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply", "--thin", "a new area"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(answer["rc"], json!(0), "{answer}");
        assert_eq!(duty.register().get_map("expert-land").unwrap().unwrap()[MARK]["thin"], json!("a new area"));
        let table = experts::read(&duty.global_dir).unwrap();
        let (sid, row) = experts::find_expert(&table, "land").unwrap();
        assert_ne!(sid, SID, "it has an id of its own");
        assert_eq!((row["built_from"].as_str(), row[AWAKE].as_str(), table.contains_key(SID)), (Some(SID), Some("expert-land"), false));
        let line = host.starts.lock().unwrap()[0].line.clone();
        assert!(line.contains(&format!("--session-id {sid}")) && !line.contains("--resume"), "{line}");
        let memory = duty.global_dir.join(".state/experts/memory/land.md");
        assert!(line.contains(&memory.display().to_string()), "its first turn names its memory: {line}");
        assert_eq!(std::fs::read_to_string(&memory).unwrap(), "the seeds\n\nwhat the pack recalled");
        assert_eq!(duty.register().get_map("expert-land").unwrap().unwrap()[MARK]["sid"], json!(sid), "so its end still stops it");

        // Its first conversation is on disk now: the next opening resumes that one, in the project its record was given.
        std::fs::write(root.join("mine/projects/-w").join(format!("{sid}.jsonl")), format!("{}\n{}\n", json!({"type": "user", "cwd": root.join("repo")}),
            json!({"type": "assistant", "timestamp": "2026-12-25T18:00:00Z", "cwd": root.join("repo"), "message": {"model": "claude-default-9", "usage": {"input_tokens": 9}}}))).unwrap();
        duty.register().update_map("expert-land", |m| { m.insert("project".into(), json!("the-lead-said")); true }).unwrap();
        let again = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(again["rc"], json!(0), "{again}");
        assert!(host.starts.lock().unwrap()[1].line.contains(&format!("--resume {sid}")));
        assert_eq!(duty.register().get_map("expert-land").unwrap().unwrap()["project"], json!("the-lead-said"));
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: a pack with no config_home (or a different home) opened into a new conversation lost its transcript
    // path without stamping the paying login home, and a first run that died before writing its transcript bricked the topic
    #[test]
    fn a_born_open_records_its_login_home_and_recovers_when_the_first_run_wrote_no_transcript() {
        let (root, duty, host) = launchable_expert_estate("born-home-recover");
        let mine = root.join("mine");
        let repo = root.join("repo");
        let transcript = mine.join("projects/-w").join(format!("{SID}.jsonl"));
        std::fs::write(&transcript, format!("{}\n{}\n",
            json!({"type": "attachment", "cwd": repo, "attachment": {"type": "injected_context"}, "rendered": [{"content": "pack memory"}]}),
            json!({"type": "user", "cwd": repo, "message": {"role": "user", "content": "seeds"}}))).unwrap();
        // Pack row has no config_home (matching live built rows whose config_home was not stamped).
        std::fs::write(
            duty.global_dir.join(experts::FILE),
            json!({SID: {"domain": "land", "topic": "land", "harness": "claude", "transcript": transcript, "session_cwd": repo, "repo": repo}}).to_string(),
        ).unwrap();
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply", "--thin", "seeds only"].iter().map(|w| (*w).to_owned()).collect();

        // Failed start on a pack rolls back cleanly: prior absence of config_home kept.
        crate::wake::rest::mark(&duty.global_dir, "expert-land", "trial", "owner", "owner", None, record::now_epoch()).unwrap();
        let blocked = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_ne!(blocked["rc"], json!(0), "resting seat must refuse: {blocked}");
        let rolled = experts::read(&duty.global_dir).unwrap();
        assert!(rolled.contains_key(SID), "pack row must be restored on failed start: {rolled:?}");
        assert!(rolled[SID].get("config_home").is_none(), "rollback must not leak paying home onto pack row");
        std::fs::remove_file(crate::lifecycle::rest_path(&duty.global_dir, "expert-land")).unwrap();

        // First real open succeeds: stamps config_home = mine so later opens find the new conversation even outside hook_homes.
        let first = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(first["rc"], json!(0), "{first}");
        let table = experts::read(&duty.global_dir).unwrap();
        let (sid1, row1) = experts::find_expert(&table, "land").unwrap();
        assert_ne!(sid1, SID);
        assert_eq!(row1.get("config_home").and_then(Value::as_str), Some(mine.to_str().unwrap()), "born row must record its login home: {row1:?}");

        // Suppose the first run died before Claude created <sid1>.jsonl: next open must recover from built_from (SID), not brick the topic.
        let recovered = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(recovered["rc"], json!(0), "dead first run with built_from pack on disk must recover: {recovered}");
        let table2 = experts::read(&duty.global_dir).unwrap();
        let (sid2, row2) = experts::find_expert(&table2, "land").unwrap();
        assert_ne!(sid2, sid1);
        assert_ne!(sid2, SID);
        assert_eq!(row2.get(BORN_OF).and_then(Value::as_str), Some(SID), "recovered row must still name the original pack: {row2:?}");
        assert!(host.starts.lock().unwrap()[1].line.contains(&format!("--session-id {sid2}")));

        // Once <sid2>.jsonl exists under mine, the next open finds it via row["config_home"] and resumes it.
        std::fs::write(mine.join("projects/-w").join(format!("{sid2}.jsonl")), format!("{}\n{}\n",
            json!({"type": "user", "cwd": repo}),
            json!({"type": "assistant", "timestamp": "2026-12-25T18:00:00Z", "cwd": repo, "message": {"model": "claude-default-9", "usage": {"input_tokens": 9}}}))).unwrap();
        let resumed = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(resumed["rc"], json!(0), "subsequent open must locate born session via recorded config_home: {resumed}");
        assert!(host.starts.lock().unwrap()[2].line.contains(&format!("--resume {sid2}")));
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: money: an opened expert with no width word of its own inherits the family width (16) and gets offered idle lanes
    #[test]
    fn an_open_gives_the_expert_width_two_until_its_end_time() {
        let (root, duty, _host) = launchable_expert_estate("expert-width");
        // Dry-run must not write a width word or mint a key.
        let dry_words: Vec<String> = ["land", "--goal", "check queue", "--dry-run"].iter().map(|w| (*w).to_owned()).collect();
        let dry_ans = super::super::as_kernel("tester", |call| open(&duty, call, &dry_words));
        assert_eq!(dry_ans["rc"], json!(0), "dry-run succeeds: {dry_ans}");
        let before: Value = serde_json::from_str(&std::fs::read_to_string(duty.global_dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(before["subagent_cap.by_family"], json!(["claude=16:valid_until=2026-12-29"]), "dry-run writes no width word");
        assert!(!duty.global_dir.join("keys/expert-land.json").exists(), "dry-run mints no key");

        let words: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(answer["rc"], json!(0), "open must succeed: {answer}");
        let after: Value = serde_json::from_str(&std::fs::read_to_string(duty.global_dir.join("settings.json")).unwrap()).unwrap();
        let cap_words: Vec<&str> = after["subagent_cap.by_family"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(cap_words.contains(&"claude=16:valid_until=2026-12-29"), "sibling family word preserved: {cap_words:?}");
        let own = cap_words.iter().find(|w| w.starts_with("expert-land=")).copied();
        assert!(
            own.is_some_and(|w| w.starts_with("expert-land=2:valid_until=20") && w.len() == "expert-land=2:valid_until=YYYY-MM-DD".len()),
            "expert must have its own width=2 word with valid_until day: {cap_words:?}"
        );
        // Stopping the expert once its window passes clears its own width word and leaves sibling words intact.
        let until = duty.register().get_map("expert-land").unwrap().unwrap()[MARK]["until"].as_f64().unwrap();
        sleep_on(&duty, until + 1.0).unwrap();
        let after_sleep: Value = serde_json::from_str(&std::fs::read_to_string(duty.global_dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(after_sleep["subagent_cap.by_family"], json!(["claude=16:valid_until=2026-12-29"]));
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: reached-people: when session-experts.json says awake but the seat record lost its expert mark, sleep_ended_experts must stop the seat instead of silently removing awake
    #[test]
    fn an_awake_row_whose_seat_record_lost_its_expert_mark_is_stopped_not_forgotten() {
        let (root, duty) = duty_over("missing-mark", true, Census::default());
        let mut unmarked = json!({"seat": "expert-land", "harness": "claude-native", "pane_host": "headless"}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "expert-land", &mut unmarked).unwrap();
        let said = sleep_on(&duty, 1500.0).unwrap();
        let record = duty.register().get_map("expert-land").unwrap().unwrap();
        assert!(
            crate::wake::rest::stop_words(&record).is_some(),
            "an awake expert whose record lost its mark must be stopped, never forgotten: {said:?}"
        );
        assert!(experts::read(&duty.global_dir).unwrap()[SID].get(AWAKE).is_none(), "{said:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_resume_of_a_marked_expert_seat_keeps_its_expert_mark() {
        let (root, duty, _host) = launchable_expert_estate("resume-keeps-mark");
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let opened = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(opened["rc"], json!(0), "open must succeed: {opened}");
        let before_mark = duty.register().get_map("expert-land").unwrap().unwrap()[MARK].clone();
        let resume_words: Vec<String> = ["seat", "resume", "expert-land", "--no-first-turn"].iter().map(|w| (*w).to_owned()).collect();
        let resumed = super::super::as_kernel("tester", |call| super::start::seat_start_verb(&duty, call, &resume_words, &resume_words[2..], StartMode::Resume));
        assert_eq!(resumed["rc"], json!(0), "resume must succeed: {resumed}");
        let after_mark = duty.register().get_map("expert-land").unwrap().unwrap().get(MARK).cloned();
        assert_eq!(after_mark, Some(before_mark), "resume must preserve the expert mark");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: reached-people: calling sleep_ended_experts with global_dir instead of fleetd-front state_root silently dropped awake without finding or stopping the seat
    #[test]
    fn sleep_ended_experts_refuses_global_dir_when_front_seats_exist() {
        let (root, duty) = duty_over("wrong-root", true, Census::default());
        let mut woken = json!({"seat": "expert-land", "harness": "claude-native", "pane_host": "headless", "expert": {"topic": "land", "sid": SID, "until": 2000.0}}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "expert-land", &mut woken).unwrap();
        let err = sleep_ended_experts(&duty.global_dir, &duty.global_dir, 2000.0, Arc::new(|_, _, _| Ok(()))).unwrap_err();
        assert!(err.contains("fleetd-front/seats"), "must refuse wrong state_root: {err}");
        assert!(experts::read(&duty.global_dir).unwrap()[SID].get(AWAKE).is_some(), "must not drop awake on wrong state_root");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn start_log_names_the_asker_for_start_resume_and_relaunch() {
        let (root, duty, _host) = launchable_expert_estate("start-log-asker");
        let log_path = duty.state_root.join("seats/expert-land.relaunch.log");
        let words: Vec<String> = ["land", "--goal", "check queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let opened = super::super::as_kernel("fleet-demokd-expert", |call| open(&duty, call, &words));
        assert_eq!(opened["rc"], json!(0), "open must succeed: {opened}");
        let log_after_open = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log_after_open.contains("fleet seat start by fleet-demokd-expert:"),
            "start log must name the asker of fleet seat start: {log_after_open:?}"
        );

        let resume_words: Vec<String> = ["seat", "resume", "expert-land", "--no-first-turn"].iter().map(|w| (*w).to_owned()).collect();
        let resumed = super::super::as_kernel("fleet-demopc", |call| {
            super::start::seat_start_verb(&duty, call, &resume_words, &resume_words[2..], StartMode::Resume)
        });
        assert_eq!(resumed["rc"], json!(0), "resume must succeed: {resumed}");
        let log_after_resume = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log_after_resume.contains("fleet seat resume by fleet-demopc:"),
            "start log must name the asker of fleet seat resume: {log_after_resume:?}"
        );

        let (relaunched, _) = duty.relaunch_as_kernel("fleet-demomc-expert", &["expert-land".to_owned(), "--no-first-turn".to_owned()]);
        assert_eq!(relaunched.rc, 0, "relaunch must succeed: {relaunched:?}");
        let log_after_relaunch = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log_after_relaunch.contains("asked by fleet-demomc-expert"),
            "start log must name the asker of fleet seat relaunch: {log_after_relaunch:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_open_of_an_old_copy_expert_tells_its_first_turn_where_the_living_code_is() {
        let (root, duty, host) = launchable_expert_estate("old-copy-first-turn");
        let archive = root.join("old-tree-archive");
        let link = root.join("old-tree-link");
        let living = root.join("living-repo");
        std::fs::create_dir_all(archive.join("scripts")).unwrap();
        std::fs::create_dir_all(archive.join("fabd")).unwrap();
        std::fs::write(archive.join("scripts/deploy.py"), "").unwrap();
        std::fs::write(archive.join("fabd/releasefollow.py"), "").unwrap();
        std::fs::create_dir_all(living.join("rust/crates/fleetd-front")).unwrap();
        std::os::unix::fs::symlink(&archive, &link).unwrap();
        let real_archive = std::fs::canonicalize(&archive).unwrap();

        let mine = root.join("mine");
        std::fs::write(
            mine.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "me@example.org"}, "projects": {real_archive.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
        )
        .unwrap();
        let transcript = mine.join("projects/-w").join(format!("{SID}.jsonl"));
        std::fs::write(&transcript, format!("{}\n", json!({"type": "user", "cwd": link}))).unwrap();
        std::fs::write(
            duty.global_dir.join("registry.json"),
            json!({"projects": {"demo-old": {"name": "demo-old", "path": link}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            duty.global_dir.join("settings.json"),
            json!({
                "fleet.culture": "plain",
                "seat.start_model": "claude-default-9",
                "ram.work_tmp": "",
                "clock.zone": "America/Los_Angeles",
                "land.meter.repo": living.to_string_lossy(),
                "subagent_cap.by_family": ["claude=16:valid_until=2026-12-29"]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            duty.global_dir.join(experts::FILE),
            json!({SID: {
                "domain": "fleetd front",
                "topic": "fleetd front",
                "harness": "claude",
                "transcript": transcript,
                "session_cwd": link,
                "repo": link,
                "config_home": mine
            }})
            .to_string(),
        )
        .unwrap();

        let words: Vec<String> = ["fleetd front", "--goal", "check front startup", "--apply"]
            .iter()
            .map(|w| (*w).to_owned())
            .collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(answer["rc"], json!(0), "open must succeed: {answer}");
        let prompts = host.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1, "one first turn sent: {prompts:?}");
        let turn = &prompts[0];
        assert!(
            turn.contains(&real_archive.display().to_string()),
            "first turn must name the old copy folder so the expert does not read dead code: {turn}"
        );
        assert!(
            turn.contains(&living.display().to_string()),
            "first turn must name the living repo: {turn}"
        );
        assert!(
            turn.contains("rust/crates/fleetd-front"),
            "first turn must name the expert's living area folder: {turn}"
        );
        assert!(
            turn.contains("fab work claim"),
            "first turn must tell the expert to open a fresh room of the living repo: {turn}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_old_copy_expert_renamed_since_its_last_wake_is_told_to_claim_its_own_seat() {
        let (root, duty, _host) = launchable_expert_estate("old-copy-renamed");
        let archive = root.join("old-tree-archive");
        let link = root.join("old-tree-link");
        let living = root.join("living-repo");
        std::fs::create_dir_all(archive.join("scripts")).unwrap();
        std::fs::create_dir_all(archive.join("fabd")).unwrap();
        std::fs::write(archive.join("scripts/deploy.py"), "").unwrap();
        std::fs::write(archive.join("fabd/releasefollow.py"), "").unwrap();
        std::fs::create_dir_all(living.join("rust/crates/fleetd-front")).unwrap();
        std::os::unix::fs::symlink(&archive, &link).unwrap();
        let real_archive = std::fs::canonicalize(&archive).unwrap();

        let mine = root.join("mine");
        std::fs::write(
            mine.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "me@example.org"}, "projects": {real_archive.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
        )
        .unwrap();
        let transcript = mine.join("projects/-w").join(format!("{SID}.jsonl"));
        std::fs::write(&transcript, format!("{}\n", json!({"type": "user", "cwd": link}))).unwrap();
        std::fs::write(
            duty.global_dir.join("registry.json"),
            json!({"projects": {"demo-old": {"name": "demo-old", "path": link}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            duty.global_dir.join("settings.json"),
            json!({
                "fleet.culture": "plain",
                "seat.start_model": "claude-default-9",
                "ram.work_tmp": "",
                "clock.zone": "America/Los_Angeles",
                "land.meter.repo": living.to_string_lossy(),
                "subagent_cap.by_family": ["claude=16:valid_until=2026-12-29"]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            duty.global_dir.join(experts::FILE),
            json!({SID: {
                "domain": "fleetd front",
                "topic": "fleetd front",
                "harness": "claude",
                "transcript": transcript,
                "session_cwd": link,
                "repo": link,
                "config_home": mine
            }})
            .to_string(),
        )
        .unwrap();
        let mut renamed = json!({"seat": "front-keeper", "harness": "claude-native", "pane_host": "headless",
            "expert": {"topic": "fleetd front", "sid": SID, "until": 1.0}}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "front-keeper", &mut renamed).unwrap();

        let words: Vec<String> = ["fleetd front", "--goal", "check front startup", "--dry-run"]
            .iter()
            .map(|w| (*w).to_owned())
            .collect();
        let answer = super::super::as_kernel("tester", |call| open(&duty, call, &words));
        assert_eq!(answer["rc"], json!(0), "open must succeed: {answer}");
        let said = answer.to_string();
        assert!(
            said.contains("fab work claim front-keeper"),
            "the renamed expert is told to claim its own seat, not the old one: {said}"
        );
        assert!(
            !said.contains("fab work claim expert-demotb"),
            "the first turn must not send the renamed expert to the old expert-<topic> seat: {said}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn native_store_unbound_expert_open_needs_a_seat_even_with_a_repo() {
        let (root, duty, host) = launchable_expert_estate("unbound-open");
        let sid = "c0de0000-0000-4000-8000-000000000077";
        let row = json!({"topic": "codex-land", "domain": "codex-land", "harness": "codex", "repo": root.join("repo")});
        std::fs::write(duty.global_dir.join(experts::FILE), json!({(sid): row}).to_string()).unwrap();
        let words = ["codex-land", "--goal", "explain the queue", "--apply"].map(str::to_owned);
        let answer = super::super::as_kernel("fleet-demopc", |call| open(&duty, call, &words));
        assert_eq!(answer["rc"], json!(1), "{answer}");
        assert!(answer.to_string().contains("without a bound seat, Fleet cannot verify this session is in the native store for codex; nothing was started"), "{answer}");
        assert!(host.starts.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: open --goal for a non-Claude seat must post the goal in chat, never in shell argv, and must not start a resting seat.
    #[test]
    fn open_goal_for_non_claude_agent_posts_row_without_goal_in_argv_and_respects_rest() {
        let (root, duty, host) = launchable_expert_estate("non-claude-open");
        let codex_bin = root.join("bin/codex");
        std::fs::write(&codex_bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        { std::fs::set_permissions(&codex_bin, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap(); }
        let (repo, codex_sid) = (root.join("repo"), "c0de0000-0000-4000-8000-000000000077");
        let mut seat = json!({"seat": "fleet-democc-codex", "harness": "vendor-cli", "family": "codex", "cli": "codex", "model": "gpt-6.3-astra", "worktree": repo, "pane_host": "orca", "session": codex_sid}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "fleet-democc-codex", &mut seat).unwrap();
        std::fs::write(duty.global_dir.join(experts::FILE), json!({(codex_sid): {"domain": "codex-land", "topic": "codex-land", "harness": "codex", "seat": "fleet-democc-codex", "repo": repo}}).to_string()).unwrap();

        let posted: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let posted_ref = Arc::clone(&posted);
        duty.bind_expert_chat(
            Arc::new(move |target, _, _, text| { posted_ref.lock().unwrap().push(text.to_owned()); Ok(experts::ExpertPosted { row_id: "123456789abc".into(), room: format!("dm-{target}") }) }),
            Arc::new(|_| Ok(None)),
        );
        let words: Vec<String> = ["codex-land", "--goal", "SECRET_GOAL_TOKEN_9911 explain the queue", "--apply"].iter().map(|w| (*w).to_owned()).collect();

        let until = record::now_epoch() + 3600.0;
        crate::wake::rest::mark(&duty.global_dir, "fleet-democc-codex", "wall rest", "owner", "owner", Some(until), record::now_epoch()).unwrap();
        let held = super::super::as_kernel("fleet-demopc", |call| open(&duty, call, &words));
        assert!(held["rc"] == json!(0) && held.to_string().contains("row waits") && held.to_string().contains(&record::epoch_ts(until).unwrap()), "{held}");
        assert!(host.starts.lock().unwrap().is_empty() && posted.lock().unwrap().len() == 1 && posted.lock().unwrap()[0].contains("SECRET_GOAL_TOKEN_9911"));

        std::fs::remove_file(crate::lifecycle::rest_path(&duty.global_dir, "fleet-democc-codex")).unwrap();
        let started = super::super::as_kernel("fleet-demopc", |call| open(&duty, call, &words));
        let starts = host.starts.lock().unwrap();
        assert!(started["rc"] == json!(0) && starts.len() == 1 && !starts[0].line.contains("SECRET_GOAL_TOKEN_9911"), "{started}; {starts:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: waking an agy expert must resume its registered conversation via agy --conversation <id> without placing the goal in argv.
    #[test]
    fn open_goal_for_agy_expert_resumes_registered_conversation_id() {
        let (root, duty, host) = launchable_expert_estate("agy-open");
        let agy_bin = root.join("bin/agy");
        std::fs::write(&agy_bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        { std::fs::set_permissions(&agy_bin, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap(); }
        let (repo, toy_home, agy_sid) = (root.join("repo"), root.join("toy-agy"), "a9000000-0000-4000-8000-000000000099");
        let mut seat = json!({"seat": "fleet-agy", "harness": "vendor-cli", "family": "agy", "cli": "agy", "agent_cmd": format!("env HOME={} agy", toy_home.display()), "worktree": repo, "pane_host": "orca"}).as_object().unwrap().clone();
        record::put_map(&duty.register(), "fleet-agy", &mut seat).unwrap();
        std::fs::write(duty.global_dir.join(experts::FILE), json!({(agy_sid): {"domain": "agy-land", "topic": "agy-land", "harness": "antigravity", "seat": "fleet-agy", "repo": repo, "config_home": toy_home}}).to_string()).unwrap();
        duty.bind_expert_chat(Arc::new(|target, _, _, _| Ok(experts::ExpertPosted { row_id: "123456789abc".into(), room: format!("dm-{target}") })), Arc::new(|_| Ok(None)));
        let words: Vec<String> = ["agy-land", "--goal", "AGY_GOAL_SECRET check build", "--apply"].iter().map(|w| (*w).to_owned()).collect();
        let opened = super::super::as_kernel("fleet-demopc", |call| open(&duty, call, &words));
        let starts = host.starts.lock().unwrap();
        assert!(opened["rc"] == json!(0) && starts.len() == 1 && starts[0].line.contains("--conversation") && starts[0].line.contains(agy_sid) && !starts[0].line.contains("AGY_GOAL_SECRET"), "{opened}; {starts:?}");
        let _ = std::fs::remove_dir_all(root);
    }
}
