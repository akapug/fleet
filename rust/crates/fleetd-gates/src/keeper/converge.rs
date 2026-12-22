
use super::conf::Conf;
use super::landgate;
use super::pass::{fetch_and_tip, judge_with, module_of, modules_at, seat_of, JobRunner, JudgeOpts, JudgeSeen, Recording};
use super::state::*;
use super::tree::{module_name, TESTS};
use crate::land::git::{self, is_oid, short};
use crate::land::lander::revert::{self, MakeRevert, RevertPush};
use fleetd_infra::crypto::{hex_encode, sha256};
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

const PUSH_COUNTER_BYTES: u64 = 8 * 1024 * 1024;
/// The revert-memory lock's poll interval: far under its shortest wait bound (the 10 s clamp floor), so a waiter
/// notices the holder's release promptly without spinning.
const REVERT_LOCK_POLL: Duration = Duration::from_millis(20);
const PATCH_CONFIG: [&str; 5] = ["--no-replace-objects", "-c", "core.quotePath=true", "-c", "core.attributesFile=/dev/null"];
const PATCH_DIFF: [&str; 12] = [
    "--binary",
    "--full-index",
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--diff-algorithm=myers",
    "--no-indent-heuristic",
    "--unified=3",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--no-color",
    "-O/dev/null",
];

fn str_list(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn ep_parent(ep: &Map<String, Value>) -> &str {
    ep.get("parent")
        .or_else(|| ep.get("before"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn notify_seats(ep: &Map<String, Value>, conf: &Conf) -> Vec<String> {
    let mut out = Vec::new();
    for cand in [ep.get("seat").and_then(Value::as_str), Some(conf.escalation_seat.as_str())] {
        if let Some(s) = cand.filter(|s| !s.is_empty()) {
            if !out.iter().any(|x| x == s) {
                out.push(s.to_owned());
            }
        }
    }
    out
}

fn notify_prefix(seats: &[String]) -> String {
    seats.iter().map(|s| format!("@{s} ")).collect()
}

fn ep_room<'a>(ep: &'a Map<String, Value>, conf: &'a Conf, project: &'a str) -> &'a str {
    ep.get("room")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| (!conf.room.is_empty()).then_some(conf.room.as_str()))
        .unwrap_or(project)
}

fn episode_notice(ep: &mut Map<String, Value>, text: &str, conf: &Conf, project: &str, runner: &dyn JobRunner) {
    let room = ep_room(ep, conf, project).to_owned();
    let timeout = Duration::from_secs(conf.notification_timeout_s.max(1) as u64);
    let refused = runner.post_notice(&room, text, None, timeout);
    ep.insert("notice".into(), json!(text));
    ep.insert("notice_pending".into(), json!(refused.is_some()));
}

// --------------------------------------------------------------------------- unloaded / cured_by / clean_end

pub(crate) fn unloaded(modules: &[String], seen: &Map<String, Value>) -> Vec<String> {
    let failed: BTreeSet<String> = str_list(seen, "red")
        .into_iter()
        .filter_map(|t| t.strip_prefix(FAILED_LOAD).map(str::to_owned))
        .collect();
    let mut held: BTreeSet<String> = BTreeSet::new();
    for key in ["unread", "module_red", "unloaded"] {
        held.extend(str_list(seen, key));
    }
    if let Some(rerun) = seen
        .get("incremental")
        .and_then(Value::as_object)
        .and_then(|inc| inc.get("rerun"))
        .and_then(Value::as_object)
        .and_then(|r| r.get("modules"))
        .and_then(Value::as_array)
    {
        let ran: BTreeSet<&str> = rerun.iter().filter_map(Value::as_str).collect();
        for m in modules {
            if !ran.contains(m.as_str()) {
                held.insert(m.clone());
            }
        }
    }
    let mut out: Vec<String> = modules
        .iter()
        .filter(|m| {
            held.contains(m.as_str())
                || failed.contains(m.as_str())
                || m.rsplit('.').next().is_some_and(|leaf| failed.contains(leaf))
        })
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

fn valid_rev(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn modules_in_tree(top: &Path, sha: &str, bound: Duration) -> Result<Vec<String>, String> {
    if !valid_rev(sha) {
        return Err(format!("git ls-tree: invalid revision {sha:?}"));
    }
    let ran = git::run(top, &["ls-tree", "-r", "--name-only", "--end-of-options", sha, "--", TESTS], bound, &[]);
    if !ran.ok() {
        return Err(format!("git ls-tree at {}: {}", short(sha), ran.said(200)));
    }
    let mut out: Vec<String> = ran
        .out
        .lines()
        .filter_map(module_name)
        .filter(|m| m.rsplit_once('.').is_some_and(|(_, leaf)| leaf.starts_with("test")))
        .collect();
    out.sort();
    out.dedup();
    Ok(out)
}

const PRESENCE_UNKNOWN: &str = "UNKNOWN";

fn land_gate_id(test: &str) -> bool {
    test.split_once('.').is_some_and(|(module, name)| module == landgate::MODULE && !name.is_empty())
}

fn clean_outcome(
    tests: &[String], seen: &Map<String, Value>, top: &Path, sha: &str, bound: Duration,
) -> Result<(&'static str, Option<String>), String> {
    // The land-gate baseline names failures, not which exact IDs exist, and the Python module census says nothing about
    // them: exact exists evidence first, else the tree at `sha` (landgate::presence), else UNKNOWN.
    let present = if !tests.is_empty() && tests.iter().all(|t| land_gate_id(t)) {
        Vec::new()
    } else {
        modules_in_tree(top, sha, bound)?
    };
    let exists = seen.get("exists").and_then(Value::as_object);
    let (mut gone, mut unknown) = (Vec::new(), Vec::new());
    for t in tests {
        match exists.and_then(|e| e.get(t)).and_then(Value::as_bool) {
            Some(true) => (),
            Some(false) => gone.push(t.as_str()),
            None if land_gate_id(t) => match landgate::presence(top, sha, &t[landgate::MODULE.len() + 1..], bound) {
                Some(true) => (),
                Some(false) => gone.push(t.as_str()),
                None => unknown.push(t.as_str()),
            },
            None if module_of(t, &present).is_none() => gone.push(t.as_str()),
            None => (),
        }
    }
    if !unknown.is_empty() {
        let mut why = format!("test presence UNKNOWN at {} (no exact exists evidence): {}", short(sha), unknown.join(" "));
        if !gone.is_empty() {
            why.push_str(&format!("; confirmed absent: {}", gone.join(" ")));
        }
        return Ok((PRESENCE_UNKNOWN, Some(why)));
    }
    if !gone.is_empty() && gone.len() == tests.len() {
        return Ok((GONE, Some(format!("its tests are no longer in the tree at {}: {}", short(sha), gone.join(" ")))));
    }
    let why = (!gone.is_empty()).then(|| format!("fixed, but {} no longer in the tree at {}", gone.join(" "), short(sha)));
    Ok((FIXED, why))
}

fn cured_by(ep: &Map<String, Value>, judged: &Map<String, Value>, top: &Path, bound: Duration) -> Result<Option<(&'static str, Option<String>)>, String> {
    let Some(judged_sha) = judged.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let mods = str_list(ep, "modules");
    let tests = str_list(ep, "tests");
    // A fresh land-gate verdict at the same SHA can supersede a red or an unknown: the red IDs, not the SHA, decide.
    if ep.get("judged").and_then(Value::as_str) == Some(judged_sha)
        && !tests.iter().all(|t| land_gate_id(t))
        && ep.get("state").and_then(Value::as_str) != Some(PRESENCE_UNKNOWN)
    {
        return Ok(None);
    }
    if tests.is_empty() || !unloaded(&mods, judged).is_empty() {
        return Ok(None);
    }
    let judged_reds: BTreeSet<String> = str_list(judged, "red").into_iter().collect();
    if tests.iter().any(|t| judged_reds.contains(t)) {
        return Ok(None);
    }
    clean_outcome(&tests, judged, top, judged_sha, bound).map(Some)
}

fn record_clean_end(ep: &mut Map<String, Value>, state_end: &str, why: Option<&str>, sha: &str, now: f64) {
    // A red that ended needs no revert: whatever blocked or queued one no longer holds main.
    ep.remove("revert_blocked");
    ep.remove("revert_intent");
    if let Some(w) = why {
        ep.insert("why".into(), json!(w));
    } else if ep.get("state").and_then(Value::as_str) == Some(PRESENCE_UNKNOWN) {
        ep.remove("why");
    }
    ep.insert("state".into(), json!(state_end));
    ep.insert("closed_at".into(), json!(now));
    if state_end == FIXED {
        ep.insert("fixed_on".into(), json!(sha));
    }
}

fn clean_end(ep: &mut Map<String, Value>, seen: &Map<String, Value>, tip: &str, top: &Path, bound: Duration, now: f64, tag: &str) -> Result<String, String> {
    let tests = str_list(ep, "tests");
    let (state_end, why) = clean_outcome(&tests, seen, top, tip, bound)?;
    record_clean_end(ep, state_end, why.as_deref(), tip, now);
    Ok(match state_end {
        GONE => format!("{tag}: gone from main {} (its tests were deleted, not fixed: {})", short(tip), tests.join(" ")),
        PRESENCE_UNKNOWN => format!("{tag}: {}", why.unwrap_or_default()),
        _ => format!("{tag}: fixed on main {} (its modules run at the tip)", short(tip)),
    })
}


fn is_hex40_or_64(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn patch_id(top: &Path, sha: &str, parent: Option<&str>, bound: Duration) -> Result<Option<String>, String> {
    if !valid_rev(sha) {
        return Err(format!("revert memory: invalid revision {sha:?}"));
    }
    let mut diff_args: Vec<&str> = PATCH_CONFIG.to_vec();
    if let Some(p) = parent.filter(|p| !p.is_empty()) {
        if !valid_rev(p) {
            return Err(format!("revert memory: invalid parent revision {p:?}"));
        }
        diff_args.push("diff");
        diff_args.extend(PATCH_DIFF);
        diff_args.extend(["--end-of-options", p, sha]);
    } else {
        diff_args.extend(["show", "--format=", "--root"]);
        diff_args.extend(PATCH_DIFF);
        diff_args.extend(["--end-of-options", sha]);
    }
    let diff = git::run(top, &diff_args, bound, &[]);
    if !diff.ok() {
        return Err(format!("revert memory: git diff: {}", diff.said(200)));
    }
    let mut pid_args: Vec<&str> = PATCH_CONFIG.to_vec();
    pid_args.extend(["patch-id", "--stable"]);
    let out = git::run_input(top, &pid_args, bound, &[], Some(diff.out.as_bytes()));
    if !out.ok() {
        return Err(format!("revert memory: git patch-id: {}", out.said(200)));
    }
    let trimmed = out.out.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() != 2 || !is_hex40_or_64(words[0]) {
        return Err("revert memory: malformed stable patch id".into());
    }
    Ok(Some(words[0].to_owned()))
}

fn load_revert_memory(path: &Path) -> Result<Vec<Map<String, Value>>, String> {
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("revert memory must be a regular file".into());
    }
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(arr) = doc.as_array() else { return Err("revert memory must be a list".into()) };
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        let Some(o) = row.as_object() else { return Err("malformed revert memory record".into()) };
        let pid_ok = o.get("patch_id").and_then(Value::as_str).is_some_and(is_hex40_or_64);
        let sha_ok = o.get("reverted_sha").and_then(Value::as_str).is_some_and(is_hex40_or_64);
        let tree_ok = o.get("reverted_tree").is_none_or(|v| v.is_null() || v.as_str().is_some_and(is_hex40_or_64));
        let ts_ok = o.get("recorded_at").filter(|v| !v.is_boolean()).and_then(Value::as_f64).is_some_and(f64::is_finite);
        let tests_ok = o
            .get("convicting_tests")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty() && a.iter().all(|t| t.as_str().is_some_and(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))));
        if !(pid_ok && sha_ok && tree_ok && ts_ok && tests_ok) {
            return Err("malformed revert memory record".into());
        }
        out.push(o.clone());
    }
    Ok(out)
}

fn remember_revert(top: &Path, state_dir: &Path, culprit: &str, parent: &str, tests: &[String], bound: Duration, now: f64) -> Result<(), String> {
    if !valid_rev(culprit)
        || (!parent.is_empty() && !valid_rev(parent))
        || tests.is_empty()
        || tests.iter().any(|t| t.is_empty() || t.chars().any(char::is_whitespace))
        || !now.is_finite()
    {
        return Err("revert memory could not be recorded: invalid tests or timestamp".into());
    }
    let mut sorted_tests: Vec<String> = tests.to_vec();
    sorted_tests.sort();
    sorted_tests.dedup();
    let Some(net_pid) = patch_id(top, culprit, (!parent.is_empty()).then_some(parent), bound)? else {
        return Err("revert memory could not be recorded: empty patch".into());
    };
    let mut pids = BTreeSet::new();
    pids.insert(net_pid);
    if !parent.is_empty() {
        let mut args: Vec<&str> = PATCH_CONFIG.to_vec();
        let range = format!("{parent}..{culprit}");
        args.extend(["rev-list", "--parents", "--no-merges", "--end-of-options", &range]);
        let list = git::run(top, &args, bound, &[]);
        if !list.ok() {
            return Err(format!("revert memory: git rev-list: {}", list.said(200)));
        }
        for line in list.out.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if let Some(&commit) = parts.first() {
                if let Some(p) = patch_id(top, commit, parts.get(1).copied(), bound)? {
                    pids.insert(p);
                }
            }
        }
    }
    let full_r = git::run(top, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{culprit}^{{commit}}")], bound, &[]);
    let tree_r = git::run(top, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{culprit}^{{tree}}")], bound, &[]);
    let full = git::py_strip(&full_r.out);
    let tree = git::py_strip(&tree_r.out);
    if !full_r.ok() || !is_oid(full) || !tree_r.ok() || !is_oid(tree) {
        return Err(format!("revert memory: resolving {}", short(culprit)));
    }
    let path = state_dir.join(REVERT_MEMORY);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let lock_path = path.with_extension("json.lock");
    let lock_wait = bound.clamp(Duration::from_secs(10), Duration::from_secs(3600));
    let deadline = Instant::now().checked_add(lock_wait).unwrap_or_else(Instant::now);
    let _guard = LockGuard::exclusive_until(&lock_path, deadline, REVERT_LOCK_POLL)
        .map_err(|e| format!("acquiring {}: {e}", lock_path.display()))?;
    let mut rows = load_revert_memory(&path)?;
    for pid in pids {
        if let Some(prior) = rows
            .iter_mut()
            .find(|r| r.get("patch_id").and_then(Value::as_str) == Some(pid.as_str()) && r.get("reverted_sha").and_then(Value::as_str) == Some(full))
        {
            let mut merged: BTreeSet<String> = str_list(prior, "convicting_tests").into_iter().collect();
            merged.extend(sorted_tests.iter().cloned());
            prior.insert("reverted_tree".into(), json!(tree));
            prior.insert("convicting_tests".into(), json!(merged.into_iter().collect::<Vec<_>>()));
        } else {
            let mut row = Map::new();
            row.insert("patch_id".into(), json!(pid));
            row.insert("reverted_sha".into(), json!(full));
            row.insert("reverted_tree".into(), json!(tree));
            row.insert("convicting_tests".into(), json!(sorted_tests));
            row.insert("recorded_at".into(), json!(now));
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| {
        let ka = (a.get("patch_id").and_then(Value::as_str).unwrap_or(""), a.get("reverted_sha").and_then(Value::as_str).unwrap_or(""));
        let kb = (b.get("patch_id").and_then(Value::as_str).unwrap_or(""), b.get("reverted_sha").and_then(Value::as_str).unwrap_or(""));
        ka.cmp(&kb)
    });
    let payload = format!("{}\n", dumps_value(&Value::Array(rows.into_iter().map(Value::Object).collect()), None, true));
    replace_atomic(&path, payload.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("writing {}: {e}", path.display()))
}

// --------------------------------------------------------------------------- revert receipt, log, overrides, revert_level

fn revert_receipt(ep: &Map<String, Value>, sha: &str, tip: &str, how: &str, notified: &[String], now: f64) -> Map<String, Value> {
    let mut tests = str_list(ep, "tests");
    tests.sort();
    let culprit = ep.get("culprit").and_then(Value::as_str).unwrap_or("");
    let parent = ep_parent(ep);
    let judged = ep.get("judged").and_then(Value::as_str).unwrap_or("");
    let decision = json!({
        "actuator_id": REVERT_ACTUATOR,
        "noun_id": culprit,
        "pre_rev": tip,
        "post_act_rev": sha,
    });
    let dec_json = dumps_value(&decision, None, true);
    let digest = hex_encode(&sha256(&[dec_json.as_bytes()]));
    let rid = format!("{REVERT_ACTUATOR}:{}", &digest[..16]);
    let mut r = Map::new();
    r.insert("actuator_id".into(), json!(REVERT_ACTUATOR));
    r.insert("noun_id".into(), json!(culprit));
    r.insert("pre_rev".into(), json!(tip));
    r.insert("post_act_rev".into(), json!(sha));
    r.insert("event".into(), json!("actuator.acted"));
    r.insert("receipt_id".into(), json!(rid));
    r.insert("noun_kind".into(), json!(REVERT_NOUN));
    r.insert("trigger_reading".into(), json!({"tests": tests, "judged": judged, "tip": tip, "proof": how}));
    r.insert(
        "act_summary".into(),
        json!(format!("reverted land {}..{} as {} on main {}", short(parent), short(culprit), short(sha), short(tip))),
    );
    r.insert("undo_cmd".into(), json!(format!("fleet land revert {sha} --apply --because TEXT")));
    r.insert("oversight_level".into(), json!(ACT));
    r.insert("reversibility_class".into(), json!("C"));
    r.insert("authority".into(), json!("tasks.trunk_keeper.auto_revert"));
    r.insert("notified".into(), json!(notified));
    r.insert("at".into(), json!(now));
    r
}

fn revert_log(state: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, String> {
    let Some(conv) = state.get("converge") else { return Ok(Vec::new()) };
    if conv.is_null() {
        return Ok(Vec::new());
    }
    let Some(conv_obj) = conv.as_object() else {
        return Err("the keeper's revert log (converge.reverts) does not read".into());
    };
    let Some(val) = conv_obj.get("reverts") else { return Ok(Vec::new()) };
    let Some(arr) = val.as_array() else {
        return Err("the keeper's revert log (converge.reverts) does not read".into());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(o) = item.as_object() else {
            return Err("the keeper's revert log (converge.reverts) does not read".into());
        };
        let rev_ok = o.get("revert").and_then(Value::as_str).is_some();
        let rid_ok = o.get("receipt_id").and_then(Value::as_str).is_some();
        let at_ok = timestamp(o.get("at")).is_some();
        let ov_ok = o.get("override").is_none_or(|v| v.is_null() || v.is_object());
        if !(rev_ok && rid_ok && at_ok && ov_ok) {
            return Err("the keeper's revert log (converge.reverts) does not read".into());
        }
        out.push(o.clone());
    }
    Ok(out)
}

fn log_revert(state: &mut Map<String, Value>, ep_idx: usize, receipt: Map<String, Value>, conf: &Conf, now: f64) {
    let rid = receipt.get("receipt_id").and_then(Value::as_str).unwrap_or("").to_owned();
    let post_rev = receipt.get("post_act_rev").and_then(Value::as_str).unwrap_or("").to_owned();
    let (culprit, seat, room) = {
        let ep = state
            .get_mut("converge")
            .and_then(Value::as_object_mut)
            .and_then(|c| c.get_mut("episodes"))
            .and_then(Value::as_array_mut)
            .and_then(|a| a.get_mut(ep_idx))
            .and_then(Value::as_object_mut);
        if let Some(o) = ep {
            o.insert("receipt".into(), Value::Object(receipt));
            (
                o.get("culprit").and_then(Value::as_str).unwrap_or("").to_owned(),
                o.get("seat").cloned().unwrap_or(Value::Null),
                o.get("room").cloned().unwrap_or(Value::Null),
            )
        } else {
            (String::new(), Value::Null, Value::Null)
        }
    };
    let Some(book) = state.entry("converge").or_insert_with(|| json!({})).as_object_mut() else { return };
    let mut log: Vec<Value> = book
        .get("reverts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.is_object())
        .cloned()
        .collect();
    if !log.iter().any(|r| r.get("receipt_id").and_then(Value::as_str) == Some(rid.as_str())) {
        log.push(json!({
            "receipt_id": rid,
            "culprit": culprit,
            "revert": post_rev,
            "seat": seat,
            "room": room,
            "at": now,
            "override": Value::Null,
        }));
    }
    if now.is_finite() {
        let since = now - (conf.revert_override_window_days as f64) * 86400.0;
        if since.is_finite() {
            log.retain(|r| timestamp(r.get("at")).is_none_or(|t| t >= since));
        }
    }
    book.insert("reverts".into(), Value::Array(log));
}

fn revert_level(state: &Map<String, Value>, conf: &Conf, now: f64) -> (&'static str, String) {
    if !now.is_finite() {
        return ("UNKNOWN", "observation timestamp is not finite".into());
    }
    let log = match revert_log(state) {
        Ok(l) => l,
        Err(why) => return ("UNKNOWN", why),
    };
    let days = conf.revert_override_window_days;
    let since = now - (days as f64) * 86400.0;
    let acts: Vec<&Map<String, Value>> = log.iter().filter(|r| timestamp(r.get("at")).is_some_and(|t| t >= since)).collect();
    let undone = acts.iter().filter(|r| r.get("override").is_some_and(Value::is_object)).count();
    let said = format!("{undone} of the keeper's {} revert(s) in the last {days} d overridden", acts.len());
    if undone > 0
        && (undone as i64) >= conf.revert_demote_overrides
        && (undone as f64) / (acts.len().max(1) as f64) >= conf.revert_demote_rate
    {
        return (
            PROPOSE,
            format!(
                "{said} (tasks.trunk_keeper.revert_demote_overrides {}, tasks.trunk_keeper.revert_demote_rate {})",
                conf.revert_demote_overrides, conf.revert_demote_rate
            ),
        );
    }
    (ACT, said)
}

/// This process's release, when it runs from an estate's `releases/<sha>/bin/`: the sha, else None.
fn own_release() -> Option<String> {
    let exe = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    let release = exe.parent()?.parent()?;
    let name = release.file_name()?.to_str()?;
    let under = release.parent()?.file_name()? == "releases";
    (under && name.len() == 40 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then(|| name.to_owned())
}

/// Writes `converge.revert_level` {level, why, auto_revert, at, release} into `state` and, under the record lock,
/// into trunk-keeper.json, on every converge pass: `level` is [`revert_level`]'s own word (ACT, PROPOSE or
/// UNKNOWN), `why` its reason, `auto_revert` the `tasks.trunk_keeper.auto_revert` this pass read, `release` this
/// keeper's release when it runs from one. Step 4 reverts only when both read act, so scripts/land revert_proof
/// counts a revert proof only while `level` is ACT and `auto_revert` true, fresh.
fn record_revert_level(state_dir: &Path, state: &mut Map<String, Value>, conf: &Conf, level: &str, why: &str, now: f64) -> Result<(), String> {
    let said = if !conf.auto_revert { format!("tasks.trunk_keeper.auto_revert is off here; {why}") } else { why.to_owned() };
    let doc = json!({"level": level, "why": said, "auto_revert": conf.auto_revert, "at": now, "release": own_release()});
    let put = |m: &mut Map<String, Value>| {
        if let Some(c) = m.entry("converge").or_insert_with(|| json!({})).as_object_mut() {
            c.insert("revert_level".into(), doc.clone());
        }
    };
    put(state);
    with_record_lock(state_dir, || {
        let mut fresh = load(state_dir)?;
        put(&mut fresh);
        save_state(state_dir, &mut fresh)
    })
}

fn undo_rows(state_dir: &Path, waiting: &BTreeSet<String>) -> Result<BTreeMap<String, Map<String, Value>>, String> {
    let path = state_dir.join(LAND_RUNS);
    // Stat-keyed (gate-2 read rate): an unchanged ledger answers from the cache, an append re-reads
    // only the bounded window. `start > 0` is the old `cut`: the window began inside a record.
    let (buf, start) = match fleetd_infra::filecache::read_tail(&path, PUSH_COUNTER_BYTES) {
        Ok(got) => got,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("the land run ledger {} does not read: {e}", path.display())),
    };
    let mut lines = buf.split(|&b| b == b'\n');
    if start > 0 {
        let _ = lines.next();
    }
    let mut out = BTreeMap::new();
    for raw in lines {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let val: Value = fleetd_infra::json::decode(raw)
            .map_err(|_| format!("the land run ledger {} holds a malformed row", path.display()))?;
        let Some(row) = val.as_object() else {
            return Err(format!("the land run ledger {} holds a non-object row", path.display()));
        };
        if row.get("kind").and_then(Value::as_str) != Some("revert") || row.get("outcome").and_then(Value::as_str) != Some("reverted") {
            continue;
        }
        let Some(reverts) = row.get("reverts").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(format!("the land run ledger {} holds an incomplete reverted row", path.display()));
        };
        let Some(_pushed) = row.get("pushed").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(format!("the land run ledger {} holds an incomplete reverted row", path.display()));
        };
        if waiting.contains(reverts) {
            out.insert(reverts.to_owned(), row.clone());
        }
    }
    Ok(out)
}

fn overrides(
    top: &Path,
    state_dir: &Path,
    conf: &Conf,
    state: &mut Map<String, Value>,
    now: f64,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, bool), String> {
    let log = revert_log(state)?;
    let waiting: BTreeSet<String> = log
        .iter()
        .filter(|r| !r.get("override").is_some_and(Value::is_object))
        .filter_map(|r| r.get("revert").and_then(Value::as_str).map(str::to_owned))
        .collect();
    if waiting.is_empty() {
        return Ok((Vec::new(), false));
    }
    let rows = undo_rows(state_dir, &waiting)?;
    if rows.is_empty() {
        return Ok((Vec::new(), false));
    }
    let bound = Duration::from_secs(conf.git_timeout_s.max(5) as u64);
    let notify_timeout = Duration::from_secs(conf.notification_timeout_s.max(1) as u64);
    // Ensure commits named by the land ledger are present in the keeper checkout before reading their trailers.
    if rows
        .values()
        .filter_map(|r| r.get("pushed").and_then(Value::as_str))
        .any(|p| !valid_rev(p) || git::run(top, &["cat-file", "-e", &format!("{p}^{{commit}}")], bound, &[]).code != 0)
    {
        let _ = fetch_and_tip(top, conf);
    }
    let mut lines = Vec::new();
    for (sha, row) in &rows {
        let pushed = row.get("pushed").and_then(Value::as_str).unwrap_or("");
        let because = row.get("because").and_then(Value::as_str);
        let at = timestamp(row.get("ts")).unwrap_or(now);
        let actor = seat_of(top, pushed, bound, state_dir);
        let (rid, culprit, entry_seat, entry_room, ov_doc) = {
            let Some(revs) = state
                .get_mut("converge")
                .and_then(Value::as_object_mut)
                .and_then(|c| c.get_mut("reverts"))
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            let Some(entry) = revs
                .iter_mut()
                .filter_map(Value::as_object_mut)
                .find(|r| r.get("revert").and_then(Value::as_str) == Some(sha.as_str()) && !r.get("override").is_some_and(Value::is_object))
            else {
                continue;
            };
            let rid = entry.get("receipt_id").and_then(Value::as_str).unwrap_or("").to_owned();
            let culprit = entry.get("culprit").and_then(Value::as_str).unwrap_or("").to_owned();
            let entry_seat = entry.get("seat").and_then(Value::as_str).map(str::to_owned);
            let entry_room = entry.get("room").and_then(Value::as_str).map(str::to_owned);
            let ov_doc = json!({
                "event": "actuator.overridden",
                "receipt_id": rid,
                "actor": actor,
                "reason": because,
                "undo": pushed,
                "at": at,
            });
            entry.insert("override".into(), ov_doc.clone());
            (rid, culprit, entry_seat, entry_room, ov_doc)
        };
        let (level, why) = revert_level(state, conf, now);
        let mut seats = Vec::new();
        for cand in [entry_seat.as_deref(), (!conf.escalation_seat.is_empty()).then_some(conf.escalation_seat.as_str())] {
            if let Some(s) = cand.filter(|s| !s.is_empty()) {
                if !seats.iter().any(|x| x == s) {
                    seats.push(s.to_owned());
                }
            }
        }
        let actor_word = actor.as_deref().map(|a| format!("@{a}")).unwrap_or_else(|| "an unnamed seat".into());
        let level_word = if level == ACT {
            "acts and notifies"
        } else if level == PROPOSE {
            "proposes only"
        } else {
            "is UNKNOWN"
        };
        let text = format!(
            "[ACT] {}trunk keeper: its revert {} of land {} was overridden by {actor_word} as {} (because: {}). Override logged on receipt {rid}; {why}, so the keeper's revert now {level_word}.",
            notify_prefix(&seats),
            short(sha),
            short(&culprit),
            short(pushed),
            because.unwrap_or("no reason given")
        );
        let mut updated_ep = false;
        if let Some(eps) = state
            .get_mut("converge")
            .and_then(Value::as_object_mut)
            .and_then(|c| c.get_mut("episodes"))
            .and_then(Value::as_array_mut)
        {
            if let Some(ep) = eps.iter_mut().filter_map(Value::as_object_mut).find(|e| {
                e.get("receipt")
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("receipt_id"))
                    .and_then(Value::as_str)
                    == Some(rid.as_str())
            }) {
                ep.insert("state".into(), json!(OVERRIDDEN));
                ep.insert("override".into(), ov_doc);
                ep.insert("closed_at".into(), json!(now));
                let fallback_room = entry_room.as_deref().unwrap_or(conf.room.as_str());
                episode_notice(ep, &text, conf, fallback_room, runner);
                updated_ep = true;
            }
        }
        if !updated_ep {
            let room = entry_room.as_deref().filter(|s| !s.is_empty()).unwrap_or(conf.room.as_str());
            let _ = runner.post_notice(room, &text, None, notify_timeout);
        }
        lines.push(format!(
            "keeper: revert {} of {} overridden by {} ({why})",
            short(sha),
            short(&culprit),
            actor.as_deref().unwrap_or("?")
        ));
    }
    Ok((lines, true))
}

// --------------------------------------------------------------------------- revert_pair & proven_revert

enum PairOutcome {
    UnreadTip { seen: JudgeSeen },
    Clean { seen: JudgeSeen },
    Conflict { why: String },
    UnreadRevert { sha: String, cured: JudgeSeen },
    NoCure { sha: String },
    AddsRed { sha: String, new: Vec<String> },
    Cures { sha: String, hosts: BTreeMap<String, String> },
}

#[allow(clippy::too_many_arguments)]
fn ask_episode(
    top: &Path,
    sha: &str,
    ep_mods: &[String],
    ep_tests: &[String],
    hosts: Option<&BTreeMap<String, String>>,
    conf: &Conf,
    now: f64,
    runner: &dyn JobRunner,
) -> Result<JudgeSeen, String> {
    let groups = modules_at(top, sha, conf)?;
    let want: BTreeSet<&str> = ep_mods.iter().map(String::as_str).collect();
    let sub: Vec<(Vec<String>, Vec<String>)> = groups
        .into_iter()
        .map(|(n, ms)| (n, ms.into_iter().filter(|m| want.contains(m.as_str())).collect::<Vec<_>>()))
        .filter(|(_, ms)| !ms.is_empty())
        .collect();
    judge_with(
        top,
        sha,
        &sub,
        conf,
        "converge",
        runner,
        JudgeOpts { exists: ep_tests, hosts, alone: false, now, ..JudgeOpts::default() },
    )
}

#[allow(clippy::too_many_arguments)]
fn revert_pair(
    top: &Path,
    ep: &Map<String, Value>,
    tip: &str,
    message: &str,
    conf: &Conf,
    now: f64,
    runner: &dyn JobRunner,
) -> Result<PairOutcome, String> {
    let bound = Duration::from_secs(conf.git_timeout_s.max(5) as u64);
    let mods = str_list(ep, "modules");
    let tests = str_list(ep, "tests");
    let seen = ask_episode(top, tip, &mods, &tests, None, conf, now, runner)?;
    let seen_map = seen.to_map();
    if !unloaded(&mods, &seen_map).is_empty() {
        return Ok(PairOutcome::UnreadTip { seen });
    }
    if !tests.iter().any(|t| seen.red.contains(t)) {
        return Ok(PairOutcome::Clean { seen });
    }
    let parent = ep_parent(ep);
    let culprit = ep.get("culprit").and_then(Value::as_str).unwrap_or("");
    // scripts/land keeper_revert_p0 reads this trailer: the one author p0 the door always honours is the keeper's revert.
    let mut trailers = format!("Fleet-Keeper-Revert: {culprit}");
    // the release whose keeper made it, so a landed revert proves that keeper's revert live (scripts/land front_read)
    if let Some(release) = own_release() {
        trailers.push_str(&format!("\nFleet-Keeper-Release: {release}"));
    }
    let sha = match revert::make_revert_checked(top, parent, culprit, tip, message, &trailers, Some(BY), bound) {
        MakeRevert::Commit(s) => s,
        MakeRevert::Conflict(why) => return Ok(PairOutcome::Conflict { why }),
        MakeRevert::Error(why) => return Err(why),
    };
    let hosts = seen.module_nodes.clone();
    let cured = ask_episode(top, &sha, &mods, &tests, Some(&hosts), conf, now, runner)?;
    let cured_map = cured.to_map();
    if !unloaded(&mods, &cured_map).is_empty() {
        return Ok(PairOutcome::UnreadRevert { sha, cured });
    }
    if tests.iter().any(|t| cured.red.contains(t)) {
        return Ok(PairOutcome::NoCure { sha });
    }
    let new: Vec<String> = cured.red.iter().filter(|t| !seen.red.contains(*t)).cloned().collect();
    if !new.is_empty() {
        return Ok(PairOutcome::AddsRed { sha, new });
    }
    Ok(PairOutcome::Cures { sha, hosts })
}

/// The marker a "cures" proof carries once its pair checked the revert adds no red the tip lacks (proven_revert).
const PROOF_RED_SETS: &str = "tip-and-revert-red-sets-v1";

fn proven_revert(top: &Path, ep: &Map<String, Value>, tip: &str, bound: Duration) -> Option<(String, String)> {
    let proof = ep.get("proof").and_then(Value::as_object)?;
    if proof.get("outcome").and_then(Value::as_str) != Some("cures") {
        return None;
    }
    // A proof from before the pair compared the tip's and the revert's whole red sets never stands: it is judged again.
    if proof.get("red_sets").and_then(Value::as_str) != Some(PROOF_RED_SETS) {
        return None;
    }
    if proof.get("tip").and_then(Value::as_str) != Some(tip) {
        return None;
    }
    let rev = proof.get("revert").and_then(Value::as_str).filter(|s| is_oid(s))?;
    let held = git::run(top, &["cat-file", "-e", &format!("{rev}^{{commit}}")], bound, &[]);
    if held.ok() {
        Some((rev.to_owned(), format!("main {} is unchanged since the proof", short(tip))))
    } else {
        None
    }
}

fn report_hosts(
    ep: &mut Map<String, Value>,
    seen: &JudgeSeen,
    tip: &str,
    log_rel: &str,
    conf: &Conf,
    project: &str,
    runner: &dyn JobRunner,
) {
    if seen.host_issues.is_empty() {
        return;
    }
    let why = seen.host_issues.iter().map(|(m, w)| format!("{m}: {w}")).collect::<Vec<_>>().join("; ");
    let key = hex_encode(&sha256(&[tip.as_bytes(), why.as_bytes()]));
    if ep.get("host_hold_posted").and_then(Value::as_str) == Some(key.as_str()) {
        return;
    }
    let culprit = ep.get("culprit").and_then(Value::as_str).unwrap_or("");
    let seats = notify_seats(ep, conf);
    let room = ep_room(ep, conf, project).to_owned();
    let text = format!(
        "[ACT] {}trunk keeper: main {} UNKNOWN; no revert of {}: {why}. Log: {log_rel}",
        notify_prefix(&seats),
        short(tip),
        short(culprit)
    );
    let refused = runner.post_notice(&room, &text, None, Duration::from_secs(conf.notification_timeout_s.max(1) as u64));
    if refused.is_none() {
        ep.insert("host_hold_posted".into(), json!(key));
    }
}

fn revert_message(top: &Path, ep: &Map<String, Value>, tip: &str, culprit_tree: &str, now: f64) -> String {
    let parent = ep_parent(ep);
    let culprit = ep.get("culprit").and_then(Value::as_str).unwrap_or("");
    let tests = str_list(ep, "tests");
    let judged = ep.get("judged").and_then(Value::as_str).unwrap_or("");
    let subject = ep
        .get("subject")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| short(culprit).to_owned());
    let title = subject.split_once(' ').map_or(subject.as_str(), |(_, rest)| rest);
    let window_min = ep.get("window_min").and_then(Value::as_i64).unwrap_or(15);
    let first_at = ep.get("first_red_at").or_else(|| ep.get("routed_at")).cloned().unwrap_or_else(|| json!(now));
    let _ = top;
    format!(
        "revert: {title}\n\nThe trunk keeper reverts land {}..{}: it first turned {} red on main (confirmed alone at {}), and its fix window, land.red_fix_window_min {window_min} min from {}, passed with them still red on main {}. Re-land the change with its fix.\n\nAttributed tree: {culprit_tree}.\nConfirmed failing IDs: {}.\n\nThis reverts commit {culprit}.\n",
        short(parent),
        short(culprit),
        tests.join(" "),
        short(judged),
        when_fmt(Some(&first_at)),
        short(tip),
        tests.join(" "),
    )
}

// --------------------------------------------------------------------------- converge + reconcile

#[allow(clippy::too_many_arguments)]
pub(crate) fn converge_and_reconcile(
    top: &Path,
    project: &str,
    state_dir: &Path,
    conf: &Conf,
    state: &mut Map<String, Value>,
    now: f64,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let mut retried = false;
    if let Some(eps) = state
        .get_mut("converge")
        .and_then(Value::as_object_mut)
        .and_then(|c| c.get_mut("episodes"))
        .and_then(Value::as_array_mut)
    {
        for ep in eps.iter_mut().filter_map(Value::as_object_mut) {
            if ep.get("notice_pending").and_then(Value::as_bool) == Some(true) {
                if let Some(txt) = ep.get("notice").and_then(Value::as_str).map(str::to_owned) {
                    episode_notice(ep, &txt, conf, project, runner);
                    retried = true;
                }
            }
        }
    }

    let (mut lines, undone, level, level_why) = match overrides(top, state_dir, conf, state, now, runner) {
        Ok((l, u)) => {
            let (lv, why) = revert_level(state, conf, now);
            (l, u, lv, why)
        }
        Err(why) => (vec![format!("keeper: revert oversight UNKNOWN: {why}")], false, "UNKNOWN", why),
    };
    // What step 4 below acts on, written each pass so the land front reads the same answer (scripts/land front_read).
    if let Err(why) = record_revert_level(state_dir, state, conf, level, &level_why, now) {
        lines.push(format!("keeper: its revert level is not recorded: {why}"));
    }
    retried = retried || undone;

    let open_indices: Vec<usize> = state
        .get("converge")
        .and_then(Value::as_object)
        .and_then(|c| c.get("episodes"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, e)| e.get("state").and_then(Value::as_str) == Some(OPEN))
        .map(|(i, _)| i)
        .collect();

    let bound = Duration::from_secs(conf.git_timeout_s.max(5) as u64);
    let push_bound = Duration::from_secs(conf.revert_push_timeout_s.max(1) as u64);
    let notify_timeout = Duration::from_secs(conf.notification_timeout_s.max(1) as u64);

    if !open_indices.is_empty() {
        let judged = state.get("judged").and_then(Value::as_object).cloned().unwrap_or_default();
        let overriding: BTreeMap<String, String> = state
            .get("converge")
            .and_then(Value::as_object)
            .and_then(|c| c.get("reverts"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter_map(|r| {
                let undo = r.get("override").and_then(Value::as_object)?.get("undo").and_then(Value::as_str)?;
                let rid = r.get("receipt_id").and_then(Value::as_str).unwrap_or("");
                Some((undo.to_owned(), rid.to_owned()))
            })
            .collect();
        let mut cached_ref: Option<String> = None;
        let mut cached_tip: Option<String> = None;
        let get_trunk = |cached_ref: &mut Option<String>, cached_tip: &mut Option<String>| -> Result<(String, String), String> {
            if let (Some(r), Some(t)) = (cached_ref.as_ref(), cached_tip.as_ref()) {
                return Ok((r.clone(), t.clone()));
            }
            let (r, t) = fetch_and_tip(top, conf)?;
            *cached_ref = Some(r.clone());
            *cached_tip = Some(t.clone());
            Ok((r, t))
        };

        for idx in open_indices {
            let ep_snap = match state
                .get("converge")
                .and_then(Value::as_object)
                .and_then(|c| c.get("episodes"))
                .and_then(Value::as_array)
                .and_then(|a| a.get(idx))
                .and_then(Value::as_object)
            {
                Some(o) => o.clone(),
                None => continue,
            };
            let culprit = ep_snap.get("culprit").and_then(Value::as_str).unwrap_or("").to_owned();
            let parent = ep_parent(&ep_snap).to_owned();
            let tests = str_list(&ep_snap, "tests");
            let tag = format!("keeper: red at {} ({})", short(&culprit), tests.join(" "));

            // 1. Replay recorded intent before considering cured/deadline/retry.
            if let Some(intent) = ep_snap.get("revert_intent").and_then(Value::as_object) {
                if let Some(intent_sha) = intent.get("sha").and_then(Value::as_str).filter(|s| is_oid(s)) {
                    let (_, tip) = get_trunk(&mut cached_ref, &mut cached_tip)?;
                    if git::run(top, &["merge-base", "--is-ancestor", intent_sha, &tip], bound, &[]).code == 0 {
                        if let Err(why) = remember_revert(top, state_dir, &culprit, &parent, &tests, bound, now) {
                            lines.push(format!(
                                "{tag}: its revert {} is on main, and {why}; the episode stays open until the memory holds it",
                                short(intent_sha)
                            ));
                            continue;
                        }
                        let receipt = intent
                            .get("receipt")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_else(|| {
                                let onto = intent.get("onto").and_then(Value::as_str).unwrap_or("");
                                revert_receipt(&ep_snap, intent_sha, onto, "a replayed intent", &[], now)
                            });
                        let intent_notice = intent.get("notice").and_then(Value::as_str).unwrap_or("").to_owned();
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.insert("state".into(), json!(REVERTED));
                            ep.insert("revert".into(), json!(intent_sha));
                            ep.insert("closed_at".into(), json!(now));
                            ep.remove("memory_hold");
                            if !intent_notice.is_empty() {
                                episode_notice(ep, &intent_notice, conf, project, runner);
                            }
                        }
                        log_revert(state, idx, receipt, conf, now);
                        lines.push(format!("{tag}: replay observed its recorded revert {} on main", short(intent_sha)));
                        retried = true;
                        continue;
                    }
                }
            }

            // 2. A later verdict that read the episode's scope and no longer reports its reds.
            if let Some((state_end, why)) = cured_by(&ep_snap, &judged, top, bound)? {
                let jsha = judged.get("sha").and_then(Value::as_str).unwrap_or("");
                // Main no longer needs the revert it handed the door: take its ticket back (best effort; a train already
                // gating it may still land it, and the override and reconcile paths read that as any other revert).
                if let Some(ticket) = door_of(&ep_snap).and_then(|d| d.get("ticket")).and_then(Value::as_str) {
                    let reason = format!("trunk keeper: main {} no longer needs it ({state_end})", short(jsha));
                    let ans = runner.run_job(&landgate::withdraw_argv(top, ticket, &reason, BY), notify_timeout);
                    lines.push(format!("{tag}: withdrew its revert ticket {ticket} (exit {})", ans.code));
                }
                if let Some(ep) = episode_mut(state, idx) {
                    record_clean_end(ep, state_end, why.as_deref(), jsha, now);
                    lines.push(match state_end {
                        GONE => format!("{tag}: gone from main {} (its tests were deleted, not fixed: {})", short(jsha), tests.join(" ")),
                        PRESENCE_UNKNOWN => format!("{tag}: {}", why.unwrap_or_default()),
                        _ => format!("keeper: episode {} FIXED on main {} ({})", short(&culprit), short(jsha), tests.join(" ")),
                    });
                }
                retried = true;
                continue;
            }

            // 3. Delivery hold.
            if ep_snap.get("delivery_pending").and_then(Value::as_bool) == Some(true) {
                lines.push(format!("{tag}: its attribution row is undelivered; no revert before delivery (first-red deadline unchanged)"));
                continue;
            }

            // 3b. A revert the door holds as a ticket waits for its train: no second pair and no second ticket. Its RESULT
            //     pushed is read on main by step 1; any other RESULT frees the episode to be proven again on the next main.
            //     The answer is read from the door's record (landgate::door_answer: the RESULT file while its waiter has
            //     not read it, else the ticket's land_runs.jsonl row), and only a ticket still queued waits. An answer the
            //     door lost is posted and the revert queued once more; a second lost answer queues no third (step 4).
            if let Some(door) = door_of(&ep_snap) {
                let ticket = door.get("ticket").and_then(Value::as_str).unwrap_or("?").to_owned();
                let isha = ep_snap.get("revert_intent").and_then(|i| i.get("sha")).and_then(Value::as_str).unwrap_or("").to_owned();
                let answer = door.get("answer").and_then(Value::as_str).map(Path::new);
                match landgate::door_answer(answer, &ticket) {
                    landgate::DoorSaid::Waits => {
                        lines.push(format!("{tag}: its revert {} waits at the land door as p0 ticket {ticket}", short(&isha)));
                        continue;
                    }
                    landgate::DoorSaid::Answered { word, line } if word == "pushed" || word == "already" => {
                        lines.push(format!("{tag}: the land door answered its revert ticket {ticket}: {line}; the next pass reads it on main"));
                        continue;
                    }
                    said => {
                        let lost = door_lost(&ep_snap) + u64::from(matches!(said, landgate::DoorSaid::Lost(_)));
                        // A red or conflict answer is counted with the main it was read on: the saved proof at that main
                        // would queue the same revert into the same refusal on every pass (step 3c holds it until main moves).
                        let answered = match &said {
                            landgate::DoorSaid::Answered { word, .. } => Some(word.clone()),
                            _ => None,
                        };
                        let refused = door_refused(&ep_snap).0 + u64::from(answered.is_some());
                        let on = if answered.is_some() { get_trunk(&mut cached_ref, &mut cached_tip)?.1 } else { String::new() };
                        let (why, next) = match said {
                            landgate::DoorSaid::Lost(why) if lost >= DOOR_ANSWERS_MAX => (
                                why,
                                format!(
                                    "that is {lost} lost answers, so no further ticket is queued; revert it by hand: fleet land revert {} --apply --because TEXT",
                                    short(&culprit)
                                ),
                            ),
                            landgate::DoorSaid::Lost(why) => {
                                (why, format!("the revert of {} is queued once more on the next pass (deadline unchanged)", short(&culprit)))
                            }
                            landgate::DoorSaid::Answered { line, .. } if refused >= DOOR_ANSWERS_MAX => (
                                format!("the land door answered its revert ticket {ticket}: {line}"),
                                format!(
                                    "that is {refused} revert tickets answered red or conflict, so no further ticket is queued; revert it by hand: fleet land revert {} --apply --because TEXT",
                                    short(&culprit)
                                ),
                            ),
                            landgate::DoorSaid::Answered { line, .. } => (
                                format!("the land door answered its revert ticket {ticket}: {line}"),
                                format!(
                                    "the revert of {} is proven and queued again once main moves past {} (deadline unchanged)",
                                    short(&culprit),
                                    short(&on)
                                ),
                            ),
                            landgate::DoorSaid::Waits => unreachable!(),
                        };
                        let text = format!("[ACT] {}trunk keeper: {why}; {next}", notify_prefix(&notify_seats(&ep_snap, conf)));
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.remove("revert_intent");
                            if lost > 0 {
                                ep.insert("door_lost".into(), json!(lost));
                            }
                            if let Some(word) = &answered {
                                ep.insert("door_refused".into(), json!({"n": refused, "main": on, "answer": word, "at": now}));
                            }
                            episode_notice(ep, &text, conf, project, runner);
                        }
                        lines.push(format!("{tag}: {why}"));
                        retried = true;
                        continue;
                    }
                }
            }

            // 3c. A revert the door answered red or conflict is queued again only once main has moved past the main it was
            // answered on, and after DOOR_ANSWERS_MAX such answers not at all (step 4).
            let (refused, refused_on) = door_refused(&ep_snap);
            if refused > 0 && refused < DOOR_ANSWERS_MAX {
                let (_, tip) = get_trunk(&mut cached_ref, &mut cached_tip)?;
                if tip == refused_on {
                    lines.push(format!(
                        "{tag}: the land door answered its revert on main {}, and main has not moved since; it is queued again once main moves past it",
                        short(&tip)
                    ));
                    continue;
                }
            }

            // 4. Revert authority / oversight hold.
            let held: Option<String> = if !conf.auto_revert {
                Some("tasks.trunk_keeper.auto_revert is off here".into())
            } else if ep_snap.get("exact").and_then(Value::as_bool) == Some(false) {
                Some(format!("main is not known to have held {}, so that step may hold several lands", short(&parent)))
            } else if door_lost(&ep_snap) >= DOOR_ANSWERS_MAX {
                Some(format!(
                    "the land door lost the answer to {} of its revert tickets, so no further one is queued; to revert it by hand: fleet land revert {} --apply --because TEXT",
                    door_lost(&ep_snap),
                    short(&culprit)
                ))
            } else if door_refused(&ep_snap).0 >= DOOR_ANSWERS_MAX {
                Some(format!(
                    "the land door refused or answered {} of its revert tickets red or conflict, so no further one is queued; to revert it by hand: fleet land revert {} --apply --because TEXT",
                    door_refused(&ep_snap).0,
                    short(&culprit)
                ))
            } else if let Some(rid) = overriding.get(&culprit) {
                Some(format!("that land overrides the keeper's revert (receipt {rid}), and an override is never reverted by the keeper"))
            } else if level != ACT {
                let how = if level == PROPOSE { "demoted to proposing" } else { "UNKNOWN" };
                Some(format!(
                    "the keeper's revert is {how}: {level_why}; to revert it by hand: fleet land revert {} --apply --because TEXT",
                    short(&culprit)
                ))
            } else {
                None
            };

            let deadline = timestamp(ep_snap.get("deadline")).unwrap_or(0.0);
            if now < deadline && (held.is_some() || ep_snap.get("proof").is_some()) {
                lines.push(format!("{tag}: its fix window is open until {}", when_fmt(Some(&json!(deadline)))));
                continue;
            }
            if let Some(ref why_held) = held {
                let seats = notify_seats(&ep_snap, conf);
                let room = ep_room(&ep_snap, conf, project).to_owned();
                let subject = ep_snap.get("subject").and_then(Value::as_str).unwrap_or(short(&culprit));
                let wmin = ep_snap.get("window_min").and_then(Value::as_i64).unwrap_or(conf.red_fix_window_min);
                if ep_snap.get("late_posted").and_then(Value::as_bool) != Some(true) {
                    let text = format!(
                        "[ACT] {}trunk keeper: red {} from {subject} is past its {wmin}-min fix window with no fix on main; {why_held}, so nothing is reverted",
                        notify_prefix(&seats),
                        tests.join(" ")
                    );
                    let refused = runner.post_notice(&room, &text, None, notify_timeout);
                    if let Some(ep) = episode_mut(state, idx) {
                        ep.insert("late_posted".into(), json!(refused.is_none()));
                    }
                    retried = true;
                }
                lines.push(format!("{tag}: past its window; no revert: {why_held}"));
                continue;
            }

            // 5. Fetch trunk tip and construct commit message.
            let (reference, tip) = get_trunk(&mut cached_ref, &mut cached_tip)?;
            let planned_log = format!("{LOGS}/{}-converge-{}.log", short(&culprit), now as i64);
            let culprit_tree = ep_snap
                .get("culprit_tree")
                .and_then(Value::as_str)
                .filter(|s| is_oid(s))
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if !valid_rev(&culprit) {
                        return String::new();
                    }
                    let r = git::run(top, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{culprit}^{{tree}}")], bound, &[]);
                    git::py_strip(&r.out).to_owned()
                });
            let message = revert_message(top, &ep_snap, &tip, &culprit_tree, now);

            // 6. Inside window: prove revert once without acting.
            if now < deadline {
                let rec = Recording::new(runner);
                let pair = revert_pair(top, &ep_snap, &tip, &message, conf, now, &rec);
                let (log_rel, unwritten) = rec.keep(state_dir, &planned_log);
                lines.extend(unwritten);
                match pair {
                    Ok(PairOutcome::Clean { seen }) => {
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.insert("proof".into(), json!({"tip": tip, "at": now, "outcome": "clean", "log": log_rel}));
                            lines.push(clean_end(ep, &seen.to_map(), &tip, top, bound, now, &tag)?);
                        }
                        retried = true;
                    }
                    Ok(PairOutcome::Cures { sha, hosts }) => {
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.insert("proof".into(), json!({"tip": tip, "at": now, "outcome": "cures", "log": log_rel, "revert": sha, "hosts": hosts, "red_sets": PROOF_RED_SETS}));
                        }
                        lines.push(format!("{tag}: its fix window is open until {}; the revert proof at main {} reads cures", when_fmt(Some(&json!(deadline))), short(&tip)));
                        retried = true;
                    }
                    Ok(other) => {
                        let outcome = match other {
                            PairOutcome::UnreadTip { .. } => "unread_tip",
                            PairOutcome::Conflict { .. } => "conflict",
                            PairOutcome::UnreadRevert { .. } => "unread_revert",
                            PairOutcome::NoCure { .. } => "no_cure",
                            PairOutcome::AddsRed { .. } => "adds_red",
                            PairOutcome::Clean { .. } | PairOutcome::Cures { .. } => unreachable!(),
                        };
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.insert("proof".into(), json!({"tip": tip, "at": now, "outcome": outcome, "log": log_rel}));
                        }
                        lines.push(format!("{tag}: its fix window is open until {}; the revert proof at main {} reads {outcome}", when_fmt(Some(&json!(deadline))), short(&tip)));
                        retried = true;
                    }
                    Err(why) => {
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.insert("proof".into(), json!({"tip": tip, "at": now, "outcome": "unread", "why": why, "log": log_rel}));
                        }
                        lines.push(format!("{tag}: its fix window is open until {}; the revert proof at main {} reads unread", when_fmt(Some(&json!(deadline))), short(&tip)));
                        retried = true;
                    }
                }
                continue;
            }

            // 7. Past window: reuse proven revert or run proof pair now.
            let seats = notify_seats(&ep_snap, conf);
            let notify_pfx = notify_prefix(&seats);
            let subject = ep_snap.get("subject").and_then(Value::as_str).unwrap_or(short(&culprit)).to_owned();
            let wmin = ep_snap.get("window_min").and_then(Value::as_i64).unwrap_or(conf.red_fix_window_min);

            let (sha, how) = if let Some((s, h)) = proven_revert(top, &ep_snap, &tip, bound) {
                lines.push(format!("{tag}: past its window; {h}, so the proven revert {} stands without a second pair", short(&s)));
                (s, h)
            } else {
                let rec = Recording::new(runner);
                let pair = revert_pair(top, &ep_snap, &tip, &message, conf, now, &rec);
                let (log_rel, unwritten) = rec.keep(state_dir, &planned_log);
                lines.extend(unwritten);
                match pair? {
                    PairOutcome::UnreadTip { seen } => {
                        let mods = str_list(&ep_snap, "modules");
                        let unl = unloaded(&mods, &seen.to_map());
                        if let Some(ep) = episode_mut(state, idx) {
                            report_hosts(ep, &seen, &tip, &log_rel, conf, project, runner);
                        }
                        lines.push(format!("{tag}: past its window, but main {} did not read {}; the next pass asks again", short(&tip), unl.join(" ")));
                        retried = true;
                        continue;
                    }
                    PairOutcome::Clean { seen } => {
                        if let Some(ep) = episode_mut(state, idx) {
                            lines.push(clean_end(ep, &seen.to_map(), &tip, top, bound, now, &tag)?);
                        }
                        retried = true;
                        continue;
                    }
                    PairOutcome::Conflict { why } => {
                        // Lands stacked on the red tip touch what it touched: the revert no longer applies. Loud, and
                        // readable: the page names the culprit and the paths, and the episode carries revert_blocked
                        // (state CONFLICT) for the land and every reader, never a silent UNKNOWN on a red main.
                        let paths: Vec<String> = why
                            .split_once(": ")
                            .map(|(_, files)| files.split_whitespace().map(str::to_owned).collect())
                            .unwrap_or_default();
                        let text = format!(
                            "[ACT] {notify_pfx}trunk keeper: revert of {} BLOCKED: red {} from {subject} is past its fix window and {why}; main stays red until it is fixed forward by hand",
                            short(&culprit),
                            tests.join(" ")
                        );
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.insert("state".into(), json!(CONFLICT));
                            ep.insert("why".into(), json!(why));
                            ep.insert("closed_at".into(), json!(now));
                            ep.insert("revert_blocked".into(), json!({"culprit": culprit, "tip": tip, "paths": paths, "at": now}));
                            ep.remove("revert_intent");
                            episode_notice(ep, &text, conf, project, runner);
                        }
                        lines.push(format!("{tag}: {why}"));
                        retried = true;
                        continue;
                    }
                    PairOutcome::UnreadRevert { sha, cured } => {
                        if let Some(ep) = episode_mut(state, idx) {
                            report_hosts(ep, &cured, &tip, &log_rel, conf, project, runner);
                        }
                        lines.push(format!("{tag}: the revert {} did not read its modules; the next pass asks again", short(&sha)));
                        retried = true;
                        continue;
                    }
                    PairOutcome::NoCure { sha } => {
                        let text = format!(
                            "[ACT] {notify_pfx}trunk keeper: red {} from {subject} is past its fix window, and reverting that land does not cure it (still red at {} on main {}); fix it forward by hand",
                            tests.join(" "),
                            short(&sha),
                            short(&tip)
                        );
                        if let Some(ep) = episode_mut(state, idx) {
                            let why = format!("still red at the revert {}", short(&sha));
                            ep.insert("state".into(), json!(NO_CURE));
                            ep.insert("closed_at".into(), json!(now));
                            // As CONFLICT: the revert failed, so the land's brake holds (scripts/land admit_blocked, front_read)
                            // until reconcile settles the episode (record_clean_end removes it).
                            ep.insert("revert_blocked".into(), json!({"culprit": culprit, "tip": tip, "paths": [], "why": why, "at": now}));
                            ep.insert("why".into(), json!(why));
                            episode_notice(ep, &text, conf, project, runner);
                        }
                        lines.push(format!("{tag}: the revert would not cure it"));
                        retried = true;
                        continue;
                    }
                    PairOutcome::AddsRed { sha, new } => {
                        let text = format!(
                            "[ACT] {notify_pfx}trunk keeper: red {} from {subject} is past its fix window, and reverting that land adds red the tip does not have ({} at {} on main {}); fix it forward by hand",
                            tests.join(" "),
                            new.join(" "),
                            short(&sha),
                            short(&tip)
                        );
                        if let Some(ep) = episode_mut(state, idx) {
                            let why = format!("the revert {} adds red {}", short(&sha), new.join(" "));
                            ep.insert("state".into(), json!(NO_CURE));
                            ep.insert("closed_at".into(), json!(now));
                            ep.insert("revert_blocked".into(), json!({"culprit": culprit, "tip": tip, "paths": [], "why": why, "at": now}));
                            ep.insert("why".into(), json!(why));
                            episode_notice(ep, &text, conf, project, runner);
                        }
                        lines.push(format!("{tag}: the revert would add red {}", new.join(" ")));
                        retried = true;
                        continue;
                    }
                    PairOutcome::Cures { sha, .. } => (sha, format!("the revert pair at main {}: the tip red, the revert green", short(&tip))),
                }
            };

            // 8. Check superseded before journalling or pushing.
            if superseded(state_dir, state, None)?.is_some() {
                lines.push("keeper: recovery proof superseded; no revert".into());
                return Ok((lines, load(state_dir)?));
            }

            let receipt = revert_receipt(&ep_snap, &sha, &tip, &how, &seats, now);
            let rid = receipt.get("receipt_id").and_then(Value::as_str).unwrap_or("").to_owned();
            let undo_cmd = receipt.get("undo_cmd").and_then(Value::as_str).unwrap_or("").to_owned();
            let notice = format!(
                "[ACT] {notify_pfx}trunk keeper: reverted land {}..{} ({subject}) as {} on main: {} stayed red past the {wmin}-min fix window. Re-land it with the fix. Receipt {rid} ({ACT}, {level_why}); undo: {undo_cmd}",
                short(&parent),
                short(&culprit),
                short(&sha),
                tests.join(" ")
            );

            // 9. Journal intent BEFORE external push.
            if let Some(ep) = episode_mut(state, idx) {
                ep.insert(
                    "revert_intent".into(),
                    json!({
                        "sha": sha,
                        "onto": tip,
                        "at": now,
                        "notice": notice,
                        "receipt": Value::Object(receipt.clone()),
                        "culprit_tree": culprit_tree,
                        "tests": tests,
                    }),
                );
            }
            *state = write_attribution(state_dir, state)?;
            retried = true;
            if superseded(state_dir, state, None)?.is_some() {
                lines.push("keeper: recovery proof superseded; no revert".into());
                return Ok((lines, load(state_dir)?));
            }

            // 10. Persist revert memory before pushing through the normal land door.
            if let Err(why) = remember_revert(top, state_dir, &culprit, &parent, &tests, bound, now) {
                let room = ep_room(&ep_snap, conf, project).to_owned();
                let already = ep_snap.get("memory_hold").and_then(Value::as_str) == Some(why.as_str());
                if !already {
                    let msg = format!("[ACT] {notify_pfx}trunk keeper: no revert of {} is pushed: {why}", short(&culprit));
                    if runner.post_notice(&room, &msg, None, notify_timeout).is_none() {
                        if let Some(ep) = episode_mut(state, idx) {
                            ep.insert("memory_hold".into(), json!(why));
                        }
                    }
                }
                lines.push(format!("{tag}: {why}; no revert is pushed before the memory holds it"));
                continue;
            }
            if let Some(ep) = episode_mut(state, idx) {
                ep.remove("memory_hold");
            }

            let pushed = if landgate::holds(top, &tip, bound)? {
                let subject_line = message.lines().next().unwrap_or("revert").to_owned();
                let ans = runner.run_job(&landgate::queue_argv(top, &sha, &subject_line, BY), push_bound);
                match landgate::read_queue(&ans.text, ans.code, &sha) {
                    landgate::Door::Queued { ticket, answer } => {
                        let text = format!(
                            "[ACT] {notify_pfx}trunk keeper: {} stayed red past the {wmin}-min fix window, so its revert {} of land {}..{} ({subject}) is queued at the land door as p0 ticket {ticket}; it lands through the door's train. Receipt {rid}; undo once landed: {undo_cmd}",
                            tests.join(" "),
                            short(&sha),
                            short(&parent),
                            short(&culprit)
                        );
                        if let Some(ep) = episode_mut(state, idx) {
                            if let Some(intent) = ep.get_mut("revert_intent").and_then(Value::as_object_mut) {
                                intent.insert("door".into(), json!({"ticket": ticket, "answer": answer, "at": now}));
                            }
                            episode_notice(ep, &text, conf, project, runner);
                        }
                        lines.push(format!("{tag}: its revert {} queued at the land door as p0 ticket {ticket}", short(&sha)));
                        continue;
                    }
                    landgate::Door::Answered { word, line } if word == "pushed" || word == "already" => {
                        RevertPush::Uncertain(format!("the land door answered {line}; the next pass reads it on main"))
                    }
                    landgate::Door::Answered { line, .. } => RevertPush::Refused(line),
                    landgate::Door::Unread(why) => RevertPush::Uncertain(why),
                }
            } else {
                revert::push_revert(top, &reference, &sha, &tip, BY, bound, push_bound)
            };
            match pushed {
                // A door that gave no ticket, and one that refused the revert at enqueue, are counted as the door's answers to its
                // tickets are (step 3b): a lost answer is tried once more at once, a refusal once more after main moves (step 3c),
                // and DOOR_ANSWERS_MAX of either kind hold the episode with the hand revert (step 4). Uncounted, a door that
                // refused every revert had the keeper re-prove and re-queue it with an [ACT] notice on every pass, and main never
                // reverted.
                RevertPush::Uncertain(why) => {
                    let lost = door_lost(&ep_snap) + 1;
                    let next = if lost >= DOOR_ANSWERS_MAX {
                        format!(
                            "that is {lost} hand-offs with no answer, so no further revert is queued; revert it by hand: fleet land revert {} --apply --because TEXT",
                            short(&culprit)
                        )
                    } else {
                        "recovery keeps its intent OPEN, observes it, and queues it once more; deadline unchanged".to_owned()
                    };
                    let text = format!(
                        "[ACT] {notify_pfx}trunk keeper: revert of {} has an uncertain outcome ({why}); it may have reached main. {next}",
                        short(&culprit)
                    );
                    if let Some(ep) = episode_mut(state, idx) {
                        ep.insert("door_lost".into(), json!(lost));
                        episode_notice(ep, &text, conf, project, runner);
                    }
                    lines.push(format!("{tag}: {why}; recorded intent retained for observation ({lost} of {DOOR_ANSWERS_MAX})"));
                    cached_tip = None;
                }
                RevertPush::Refused(refused) => {
                    let n = door_refused(&ep_snap).0 + 1;
                    let next = if n >= DOOR_ANSWERS_MAX {
                        format!(
                            "that is {n} refusals, so no further revert is queued; revert it by hand: fleet land revert {} --apply --because TEXT",
                            short(&culprit)
                        )
                    } else {
                        format!("it is proven and queued again once main moves past {} (deadline unchanged)", short(&tip))
                    };
                    let text = format!(
                        "[ACT] {notify_pfx}trunk keeper: revert of {} refused by the normal land door: {refused}; {next}",
                        short(&culprit)
                    );
                    if let Some(ep) = episode_mut(state, idx) {
                        ep.insert("door_refused".into(), json!({"n": n, "main": tip, "answer": "refused", "at": now}));
                        episode_notice(ep, &text, conf, project, runner);
                    }
                    lines.push(format!("{tag}: normal land door reported refusal for {} ({refused}); the next pass observes its intent before retrying", short(&sha)));
                    cached_tip = None;
                }
                RevertPush::Pushed => {
                    if let Some(ep) = episode_mut(state, idx) {
                        ep.insert("state".into(), json!(REVERTED));
                        ep.insert("revert".into(), json!(sha));
                        ep.insert("closed_at".into(), json!(now));
                        episode_notice(ep, &notice, conf, project, runner);
                    }
                    log_revert(state, idx, receipt, conf, now);
                    cached_tip = Some(sha.clone());
                    lines.push(format!("{tag}: reverted as {}", short(&sha)));
                }
            }
        }
    }

    if retried {
        *state = write_attribution(state_dir, state)?;
    }

    // 12. Reconcile closed NO_CURE / CONFLICT / UNKNOWN episodes against later scoped evidence.
    let rec_lines = reconcile(top, state_dir, conf, state, now)?;
    lines.extend(rec_lines);
    Ok((lines, state.clone()))
}

fn door_lost(ep: &Map<String, Value>) -> u64 {
    ep.get("door_lost").and_then(Value::as_u64).unwrap_or(0)
}

/// How many of an episode's revert tickets the land door answered red or conflict (step 3b), and the main the last was read on.
fn door_refused(ep: &Map<String, Value>) -> (u64, String) {
    let r = ep.get("door_refused");
    let n = r.and_then(|r| r.get("n")).and_then(Value::as_u64).unwrap_or(0);
    (n, r.and_then(|r| r.get("main")).and_then(Value::as_str).unwrap_or("").to_owned())
}

/// The door's failures of one episode's revert, each kind counted on its own: a lost answer queues the revert once more at
/// once, a red or conflict answer once more after main moves (step 3c); this many of either kind queue no further ticket,
/// and the episode holds with the hand revert (step 4).
const DOOR_ANSWERS_MAX: u64 = 2;

fn door_of(ep: &Map<String, Value>) -> Option<&Map<String, Value>> {
    ep.get("revert_intent")?.get("door")?.as_object()
}

/// How long a red that cleared may sit at test presence UNKNOWN before it closes GONE.
const PRESENCE_UNKNOWN_MAX_S: f64 = 7.0 * 86400.0;

/// Why an UNKNOWN episode that no evidence settles ends GONE now: its land left main's history, or a clean verdict dated
/// at least [`PRESENCE_UNKNOWN_MAX_S`] after `closed_at` still observes main clear. None: it stays UNKNOWN.
fn unknown_ends(ep: &Map<String, Value>, top: &Path, main: &str, judged_at: Option<f64>, bound: Duration) -> Option<String> {
    let culprit = ep.get("culprit").and_then(Value::as_str).unwrap_or("");
    if valid_rev(culprit) && valid_rev(main) && git::run(top, &["merge-base", "--is-ancestor", culprit, main], bound, &[]).code == 1 {
        return Some(format!("its land {} is no longer on main {}, so its red cannot come back from it", short(culprit), short(main)));
    }
    let since = timestamp(ep.get("closed_at"))?;
    let observed = judged_at?;
    (observed - since >= PRESENCE_UNKNOWN_MAX_S).then(|| {
        format!(
            "its red stayed clear on main for {} d and no gate reads presence for {}; closed GONE (main {})",
            ((observed - since) / 86400.0).floor(),
            str_list(ep, "tests").join(" "),
            short(main)
        )
    })
}

fn episode_mut(state: &mut Map<String, Value>, idx: usize) -> Option<&mut Map<String, Value>> {
    state
        .get_mut("converge")
        .and_then(Value::as_object_mut)
        .and_then(|c| c.get_mut("episodes"))
        .and_then(Value::as_array_mut)
        .and_then(|a| a.get_mut(idx))
        .and_then(Value::as_object_mut)
}

fn reconcile(top: &Path, state_dir: &Path, conf: &Conf, state: &mut Map<String, Value>, now: f64) -> Result<Vec<String>, String> {
    let judged = state.get("judged").and_then(Value::as_object).cloned().unwrap_or_default();
    let Some(jsha) = judged.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let bound = Duration::from_secs(conf.git_timeout_s.max(5) as u64);
    let judged_at = timestamp(judged.get("at"));
    let mut lines = Vec::new();
    let mut changed = false;
    if let Some(eps) = state
        .get_mut("converge")
        .and_then(Value::as_object_mut)
        .and_then(|c| c.get_mut("episodes"))
        .and_then(Value::as_array_mut)
    {
        for ep in eps.iter_mut().filter_map(Value::as_object_mut) {
            let st = ep.get("state").and_then(Value::as_str).unwrap_or("").to_owned();
            if !matches!(st.as_str(), NO_CURE | CONFLICT | PRESENCE_UNKNOWN) {
                continue;
            }
            if let (Some(ja), Some(ca)) = (judged_at, timestamp(ep.get("closed_at"))) {
                if ja < ca {
                    continue;
                }
            }
            let Some((mut state_end, mut why)) = cured_by(ep, &judged, top, bound)? else { continue };
            // Repeated incomplete evidence neither settles UNKNOWN nor renews its timestamp, until the episode's land has
            // left main or its red has stayed clear past PRESENCE_UNKNOWN_MAX_S: then it closes GONE, saying which.
            if st == PRESENCE_UNKNOWN && state_end == PRESENCE_UNKNOWN {
                let Some(ended) = unknown_ends(ep, top, jsha, judged_at, bound) else { continue };
                (state_end, why) = (GONE, Some(ended));
            }
            let culprit = ep.get("culprit").and_then(Value::as_str).unwrap_or("").to_owned();
            let tests = str_list(ep, "tests");
            record_clean_end(ep, state_end, why.as_deref(), jsha, now);
            ep.insert("was".into(), json!(st));
            ep.insert("superseded_by".into(), json!(jsha));
            let what = match state_end {
                GONE if st == PRESENCE_UNKNOWN => why.clone().unwrap_or_default(),
                GONE => format!("its tests are no longer in the tree at {} (deleted, not fixed)", short(jsha)),
                PRESENCE_UNKNOWN => why.unwrap_or_default(),
                _ => format!("main {} read its tests green", short(jsha)),
            };
            lines.push(format!("keeper: red at {} ({}) was {st}, now {state_end}: {what}", short(&culprit), tests.join(" ")));
            changed = true;
        }
    }
    if changed {
        *state = write_attribution(state_dir, state)?;
    }
    Ok(lines)
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn land_gate_presence_respects_the_episode_scope_and_its_reds() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let x = "land-gate.a:src/lib.rs::x";
        let y = "land-gate.a:src/lib.rs::y";
        let other = "land-gate.a:src/lib.rs::other";
        let ep = json!({"judged": sha, "modules": ["land-gate"], "tests": [x, y]});
        let mut judged = json!({"sha": sha, "red": [other], "exists": {(x): false}});
        let read = |j: &Value| {
            // A land-gate-only scope never consults a Python tree census.
            cured_by(ep.as_object().unwrap(), j.as_object().unwrap(), Path::new(""), Duration::ZERO).unwrap()
        };
        let (state, why) = read(&judged).unwrap();
        assert_eq!(state, PRESENCE_UNKNOWN);
        let why = why.unwrap();
        assert!(why.contains(y) && why.contains(&format!("confirmed absent: {x}")), "{why}");

        judged["exists"][y] = json!(true);
        let (state, why) = read(&judged).unwrap();
        assert_eq!(state, FIXED, "exact true for Y and false for X preserve the mixed judgment");
        assert!(why.unwrap().contains(x));
        judged["exists"].as_object_mut().unwrap().remove(y);

        judged["incremental"] = json!({"rerun": {"modules": ["tests.test_elsewhere"]}});
        assert!(read(&judged).is_none(), "a pass outside the episode scope cannot settle it");

        judged.as_object_mut().unwrap().remove("incremental");
        judged["red"] = json!([x]);
        assert!(read(&judged).is_none(), "an actual scoped red outranks missing presence for another ID");
    }

    #[test]
    fn patch_id_refuses_leading_dash_output_flag_injection() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-converge-patchid-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let marker = dir.join("pwned-output");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("spawn git");
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "hello\n").expect("write file");
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "init"]);

        let evil = format!("--output={}", marker.display());
        let res = patch_id(&repo, &evil, None, Duration::from_secs(10));
        let created = marker.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!created, "patch_id created file via --output= git option injection!");
        assert!(res.is_err(), "patch_id must refuse leading-dash sha: {res:?}");
    }

    #[test]
    fn revert_level_fails_closed_and_log_revert_preserves_history_on_nan_now() {
        let conf = Conf {
            revert_demote_overrides: 1,
            revert_demote_rate: 0.5,
            ..Conf::default()
        };
        let mut state = Map::new();
        state.insert(
            "converge".into(),
            json!({
                "episodes": [],
                "reverts": [
                    {"receipt_id": "r1", "revert": "a".repeat(40), "at": 1_700_000_000.0, "override": {"undo": "b".repeat(40)}},
                    {"receipt_id": "r2", "revert": "c".repeat(40), "at": 1_700_000_100.0, "override": {"undo": "d".repeat(40)}}
                ]
            }),
        );
        let (level, _) = revert_level(&state, &conf, f64::NAN);
        assert_eq!(level, "UNKNOWN", "revert_level failed open to {level} on NaN timestamp");

        let mut receipt = Map::new();
        receipt.insert("receipt_id".into(), json!("r3"));
        receipt.insert("post_act_rev".into(), json!("e".repeat(40)));
        log_revert(&mut state, 0, receipt, &conf, f64::NAN);
        let kept = state
            .get("converge")
            .and_then(|c| c.get("reverts"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert!(kept >= 2, "log_revert wiped existing revert history on NaN timestamp (kept={kept})");
    }

    struct NoJobs;
    impl JobRunner for NoJobs {
        fn run_job(&self, _argv: &[String], _timeout: Duration) -> super::super::pass::JobOutput {
            super::super::pass::JobOutput { code: -1, text: String::new() }
        }
        fn capacity(&self, _timeout: Duration) -> Option<Map<String, Value>> {
            None
        }
        fn post_notice(&self, _room: &str, _text: &str, _recipient: Option<&str>, _timeout: Duration) -> Option<String> {
            None
        }
    }

    #[test]
    fn each_converge_pass_writes_the_keepers_effective_revert_level() {
        let dir = std::env::temp_dir().join(format!("keeper-revert-level-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let pass = |conf: &Conf, reverts: Value, now: f64| {
            let mut state = Map::new();
            state.insert("converge".into(), json!({"episodes": [], "reverts": reverts}));
            converge_and_reconcile(&dir, "p", &dir, conf, &mut state, now, &NoJobs).expect("converge");
            let kept = load(&dir).expect("load");
            let on_disk = kept.get("converge").and_then(|c| c.get("revert_level")).cloned().unwrap_or(Value::Null);
            let in_state = state.get("converge").and_then(|c| c.get("revert_level")).cloned().unwrap_or(Value::Null);
            assert_eq!(on_disk, in_state, "the pass's state and trunk-keeper.json disagree");
            on_disk
        };
        let on = Conf::default();
        let got = pass(&on, json!([]), 1_700_000_000.0);
        assert_eq!(got["level"], ACT, "{got}");
        assert_eq!(got["auto_revert"], true, "{got}");
        assert_eq!(got["at"], 1_700_000_000.0, "{got}");
        let off = Conf { auto_revert: false, ..Conf::default() };
        let got = pass(&off, json!([]), 1_700_000_100.0);
        assert_eq!(got["auto_revert"], false, "auto_revert false must be written: {got}");
        assert!(got["why"].as_str().is_some_and(|w| w.contains("tasks.trunk_keeper.auto_revert is off")), "{got}");
        let demote = Conf { revert_demote_overrides: 1, revert_demote_rate: 0.5, ..Conf::default() };
        let overridden = json!([{"receipt_id": "r1", "revert": "a".repeat(40), "at": 1_700_000_000.0, "override": {"undo": "b".repeat(40)}}]);
        let got = pass(&demote, overridden, 1_700_000_200.0);
        assert_eq!(got["level"], PROPOSE, "an override past the demotion line must read propose: {got}");
        let got = pass(&on, json!([]), f64::NAN);
        assert_eq!(got["level"], "UNKNOWN", "a NaN clock must read UNKNOWN: {got}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
