use super::census::*;

#[derive(Clone)]
pub(super) struct Walk {
    pub(super) running: bool,
    pub(super) newest: Option<String>,
    pub(super) waiting: bool,
    pub(super) ended: bool,
    pub(super) interrupted: bool,
    /// The tool calls of its own that have no result yet, each as the shell text it runs ([`machinewait::texts`]).
    pub(super) open: Vec<Vec<String>>,
    /// The background shells it started whose end it was not told.
    pub(super) shells: Vec<String>,
    /// The act of a call that waits for an answer nobody is asked, in one line ([`unanswered`]).
    pub(super) unanswered: Option<String>,
    /// The permission question the harness says a script of its own stands at.
    pub(super) asked: Option<Asked>,
    /// Its last act in its own words: the last written sentence of its own tail, else the description of the last call
    /// that carried one (a later call with none does not wipe it). Never the raw command. None when neither stands in
    /// the tail read.
    pub(super) last_act: Option<String>,
}

/// The harness's word that a script's inner call stands at a permission question: the script's number, the shell text it runs
/// (its act when it runs none; empty when the script is out of the tail read), when the word came and how long the call had
/// waited by then. It holds until another answer or another call than a `Poll` follows.
#[derive(Clone)]
pub(super) struct Asked {
    pub(super) eval: String,
    pub(super) cmd: String,
    pub(super) at: Option<f64>,
    pub(super) stood: f64,
}

/// A call as this walk keeps it while it is open or its script may still run: the tool, its act in one line and its shell text.
pub(super) struct Call {
    pub(super) tool: String,
    pub(super) act: String,
    pub(super) texts: Vec<String>,
}

pub(super) fn act_of(input: &Value) -> String {
    let words = ["description", "command", "code", "file_path", "url"].iter().find_map(|k| input[*k].as_str().filter(|s| !s.trim().is_empty()));
    words.map(shown).unwrap_or_default()
}

pub(super) fn shown(text: &str) -> String {
    text.trim().lines().next().unwrap_or_default().chars().take(CMD_SHOWN).collect()
}

/// The act of a child's call that waits for an answer nobody gives: every open call is of a bounded tool and runs none of
/// `subagent_cap.machine_wait_commands` (parallel calls return in one batch, so a sibling wait holds a bounded call's result
/// too).
pub(super) fn unanswered(open: &BTreeMap<String, Call>, k: &Knobs) -> Option<String> {
    open.values().next()
        .filter(|_| open.values().all(|c| BOUNDED_TOOLS.contains(&c.tool.as_str()) && !machinewait::waits(&c.texts, &k.machine_wait_commands)))
        .map(|c| c.act.clone())
}

/// The permission question `rec`, a child's record, says one of its scripts stands at ([`Asked`]): taken only when the
/// harness itself says the inner call has not started for at least `min_stood_s` seconds, so a brand-new call (`started
/// after 0s`) is never aged across a following `Poll`.
pub(super) fn asked_in(
    rec: &Value,
    names: &BTreeMap<String, String>,
    scripts: &BTreeMap<String, String>,
    min_stood_s: f64,
) -> Option<Asked> {
    content_blocks(rec.get("message")).into_iter().flatten()
        .filter(|b| b["type"].as_str() == Some("tool_result")
            && b["tool_use_id"].as_str().and_then(|id| names.get(id)).is_some_and(|t| t == "Poll" || fleetd_infra::transcript::REPL_TOOLS.contains(&t.as_str())))
        .find_map(|b| {
            let text = match &b["content"] {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
                _ => return None,
            };
            // A quoted event is escaped in its `<`, so only the harness's own tag opens one.
            let (eval, stood) = text.split("<event ").skip(1).filter_map(|e| e.split_once('>'))
                .filter(|(head, _)| head.contains("kind=\"repl-status\""))
                .find_map(|(_, body)| {
                    let mut segs = body.split("</event>").next()?.split(PROMPT_WORDS_TEST).peekable();
                    while let Some(raw) = segs.next() {
                        if segs.peek().is_none() {
                            break;
                        }
                        let before = raw.replace("&#39;", "'");
                        let Some((_, after_hash)) = before.rsplit_once('#') else { continue };
                        let eval: String = after_hash.chars().take_while(char::is_ascii_digit).collect();
                        if eval.is_empty() {
                            continue;
                        }
                        let Some((_, waited)) = before.rsplit_once("started after ") else { continue };
                        let stood = spelled_s(waited);
                        if stood >= min_stood_s {
                            return Some((eval, stood));
                        }
                    }
                    None
                })?;
            let at = rec.get("timestamp").and_then(Value::as_str)
                .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339).map(|t| t.as_unix_f64());
            Some(Asked { cmd: scripts.get(&eval).cloned().unwrap_or_default(), eval, at, stood })
        })
}

/// The seconds of the harness's `1h 4m 26s`, read up to its first other word.
pub(super) fn spelled_s(text: &str) -> f64 {
    text.split_whitespace().map_while(|w| {
        let w = w.trim_end_matches([',', '.', ')', ';']);
        let unit = match w.chars().last()? { 'd' => 86_400.0, 'h' => 3600.0, 'm' => 60.0, 's' => 1.0, _ => return None };
        w[..w.len() - 1].parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n * unit)
    }).sum()
}

/// Whether a helper's permission-question hint is told to its seat: only when no command of that same helper still runs.
pub(super) fn asked_told(shells: &[String], live: &BTreeMap<String, Shell>) -> bool {
    !shells.iter().any(|id| live.contains_key(id))
}

pub(super) fn tail_walk(lines: &[String], k: &Knobs) -> Walk {
    let (mut last, mut newest): (Option<Value>, Option<String>) = (None, None);
    let (mut started, mut done) = (BTreeSet::new(), BTreeSet::new());
    let (mut calls, mut script): (BTreeMap<String, Call>, String) = Default::default();
    let mut asked: Option<Asked> = None;
    // Every call's tool by its id, and what each dispatched script runs by its number.
    let (mut names, mut scripts): (BTreeMap<String, String>, BTreeMap<String, String>) = Default::default();
    // Its last act in its own words: the last written sentence (`last_text`), else the last call's description (`last_desc`).
    let (mut last_text, mut last_desc): (Option<String>, Option<String>) = (None, None);
    for line in lines {
        if let Ok(rec @ Value::Object(_)) = serde_json::from_str::<Value>(line) {
            for block in content_blocks(rec.get("message")).into_iter().flatten() {
                match (block["type"].as_str(), block["id"].as_str(), block["tool_use_id"].as_str()) {
                    (Some("tool_use"), Some(id), _) => {
                        if let Some(code) = block["input"]["code"].as_str() {
                            code.clone_into(&mut script);
                        }
                        let tool = block["name"].as_str().unwrap_or_default().to_owned();
                        if let Some(desc) = block["input"]["description"].as_str().map(shown).filter(|d| !d.is_empty()) {
                            last_desc = Some(desc);
                        }
                        names.insert(id.to_owned(), tool.clone());
                        calls.insert(id.to_owned(), Call { tool, act: act_of(&block["input"]), texts: machinewait::texts(block, &script) });
                    }
                    (Some("tool_result"), _, Some(id)) => {
                        if let Some(call) = calls.remove(id) {
                            if let Some(eval) = block["content"].as_str().and_then(|s| s.strip_prefix("(dispatched #")?.strip_suffix(')')) {
                                scripts.insert(eval.to_owned(), if call.texts.is_empty() { call.act } else { shown(&call.texts.join("; ")) });
                            }
                        }
                    }
                    _ => {}
                }
            }
            let who = rec.get("type").and_then(Value::as_str);
            let polls = || content_blocks(rec.get("message")).into_iter().flatten()
                .all(|b| b["type"].as_str() != Some("tool_use") || b["name"].as_str() == Some("Poll"));
            if who == Some("user") || (who == Some("assistant") && !polls()) {
                asked = asked_in(&rec, &names, &scripts, k.asked_min_stood_s);
            }
            if matches!(who, Some("assistant" | "user")) {
                last = Some(rec.clone());
                if who == Some("assistant") {
                    if let Some(text) = content_blocks(rec.get("message")).into_iter().flatten()
                        .filter(|b| b["type"].as_str() == Some("text"))
                        .filter_map(|b| b["text"].as_str())
                        .map(shown).find(|t| !t.is_empty())
                    {
                        last_text = Some(text);
                    }
                }
            }
            started.extend(background_starts(&rec));
            if let Some(ts) = rec.get("timestamp").and_then(Value::as_str) {
                if newest.as_deref().is_none_or(|n| ts > n) {
                    newest = Some(ts.to_owned());
                }
            }
        }
        if line.contains(NOTE) {
            done.extend(task_ids(line));
        }
    }
    let shells: Vec<String> = started.difference(&done).cloned().collect();
    let parked = !shells.is_empty();
    let unanswered = last.as_ref().and_then(|_| unanswered(&calls, k));
    let open: Vec<Vec<String>> = calls.into_values().map(|c| c.texts).collect();
    let Some(last) = last else {
        return Walk { running: true, newest, waiting: false, ended: false, interrupted: false, open, shells, unanswered, asked, last_act: last_text.or(last_desc) };
    };
    if interrupted(&last, &k.interrupt_marker) {
        return Walk { running: false, newest, waiting: false, ended: false, interrupted: true, open: Vec::new(), shells, unanswered: None, asked: None, last_act: last_text.or(last_desc) };
    }
    let msg = last.get("message");
    let stop = msg.and_then(|m| m.get("stop_reason")).and_then(Value::as_str);
    let has_tool = content_blocks(msg)
        .is_some_and(|b| b.iter().any(|x| x.get("type").and_then(Value::as_str) == Some("tool_use")));
    let ended = last.get("type").and_then(Value::as_str) == Some("assistant")
        && matches!(stop, Some("end_turn" | "stop_sequence"))
        && !thinking_only(msg)
        && !has_tool;
    if parked {
        return Walk { running: true, newest, waiting: ended, ended, interrupted: false, open, shells, unanswered, asked, last_act: last_text.or(last_desc) };
    }
    Walk { running: !ended, newest, waiting: false, ended, interrupted: false, open, shells, unanswered, asked, last_act: last_text.or(last_desc) }
}

/// The description a child was started with, cut to 60 characters (its transcript's own `.meta.json`); empty when none reads.
pub(super) fn label_of(path: &Path) -> String {
    let meta = path.with_extension("meta.json");
    let doc = fleetd_infra::fs::read_regular(&meta).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok());
    doc.as_ref().and_then(|d| d["description"].as_str()).unwrap_or_default().trim().chars().take(60).collect()
}

pub(super) fn helper_group(row: &Value) -> u8 {
    match row["state"].as_str() {
        Some("stands at a permission question") => 0,
        Some(s) if !s.starts_with("waits for") && !s.starts_with("stands at")
            && row["age_s"].as_f64().is_some_and(|age| age > 600.0) => 1,
        _ => 2,
    }
}

pub(super) fn content_blocks(msg: Option<&Value>) -> Option<&Vec<Value>> {
    msg.and_then(|m| m.get("content")).and_then(Value::as_array)
}

pub(super) fn interrupted(rec: &Value, mark: &str) -> bool {
    if mark.is_empty() || rec.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(msg) = rec.get("message").filter(|m| m.is_object()) else { return false };
    match msg.get("content") {
        Some(Value::String(s)) => s.starts_with(mark),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text").and_then(Value::as_str).unwrap_or_default().starts_with(mark)
        }),
        _ => false,
    }
}

pub(super) fn thinking_only(msg: Option<&Value>) -> bool {
    content_blocks(msg).is_some_and(|b| {
        !b.is_empty() && b.iter().all(|x| matches!(x.get("type").and_then(Value::as_str), Some("thinking" | "redacted_thinking")))
    })
}

/// Byte cap when reading a child subagent's `.meta.json` completion flag.
pub(super) const FINISHED_META_MAX_BYTES: u64 = 65_536;

/// The `.meta.json` a transcript's `finished` record lives in — `<stem>.meta.json` beside the plain
/// name of `path` ([`finished_record`], and the shared walk's watch list).
pub(super) fn finished_meta_path(path: &Path) -> PathBuf {
    let plain = fleetd_infra::transcript::plain_name(path);
    let p = plain.to_string_lossy();
    match p.strip_suffix(".jsonl") {
        Some(stem) => PathBuf::from(format!("{stem}.meta.json")),
        None => PathBuf::from(format!("{p}.meta.json")),
    }
}

pub(super) fn finished_record(path: &Path, st: Option<&fs::Metadata>) -> bool {
    let meta_path = finished_meta_path(path);
    let Ok(ms) = fs::symlink_metadata(&meta_path) else { return false };
    if !ms.file_type().is_file() {
        return false;
    }
    let own = match st {
        Some(s) => mtime(s),
        None => match fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file()) {
            Some(s) => mtime(&s),
            None => return false,
        },
    };
    if own > mtime(&ms) + META_SLACK_S {
        return false;
    }
    let Ok(buf) = fleetd_infra::filecache::read_bounded(&meta_path, FINISHED_META_MAX_BYTES) else {
        return false;
    };
    serde_json::from_slice::<Value>(&buf).ok().and_then(|d| d.get("finished").cloned()) == Some(Value::Bool(true))
}

pub(super) fn harness_started(sess: &Path, proc: &Path) -> Option<f64> {
    live_harnesses(sess, proc)?.into_iter().map(|(_, at)| at).reduce(f64::min)
}

pub(super) fn live_harnesses(sess: &Path, proc: &Path) -> Option<Vec<(i64, f64)>> {
    live_harnesses_with_ticks(sess, proc).map(|v| v.into_iter().map(|(pid, at, _)| (pid, at)).collect())
}

pub(super) fn registry_harnesses_with_ticks(sid: &str, proc: &Path, projects: &Path) -> Option<Vec<HarnessEntry>> {
    let reg = projects.parent()?.join("sessions");
    let mut out = Vec::new();
    for entry in fs::read_dir(reg).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".json").filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) else {
            continue;
        };
        let Some(doc) = fleetd_infra::fs::read_regular(&entry.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        if doc.get("sessionId").and_then(Value::as_str) != Some(sid) {
            continue;
        }
        let (Some(pid), Some(started)) = (doc.get("pid").and_then(Value::as_i64), doc.get("startedAt").and_then(Value::as_f64)) else {
            continue;
        };
        let ticks = match doc.get("procStart") {
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => continue,
        };
        if pid.to_string() != stem || doc.get("pid").is_some_and(Value::is_boolean) {
            continue;
        }
        if stat_field(proc, pid, 19).as_deref() == Some(ticks.as_str()) {
            out.push((pid, started / 1000.0, ticks));
        }
    }
    Some(out)
}

pub(super) fn live_harnesses_with_ticks(sess: &Path, proc: &Path) -> Option<Vec<HarnessEntry>> {
    let projects = sess.parent()?.parent()?;
    if projects.file_name()? != "projects" {
        return None;
    }
    let sid = sess.file_name()?.to_string_lossy().into_owned();
    let out = registry_harnesses_with_ticks(&sid, proc, projects)?;
    if out.is_empty() {
        return harnesses_from_resume_with_ticks(sess, proc, projects);
    }
    Some(out)
}

/// Live harnesses holding `sess` with no registry file in the home its path names: cmdline `--resume <session>` and
/// environ `CLAUDE_CONFIG_DIR` naming a config home whose `projects` folder is this transcript's. Two config homes
/// share one projects folder through a symlink, so the home a transcript path names need not be its harness's. None
/// when the process table does not list.
pub(super) fn current_effective_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(fleetd_infra::peer::effective_uid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

pub(super) fn resumed_sessions(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, word) in argv.iter().enumerate() {
        if let Some(rest) = word.strip_prefix("--resume=") {
            if !rest.is_empty() {
                out.push(rest.to_owned());
            }
        } else if word == "--resume" {
            if let Some(next) = argv.get(i + 1).filter(|s| !s.is_empty()) {
                out.push(next.clone());
            }
        }
    }
    out
}

pub(super) fn scan_resume_index_with_prev(
    proc: &Path,
    own_uid: Option<u32>,
    prev_envs: &HashMap<(i64, String), PathBuf>,
) -> Option<HashMap<String, Vec<ResumeProc>>> {
    let entries = fs::read_dir(proc).ok()?;
    let btime = btime_of(proc);
    let mut by_sid: HashMap<String, Vec<ResumeProc>> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<i64>() else { continue };
        if pid <= 0 {
            continue;
        }
        if let Some(uid) = own_uid {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.uid() != uid {
                continue;
            }
        }
        let Some(argv) = read_cmdline_for_resume(&entry.path().join("cmdline")) else { continue };
        let sids = resumed_sessions(&argv);
        if sids.is_empty() {
            continue;
        }
        let Some(btime) = btime else { continue };
        let Some(ticks_str) = stat_field(proc, pid, 19) else { continue };
        let Some(ticks) = ticks_str.parse::<f64>().ok() else { continue };
        let config_dir = match prev_envs.get(&(pid, ticks_str.clone())) {
            Some(cached) => cached.clone(),
            None => {
                let Ok(env) = fleetd_infra::fs::read_regular(&entry.path().join("environ")) else { continue };
                let Some(config) = env_value(&env, "CLAUDE_CONFIG_DIR") else { continue };
                PathBuf::from(config)
            }
        };
        let rp = ResumeProc {
            pid,
            started: btime + ticks / 100.0,
            ticks: ticks_str,
            config_dir,
        };
        for sid in sids {
            if by_sid.len() >= MEMO_MAX && !by_sid.contains_key(&sid) {
                continue;
            }
            by_sid.entry(sid).or_default().push(rp.clone());
        }
    }
    Some(by_sid)
}

pub(super) fn harnesses_from_resume_with_ticks(sess: &Path, proc: &Path, projects: &Path) -> Option<Vec<HarnessEntry>> {
    harnesses_from_resume_with_uid(sess, proc, projects, current_effective_uid())
}

pub(super) fn harnesses_from_resume_with_uid(
    sess: &Path,
    proc: &Path,
    projects: &Path,
    own_uid: Option<u32>,
) -> Option<Vec<HarnessEntry>> {
    let sid = sess.file_name()?.to_string_lossy().into_owned();
    let entries = fs::read_dir(proc).ok()?;
    // No boot time means no start we can prove. An empty answer, not an unknown one: the table did list.
    let btime = btime_of(proc);
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<i64>() else { continue };
        if pid <= 0 {
            continue;
        }
        if let Some(uid) = own_uid {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.uid() != uid {
                continue;
            }
        }
        let Some(argv) = read_cmdline(&entry.path().join("cmdline")) else { continue };
        if !resumes_session(&argv, &sid) {
            continue;
        }
        let Ok(env) = fleetd_infra::fs::read_regular(&entry.path().join("environ")) else { continue };
        let Some(config) = env_value(&env, "CLAUDE_CONFIG_DIR") else { continue };
        if !same_home(&Path::new(&config).join("projects"), projects) {
            continue;
        }
        let Some(btime) = btime else { continue };
        let Some(ticks_str) = stat_field(proc, pid, 19) else { continue };
        let Some(ticks) = ticks_str.parse::<f64>().ok() else { continue };
        out.push((pid, btime + ticks / 100.0, ticks_str));
    }
    Some(out)
}

pub(super) fn btime_of(proc: &Path) -> Option<f64> {
    let raw = fleetd_infra::fs::read_regular(&proc.join("stat")).ok()?;
    String::from_utf8_lossy(&raw).lines().find_map(|l| l.strip_prefix("btime ").and_then(|v| v.trim().parse().ok()))
}

pub(super) fn read_cmdline(path: &Path) -> Option<Vec<String>> {
    let raw = fleetd_infra::fs::read_regular(path).ok()?;
    Some(raw.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect())
}

/// Read `/proc/<pid>/cmdline` for `--resume` discovery: probes the first 4 KiB first and only reads
/// beyond 4 KiB when `argv[0]` names a Claude/Node harness or the probe already contains `--resume`,
/// avoiding 68 KiB reads of unrelated `ssh` remote-script cmdlines while still parsing long harness argv.
pub(super) fn read_cmdline_for_resume(path: &Path) -> Option<Vec<String>> {
    // fail-open-allow: procfs /proc/<pid>/cmdline read returns None when a process exits concurrently
    let mut f = fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = Vec::new();
    let probe_limit = (RESUME_CMDLINE_PROBE_BYTES + 1) as u64;
    (&mut f).take(probe_limit).read_to_end(&mut raw).ok()?;
    if raw.len() > RESUME_CMDLINE_PROBE_BYTES {
        let argv0 = raw.split(|b| *b == 0).next().unwrap_or(&[]);
        let argv0_lower = String::from_utf8_lossy(argv0).to_ascii_lowercase();
        let may_resume = argv0_lower.contains("claude")
            || argv0_lower.contains("node")
            || raw.windows(8).any(|w| w == b"--resume");
        if !may_resume {
            return None;
        }
        let rem = RESUME_CMDLINE_MAX_BYTES.saturating_sub(raw.len() as u64);
        if rem > 0 {
            f.take(rem).read_to_end(&mut raw).ok()?;
        }
    }
    Some(
        raw.split(|b| *b == 0)
            .filter(|w| !w.is_empty())
            .map(|w| String::from_utf8_lossy(w).into_owned())
            .collect(),
    )
}

pub(super) fn resumes_session(argv: &[String], sid: &str) -> bool {
    argv.iter().enumerate().any(|(i, word)| {
        word.strip_prefix("--resume=").is_some_and(|rest| rest == sid) || (word == "--resume" && argv.get(i + 1).is_some_and(|next| next == sid))
    })
}

pub(super) fn env_value(raw: &[u8], key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    raw.split(|b| *b == 0).find_map(|field| std::str::from_utf8(field).ok()?.strip_prefix(&prefix).map(str::to_owned))
}

pub(super) fn same_home(config: &Path, home: &Path) -> bool {
    if config == home {
        return true;
    }
    match (fs::canonicalize(config), fs::canonicalize(home)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub(super) fn descends(mut pid: i64, ancestors: &BTreeSet<i64>, proc: &Path) -> bool {
    for _ in 0..64 {
        if ancestors.contains(&pid) {
            return true;
        }
        match stat_field(proc, pid, 1).and_then(|p| p.parse::<i64>().ok()) {
            Some(parent) if parent > 1 => pid = parent,
            _ => return false,
        }
    }
    false
}

/// Field `n` (0-based) after the command name of `/proc/<pid>/stat`.
pub(super) fn stat_field(proc: &Path, pid: i64, n: usize) -> Option<String> {
    let raw = fleetd_infra::fs::read_regular(&proc.join(pid.to_string()).join("stat")).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    let after = raw.get(raw.rfind(')')? + 2..)?;
    after.split_whitespace().nth(n).map(str::to_owned)
}

/// The harness transcript directories and the corresponding parent stop-id prefixes.
pub(super) fn transcript_folders(sess: &Path) -> Result<Vec<(PathBuf, String)>, Unread> {
    let base = sess.join("subagents");
    let mut folders = vec![(base.clone(), String::new())];
    match fs::read_dir(base.join("workflows")) {
        Ok(entries) => {
            for entry in entries {
                let e = entry.map_err(|_| Unread("workflows".into()))?;
                if e.file_type().map_err(|_| Unread("workflows".into()))?.is_dir() {
                    folders.push((e.path(), format!("{}/", e.file_name().to_string_lossy())));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(Unread("workflows".into())),
    }
    Ok(folders)
}

pub(super) fn transcripts(sess: &Path, now: f64, deadline: Option<Instant>, k: &Knobs) -> Result<Vec<(String, PathBuf, fs::Metadata)>, Unread> {
    let folders = transcript_folders(sess)?;
    let budget = || deadline.is_some_and(|d| Instant::now() >= d);
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut out = Vec::new();
    for (folder, prefix) in folders {
        if budget() {
            return Err(Unread("budget".into()));
        }
        let files = match fleetd_infra::transcript::agent_files(&folder, deadline) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return Err(Unread("budget".into())),
            Err(_) => return Err(Unread(folder.display().to_string())),
        };
        for fleetd_infra::transcript::AgentFile { id, path, meta: st } in files.iter() {
            if !st.file_type().is_file() {
                continue;
            }
            if now - mtime(st) >= k.live_max_age_s {
                continue;
            }
            if !seen.insert((st.dev(), st.ino())) {
                continue;
            }
            out.push((format!("{prefix}{id}"), path.clone(), st.clone()));
        }
    }
    Ok(out)
}

/// Every agent transcript of the session whatever its age, newest first `(path, mtime, len)`; None when the folder will not list.
pub(super) fn every_transcript(sess: &Path) -> Option<Vec<(PathBuf, f64, u64)>> {
    let base = sess.join("subagents");
    let mut folders = vec![base.clone()];
    if let Ok(entries) = fs::read_dir(base.join("workflows")) {
        folders.extend(entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()));
    }
    let mut out = Vec::new();
    for folder in folders {
        let entries = match fs::read_dir(&folder) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && folder == base => return Some(Vec::new()),
            Err(_) => return None,
        };
        let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_prefix("agent-").and_then(fleetd_infra::transcript::stem) else { continue };
            let path = e.path();
            if !fleetd_infra::transcript::is_packed(&path) || !by_id.contains_key(id) {
                by_id.insert(id.to_owned(), path);
            }
        }
        for (_, path) in by_id {
            // The entry itself, never a link's target: a FIFO, a link (dangling or not) or a directory named like a
            // transcript is not one, and is skipped rather than read or allowed to end the enumeration.
            let m = fs::symlink_metadata(&path).ok()?;
            if !m.file_type().is_file() {
                continue;
            }
            out.push((path, mtime(&m), m.len()));
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    Some(out)
}
