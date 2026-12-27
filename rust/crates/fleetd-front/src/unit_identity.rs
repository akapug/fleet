//! Runs inside `fleetd` (wired into `tick::corpus`'s daily pass) with zero Python or repo-checkout dependency so every
//! release is self-contained. It LANDS NOTHING, STARTS NOTHING, SIGNALS NOTHING and ENROLS NOTHING.

use regex_lite::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

const IDENTITIES_FILE: &str = "unit-identities.json";
const KEY_FILE_VAR: &str = "FLEETD_KEY_FILE";
const CHAT_NAME_VAR: &str = "FLEET_CHAT_NAME";
const BATCH_RUNNER: &str = "hub-batch-run";
const SCRIPT_MAX_BYTES: u64 = 1 << 20;

/// One enabled user unit that posts to the front with no usable bound identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DailyRow {
    pub(crate) unit: String,
    pub(crate) posts_in: String,
    pub(crate) why: String,
    pub(crate) fingerprint: String,
    pub(crate) enrol: String,
}

#[derive(Debug, Default)]
struct UnitInfo {
    id: String,
    exec_start: Vec<String>,
    environment: String,
    triggers: String,
}

/// Run the read-only daily unit-identity census against the live user systemd manager.
pub(crate) fn daily(global: &Path) -> Result<Vec<DailyRow>, String> {
    daily_with(global, &systemctl, None)
}

/// Run the read-only daily unit-identity census with an explicit `systemctl` runner and optional unit dir.
pub(crate) fn daily_with(
    global: &Path,
    run: &dyn Fn(&[&str]) -> Result<String, String>,
    unit_dir: Option<&Path>,
) -> Result<Vec<DailyRow>, String> {
    let identities = read_identities(global)?;
    let identities_display = global.join(IDENTITIES_FILE).display().to_string();
    let home = home_dir();
    let enabled = enabled_units(run, unit_dir)?;
    let services = show(&enabled, run)?;
    let mut rows = Vec::new();
    for (unit, posts_in, own_key, env_name, script_declares) in posting_units(&services, &home) {
        let bound = bound_key(&identities, &posts_in, &env_name);
        if own_key {
            continue;
        }
        let why = if !env_name.is_empty() && bound.is_some() {
            continue;
        } else if !env_name.is_empty() {
            format!(
                "posts in {posts_in}, but it declares {CHAT_NAME_VAR}={env_name}: the front refuses a post as that name unless the unit is enrolled under it"
            )
        } else if script_declares {
            format!(
                "posts in {posts_in}, but a script it runs declares its own chat name: the post proves no key unless the unit is enrolled under the name it posts as"
            )
        } else if bound.is_some() {
            continue;
        } else {
            format!("posts in {posts_in}, which has no bound key in {identities_display}")
        };
        let fp = fingerprint(&unit, &posts_in, &why, &env_name);
        let enrol = enrol_command(&posts_in, &env_name);
        rows.push(DailyRow { unit, posts_in, why, fingerprint: fp, enrol });
    }
    Ok(rows)
}

/// What a call refused for want of a key leaves in its unit's journal: the client's own words ("no seat key", said before
/// it dials) and the front's refusal class.
const REFUSED_FOR_NO_KEY: &str = "no seat key|authentication_required";

/// The days of journal a unit's refused calls are counted over.
pub(crate) const REFUSED_DAYS: u32 = 7;

/// {unit: refused calls} over the last [`REFUSED_DAYS`] of the user journal, from one `journalctl`; a unit with none is
/// absent. The front names no unit for a call with no key, so the unit's own journal is the record: a script that throws
/// its client's stderr away leaves nothing here.
pub(crate) fn refused_calls(units: &[&str]) -> Result<BTreeMap<String, u64>, String> {
    let mut cmd = std::process::Command::new("journalctl");
    cmd.args(["--user", "-q", "-o", "json", "--output-fields=_SYSTEMD_USER_UNIT", "-g", REFUSED_FOR_NO_KEY]);
    cmd.arg(format!("--since={REFUSED_DAYS} days ago"));
    cmd.args(units.iter().map(|unit| format!("_SYSTEMD_USER_UNIT={unit}")));
    let ran = fleetd_infra::child::bounded(&mut cmd, None, Duration::from_secs(300))
        .map_err(|e| format!("journalctl --user: {e}"))?;
    if !ran.finished() {
        return Err("journalctl --user: timed out".to_owned());
    }
    // journalctl -g ends 1 with nothing said when no line matched.
    let none_matched = ran.code() == Some(1) && ran.out_text().is_empty() && ran.err_text().trim().is_empty();
    if !ran.ok() && !none_matched {
        return Err(format!("journalctl --user exited {}: {}", ran.code().unwrap_or(-1), ran.err_text().trim()));
    }
    let mut counts = BTreeMap::new();
    for line in ran.out_text().lines() {
        let row: Value = serde_json::from_str(line).map_err(|e| format!("journalctl --user: a line does not read: {e}"))?;
        if let Some(unit) = row.get("_SYSTEMD_USER_UNIT").and_then(Value::as_str) {
            *counts.entry(unit.to_owned()).or_insert(0) += 1;
        }
    }
    Ok(counts)
}

fn systemctl(words: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.arg("--user").args(words);
    let first = words.first().copied().unwrap_or("");
    let ran = fleetd_infra::child::bounded(&mut cmd, None, Duration::from_secs(30))
        .map_err(|e| format!("systemctl --user {first}: {e}"))?;
    if !ran.finished() {
        return Err(format!("systemctl --user {first}: timed out"));
    }
    if !ran.ok() {
        let err = ran.err_text();
        let trimmed = err.trim();
        let tail = trimmed
            .char_indices()
            .rev()
            .nth(199)
            .map_or(trimmed, |(idx, _)| &trimmed[idx..]);
        return Err(format!("systemctl --user {first} exited {}: {tail}", ran.code().unwrap_or(-1)));
    }
    Ok(ran.out_text())
}

fn show(units: &[String], run: &dyn Fn(&[&str]) -> Result<String, String>) -> Result<Vec<UnitInfo>, String> {
    if units.is_empty() {
        return Ok(Vec::new());
    }
    let mut argv = Vec::with_capacity(3 + units.len());
    argv.push("show");
    argv.push("-p");
    argv.push("Id,ExecStart,Environment,Triggers");
    for u in units {
        argv.push(u.as_str());
    }
    let out = run(&argv)?;
    let mut rows = Vec::new();
    let mut cur = UnitInfo::default();
    let mut has_any = false;
    for line in out.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if has_any {
                rows.push(std::mem::take(&mut cur));
                has_any = false;
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        has_any = true;
        match key {
            "ExecStart" => cur.exec_start.push(extract_exec_argv(value).to_owned()),
            "Id" => cur.id = value.to_owned(),
            "Environment" => cur.environment = value.to_owned(),
            "Triggers" => cur.triggers = value.to_owned(),
            _ => {}
        }
    }
    Ok(rows)
}

fn extract_exec_argv(value: &str) -> &str {
    if let Some(after) = value.split_once("argv[]=").map(|(_, rest)| rest) {
        if let Some((argv, _)) = after.split_once(" ; ignore_errors=") {
            return argv;
        }
    }
    value
}

fn home_dir() -> String {
    std::env::var("HOME").ok().filter(|s| !s.is_empty()).unwrap_or_default()
}

fn default_unit_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("FLEET_USER_UNIT_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(expand_tilde(trimmed, &home_dir()));
        }
    }
    PathBuf::from(home_dir()).join(".config/systemd/user")
}

fn enabled_template_instances(unit_dir: Option<&Path>) -> Vec<String> {
    let dir = unit_dir.map(Path::to_path_buf).unwrap_or_else(default_unit_dir);
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut found = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if !name_str.ends_with(".wants") || !entry.path().is_dir() {
            continue;
        }
        let Ok(children) = std::fs::read_dir(entry.path()) else { continue };
        for child in children.flatten() {
            let cname = child.file_name();
            let Some(s) = cname.to_str() else { continue };
            if s.contains('@') && (s.ends_with(".service") || s.ends_with(".timer")) {
                found.insert(s.to_owned());
            }
        }
    }
    found.into_iter().collect()
}

fn enabled_units(
    run: &dyn Fn(&[&str]) -> Result<String, String>,
    unit_dir: Option<&Path>,
) -> Result<Vec<String>, String> {
    let listed = run(&["list-unit-files", "--state=enabled", "--type=service,timer", "--no-legend"])?;
    let mut names: Vec<String> = listed
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| !name.contains("@."))
        .map(str::to_owned)
        .collect();
    names.extend(enabled_template_instances(unit_dir));
    let mut services: BTreeSet<String> = names.iter().filter(|n| n.ends_with(".service")).cloned().collect();
    let timers: Vec<String> = names.into_iter().filter(|n| n.ends_with(".timer")).collect();
    for row in show(&timers, run)? {
        for word in row.triggers.split_whitespace() {
            if word.ends_with(".service") {
                services.insert(word.to_owned());
            }
        }
    }
    Ok(services.into_iter().collect())
}

fn read_identities(global: &Path) -> Result<BTreeMap<String, (String, String)>, String> {
    let path = global.join(IDENTITIES_FILE);
    // fail-open-allow: absent unit-identities.json means no units are enrolled yet; every other read error propagates as Err.
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{} does not read: {e}", path.display())),
    };
    let doc: Value = serde_json::from_str(&raw).map_err(|e| format!("{} does not read: {e}", path.display()))?;
    let Some(units) = doc.get("units").and_then(Value::as_object) else {
        return Err(format!("{} holds no units map", path.display()));
    };
    let mut out = BTreeMap::new();
    for (unit, row) in units {
        if let Some(obj) = row.as_object() {
            let name = obj.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
            let key = obj.get("key").and_then(Value::as_str).unwrap_or_default().to_owned();
            out.insert(unit.clone(), (name, key));
        }
    }
    Ok(out)
}

fn shlex_split(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut single = false;
    let mut double = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if single {
            if c == '\'' {
                single = false;
            } else {
                cur.push(c);
            }
        } else if double {
            if c == '"' {
                double = false;
            } else if c == '\\' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                        cur.push(chars.next().unwrap_or(next));
                    } else {
                        cur.push('\\');
                    }
                } else {
                    cur.push('\\');
                }
            } else {
                cur.push(c);
            }
        } else if c.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
        } else if c == '\'' {
            single = true;
            in_token = true;
        } else if c == '"' {
            double = true;
            in_token = true;
        } else if c == '\\' {
            in_token = true;
            if let Some(next) = chars.next() {
                cur.push(next);
            }
        } else {
            in_token = true;
            cur.push(c);
        }
    }
    if single || double {
        return line.split_whitespace().map(str::to_owned).collect();
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn basename(tok: &str) -> &str {
    let trimmed = tok.trim_start_matches(['-', '@', ':', '+', '!']);
    Path::new(trimmed).file_name().and_then(|s| s.to_str()).unwrap_or(trimmed)
}

fn batch_unit(line: &str) -> (Option<String>, Vec<String>) {
    let toks = shlex_split(line);
    if toks.first().map(|t| basename(t)) != Some(BATCH_RUNNER) {
        return (None, toks);
    }
    let mut batch: Option<String> = None;
    let mut rest = Vec::new();
    let mut payload = &toks[1..];
    let mut i = 0;
    while i < payload.len() {
        let word = &payload[i];
        if word == "--" {
            payload = &payload[i + 1..];
            break;
        }
        if let Some(val) = word.strip_prefix("--unit=") {
            batch = Some(val.to_owned());
        } else if word == "--unit" || word == "-u" {
            batch = Some(payload.get(i + 1).cloned().unwrap_or_default());
            i += 1;
        } else if word.starts_with('-') && !word.starts_with("--") && word[1..].contains('u') {
            let after_u = word[1..].split_once('u').map(|(_, r)| r).unwrap_or("");
            if !after_u.is_empty() {
                batch = Some(after_u.to_owned());
            } else {
                batch = Some(payload.get(i + 1).cloned().unwrap_or_default());
            }
        } else {
            rest.push(word.clone());
        }
        i += 1;
    }
    let Some(name) = batch.filter(|s| !s.is_empty()) else {
        return (None, toks);
    };
    let unit = if name.ends_with(".service") { name } else { format!("{name}.service") };
    (Some(unit), payload.to_vec())
}

fn expand_tilde(path: &str, home: &str) -> String {
    if home.is_empty() {
        return path.to_owned();
    }
    if path == "~" {
        home.to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        path.to_owned()
    }
}

fn expand_token(token: &str, home: &str) -> String {
    let out = token
        .replace("%%", "\x00")
        .replace("%h", home)
        .replace("%H", home)
        .replace("%E", "")
        .replace('\x00', "%");
    expand_tilde(&out, home)
}

fn read_script(token: &str, home: &str) -> Option<String> {
    let path = expand_token(token, home);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > SCRIPT_MAX_BYTES {
        return None;
    }
    let raw = std::fs::read(&path).ok()?;
    if raw.starts_with(b"\x7fELF") || raw[..raw.len().min(4096)].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn is_word_or_hyphen(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

fn names_client(line: &str) -> bool {
    for needle in ["fleet", "fab"] {
        let mut start = 0;
        while let Some(pos) = line[start..].find(needle) {
            let abs = start + pos;
            let end = abs + needle.len();
            let before_ok = line[..abs].chars().next_back().is_none_or(|c| !is_word_or_hyphen(c));
            let after_ok = line[end..].chars().next().is_none_or(|c| !is_word_or_hyphen(c));
            if before_ok && after_ok {
                return true;
            }
            start = abs + 1;
        }
    }
    false
}

fn live_lines(text: &str) -> Vec<&str> {
    text.lines().filter(|line| !line.trim_start().starts_with('#')).collect()
}

fn posts_in_script(text: &str) -> bool {
    live_lines(text).into_iter().any(names_client)
}

fn declares_in_script(text: &str) -> bool {
    static RE_ASSIGN: OnceLock<Regex> = OnceLock::new();
    static RE_DICT: OnceLock<Regex> = OnceLock::new();
    static RE_OTHER: OnceLock<Regex> = OnceLock::new();
    let joined = live_lines(text).join("\n");
    let bytes = joined.as_bytes();
    let re_assign = RE_ASSIGN.get_or_init(|| Regex::new(r"\bFLEET_CHAT_NAME\s*=").unwrap());
    if re_assign.find_iter(&joined).any(|m| bytes.get(m.end()) != Some(&b'=')) {
        return true;
    }
    let re_dict = RE_DICT.get_or_init(|| Regex::new(r#"["']FLEET_CHAT_NAME["']\s*(?::|\]\s*=)"#).unwrap());
    if re_dict.find_iter(&joined).any(|m| !m.as_str().ends_with('=') || bytes.get(m.end()) != Some(&b'=')) {
        return true;
    }
    let re_other = RE_OTHER.get_or_init(|| {
        Regex::new(r#"(?m)\b(?:putenv|setdefault)\s*\(\s*["']FLEET_CHAT_NAME["']\s*,|\bseat_env\(|(?:^|[\s"'])--seat(?:$|[\s"'=])"#).unwrap()
    });
    re_other.is_match(&joined)
}

fn posts(tokens: &[String], home: &str) -> bool {
    for tok in tokens {
        if matches!(basename(tok), "fleet" | "fab") {
            return true;
        }
        if let Some(text) = read_script(tok, home) {
            if posts_in_script(&text) {
                return true;
            }
        }
    }
    false
}

fn declares(tokens: &[String], home: &str) -> bool {
    for tok in tokens {
        if matches!(basename(tok), "fleet" | "fab") {
            continue;
        }
        if let Some(text) = read_script(tok, home) {
            if declares_in_script(&text) {
                return true;
            }
        }
    }
    false
}

fn has_own_key(environment: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"(?:^|\s){KEY_FILE_VAR}(?:=|\s)")).unwrap())
        .is_match(environment)
}

fn env_chat_name(environment: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"(?:^|\s){CHAT_NAME_VAR}=(\S*)")).unwrap())
        .captures(environment)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default()
}

fn bound_key<'a>(
    identities: &'a BTreeMap<String, (String, String)>,
    unit: &str,
    declared: &str,
) -> Option<&'a str> {
    let (name, key) = identities.get(unit)?;
    if name.is_empty() || !Path::new(key).is_absolute() || !Path::new(key).is_file() {
        return None;
    }
    if !declared.is_empty() && !declared.eq_ignore_ascii_case(name) {
        return None;
    }
    Some(name.as_str())
}

fn posting_units(services: &[UnitInfo], home: &str) -> Vec<(String, String, bool, String, bool)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in services {
        if raw.id.is_empty() {
            continue;
        }
        let own_key = has_own_key(&raw.environment);
        let env_name = env_chat_name(&raw.environment);
        for line in &raw.exec_start {
            let (batch, payload) = batch_unit(line);
            let posts_in = batch.unwrap_or_else(|| raw.id.clone());
            let pair = (raw.id.clone(), posts_in.clone());
            if seen.contains(&pair) || !posts(&payload, home) {
                continue;
            }
            seen.insert(pair);
            out.push((raw.id.clone(), posts_in, own_key, env_name.clone(), declares(&payload, home)));
        }
    }
    out
}

fn fingerprint(unit: &str, posts_in: &str, why: &str, env_name: &str) -> String {
    let body = fleetd_infra::pyjson::dumps_value(
        &serde_json::json!({
            "unit": unit,
            "posts_in": posts_in,
            "env_name": env_name,
            "why": why,
        }),
        None,
        true,
    );
    fleetd_infra::crypto::sha256_hex(body.as_bytes())[..16].to_owned()
}

fn enrol_command(unit: &str, env_name: &str) -> String {
    let name = if env_name.is_empty() { unit } else { env_name };
    format!("fleet unit enrol {unit} --name {name} --apply")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: reached-people: fingerprint drift or broken hub-batch-run / script detectors either spam daily alerts
    /// or silently miss keyless posting services.
    #[test]
    fn fingerprint_and_detectors_match_census_rules() {
        let why = "posts in tier-dedupe.service, which has no bound key in /tmp/u.json";
        let fp = fingerprint("tier-dedupe.service", "tier-dedupe.service", why, "");
        let expected_json = r#"{"env_name": "", "posts_in": "tier-dedupe.service", "unit": "tier-dedupe.service", "why": "posts in tier-dedupe.service, which has no bound key in /tmp/u.json"}"#;
        assert_eq!(fp, &fleetd_infra::crypto::sha256_hex(expected_json.as_bytes())[..16]);

        let (b, payload) = batch_unit("/usr/local/bin/hub-batch-run --unit=nightly-job -- /bin/sh /tmp/run.sh");
        assert_eq!(b.as_deref(), Some("nightly-job.service"));
        assert_eq!(payload, vec!["/bin/sh", "/tmp/run.sh"]);

        assert!(posts_in_script("# fleet in comment\n/usr/bin/fleet chat post\n"));
        assert!(!posts_in_script("# fleet in comment\necho 'fleet-name-with-hyphen'\n"));
        assert!(!posts_in_script("echo fabric\n"));
        assert!(posts_in_script("fab task list\n"));

        assert!(declares_in_script("FLEET_CHAT_NAME=bot\n"));
        assert!(!declares_in_script("if [ \"$FLEET_CHAT_NAME\" == \"bot\" ]; then :; fi\n"));
        assert!(!declares_in_script("# FLEET_CHAT_NAME=bot\n"));
        assert!(declares_in_script("fleet chat post --seat helper\n"));
        assert!(declares_in_script("env = seat_env('helper')\n"));
    }

    /// danger: reached-people: enrolling the outer wrapper unit instead of `posts_in` leaves `hub-batch-run --unit=X`
    /// posts keyless forever because `bound_key` checks `posts_in`.
    #[test]
    fn batch_unit_enrol_command_targets_posts_in_matching_bound_key() {
        let tmp = std::env::temp_dir().join(format!(
            "unit-identity-batch-enrol-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let global = tmp.join("global");
        let unit_dir = tmp.join("units");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&unit_dir).unwrap();
        let script = tmp.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\nfleet chat post --room alerts -- hi\n").unwrap();
        let run = |words: &[&str]| -> Result<String, String> {
            match words.first().copied() {
                Some("list-unit-files") => Ok("wrapper.service enabled\n".to_owned()),
                Some("show") => Ok(format!(
                    "Id=wrapper.service\n\
                     ExecStart={{ path=/usr/local/bin/hub-batch-run ; argv[]=/usr/local/bin/hub-batch-run --unit=nightly-job -- /bin/sh {} ; ignore_errors=no }}\n\
                     Environment=\nTriggers=\n\n",
                    script.display()
                )),
                other => Err(format!("unexpected systemctl call: {other:?}")),
            }
        };

        let rows = daily_with(&global, &run, Some(&unit_dir)).unwrap();
        assert_eq!(rows.len(), 1, "expected one keyless batch row: {rows:?}");
        assert_eq!(rows[0].unit, "wrapper.service");
        assert_eq!(rows[0].posts_in, "nightly-job.service");
        assert_eq!(
            rows[0].enrol,
            "fleet unit enrol nightly-job.service --name nightly-job.service --apply"
        );

        let key = tmp.join("nightly-job.key");
        std::fs::write(&key, "k").unwrap();
        std::fs::write(
            global.join(IDENTITIES_FILE),
            serde_json::json!({"units": {"nightly-job.service": {"name": "nightly-job.service", "key": key.display().to_string()}}}).to_string(),
        )
        .unwrap();
        let cleared = daily_with(&global, &run, Some(&unit_dir)).unwrap();
        assert!(cleared.is_empty(), "enrolling posts_in must clear the batch row: {cleared:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
