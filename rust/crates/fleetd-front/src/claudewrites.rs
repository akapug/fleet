//! Each row names one of fleet's writers (`WRITERS`, and `OUTSIDE` for what lies outside a Claude home); the
//! outside-writers check (checks/outsidewriters.go) holds each writer in the source to saying whose file it writes.
//!
//! What it ports natively:
//! - help (`-h`, `--help`, including alongside `--json` or `--page`) as `USAGE`;
//! - `argv.guard_tail`'s refusals of unknown flags (with near-miss suggestion) and unexpected positionals;
//! - `--page` prints `docs/what-fleet-changes-in-claude-code.md`, embedded in the binary at build time.
//!   It takes precedence over `--json`, as in `claudewrites.serve`;
//! - bare `fleet claude-changes` and `fleet claude-changes --json`: all writer rows, settings-driven home globbing
//!   and value comparisons (reading every setting from `SettingsReadMount`, never hardcoded).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::duty::CliAnswer as Answer;
use fleetd_infra::pyjson::{self, PyJson as Py};
use fleetd_seats::guide::CLAUDE_GUIDE;
use serde_json::Value as SettingValue;

/// claudewrites.py `USAGE`.
const USAGE: &str = concat!(
    "usage: fleet claude-changes [--json|--page]\n",
    "Every change fleet makes in a Claude Code home on this machine: the file and key, the value held now, whether ",
    "fleet renders it, why, and the fleet setting that turns it off. Read-only; changes no default. `--page` prints ",
    "the copy of docs/what-fleet-changes-in-claude-code.md embedded in the binary at build time. It does not ",
    "regenerate the page from current settings. The last part names what fleet writes outside Claude Code's folders and its ",
    "own, and how to remove it.",
);

/// claudewrites.py `PAGE` (docs/what-fleet-changes-in-claude-code.md), shipped in this binary.
const PAGE: &str = include_str!("../../../../docs/what-fleet-changes-in-claude-code.md");

const SUBAGENT_CACHE_TTLS: &[&str] = &["1h", "5m"];
const STATUS_MARK: &str = fleetd_seats::seathooks::STATUSLINE_MARK;
const HOOK_SWITCH_MARK: &str = ": fleet move_seat front-seats;";
const MCP_PREFIX: &str = "mcp__";
const GUIDE_BEGIN_PREFIX: &str = "<!-- fleet seat guide: begin. fleet repl";
const ROLE_MARKER: &str = "# fleet-managed native agent recipe";
const LISTING_WINDOW_TOKENS: i64 = 200_000;
const LISTING_CHARS_PER_TOKEN: i64 = 4;


fn s_py(text: &str) -> Py {
    Py::Str(text.to_owned())
}

fn dict_py(items: Vec<(&str, Py)>) -> Py {
    Py::Object(items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

struct Ctx<'a> {
    settings: &'a fleetd_store::settings::products::Product,
    fleet_home: PathBuf,
    fleet_global: &'a Path,
    state_root: &'a Path,
    release_root: &'a Path,
    user_home: String,
}

impl<'a> Ctx<'a> {
    /// The fleet setting `key` as duty 11's fold reads it (the flat value the catalog takes, else the shipped default).
    fn setting(&self, key: &str) -> Option<SettingValue> {
        self.settings.lookup(key, None).map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
    }

    fn setting_bool(&self, key: &str) -> Option<bool> {
        Some(match self.setting(key)? {
            SettingValue::Bool(b) => b,
            SettingValue::Number(n) => n.as_f64() != Some(0.0),
            SettingValue::String(s) => !s.is_empty(),
            SettingValue::Null => false,
            SettingValue::Array(a) => !a.is_empty(),
            SettingValue::Object(o) => !o.is_empty(),
        })
    }

    fn setting_i64(&self, key: &str) -> Option<i64> {
        match self.setting(key)? {
            SettingValue::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
            SettingValue::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    fn setting_str(&self, key: &str) -> Option<String> {
        match self.setting(key)? {
            SettingValue::String(s) => Some(s),
            SettingValue::Number(n) => Some(n.as_i64().map_or_else(|| pyjson::float_repr(n.as_f64().unwrap_or(0.0)), |i| i.to_string())),
            SettingValue::Bool(b) => Some(if b { "True".into() } else { "False".into() }),
            SettingValue::Null => Some(String::new()),
            _ => None,
        }
    }

    fn setting_str_list(&self, key: &str) -> Option<Vec<String>> {
        match self.setting(key)? {
            SettingValue::Array(items) => Some(items.into_iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()),
            _ => None,
        }
    }
}

fn expand_tilde(path: &str, user_home: &str) -> String {
    fleetd_infra::fs::configwrite::tilde_path(path, Some(Path::new(user_home)), fleetd_infra::fs::configwrite::TILDE_TRIM_BARE).to_string_lossy().into_owned()
}

fn realpath_str(p: &Path) -> String {
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Simple filesystem glob supporting `*` and `?` in path segments (matches Python `glob.glob` for home patterns).
fn glob_paths(pattern: &str) -> Vec<String> {
    if !pattern.contains('*') && !pattern.contains('?') {
        return if Path::new(pattern).exists() {
            vec![pattern.to_string()]
        } else {
            Vec::new()
        };
    }
    let abs = pattern.starts_with('/');
    let parts: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let mut current: Vec<PathBuf> = vec![if abs { PathBuf::from("/") } else { PathBuf::from(".") }];
    for seg in parts {
        let mut next = Vec::new();
        let is_glob = seg.contains('*') || seg.contains('?');
        for base in current {
            if !is_glob {
                let cand = base.join(seg);
                if cand.exists() {
                    next.push(cand);
                }
            } else if let Ok(rd) = fs::read_dir(&base) {
                let mut names: Vec<String> = rd
                    .filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                names.sort();
                for name in names {
                    if name.starts_with('.') && !seg.starts_with('.') {
                        continue;
                    }
                    if fleetd_infra::glob::fnmatch_case(&name, seg) {
                        next.push(base.join(name));
                    }
                }
            }
        }
        current = next;
    }
    let mut out: Vec<String> = current.into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
    out.sort();
    out
}

fn homes_for(ctx: &Ctx<'_>, patterns_key: &str) -> Vec<(String, String)> {
    let Some(patterns) = ctx.setting_str_list(patterns_key) else {
        return Vec::new();
    };
    let fleet_home_str = ctx.fleet_home.to_string_lossy().into_owned();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for pattern in patterns {
        let spelled = pattern.replace("{fleet_home}", &fleet_home_str);
        let spelled = expand_tilde(&spelled, &ctx.user_home);
        for path in glob_paths(&spelled) {
            let p = Path::new(&path);
            let real = realpath_str(p);
            if seen.contains(&real) || !Path::new(&real).is_dir() {
                continue;
            }
            seen.insert(real.clone());
            let label = if let Some(rest) = path.strip_prefix(&ctx.user_home) {
                format!("~{rest}")
            } else {
                path
            };
            out.push((label, real));
        }
    }
    out
}

/// Claude Code config-home JSON filename (not fleet settings).
const CLAUDE_SETTINGS_FILE: &str = "settings.json";
/// Fab host settings JSON filename (not fleet settings).
const FAB_SETTINGS_FILE: &str = "settings.json";

fn settings_doc(cdir: &str) -> Option<Py> {
    let text = fs::read_to_string(Path::new(cdir).join(CLAUDE_SETTINGS_FILE)).ok()?;
    let doc = pyjson::loads(if text.is_empty() { "{}" } else { &text })?;
    matches!(doc, Py::Object(_)).then_some(doc)
}

fn scalar_text(v: &Py) -> String {
    match v {
        Py::Bool(true) => "true".to_string(),
        Py::Bool(false) => "false".to_string(),
        Py::Int(d) => d.clone(),
        Py::Float(f) => pyjson::dumps_spaced(&Py::Float(*f)),
        Py::Str(_) => "a string".to_string(),
        Py::Object(_) => "an object".to_string(),
        Py::Array(_) => "a list".to_string(),
        Py::Null => "NoneType".to_string(),
    }
}

fn number_text(v: &Py) -> String {
    if let Some(s) = v.as_str() {
        if !s.is_empty() && s.is_ascii() && s.bytes().all(|b| b.is_ascii_digit()) {
            return s.to_owned();
        }
        return "a string".to_string();
    }
    scalar_text(v)
}

fn read_compaction(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let held = !matches!(doc.get("autoCompactEnabled"), Some(Py::Bool(false)));
    let want = ctx
        .setting_bool("seatconfig.auto_compact_enabled")
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool("seatconfig.auto_compact_enabled"));
    (
        if held { "on" } else { "off" }.into(),
        if held == want { "observed match" } else { "observed different" }.into(),
    )
}

fn read_auto_continue(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let Some(held) = doc.get("autoContinueAtUsageLimit") else {
        return ("absent".into(), "observed different".into());
    };
    if matches!(held, Py::Null) {
        return ("absent".into(), "observed different".into());
    }
    (
        scalar_text(held),
        if matches!(held, Py::Bool(false)) { "observed match" } else { "observed different" }.into(),
    )
}

fn read_window(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let held = match doc.get("env") {
        Some(env @ Py::Object(_)) => env.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        _ => None,
    };
    let want = ctx.setting_i64("seatconfig.auto_compact_window").map(|n| n.to_string());
    match held {
        None | Some(Py::Null) => ("absent".into(), "observed different".into()),
        Some(v) => {
            let matched = want.as_deref().is_some_and(|w| v.as_str() == Some(w));
            (number_text(v), if matched { "observed match" } else { "observed different" }.into())
        }
    }
}

fn read_subagent_cache_ttl(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let held = doc.get("subagentPromptCacheTtl").filter(|v| !matches!(v, Py::Null));
    let want = Some(fleetd_seats::harnesskeys::SUBAGENT_CACHE_TTL_DEFAULT);
    let shown = match held {
        None => "absent".to_string(),
        Some(v) => match v.as_str() {
            Some(s) if SUBAGENT_CACHE_TTLS.contains(&s) => s.to_owned(),
            _ => "other".to_string(),
        },
    };
    let matched = held.and_then(Py::as_str) == want;
    (shown, if matched { "observed match" } else { "observed different" }.into())
}

fn read_account_question(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let held = match doc.get("env") {
        Some(env @ Py::Object(_)) => env.get(fleetd_seats::harnesskeys::ACCOUNT_DIALOG_OFF).filter(|v| !matches!(v, Py::Null)),
        _ => None,
    };
    let shown = held.map_or_else(|| "absent".to_string(), |v| if v.as_str() == Some("1") { "on".into() } else { scalar_text(v) });
    let matched = match fleetd_seats::duty::account_question_off(ctx.fleet_global, ctx.state_root, Path::new(cdir)) {
        Err(_) => return (shown, "UNKNOWN".into()),
        Ok(None) => return (shown, "nothing to check".into()),
        Ok(Some(off)) => if off { held.and_then(Py::as_str) == Some("1") } else { held.is_none() },
    };
    (shown, if matched { "observed match" } else { "observed different" }.into())
}

fn read_code_mode(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let held = match doc.get("env") {
        Some(env @ Py::Object(_)) => env.get("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE").filter(|v| !matches!(v, Py::Null)),
        _ => None,
    };
    let shown = match held {
        None => "absent".to_string(),
        Some(v) if v.as_str() == Some("1") => "on".to_string(),
        Some(Py::Str(s)) => fleetd_infra::text::repr(s),
        Some(v) => scalar_text(v),
    };
    let seats: Vec<String> = ctx
        .setting_str_list("seatconfig.code_mode_seats")
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect();
    let mut listed = false;
    if !seats.is_empty() {
        let proxy_root = format!("{}/", realpath_str(&ctx.fleet_global.join("seats")).trim_end_matches('/'));
        let target_real = realpath_str(Path::new(cdir));
        let seats_dir = ctx.state_root.join("seats");
        for seat in seats {
            let p = seats_dir.join(format!("{seat}.json"));
            let Ok(text) = fs::read_to_string(&p) else { continue };
            let Some(rec) = pyjson::loads(&text) else { continue };
            let Some(ch) = rec.get("config_home").and_then(Py::as_str).filter(|s| !s.is_empty()) else { continue };
            let real = realpath_str(Path::new(&ch));
            if format!("{real}/").starts_with(&proxy_root) {
                continue;
            }
            if real == target_real {
                listed = true;
                break;
            }
        }
    }
    let matched = if listed {
        held.and_then(Py::as_str) == Some("1")
    } else {
        held.is_none()
    };
    (shown, if matched { "fleet's" } else { "not fleet's" }.into())
}

fn read_listing(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let rest_val = ctx.setting_str("skills.rest_listing").unwrap_or_default();
    let mut hidden = 0usize;
    if let Some(Py::Object(over)) = doc.get("skillOverrides") {
        for (_, v) in over {
            if v.as_str() == Some(rest_val.as_str()) {
                hidden += 1;
            }
        }
    }
    (
        format!("{hidden} skill(s) at {rest_val}"),
        if hidden > 0 { "observed match" } else { "observed different" }.into(),
    )
}

fn resolve_skills_hub(ctx: &Ctx<'_>) -> Option<PathBuf> {
    for var in ["FLEET_SKILLS_HUB", "SKILLS_HUB"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                return Some(PathBuf::from(expand_tilde(&v, &ctx.user_home)));
            }
        }
    }
    let fab_dir = std::env::var("FAB_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&ctx.user_home).join(".fab"));
    let authored = fab_dir.join("_global").join(FAB_SETTINGS_FILE);
    let text = fs::read_to_string(&authored).ok()?;
    let doc = pyjson::loads(&text)?;
    let canonical = doc.get("host")?.get("skills_canonical")?.as_str()?;
    if canonical.is_empty() {
        return None;
    }
    Some(PathBuf::from(expand_tilde(canonical, &ctx.user_home)))
}

fn skill_description(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let rest = text.strip_prefix("---")?.trim_start_matches([' ', '\t']);
    let body = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    for line in body.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.starts_with("---") && trimmed[3..].bytes().all(|b| b == b' ' || b == b'\t') {
            break;
        }
        if let Some(val) = trimmed.strip_prefix("description:") {
            let v = val.trim();
            if v.is_empty() || v.starts_with('>') || v.starts_with('|') {
                return None;
            }
            let unq = if v.len() > 1
                && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
            {
                &v[1..v.len() - 1]
            } else {
                v
            };
            return Some(unq.to_string());
        }
    }
    None
}

fn budget_floor(doc: &Py, ctx: &Ctx<'_>) -> Option<f64> {
    let hub = resolve_skills_hub(ctx)?;
    if !hub.is_dir() {
        return None;
    }
    let front: HashSet<String> = ctx.setting_str_list("skills.front")?.into_iter().collect();
    let rest = ctx.setting_str("skills.rest_listing")?;
    let bundled = fleetd_seats::harnesskeys::SKILL_LISTING_BUNDLED_CHARS;
    let headroom = fleetd_seats::harnesskeys::SKILL_LISTING_HEADROOM;
    if let Some(cur) = doc.get("skillOverrides") {
        if !matches!(cur, Py::Null | Py::Object(_)) {
            return None;
        }
    }
    let rd = fs::read_dir(&hub).ok()?;
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && hub.join(n).join("SKILL.md").is_file())
        .collect();
    names.sort();
    let mut total: i64 = 0;
    for name in names {
        let state = if front.contains(&name) { "on" } else { rest.as_str() };
        if state == "off" || state == "user-invocable-only" {
            continue;
        }
        total += name.chars().count() as i64;
        if state == "on" {
            if let Some(desc) = skill_description(&hub.join(&name).join("SKILL.md")) {
                total += desc.chars().count() as i64 + 2;
            }
        }
    }
    let need = (total + bundled) as f64;
    let window_tokens = doc
        .get("env")
        .and_then(|e| e.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"))
        .and_then(|v| match v {
            Py::Int(d) => d.parse::<i64>().ok(),
            Py::Str(_) => v.as_str().and_then(|s| s.trim().parse::<i64>().ok()),
            _ => None,
        })
        .filter(|&w| w > 0)
        .unwrap_or(LISTING_WINDOW_TOKENS);
    let target = need * headroom;
    let step = 1e-6_f64;
    let raw = ((target / (window_tokens * LISTING_CHARS_PER_TOKEN) as f64) / step).ceil() * step;
    Some((raw * 1e6).round() / 1e6)
}

fn read_budget(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let Some(held) = doc.get("skillListingBudgetFraction").filter(|v| !matches!(v, Py::Null)) else {
        return ("absent".into(), "observed different".into());
    };
    let shown = scalar_text(held);
    let num = match held {
        Py::Int(d) => d.parse::<f64>().ok(),
        Py::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    };
    let Some(val) = num else {
        return (shown, "would be replaced".into());
    };
    let Some(floor) = budget_floor(&doc, ctx) else {
        return (shown, "comparison unknown".into());
    };
    (shown, if val >= floor { "observed match" } else { "would be replaced" }.into())
}

fn read_retention(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let want = ctx
        .setting_i64("corpus.claude_cleanup_days")
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_i64("corpus.claude_cleanup_days")) as f64;
    let Some(held) = doc.get("cleanupPeriodDays").filter(|v| !matches!(v, Py::Null)) else {
        return ("absent".into(), "observed different".into());
    };
    let days = match held {
        Py::Int(d) => d.parse::<f64>().ok().map(|f| (d.clone(), f)),
        Py::Float(f) if f.is_finite() => Some((pyjson::dumps_spaced(&Py::Float(*f)), *f)),
        _ => None,
    };
    match days {
        None => (scalar_text(held), "observed different".into()),
        Some((text, v)) => (text, if v >= want { "observed match" } else { "observed different" }.into()),
    }
}

fn known_fleet_events(release_root: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(text) = fs::read_to_string(release_root.join("routes.json")) else { return out };
    let Some(doc) = pyjson::loads(&text) else { return out };
    if let Some(Py::Object(hooks)) = doc.get("hooks") {
        for (k, _) in hooks {
            if let Ok(name) = Ok::<String, ()>(k.clone()) {
                out.insert(name);
            }
        }
    }
    out
}

fn is_fleet_hook(hook: &Py) -> bool {
    let Some(cmd) = hook.get("command").and_then(Py::as_str) else { return false };
    if cmd.starts_with(HOOK_SWITCH_MARK) {
        return true;
    }
    use fleetd_infra::regex::Regex;
    if Regex::new(r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+ )*(?:'[^']*/bin/fleet-seat-hook'|[^\s']*/bin/fleet-seat-hook)(?:\s|$)").is_ok_and(|rx| rx.is_match(cmd)) {
        return true;
    }
    if Regex::new(r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+ )*(?:exec )?(?:\S+/bin/fleetc-hook )?\S+/bin/(?:fleet-hook|fleetc) ").is_ok_and(|rx| rx.is_match(cmd)) {
        return true;
    }
    if let Some(idx) = cmd.find("/bin/fleet-hook") {
        let after = &cmd[idx + "/bin/fleet-hook".len()..];
        let next_word = after.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-');
        if !next_word {
            return true;
        }
    }
    false
}

fn read_hooks(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let known = known_fleet_events(ctx.release_root);
    let mut fleet_events = Vec::new();
    if let Some(Py::Object(hooks)) = doc.get("hooks") {
        for (k, rows) in hooks {
            let Ok(event) = Ok::<String, ()>(k.clone()) else { continue };
            let Py::Array(groups) = rows else { continue };
            let has_fleet = groups.iter().any(|g| {
                matches!(g.get("hooks"), Some(Py::Array(hs)) if hs.iter().any(is_fleet_hook))
            });
            if has_fleet {
                fleet_events.push(event);
            }
        }
    }
    fleet_events.sort();
    let named: Vec<&str> = fleet_events.iter().filter(|e| known.contains(e.as_str())).map(String::as_str).collect();
    let other = fleet_events.len() - named.len();
    let named_str = if named.is_empty() { "none".to_string() } else { named.join(", ") };
    let mut text = format!("{} event(s) run fleet's hook: {named_str}", fleet_events.len());
    if other > 0 {
        text.push_str(&format!(" (+{other} other event name(s))"));
    }
    (text, if !fleet_events.is_empty() { "observed match" } else { "observed different" }.into())
}

fn read_statusline(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let cmd = doc.get("statusLine").and_then(|sl| sl.get("command")).and_then(Py::as_str);
    match cmd {
        None => ("absent".into(), "observed different".into()),
        Some(c) if c.starts_with(STATUS_MARK) => ("fleet's footer".into(), "observed match".into()),
        Some(_) => ("the owner's own footer".into(), "observed different".into()),
    }
}

fn read_idle(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let Some(held) = doc.get("idleCompaction").filter(|v| !matches!(v, Py::Null)) else {
        return ("absent".into(), "observed different".into());
    };
    (
        scalar_text(held),
        if matches!(held, Py::Bool(false)) { "observed match" } else { "observed different" }.into(),
    )
}

fn read_retired_settings(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let present = matches!(doc.get("promptSuggestionEnabled"), Some(Py::Bool(false)));
    if present {
        ("promptSuggestionEnabled present".into(), "observed different".into())
    } else {
        ("absent".into(), "observed match".into())
    }
}

fn read_denies(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let deny = match doc.get("permissions").and_then(|p| p.get("deny")) {
        Some(Py::Array(xs)) => xs,
        _ => return ("0 deny rule(s), 0 of them MCP".into(), "observed different".into()),
    };
    let mcp = deny
        .iter()
        .filter(|r| r.as_str().is_some_and(|s| s.starts_with(MCP_PREFIX)))
        .count();
    (
        format!("{} deny rule(s), {mcp} of them MCP", deny.len()),
        if mcp > 0 { "observed match" } else { "observed different" }.into(),
    )
}

fn read_skills_link(cdir: &str, ctx: &Ctx<'_>) -> (String, String) {
    let path = Path::new(cdir).join("skills");
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return ("absent".into(), "observed different".into());
    };
    if !meta.file_type().is_symlink() {
        return ("a real directory".into(), "observed different".into());
    }
    let target = fs::read_link(&path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(hub) = resolve_skills_hub(ctx) else {
        return (target, "observed different".into());
    };
    let hub_real = realpath_str(&hub);
    let path_real = realpath_str(&path);
    (target, if path_real == hub_real { "observed match" } else { "observed different" }.into())
}

fn read_guide(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let holds = |rel: &str| fs::read_to_string(Path::new(cdir).join(rel)).is_ok_and(|text| text.contains(GUIDE_BEGIN_PREFIX));
    if holds(CLAUDE_GUIDE) {
        ("fleet's own file".into(), "observed match".into())
    } else if holds("CLAUDE.md") {
        ("a block in CLAUDE.md".into(), "observed match".into())
    } else {
        ("no fleet guide".into(), "observed different".into())
    }
}

fn read_agents(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let where_dir = Path::new(cdir).join("agents");
    let Ok(rd) = fs::read_dir(&where_dir) else {
        return ("absent".into(), "observed different".into());
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".md"))
        .collect();
    names.sort();
    let mut fleet = 0usize;
    for name in &names {
        if let Ok(text) = fs::read_to_string(where_dir.join(name)) {
            let head: String = text.chars().take(4096).collect();
            if head.contains(ROLE_MARKER) {
                fleet += 1;
            }
        }
    }
    (
        format!("{} recipe(s), {fleet} fleet's", names.len()),
        if fleet > 0 { "observed match" } else { "observed different" }.into(),
    )
}

fn read_compaction_words(cdir: &str, _ctx: &Ctx<'_>) -> (String, String) {
    let Some(doc) = settings_doc(cdir) else { return ("UNKNOWN".into(), "UNKNOWN".into()) };
    let present = matches!(doc.get("env"), Some(env @ Py::Object(_)) if env.get("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").is_some());
    if present {
        ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE present".into(), "observed different".into())
    } else {
        ("absent".into(), "observed match".into())
    }
}

fn read_flags(ctx: &Ctx<'_>) -> (String, String) {
    let forced = ctx.setting_str_list("precompute.force_flags").unwrap_or_default();
    let Some(orca_spelled) = ctx.setting_str("seats.orca_user_data") else {
        return ("UNKNOWN".into(), "UNKNOWN".into());
    };
    let orca_root = expand_tilde(&orca_spelled, &ctx.user_home);
    let mine = realpath_str(&PathBuf::from(&ctx.user_home).join(".claude"));
    let pattern = format!("{}/claude-profiles/*/home", orca_root.trim_end_matches('/'));
    let mut covered = BTreeSet::new();
    for path in glob_paths(&pattern) {
        let real = realpath_str(Path::new(&path));
        if real != mine && Path::new(&real).join(".claude.json").is_file() {
            covered.insert(real);
        }
    }
    let mut on = 0usize;
    for real in &covered {
        let Ok(text) = fs::read_to_string(Path::new(real).join(".claude.json")) else { continue };
        let Some(doc) = pyjson::loads(if text.is_empty() { "{}" } else { &text }) else { continue };
        if let Some(features @ Py::Object(_)) = doc.get("cachedGrowthBookFeatures") {
            if forced.iter().all(|f| matches!(features.get(f), Some(Py::Bool(true)))) {
                on += 1;
            }
        }
    }
    let flags_label = if forced.is_empty() { "no flag".to_string() } else { forced.join(", ") };
    (
        format!("{on} of {} covered home(s) hold {flags_label} on", covered.len()),
        if on > 0 { "observed match" } else { "observed different" }.into(),
    )
}

fn read_alias(ctx: &Ctx<'_>) -> (String, String) {
    // The shipped `accounts.fleet_home_path` says `{fleet}` (shipped_fleet.json), not `{fleet_home}`: expand it the way
    // every other reader of the setting does (`fleetd_seats::rehome::fleet_home`), or the link reads absent.
    let Some(p) = fleetd_seats::rehome::fleet_home(ctx.setting("accounts.fleet_home_path").as_ref(), ctx.fleet_global) else {
        return ("absent".into(), "observed different".into());
    };
    if fs::symlink_metadata(&p).is_err() {
        return ("absent".into(), "observed different".into());
    }
    (realpath_str(&p), "observed match".into())
}

fn read_trust(_ctx: &Ctx<'_>) -> (String, String) {
    ("unchanged when you move a project folder".into(), "observed match".into())
}

fn read_permission(ctx: &Ctx<'_>) -> (String, String) {
    match ctx.setting_str("seat.launch_permission_mode") {
        Some(v) if !v.is_empty() => (v, "observed match".into()),
        _ => ("UNKNOWN".into(), "UNKNOWN".into()),
    }
}

fn read_shim(ctx: &Ctx<'_>) -> (String, String) {
    let installed = PathBuf::from(&ctx.user_home).join(".local/bin/claude");
    let source = ctx.release_root.join("fleetd/seats/claude_shim.sh");
    let Ok(got) = fs::read(&installed) else {
        return ("not installed".into(), "observed different".into());
    };
    let inst_str = installed.to_string_lossy().into_owned();
    let Ok(want) = fs::read(&source) else {
        return (inst_str, "UNKNOWN".into());
    };
    (inst_str, if got == want { "observed match" } else { "observed different" }.into())
}

/// apiKeyHelper stands only in a project's own account folder (`<global>/accounts/claude/NAME`, `fleetd_seats::ownaccount`),
/// written by `fleet projects account NAME --sign-in --apply` / a start on that project. Report how many of those folders
/// hold the key command now; fleet writes nothing here, so this only reads what stands.
fn read_api_key_helper(ctx: &Ctx<'_>) -> (String, String) {
    let pattern = format!("{}/accounts/claude/*/settings.json", ctx.fleet_global.to_string_lossy().trim_end_matches('/'));
    let mut held = 0usize;
    let mut seen = 0usize;
    for path in glob_paths(&pattern) {
        seen += 1;
        let dir = Path::new(&path).parent().map_or_else(String::new, |p| p.to_string_lossy().into_owned());
        if let Some(doc) = settings_doc(&dir) {
            if doc.get("apiKeyHelper").is_some_and(|v| !matches!(v, Py::Null)) {
                held += 1;
            }
        }
    }
    (
        format!("{held} of {seen} account folder(s) hold apiKeyHelper"),
        if held > 0 { "observed match" } else { "observed different" }.into(),
    )
}

enum ReaderKind {
    PerHome(fn(&str, &Ctx<'_>) -> (String, String)),
    Machine(fn(&Ctx<'_>) -> (String, String)),
}

struct WriterDef {
    site: &'static str,
    key: &'static str,
    file: &'static str,
    homes: Option<&'static str>,
    setting: Option<&'static str>,
    why: &'static str,
    reader: ReaderKind,
}

const WRITERS: &[WriterDef] = &[
    WriterDef {
        site: "seat-config:compaction",
        key: "autoCompactEnabled",
        file: "settings.json",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("seatconfig.auto_compact_enabled"),
        why: "Claude Code's own auto-compaction stays on as a backstop for when Fleet's earlier fold does not run in time.",
        reader: ReaderKind::PerHome(read_compaction),
    },
    WriterDef {
        site: "seat-config:no-auto-continue",
        key: "autoContinueAtUsageLimit",
        file: "settings.json",
        homes: Some("seatconfig.claude_homes"),
        setting: None,
        why: "Claude Code does not wait and resume spending by itself after a usage limit resets; fleet's modes govern spend.",
        reader: ReaderKind::PerHome(read_auto_continue),
    },
    WriterDef {
        site: "seat-config:compaction",
        key: "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
        file: "settings.json env",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("seatconfig.auto_compact_window"),
        why: "Sets when Claude Code compacts without changing the profile's maximum context size.",
        reader: ReaderKind::PerHome(read_window),
    },
    WriterDef {
        site: "seat-config:subagent-cache-ttl",
        key: "subagentPromptCacheTtl",
        file: "settings.json",
        homes: Some("seatconfig.claude_homes"),
        setting: None,
        why: "Subagent requests get the one-hour prompt cache a subscription's main conversation has, so a subagent waiting past five minutes does not rewrite its whole context.",
        reader: ReaderKind::PerHome(read_subagent_cache_ttl),
    },
    WriterDef {
        site: "seat-config:account-question",
        key: "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG",
        file: "settings.json env",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("autoswitch.account_copy_auto_send"),
        why: "On a shared account's home a seat goes on after an account switch without Claude Code's question; a project's own account, and one your settings do not name yours, keeps it.",
        reader: ReaderKind::PerHome(read_account_question),
    },
    WriterDef {
        site: "seat-config:code-mode",
        key: "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE",
        file: "settings.json env",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("seatconfig.code_mode_seats"),
        why: "Experimental code mode is on for a home a listed seat names and removed from every other; the trial measured 0.71x tokens, interactive panes only.",
        reader: ReaderKind::PerHome(read_code_mode),
    },
    WriterDef {
        site: "seat-config:plan-settings",
        key: "skillListingBudgetFraction",
        file: "settings.json",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("skills.front"),
        why: "The skill-listing budget is sized from the shipped descriptions so the front's descriptions are not dropped.",
        reader: ReaderKind::PerHome(read_budget),
    },
    WriterDef {
        site: "seat-config:plan-settings",
        key: "skills.rest_listing",
        file: "settings.json skillOverrides",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("skills.rest_listing"),
        why: "Every hub skill outside skills.front is listed by name alone; the model or /name still loads it.",
        reader: ReaderKind::PerHome(read_listing),
    },
    WriterDef {
        site: "corpus:claude-retention",
        key: "cleanupPeriodDays",
        file: "settings.json",
        homes: Some("corpus.claude_config_globs"),
        setting: Some("corpus.claude_cleanup_days"),
        why: "Raised at every start of a Claude Code agent, and again by `fleet corpus backup`: it keeps transcripts ~100 years instead of Claude's 30-day default. A home of yours is raised only when your settings name the key.",
        reader: ReaderKind::PerHome(read_retention),
    },
    WriterDef {
        site: "seat-hooks:ensure",
        key: "seathooks.events",
        file: "settings.json hooks",
        homes: Some("door.hook_homes"),
        setting: Some("seathooks.events"),
        why: "Every hook event fleet answers runs one `fleetc hook` command; a user's own hooks are kept beside it.",
        reader: ReaderKind::PerHome(read_hooks),
    },
    WriterDef {
        site: "projects:own-account",
        key: "apiKeyHelper",
        file: "settings.json",
        homes: None,
        setting: None,
        why: "A `fleetc` command in the folder of a project you gave an API key of its own: Claude Code runs it to get that key from Fleet, so the key itself stands in no settings file.",
        reader: ReaderKind::Machine(read_api_key_helper),
    },
    WriterDef {
        site: "seat-hooks:ensure",
        key: "[fleet seat] ",
        file: "settings.json statusLine",
        homes: Some("door.hook_homes"),
        setting: Some("alive.statusline"),
        why: "In every home when on, else in the homes of the seats statusline.seats names: a footer with the plan used, or a local model's speed. Otherwise the footer you had.",
        reader: ReaderKind::PerHome(read_statusline),
    },
    WriterDef {
        site: "seats:idle-compaction",
        key: "idleCompaction",
        file: "settings.json",
        homes: Some("seatconfig.claude_homes"),
        setting: None, // lead role (inlined constant)
        why: "A lead's home gets idle compaction off, so a seat sitting idle is not compacted unprecomputed.",
        reader: ReaderKind::PerHome(read_idle),
    },
    WriterDef {
        site: "seat-config:retire-settings",
        key: "promptSuggestionEnabled",
        file: "settings.json",
        homes: Some("door.hook_homes"),
        setting: None,
        why: "A key fleet once wrote and has retired is removed while it still holds fleet's value; the presence rule replaced suggestions off.",
        reader: ReaderKind::PerHome(read_retired_settings),
    },
    WriterDef {
        site: "seats:tool-denies",
        key: "seat.tool_denies",
        file: "settings.json permissions.deny",
        homes: Some("door.hook_homes"),
        setting: Some("seat.tool_denies"),
        why: "A seat's family tool denies are appended to permissions.deny; a user's own rules are never removed.",
        reader: ReaderKind::PerHome(read_denies),
    },
    WriterDef {
        site: "seat-config:skills",
        key: "skills",
        file: "skills (symlink)",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("fleet.culture"),
        why: "A home's skills/ is linked to fleet's one skills hub, so a flip of the front moves every seat's copy. A link or folder of yours is left.",
        reader: ReaderKind::PerHome(read_skills_link),
    },
    WriterDef {
        site: "seat-config:guide",
        key: "<!-- fleet seat guide: begin. fleet replaces everything down to the end marker from culture/fleet/seat-guides/ -->",
        file: CLAUDE_GUIDE,
        homes: Some("seatconfig.claude_homes"),
        setting: Some("fleet.culture"),
        why: "The family's seat guide, in a file of fleet's own, so a program that rewrites CLAUDE.md cannot remove it; CLAUDE.md holds it only when the home's rules/ is a link.",
        reader: ReaderKind::PerHome(read_guide),
    },
    WriterDef {
        site: "seat-config:roles",
        key: "# fleet-managed native agent recipe",
        file: "agents/<role>.md",
        homes: Some("seatconfig.claude_homes"),
        setting: Some("fleet.culture"),
        why: "One subagent recipe per culture role, marked fleet-managed; a file fleet did not write refuses the home.",
        reader: ReaderKind::PerHome(read_agents),
    },
    WriterDef {
        site: "bones:feature-flags",
        key: "cachedGrowthBookFeatures",
        file: ".claude.json",
        homes: None,
        setting: Some("precompute.force_flags"),
        why: "Claude Code's precomputed-compaction flag is forced on in the cached feature flags, on a timer.",
        reader: ReaderKind::Machine(read_flags),
    },
    WriterDef {
        site: "seat-config:retire-compaction-env",
        key: "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
        file: "settings.json env",
        homes: Some("door.hook_homes"),
        setting: Some("seat.env"),
        why: "A proxy seat's home has a stale compaction percentage removed, so the harness uses its own arm point.",
        reader: ReaderKind::PerHome(read_compaction_words),
    },
    WriterDef {
        site: "accounts:retarget",
        key: "accounts.fleet_home_path",
        file: "fleet-claude-home (symlink)",
        homes: None,
        setting: Some("accounts.fleet_home_path"),
        why: "The stable config-dir alias every seat runs as CLAUDE_CONFIG_DIR is re-pointed on an account switch.",
        reader: ReaderKind::Machine(read_alias),
    },
    WriterDef {
        site: "projects:trust-map",
        key: "projects",
        file: ".claude.json",
        homes: None,
        setting: None,
        why: "Fleet does not change this when you move a project folder: Claude Code's folder trust and session history stay with the old path.",
        reader: ReaderKind::Machine(read_trust),
    },
    WriterDef {
        site: "seats:claude-args",
        key: "--permission-mode",
        file: "claude argv",
        homes: None,
        setting: Some("seat.launch_permission_mode"),
        why: "Every fleet-launched seat starts with this permission mode; the default is bypassPermissions, and dontAsk for a home that has not accepted its page.",
        reader: ReaderKind::Machine(read_permission),
    },
    WriterDef {
        site: "fleetd/seats/claude_shim.sh",
        key: "claude_shim.sh",
        file: "~/.local/bin/claude",
        homes: None,
        setting: None,
        why: "A release may carry its own start script for `claude`; the public ones carry none and leave this file alone.",
        reader: ReaderKind::Machine(read_shim),
    },
];

/// Where a row of [`OUTSIDE`] lies: a fixed place, or the file each `<cli>=<file>` word of a setting names.
enum Place {
    At(&'static str),
    Setting(&'static str),
    Words(&'static str),
    /// The same, for words that name a folder: this name in each folder, once.
    In(&'static str, &'static str),
}

/// What Fleet and its installer write outside their own folders (~/.fleet, ~/.fab, ~/.local/share/fabd) and outside a Claude
/// folder's files, which [`WRITERS`] names. docs/remove.md gives the same rows, bound by a test below.
struct OutsideDef {
    place: Place,
    when: &'static str,
    /// How to take it out; `{path}` is the place.
    undo: &'static str,
    off: Option<&'static str>,
}

const CODEX_HOOKS_UNDO: &str = "under `hooks`, delete the entries whose `command` starts with `: fleet`; yours stay";

const OUTSIDE: &[OutsideDef] = &[
    OutsideDef {
        place: Place::Words("seats.vendor_cli_hooks_file"),
        when: "an agent of that program is added or starts",
        // agy keeps a named `fleet` key; codex's row uses CODEX_HOOKS_UNDO in `outside_rows`.
        undo: "delete the entry named `fleet`",
        off: None,
    },
    OutsideDef {
        place: Place::Words("seats.vendor_cli_guide_file"),
        when: "an agent of that program starts, and at each upgrade",
        undo: "`rm {path}`",
        off: None,
    },
    OutsideDef {
        place: Place::Words("seats.vendor_cli_trust_file"),
        when: "an agent of that program starts: its project folder is marked as trusted",
        undo: "delete your agents' folders from the list",
        off: None,
    },
    OutsideDef {
        place: Place::In("seats.vendor_cli_skills_home", "skills"),
        when: "an agent of that program starts, and at each upgrade, only where you have no `skills` there: a link to Fleet's skills; where Codex made that folder itself, one link a skill inside it",
        undo: "`rm {path}` if it is a link into `~/.fleet`, else `find {path} -maxdepth 1 -lname '*/.fleet/*' -delete`",
        off: None,
    },
    OutsideDef {
        place: Place::Words("culture.tool_guide_files"),
        when: "each upgrade and `fleet seat supervise --render-guides`: only the block between the file's `tool guide` marks",
        undo: "delete the lines between its `tool guide: begin` and `tool guide: end` mark lines",
        off: None,
    },
    OutsideDef {
        place: Place::At("<project>/.git/config"),
        when: "`fleet projects add --apply`, and each lane an agent claims",
        undo: "`fleet projects forget NAME --apply` before you remove Fleet: it takes its lines `fab.trunkRef` and `fab.trunkRemote` out, or puts back what stood there before; `git branch -D lane/NAME` takes a lane's lines out with its branch",
        off: None,
    },
    OutsideDef {
        place: Place::At("~/.config/orca/claude-profiles/*"),
        when: "only once you turn `precompute.force_all_homes` on, then every few minutes, in each Claude account Orca keeps, also one that no agent of yours uses: one flag in its `.claude.json`",
        undo: "nothing: it is Claude Code's own cache, and Claude Code fetches it again",
        off: Some("precompute.force_all_homes"),
    },
    OutsideDef {
        place: Place::Setting("gcloop.trash_dir"),
        when: "cleanup moves old logs and finished work here; they are deleted automatically only once you turn on `trash.reap_apply`, or manually when you run `fleet gc --step trash-reap --apply` with a reviewed dry manifest",
        undo: "look through `gcloop`, `work-gc`, `fleet-disk` and `fleet-cache` in it, then `rm -rf {path}/gcloop {path}/work-gc {path}/fleet-disk {path}/fleet-cache` and, once it is empty, `rmdir {path}`; `fleet-cache` appears only once you declare `disk.trash_path`; the setting stops the server's own cleanup, not a `fab work gc --apply` you run",
        off: Some("gcloop.enabled"),
    },
    OutsideDef {
        place: Place::At("<mount>/.fleet-trash"),
        when: "the same cleanup, for a file on another disk or mount: the folder is at the top of that mount",
        undo: "look through it, then delete it",
        off: Some("gcloop.enabled"),
    },
    OutsideDef {
        place: Place::At("~/corpus-archive"),
        when: "only when you run `fleet corpus backup`: copies of your agents' transcripts and your own",
        undo: "delete it if you do not want the copies",
        off: None,
    },
    OutsideDef {
        place: Place::Setting("owner_web.config_backups_dir"),
        when: "Fleet changes a settings file of an agent program: copies of the file as it was before",
        undo: "delete it if you do not want the copies",
        off: None,
    },
    OutsideDef {
        place: Place::At("~/.agent-browser"),
        when: "an agent starts and the program `agent-browser` is on this computer: a folder for that agent's web pages, with a link to the logins you saved",
        undo: "Check `~/.agent-browser/namespaces` first. If any name like Fleet's (`a` and 16 hexadecimal digits) is yours, skip this step. Otherwise `find ~/.agent-browser -mindepth 4 -maxdepth 4 -path '*/namespaces/a????????????????/state/sessions' ! -path '*/namespaces/*[!0-9a-f]*/state/sessions' -lname ../../../sessions -delete` removes the links, not the saved logins. To remove all empty folders there too: `find ~/.agent-browser -mindepth 1 -type d -empty -delete` and `rmdir ~/.agent-browser`",
        off: None,
    },
    OutsideDef {
        place: Place::At("~/.local/bin/agent"),
        when: "only when it is a broken link into `~/.grok`: it then leads to Grok's own `agent` again",
        undo: "nothing: it is Grok's link",
        off: Some("incidents.effects_enabled"),
    },
    OutsideDef {
        place: Place::At("~/.gemini/antigravity-cli/expert-packs"),
        when: "an `fleet expert build` or `fleet expert rebuild` for an agy seat: the whole pack it keeps beside the ported conversation",
        undo: "`rm -rf {path}`",
        off: None,
    },
    OutsideDef {
        place: Place::At("~/.gemini/antigravity-cli/conversations/*.db"),
        when: "an `fleet expert build` or `fleet expert rebuild` for an agy seat: the `.db` conversation it ports into agy's own store; the folder and agy's own conversations stay",
        undo: "delete the `.db` files the agy experts' records name (`transcript` in `fleet expert list --json`)",
        off: None,
    },
    OutsideDef {
        place: Place::At("<devin config home>/mcp_config.json"),
        when: "a Devin seat starts or its hooks are rendered (`fleet seat rerender --hooks --apply`) while `seats.devin_mcp_servers` names servers",
        undo: "under `mcpServers`, delete the entries whose `args` end `--header-file <name>.headers`; `rm {path}` only when the file holds nothing else",
        off: None,
    },
    OutsideDef {
        place: Place::At("<devin config home>/<name>.headers"),
        when: "a Devin seat starts or its hooks are rendered, one per server `seats.devin_mcp_servers` names",
        undo: "delete each `<name>.headers` file beside `mcp_config.json`",
        off: None,
    },
    OutsideDef {
        place: Place::At("~/.config/systemd/user/morph-proxy@<seat>.service.d/http1.conf"),
        when: "a proxy seat's start or `fleet seat rerender`, for a family `proxy.http1_families` names",
        undo: "`rm {path}`; taking the family out of `proxy.http1_families` removes it at the next rerender",
        off: None,
    },
];

struct OutsideRow {
    path: String,
    when: &'static str,
    undo: String,
    off: Option<&'static str>,
}

/// The rows of [`OUTSIDE`] with the places the settings name now. A word that lies in the seat's own folder is Fleet's.
fn outside_rows(text: impl Fn(&str) -> Option<String>, words: impl Fn(&str) -> Option<Vec<String>>) -> Vec<OutsideRow> {
    OUTSIDE
        .iter()
        .flat_map(|def| {
            let mut entries: Vec<(Option<String>, String)> = match def.place {
                Place::At(path) => vec![(None, path.to_owned())],
                Place::Setting(key) => vec![(None, text(key).unwrap_or_else(|| format!("UNKNOWN ({key} does not read)")))],
                Place::Words(key) | Place::In(key, _) => match words(key) {
                    Some(words) => words.iter().filter_map(|w| w.split_once('=')).map(|(cli, p)| {
                        let path = match def.place {
                            Place::In(_, leaf) => format!("{}/{leaf}", p.trim_end_matches('/')),
                            _ => p.to_owned(),
                        };
                        (Some(cli.trim().to_owned()), path)
                    }).filter(|(_, p)| !p.starts_with("{seatdir}")).collect(),
                    None => vec![(None, format!("UNKNOWN ({key} does not read)"))],
                },
            };
            let mut seen = HashSet::new();
            entries.retain(|(_, p)| seen.insert(p.clone()));
            entries.into_iter().map(|(cli, path)| {
                let undo = if matches!(def.place, Place::Words("seats.vendor_cli_hooks_file")) && cli.as_deref() == Some("codex") {
                    CODEX_HOOKS_UNDO.to_owned()
                } else {
                    def.undo.replace("{path}", &path)
                };
                OutsideRow { undo, when: def.when, off: def.off, path }
            }).collect::<Vec<_>>()
        })
        .collect()
}

/// Whether a row's place is there now; a place with a `*` or a `<project>` is not one path and is not looked for.
fn held(row: &OutsideRow, user_home: &str) -> &'static str {
    if row.path.contains(['*', '<']) || row.path.starts_with("UNKNOWN") {
        return "not looked for";
    }
    match fs::symlink_metadata(expand_tilde(&row.path, user_home)) {
        Ok(_) => "there now",
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "not there",
        Err(_) => "UNKNOWN",
    }
}

struct ChangeRow {
    file: &'static str,
    key: &'static str,
    site: &'static str,
    value: String,
    wrote: String,
    why: &'static str,
    off: Option<&'static str>,
    homes: Vec<String>,
    launch: bool,
}

fn build_rows(ctx: &Ctx<'_>) -> Vec<ChangeRow> {
    let mut out = Vec::new();
    for w in WRITERS {
        match w.reader {
            ReaderKind::Machine(f) => {
                let (value, wrote) = f(ctx);
                out.push(ChangeRow {
                    file: w.file,
                    key: w.key,
                    site: w.site,
                    value,
                    wrote,
                    why: w.why,
                    off: w.setting,
                    homes: vec!["(this machine)".to_string()],
                    launch: false,
                });
            }
            ReaderKind::PerHome(f) => {
                let homes = w.homes.map(|k| homes_for(ctx, k)).unwrap_or_default();
                if homes.is_empty() {
                    out.push(ChangeRow {
                        file: w.file,
                        key: w.key,
                        site: w.site,
                        value: "no home here".to_string(),
                        wrote: "UNKNOWN".to_string(),
                        why: w.why,
                        off: w.setting,
                        homes: vec!["(this machine)".to_string()],
                        launch: false,
                    });
                } else {
                    for (label, real) in homes {
                        let (value, wrote) = f(&real, ctx);
                        out.push(ChangeRow {
                            file: w.file,
                            key: w.key,
                            site: w.site,
                            value,
                            wrote,
                            why: w.why,
                            off: w.setting,
                            homes: vec![label],
                            launch: false,
                        });
                    }
                }
            }
        }
    }
    out
}

fn render_outside(rows: &[OutsideRow], user_home: &str) -> Vec<String> {
    let mut lines = vec![String::new(), "  OUTSIDE Claude Code's folders and Fleet's own, Fleet writes here too:".to_owned()];
    for row in rows {
        lines.push(String::new());
        lines.push(format!("  {}  ({})", row.path, held(row, user_home)));
        lines.push(format!("    when:   {}", row.when));
        lines.push(format!("    remove: {}", row.undo));
        lines.extend(row.off.map(|s| format!("    off:    fleet settings set {s} ...")));
    }
    lines
}

fn render_text(rows: &[ChangeRow], outside: &[String]) -> Vec<String> {
    let mut lines = vec![
        "fleet claude-changes: what fleet changes in a Claude Code home on this machine (read-only; no default is changed)".to_string(),
    ];
    type GroupKey = (&'static str, &'static str, &'static str, &'static str, Option<&'static str>);
    let mut group_order: Vec<GroupKey> = Vec::new();
    let mut group_rows: std::collections::HashMap<GroupKey, Vec<&ChangeRow>> = std::collections::HashMap::new();
    for row in rows {
        let key = (row.file, row.key, row.site, row.why, row.off);
        if !group_rows.contains_key(&key) {
            group_order.push(key);
        }
        group_rows.entry(key).or_default().push(row);
    }
    for key in &group_order {
        let (file, rkey, site, why, off) = *key;
        lines.push(String::new());
        lines.push(format!("  {file}  {rkey}"));
        lines.push(format!("    why:    {why}"));
        lines.push(format!(
            "    off:    {}",
            match off {
                Some(s) => format!("fleet settings set {s} ..."),
                None => "nothing turns this off".to_string(),
            }
        ));
        lines.push(format!("    writer: {site}"));
        if let Some(items) = group_rows.get(key) {
            for row in items {
                if row.launch {
                    lines.push(format!("    {:<46} {}", "(this machine)", row.value));
                } else {
                    lines.push(format!("    {:<46} {}  ({})", row.homes.join(", "), row.value, row.wrote));
                }
            }
        }
    }
    let unique_homes: HashSet<&str> = rows.iter().flat_map(|r| r.homes.iter().map(String::as_str)).collect();
    lines.push(String::new());
    lines.push(format!(
        "  {} change(s) across {} home(s). Nothing here is undone by this verb: the off switch is named, and turning it is yours.",
        group_order.len(),
        unique_homes.len()
    ));
    lines.extend_from_slice(outside);
    lines
}

fn render_json(rows: &[ChangeRow], outside: &[OutsideRow], user_home: &str) -> Vec<String> {
    let changes: Vec<Py> = rows
        .iter()
        .map(|r| {
            dict_py(vec![
                ("file", s_py(r.file)),
                ("key", s_py(r.key)),
                ("site", s_py(r.site)),
                ("value", s_py(&r.value)),
                ("wrote", s_py(&r.wrote)),
                ("why", s_py(r.why)),
                ("off", r.off.map(s_py).unwrap_or(Py::Null)),
                ("homes", Py::Array(r.homes.iter().map(|h| s_py(h)).collect())),
                ("launch", Py::Bool(r.launch)),
            ])
        })
        .collect();
    let doc = dict_py(vec![
        ("changes", Py::Array(changes)),
        (
            "outside",
            Py::Array(
                outside
                    .iter()
                    .map(|r| {
                        dict_py(vec![
                            ("path", s_py(&r.path)),
                            ("held", s_py(held(r, user_home))),
                            ("when", s_py(r.when)),
                            ("remove", s_py(&r.undo)),
                            ("off", r.off.map(s_py).unwrap_or(Py::Null)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ]);
    vec![pyjson::dumps_indented_utf8(&doc, 1)]
}

pub fn serve(global: &Path, state_root: &Path, release_root: Option<&Path>, args: &[String]) -> Answer {
    if let Some((rc, said)) = fleetd_infra::argv::guard_tail("fleet claude-changes", args, &["--json", "--page"], &[], USAGE) {
        let said: Vec<String> = said.split('\n').map(String::from).collect();
        return if rc == 0 { Answer::out(0, said) } else { Answer { lines: Vec::new(), notes: said, rc } };
    }
    if args.iter().any(|a| a == "--page") {
        return Answer::out(0, PAGE.split('\n').map(String::from).collect());
    }
    let Some(settings) = fleetd_store::SettingsDuty::new(global).fold().get("fleet").cloned() else {
        return Answer::refuse(1, "fleet claude-changes: UNKNOWN — no fleet settings product is composed here, so no row can be read".into());
    };
    let fleet_home = global.parent().map(Path::to_path_buf).unwrap_or_else(|| global.to_path_buf());
    let user_home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
    let unknown_root = PathBuf::new();
    let ctx = Ctx {
        settings: &settings,
        fleet_home,
        fleet_global: global,
        state_root,
        release_root: release_root.unwrap_or(&unknown_root),
        user_home,
    };
    let rows = build_rows(&ctx);
    let outside = outside_rows(|key| ctx.setting_str(key), |key| ctx.setting_str_list(key));
    let lines = if args.iter().any(|a| a == "--json") {
        render_json(&rows, &outside, &ctx.user_home)
    } else {
        render_text(&rows, &render_outside(&outside, &ctx.user_home))
    };
    Answer::out(0, lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn guard_tail_handles_help_and_bad_flags() {
        for argv in ["-h", "--help", "--json -h", "--page --help", "--jsno", "--bogus", "extra", "extra -h"] {
            assert!(
                fleetd_infra::argv::guard_tail("fleet claude-changes", &words(argv), &["--json", "--page"], &[], USAGE).is_some(),
                "{argv}"
            );
        }
    }

    #[test]
    fn help_describes_the_page_embedded_at_build_time() {
        for argv in ["--help", "--page -h", "--json --page --help"] {
            let got = serve(Path::new("/nonexistent/_global"), Path::new("/nonexistent"), None, &words(argv));
            assert_eq!(got.rc, 0, "{argv}");
            let help = got.lines.join("\n");
            assert!(help.contains("`--page` prints") && help.contains("embedded in the binary at build time"), "{help}");
            assert!(!help.contains("rendered from the same rows"), "{help}");
        }
    }

    #[test]
    fn the_page_is_the_shipped_doc_whatever_the_release_holds() {
        let got = serve(Path::new("/nonexistent/_global"), Path::new("/nonexistent"), None, &words("--json --page"));
        assert_eq!(got.rc, 0);
        assert_eq!(got.lines[0], "# What Fleet changes in Claude Code");
        assert!(got.lines.iter().any(|l| l == "## Turn one off"), "the page's own off-switch section");
    }

    /// docs/remove.md is this list, row for row, as the shipped settings name the places.
    #[test]
    fn the_remove_page_names_every_place_outside() {
        let guide = include_str!("../../../../docs/remove.md");
        let shipped: SettingValue = serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))).unwrap();
        let default = |key: &str| shipped["keys"][key]["default"].clone();
        let rows = outside_rows(
            |key| default(key).as_str().map(str::to_owned),
            |key| default(key).as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()),
        );
        assert!(rows.iter().any(|r| r.path.starts_with("~/.gemini/")) && rows.iter().any(|r| r.path.starts_with("~/.grok/")));
        let want: Vec<String> = rows
            .iter()
            .map(|r| format!("| `{}` | {} | {}{} |", r.path, r.when, r.undo, r.off.map(|s| format!(" (to stop it: `{s}`)")).unwrap_or_default()))
            .collect();
        let got: Vec<&str> = guide.lines().filter(|l| l.starts_with("| `")).collect();
        assert_eq!(got, want, "docs/remove.md must hold these rows:\n{}", want.join("\n"));
    }

}
