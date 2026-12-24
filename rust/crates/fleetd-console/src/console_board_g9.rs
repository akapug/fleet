//! - Leg 1 (**export follow**): reads `export-follow/last-decision.json` and `export-follow/state.json`
//!   (`fab_home()/_global/.state/export-follow/`, fallback `<global>/.state/export-follow/`). Fail-closed on
//!   missing/corrupt/symlink state, `action == "off"` or `export.follow_enabled == false`, scanner refusals,
//!   or stale `last_exported_source` vs target (`bones.goal.candidate` -> live release -> `origin/main`). While the
//!   release follower's own record holds the live release behind an open flip or post-flip watch, the target is the
//!   newest release whose watch passed, the one the export takes ([`held_target`]).
//! - Leg 2 (**naive-agent review**): reads `bones.goal.naive_review_file` (default
//!   `<global>/artifacts/fleet/naive-review.json`). Fail-closed on missing/corrupt/symlink receipt,
//!   `majors_open > 0` (or failed major checks/findings), export follow off, or stale `agent_loop.export.main`
//!   / `source` vs `last_exported_commit` / `last_exported_source`.
//! - Leg 3 (**public flip**): owner's call (informational, `ok: null`, `owner: true`).
//!
//! Zero network calls and zero subprocesses on page reads (`read_no_follow` with bounded `FILE_CAP`).

use crate::console_board::ConsoleSources;
use crate::backing::read_cached_bounded_bytes;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const FILE_CAP: u64 = 8 << 20;
const EXPORT_FOLLOW_SUBDIR: &str = "export-follow";
const LAST_DECISION_FILE: &str = "last-decision.json";
const CURSOR_FILE: &str = "state.json";
const NAIVE_REVIEW_KEY: &str = "bones.goal.naive_review_file";
const NAIVE_REVIEW_DEFAULT: &str = "artifacts/fleet/naive-review.json";
const CANDIDATE_KEY: &str = "bones.goal.candidate";
const EXPORT_MAX_COMMITS_BEHIND_KEY: &str = "bones.goal.export_max_commits_behind";
const FOLLOW_ENABLED_KEY: &str = "export.follow_enabled";
const RELEASE_ESTATE_KEY: &str = "release.follow.estate_root";
const RELEASE_WATCH_KEY: &str = "release.follow.watch_s";
const RELEASE_STATE_FILE: &str = "follow-state.json";
const RELEASE_ACTIVATION_FILE: &str = "follow-activation.json";
/// How far ahead of this clock a hold's start may read before it is no start at all.
const HOLD_FUTURE_SKEW_S: f64 = 300.0;

const EXPORT_LABEL: &str = "export follow";
const EXPORT_BAR: &str = "written to the clean export repo with 0 scanner refusals";
const EXPORT_SWEEP: &str = "found: rust/crates/fleetd-release/src/export/follow.rs:33";

const REVIEW_LABEL: &str = "naive-agent review";
const REVIEW_BAR: &str = "naive-agent review of that exported copy with majors_open == 0";
const REVIEW_SWEEP: &str = "found: rust/crates/fleetd-release/src/export/review.rs:1";

fn clip(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn is_hex(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha_matches(a: &str, b: &str) -> bool {
    let (al, bl) = (a.trim().to_ascii_lowercase(), b.trim().to_ascii_lowercase());
    is_hex(&al, 7, 40) && is_hex(&bl, 7, 40) && (al == bl || bl.starts_with(&al) || al.starts_with(&bl))
}

fn expand_path(raw: &str, src: &ConsoleSources) -> PathBuf {
    let g_str = src.global.to_string_lossy();
    let f_str = src.global.parent().unwrap_or(&src.global).to_string_lossy();
    let replaced = raw.replace("{global}", &g_str).replace("{fleet}", &f_str);
    if replaced == "~" {
        src.home.clone().unwrap_or_else(|| PathBuf::from("~"))
    } else if let (Some(rest), Some(h)) = (replaced.strip_prefix("~/"), &src.home) {
        h.join(rest)
    } else {
        PathBuf::from(replaced)
    }
}

enum JsonFile {
    Present(Map<String, Value>),
    Missing,
    Err(String),
}

fn read_json_object(path: &Path) -> JsonFile {
    let bytes = match read_cached_bounded_bytes(path, FILE_CAP as usize) {
        Ok(b) => b,
        Err(crate::backing::ReadError::NotFound) => return JsonFile::Missing,
        Err(e) => return JsonFile::Err(format!("{} unreadable: {e}", path.display())),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => JsonFile::Present(m),
        Ok(_) => JsonFile::Err(format!("parse error: {} is not a JSON object", path.display())),
        Err(e) => JsonFile::Err(format!("parse error: {} is not valid JSON: {e}", path.display())),
    }
}

struct G9Settings {
    follow_enabled: Option<bool>,
    candidate: Option<String>,
    export_max_commits_behind: u64,
    naive_review_path: PathBuf,
    naive_review_source: String,
    release_estate: Option<PathBuf>,
    release_watch_s: u64,
}

/// `key` as the settings view holds it, under its own name or a former one, else its shipped default.
fn setting_or_shipped(view: &Map<String, Value>, key: &str) -> Option<Value> {
    let catalog = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
    let former = catalog.keys.get(key).and_then(|e| e.get("was")).map(fleetd_store::settings::val::to_serde);
    let former = former.as_ref().and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    std::iter::once(key)
        .chain(former)
        .find_map(|k| view.get(k).filter(|v| !v.is_null()).cloned())
        .or_else(|| catalog.default_of(key).map(fleetd_store::settings::val::to_serde))
}

fn read_g9_settings(
    src: &ConsoleSources,
    repo: Option<&Path>,
    journal: Option<&Path>,
    now: f64,
) -> Result<G9Settings, String> {
    let settings_path = src.global.join("settings.json");
    let view = match read_json_object(&settings_path) {
        JsonFile::Present(obj) => fleetd_infra::settings_until::until_view(&obj, now),
        JsonFile::Missing => Map::new(),
        JsonFile::Err(why) => return Err(why),
    };
    let follow_enabled = match view.get(FOLLOW_ENABLED_KEY) {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(format!(
                "parse error: {FOLLOW_ENABLED_KEY} in {} is not a boolean",
                settings_path.display()
            ));
        }
    };
    let candidate = view
        .get(CANDIDATE_KEY)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_hex(s, 40, 40));
    let raw_nr = view
        .get(NAIVE_REVIEW_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (expanded, naive_review_source) = match raw_nr {
        Some(val) => (
            expand_path(val, src),
            format!("{NAIVE_REVIEW_KEY} in {}", settings_path.display()),
        ),
        None => (
            src.global.join(NAIVE_REVIEW_DEFAULT),
            format!("default {{global}}/{NAIVE_REVIEW_DEFAULT} ({NAIVE_REVIEW_KEY} unset)"),
        ),
    };
    let naive_review_path = if expanded.is_absolute() {
        expanded
    } else if let Some(r) = repo {
        r.join(&expanded)
    } else if let Some(j) = journal {
        j.join(&expanded)
    } else {
        src.global.join(&expanded)
    };
    let export_max_commits_behind = view
        .get(EXPORT_MAX_COMMITS_BEHIND_KEY)
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().and_then(|x| u64::try_from(x).ok())))
        .unwrap_or(0);
    let release_estate = setting_or_shipped(&view, RELEASE_ESTATE_KEY)
        .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| expand_path(s, src)))
        .map(|p| if p.is_absolute() { p } else { src.global.join(p) });
    let release_watch_s = setting_or_shipped(&view, RELEASE_WATCH_KEY).and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(G9Settings {
        release_estate,
        release_watch_s,
        follow_enabled,
        candidate,
        export_max_commits_behind,
        naive_review_path,
        naive_review_source,
    })
}

/// Resolve the export-follow state directory (`fab_home()/_global/.state/export-follow`, fallback
/// `<global>/.state/export-follow`), keeping isolated test `ConsoleSources` hermetic from host `FAB_HOME`.
fn resolve_export_follow_dir(src: &ConsoleSources) -> (PathBuf, String) {
    let global_dir = src.global.join(".state").join(EXPORT_FOLLOW_SUBDIR);
    let fleet_home = src.global.parent();
    let home_str = src.home.as_deref().and_then(Path::to_str);
    let default_fleet = src.home.as_deref().map(|h| h.join(fleetd_infra::fabhome::FLEET_ROOT));
    let is_default_fleet = matches!((fleet_home, default_fleet.as_deref()), (Some(f), Some(d)) if f == d);
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    let env_home = std::env::var_os("HOME").map(PathBuf::from);
    if is_default_fleet && src.home.as_deref() == env_home.as_deref() {
        if let Some(fab_env) = std::env::var(fleetd_infra::fabhome::FAB_ENV)
            .ok()
            .filter(|v| !v.is_empty())
        {
            if let Some(fab) = fleetd_infra::fabhome::resolve(Some(&fab_env), fleet_home, home_str, None) {
                let d = fab.join("_global/.state").join(EXPORT_FOLLOW_SUBDIR);
                if d != global_dir {
                    candidates.push((d, "FAB_HOME/_global/.state/export-follow".into()));
                }
            }
        }
    }
    if let Some(fab) = fleetd_infra::fabhome::resolve(None, fleet_home, home_str, None) {
        let d = fab.join("_global/.state").join(EXPORT_FOLLOW_SUBDIR);
        if d != global_dir && !candidates.iter().any(|(p, _)| *p == d) {
            candidates.push((d, "fab_home()/_global/.state/export-follow".into()));
        }
    }
    candidates.push((global_dir.clone(), "<global>/.state/export-follow".into()));
    let has_entry = |dir: &Path| {
        std::fs::symlink_metadata(dir.join(LAST_DECISION_FILE)).is_ok()
            || std::fs::symlink_metadata(dir.join(CURSOR_FILE)).is_ok()
    };
    for (dir, label) in &candidates {
        if has_entry(dir) {
            return (dir.clone(), label.clone());
        }
    }
    if is_default_fleet {
        candidates.into_iter().next().unwrap_or((global_dir, "<global>/.state/export-follow".into()))
    } else {
        (global_dir, "<global>/.state/export-follow".into())
    }
}

fn opt_string_field(obj: &Map<String, Value>, key: &str, path: &Path) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let t = s.trim();
            Ok((!t.is_empty()).then(|| t.to_owned()))
        }
        Some(_) => Err(format!("parse error: {} field {key:?} is not a string", path.display())),
    }
}

fn opt_string_list(obj: &Map<String, Value>, key: &str, path: &Path) -> Result<Vec<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(format!("parse error: {} field {key:?} contains non-string entry", path.display()));
                };
                if !s.trim().is_empty() {
                    out.push(s.trim().to_owned());
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("parse error: {} field {key:?} is not an array", path.display())),
    }
}

fn commits_behind_in_recent(recent_commits: &[String], source: &str, target: &str) -> Option<u64> {
    if sha_matches(source, target) {
        return Some(0);
    }
    let tgt_idx = recent_commits.iter().position(|c| sha_matches(c, target))?;
    let src_idx = recent_commits.iter().position(|c| sha_matches(c, source))?;
    (src_idx >= tgt_idx).then_some((src_idx - tgt_idx) as u64)
}

/// The release the export owes while the release follower holds `live` behind an open flip (`follow-activation.json`) or
/// post-flip watch (`follow-state.json` `watch`): the newest one whose latest watch passed and that is not marked tried,
/// the choice the export follow makes. None when neither is open on `live`, a record does not read, or the hold has stood
/// for twice the watch window or starts in the future: a hold nobody closes does not excuse the lag, and the live release is
/// the target again.
fn held_target(settings: &G9Settings, live: &str, now: f64) -> Option<String> {
    let estate = settings.release_estate.as_deref()?;
    let read = |name: &str| match read_json_object(&estate.join(name)) {
        JsonFile::Present(m) => Some(m),
        JsonFile::Missing | JsonFile::Err(_) => None,
    };
    let bound = settings.release_watch_s.saturating_mul(2) as f64;
    let holds = |sha: Option<&Value>, since: Option<&Value>| {
        sha.and_then(Value::as_str).is_some_and(|s| sha_matches(s, live))
            && since.and_then(Value::as_f64).is_some_and(|at| (-HOLD_FUTURE_SKEW_S..=bound).contains(&(now - at)))
    };
    let state = read(RELEASE_STATE_FILE)?;
    let watched = state.get("watch").and_then(Value::as_object).is_some_and(|w| holds(w.get("sha"), w.get("armed_at")));
    if !watched && !read(RELEASE_ACTIVATION_FILE).is_some_and(|a| holds(a.get("to"), a.get("at"))) {
        return None;
    }
    let tried: Vec<&str> = state.get("tried").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let mut seen: Vec<&str> = Vec::new();
    for end in state.get("watch_ends").and_then(Value::as_array)?.iter().rev() {
        let sha = end.get("sha").and_then(Value::as_str).filter(|s| is_hex(s, 40, 40))?;
        let latest = !seen.contains(&sha);
        seen.push(sha);
        let passed = end.get("outcome").and_then(Value::as_str) == Some("passed");
        if latest && passed && !tried.contains(&sha) && !sha_matches(sha, live) {
            return Some(sha.to_owned());
        }
    }
    None
}

fn read_export_follow(
    src: &ConsoleSources,
    settings: &Result<G9Settings, String>,
    live_release: Option<&str>,
    main_sha: Option<&str>,
    recent_commits: &[String],
    now: f64,
) -> Value {
    let (state_dir, dir_source) = resolve_export_follow_dir(src);
    let decision_path = state_dir.join(LAST_DECISION_FILE);
    let cursor_path = state_dir.join(CURSOR_FILE);
    let basis = format!("{} ({{{LAST_DECISION_FILE},{CURSOR_FILE}}}, {dir_source})", state_dir.display());
    let settings = match settings {
        Ok(s) => s,
        Err(why) => {
            return json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "path": state_dir.display().to_string(),
                "why": why, "basis": basis});
        }
    };

    let live = live_release.map(str::trim).filter(|s| is_hex(s, 7, 40));
    let held = live.filter(|_| settings.candidate.is_none()).and_then(|l| held_target(settings, l, now));
    let held_release = live.filter(|_| held.is_some());
    let (target_sha, target_kind) = if let Some(cand) = settings.candidate.as_deref() {
        (Some(cand.to_owned()), Some("candidate"))
    } else if held.is_some() {
        (held, Some("newest_passed_release"))
    } else if let Some(live) = live {
        (Some(live.to_owned()), Some("live_release"))
    } else if let Some(main) = main_sha.map(str::trim).filter(|s| is_hex(s, 7, 40)) {
        (Some(main.to_owned()), Some("main"))
    } else {
        (None, None)
    };

    let decision = match read_json_object(&decision_path) {
        JsonFile::Present(m) => Some(m),
        JsonFile::Missing => None,
        JsonFile::Err(why) => {
            return json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "path": decision_path.display().to_string(),
                "why": why, "basis": basis});
        }
    };
    let cursor = match read_json_object(&cursor_path) {
        JsonFile::Present(m) => Some(m),
        JsonFile::Missing => None,
        JsonFile::Err(why) => {
            return json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "path": cursor_path.display().to_string(),
                "why": why, "basis": basis});
        }
    };
    if decision.is_none() && cursor.is_none() {
        return json!({
            "state": "UNKNOWN", "verdict": "UNKNOWN", "path": state_dir.display().to_string(),
            "why": format!("no_sensor: export-follow state missing at {} ({{{LAST_DECISION_FILE},{CURSOR_FILE}}})", state_dir.display()),
            "basis": basis,
        });
    }

    let parse_err = |why: String| {
        json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "path": state_dir.display().to_string(),
            "why": why, "basis": basis})
    };
    // The release the pass says is the export already, with the open hold the one thing it waits for; every other deferral
    // (settings or a record that does not read, a check still running) names none.
    let waits_with = decision.as_ref().and_then(|m| m.get("held_current")).and_then(Value::as_str);
    let (action, decision_why, decision_at, decision_refusals) = match &decision {
        Some(m) => {
            let action = match opt_string_field(m, "action", &decision_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            let why = match opt_string_field(m, "why", &decision_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            let refusals = match opt_string_list(m, "refusals", &decision_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            (action, why, m.get("at").cloned().unwrap_or(Value::Null), refusals)
        }
        None => (None, None, Value::Null, Vec::new()),
    };
    let (last_source, last_commit, last_at, last_files, last_target, refused_source, cursor_refusals) = match &cursor {
        Some(m) => {
            let src_sha = match opt_string_field(m, "last_exported_source", &cursor_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            let commit = match opt_string_field(m, "last_exported_commit", &cursor_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            let target = match opt_string_field(m, "last_target", &cursor_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            let ref_src = match opt_string_field(m, "last_refused_source", &cursor_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            let refs = match opt_string_list(m, "last_refusals", &cursor_path) {
                Ok(v) => v,
                Err(why) => return parse_err(why),
            };
            (
                src_sha,
                commit,
                m.get("last_exported_at").and_then(Value::as_u64),
                m.get("last_file_count").and_then(Value::as_u64),
                target,
                ref_src,
                refs,
            )
        }
        None => (None, None, None, None, None, None, Vec::new()),
    };

    let refusals_sample: Vec<String> = if !cursor_refusals.is_empty() {
        cursor_refusals.iter().take(3).map(|s| clip(s, 120)).collect()
    } else {
        decision_refusals.iter().take(3).map(|s| clip(s, 120)).collect()
    };
    let refusals_n = cursor_refusals.len().max(decision_refusals.len()) as u64;

    let held_current = held_release.is_some()
        && matches!((last_source.as_deref(), waits_with, target_sha.as_deref()),
            (Some(exp), Some(with), Some(tgt)) if sha_matches(exp, tgt) && sha_matches(with, tgt));
    let mut issues: Vec<String> = Vec::new();
    if action.as_deref() == Some("off") {
        match decision_why.as_deref() {
            Some(w) => issues.push(format!("export follow is off: {}", clip(w, 160))),
            None => issues.push("export follow is off (action=off)".into()),
        }
    } else if settings.follow_enabled == Some(false) {
        issues.push(format!("{FOLLOW_ENABLED_KEY} is false in settings.json"));
    } else if held_current && action.as_deref() == Some("deferred") {
        // The pass has nothing to write until the held release's watch closes: the export already is the one it owes, and
        // the pass itself says that hold is all it waits for.
    } else if let Some(act) = action.as_deref().filter(|a| !matches!(*a, "exported" | "none")) {
        match decision_why.as_deref() {
            Some(w) => issues.push(format!("last pass action={act}: {}", clip(w, 160))),
            None => issues.push(format!("last pass action={act}")),
        }
    }

    if refusals_n > 0 {
        issues.push(format!("{refusals_n} scanner refusal(s): {}", refusals_sample.join("; ")));
    } else if let Some(rs) = refused_source.as_deref() {
        issues.push(format!("export of {} was refused", clip(rs, 12)));
    }

    if last_source.is_none() {
        if issues.is_empty() || action.as_deref() != Some("off") {
            issues.push("no export recorded in state.json (last_exported_source missing)".into());
        }
    } else if last_commit.is_none() {
        issues.push("last_exported_commit missing in state.json".into());
    }

    let matches_target = match (last_source.as_deref(), target_sha.as_deref()) {
        (Some(exp), Some(tgt)) => Some(sha_matches(exp, tgt)),
        _ => None,
    };
    let commits_behind = match (last_source.as_deref(), target_sha.as_deref(), matches_target) {
        (_, _, Some(true)) => Some(0),
        (Some(exp), Some(tgt), Some(false)) if settings.export_max_commits_behind > 0 => {
            commits_behind_in_recent(recent_commits, exp, tgt)
        }
        _ => None,
    };
    let stale_vs_target = match (matches_target, commits_behind) {
        (Some(true), _) => Some(false),
        (Some(false), Some(n)) if n <= settings.export_max_commits_behind => Some(false),
        (Some(false), _) => Some(true),
        (None, _) => None,
    };

    let (verdict, ok, state, why): (&str, Value, Option<&str>, Option<String>) = if !issues.is_empty() {
        ("FAIL", Value::from(false), None, Some(issues.join("; ")))
    } else if decision.is_none() {
        (
            "UNKNOWN",
            Value::Null,
            Some("UNKNOWN"),
            Some(format!("{} missing; cannot confirm export follow is enabled", decision_path.display())),
        )
    } else if stale_vs_target == Some(true) {
        let why = format!(
            "stale export: last_exported_source {} != {} {}",
            clip(last_source.as_deref().unwrap_or("?"), 12),
            target_kind.unwrap_or("target"),
            clip(target_sha.as_deref().unwrap_or("?"), 12)
        );
        ("STALE", Value::from(false), None, Some(why))
    } else if target_sha.is_none() {
        (
            "UNKNOWN",
            Value::Null,
            Some("UNKNOWN"),
            Some("target commit (candidate, live release, or origin/main) unread; cannot verify export freshness".into()),
        )
    } else {
        ("PASS", Value::from(true), None, None)
    };

    let mut out = json!({
        "verdict": verdict,
        "ok": ok,
        "path": state_dir.display().to_string(),
        "decision_path": decision_path.display().to_string(),
        "cursor_path": cursor_path.display().to_string(),
        "source": dir_source,
        "follow_enabled": settings.follow_enabled,
        "action": action,
        "decision_at": decision_at,
        "decision_why": decision_why,
        "last_exported_source": last_source,
        "last_exported_commit": last_commit,
        "last_exported_at": last_at,
        "last_file_count": last_files,
        "last_target": last_target,
        "last_refused_source": refused_source,
        "commits_behind": commits_behind,
        "max_commits_behind": settings.export_max_commits_behind,
        "refusals_n": refusals_n,
        "refusals": refusals_sample,
        "target_sha": target_sha,
        "target_kind": target_kind,
        "held_release": held_release,
        "matches_target": matches_target,
        "stale_vs_target": stale_vs_target,
        "issues": issues,
        "basis": basis,
    });
    if let Some(st) = state {
        out["state"] = json!(st);
    }
    if let Some(w) = why {
        out["why"] = json!(w);
    }
    out
}

fn read_naive_review(settings: &Result<G9Settings, String>, export: &Value) -> Value {
    let settings = match settings {
        Ok(s) => s,
        Err(why) => return json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "why": why}),
    };
    let path = &settings.naive_review_path;
    let path_str = path.display().to_string();
    let source = &settings.naive_review_source;
    let basis = format!("{} ({source})", path.display());

    let doc = match read_json_object(path) {
        JsonFile::Present(m) => m,
        JsonFile::Missing => {
            return json!({
                "state": "UNKNOWN", "verdict": "UNKNOWN", "path": path_str, "source": source,
                "why": format!("no_sensor: naive-review receipt missing at {} ({source})", path.display()),
                "basis": basis,
            });
        }
        JsonFile::Err(why) => {
            return json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "path": path_str, "source": source,
                "why": why, "basis": basis});
        }
    };
    let Some(agent_loop) = doc.get("agent_loop").and_then(Value::as_object) else {
        return json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "path": path_str, "source": source,
            "why": format!("parse error: {} missing agent_loop object", path.display()), "basis": basis});
    };
    let Some(majors_open) = agent_loop.get("majors_open").and_then(Value::as_u64) else {
        return json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "path": path_str, "source": source,
            "why": format!("parse error: {} missing numeric agent_loop.majors_open", path.display()), "basis": basis});
    };
    let minors_open = agent_loop.get("minors_open").and_then(Value::as_u64);
    let date = agent_loop.get("date").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let how = agent_loop.get("how").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let ex_obj = agent_loop.get("export").and_then(Value::as_object);
    let export_main = ex_obj
        .and_then(|e| e.get("main"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let export_source = ex_obj
        .and_then(|e| e.get("source"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let export_at = ex_obj
        .and_then(|e| e.get("at"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let export_files = ex_obj.and_then(|e| e.get("files")).and_then(Value::as_u64);

    let failed_major_checks: Vec<String> = agent_loop
        .get("checks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| {
            c.get("major").and_then(Value::as_bool) == Some(true)
                && c.get("ok").and_then(Value::as_bool) == Some(false)
        })
        .map(|c| clip(c.get("check").and_then(Value::as_str).unwrap_or("unnamed check"), 80))
        .collect();
    let open_major_findings: Vec<String> = agent_loop
        .get("findings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|f| {
            f.get("severity").and_then(Value::as_str) == Some("major")
                && f.get("fixed").and_then(Value::as_bool) != Some(true)
        })
        .map(|f| clip(f.get("id").or_else(|| f.get("what")).and_then(Value::as_str).unwrap_or("major finding"), 80))
        .collect();

    let mut issues: Vec<String> = Vec::new();
    if majors_open > 0 {
        if failed_major_checks.is_empty() {
            issues.push(format!("majors_open={majors_open}"));
        } else {
            let shown: Vec<String> = failed_major_checks.iter().take(3).cloned().collect();
            issues.push(format!("majors_open={majors_open}: {}", shown.join(", ")));
        }
    } else if !failed_major_checks.is_empty() {
        let shown: Vec<String> = failed_major_checks.iter().take(3).cloned().collect();
        issues.push(format!("{} failed major check(s): {}", failed_major_checks.len(), shown.join(", ")));
    } else if !open_major_findings.is_empty() {
        let shown: Vec<String> = open_major_findings.iter().take(3).cloned().collect();
        issues.push(format!("{} open major finding(s): {}", open_major_findings.len(), shown.join(", ")));
    }
    if export_main.is_none() {
        issues.push("review receipt missing agent_loop.export.main".into());
    }

    let export_known = !export.is_null() && export.get("state").and_then(Value::as_str) != Some("UNKNOWN");
    let export_off = export.get("action").and_then(Value::as_str) == Some("off")
        || export.get("follow_enabled").and_then(Value::as_bool) == Some(false);
    let last_exported_commit = export.get("last_exported_commit").and_then(Value::as_str);
    let last_exported_source = export.get("last_exported_source").and_then(Value::as_str);

    let matches_export_commit = match (export_main.as_deref(), last_exported_commit) {
        (Some(rm), Some(ec)) => Some(sha_matches(rm, ec)),
        _ => None,
    };
    let matches_export_source = match (export_source.as_deref(), last_exported_source) {
        (Some(rs), Some(es)) => Some(sha_matches(rs, es)),
        _ => None,
    };
    let stale_vs_export = if matches_export_commit == Some(false) || matches_export_source == Some(false) {
        Some(true)
    } else if matches_export_commit == Some(true) {
        Some(false)
    } else {
        None
    };

    let (verdict, ok, why): (&str, Value, Option<String>) = if !issues.is_empty() {
        ("FAIL", Value::from(false), Some(issues.join("; ")))
    } else if export_off {
        (
            "FAIL",
            Value::from(false),
            Some("export follow is off; review on file cannot cover a current export".into()),
        )
    } else if stale_vs_export == Some(true) {
        let reason = if matches_export_commit == Some(false) {
            format!(
                "stale review: export.main {} != last_exported_commit {}",
                clip(export_main.as_deref().unwrap_or("?"), 12),
                clip(last_exported_commit.unwrap_or("?"), 12)
            )
        } else {
            format!(
                "stale review: export.source {} != last_exported_source {}",
                clip(export_source.as_deref().unwrap_or("?"), 12),
                clip(last_exported_source.unwrap_or("?"), 12)
            )
        };
        ("STALE", Value::from(false), Some(reason))
    } else if export_known && last_exported_commit.is_none() {
        (
            "FAIL",
            Value::from(false),
            Some("no exported commit in export-follow/state.json; review on file cannot cover a current export".into()),
        )
    } else if !export_known {
        (
            "UNKNOWN",
            Value::Null,
            Some("cannot verify review freshness: export-follow state unread".into()),
        )
    } else {
        ("PASS", Value::from(true), None)
    };

    let mut out = json!({
        "verdict": verdict,
        "ok": ok,
        "path": path_str,
        "source": source,
        "date": date,
        "how": how,
        "export_main": export_main,
        "export_source": export_source,
        "export_at": export_at,
        "export_files": export_files,
        "majors_open": majors_open,
        "minors_open": minors_open,
        "last_exported_commit": last_exported_commit,
        "last_exported_source": last_exported_source,
        "matches_export_commit": matches_export_commit,
        "matches_export_source": matches_export_source,
        "stale_vs_export": stale_vs_export,
        "issues": issues,
        "basis": basis,
    });
    if let Some(w) = why {
        out["why"] = json!(w);
    }
    out
}

/// Read both Gate 9 local on-disk sensors (`export` and `naive_review`) with zero network calls and zero subprocesses.
pub(crate) fn read_gate9(
    src: &ConsoleSources,
    repo: Option<&Path>,
    journal: Option<&Path>,
    live_release: Option<&str>,
    main_sha: Option<&str>,
    recent_commits: &[String],
    now: f64,
) -> (Value, Value) {
    let settings = read_g9_settings(src, repo, journal, now);
    let export = read_export_follow(src, &settings, live_release, main_sha, recent_commits, now);
    let naive_review = read_naive_review(&settings, &export);
    (export, naive_review)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn is_unknown(v: &Value) -> bool {
    v.is_null() || v.get("state").and_then(Value::as_str) == Some("UNKNOWN")
}

/// Build the Gate 9 readings list (`export follow`, `naive-agent review`, `public flip`).
pub(crate) fn gate9_readings(r: &Map<String, Value>) -> Vec<Value> {
    let ex = r.get("export").cloned().unwrap_or(Value::Null);
    let nr = r.get("naive_review").cloned().unwrap_or(Value::Null);

    let ex_reading = if is_unknown(&ex) {
        let why = ex
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("no_sensor: export-follow state unread");
        json!({
            "label": EXPORT_LABEL, "value": Value::Null, "ok": Value::Null,
            "basis": s(&ex, "basis"), "why": why, "bar": EXPORT_BAR, "leg": true, "sweep": EXPORT_SWEEP,
        })
    } else {
        let verdict = s(&ex, "verdict");
        let act = ex.get("action").and_then(Value::as_str).unwrap_or("?");
        let src12 = ex.get("last_exported_source").and_then(Value::as_str).map(|x| clip(x, 12)).unwrap_or_else(|| "none".into());
        let com12 = ex.get("last_exported_commit").and_then(Value::as_str).map(|x| clip(x, 12)).unwrap_or_else(|| "none".into());
        let files = ex.get("last_file_count").and_then(Value::as_u64).map(|n| n.to_string()).unwrap_or_else(|| "?".into());
        let ref_n = ex.get("refusals_n").and_then(Value::as_u64).unwrap_or(0);
        let why = ex.get("why").and_then(Value::as_str);
        let held = match ex.get("held_release").and_then(Value::as_str) {
            Some(live) => format!("; the newest release whose watch passed, while live {} is held by its flip or watch", clip(live, 12)),
            None => String::new(),
        };
        let summary = match verdict {
            "PASS" => format!("PASS: action={act}, source {src12} -> export {com12} ({files} files, 0 refusals{held})"),
            "STALE" => format!("STALE: {} (action={act}, export {com12})", why.unwrap_or("export behind target")),
            _ => format!("FAIL: {} (action={act}, {ref_n} refusals)", why.unwrap_or("export follow failed")),
        };
        let mut row = json!({
            "label": EXPORT_LABEL, "value": summary, "ok": ex["ok"], "basis": s(&ex, "basis"),
            "bar": EXPORT_BAR, "leg": true, "sweep": EXPORT_SWEEP,
        });
        if let Some(obj) = row.as_object_mut() {
            for k in [
                "verdict", "action", "last_exported_source", "last_exported_commit", "last_exported_at",
                "last_file_count", "refusals_n", "target_sha", "target_kind", "held_release", "matches_target", "stale_vs_target",
            ] {
                obj.insert(k.into(), ex.get(k).cloned().unwrap_or(Value::Null));
            }
            if let Some(w) = why {
                obj.insert("why".into(), Value::from(w));
            }
        }
        row
    };

    let nr_reading = if is_unknown(&nr) {
        let why = nr
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("no_sensor: naive-review receipt unread");
        json!({
            "label": REVIEW_LABEL, "value": Value::Null, "ok": Value::Null,
            "basis": s(&nr, "basis"), "why": why, "bar": REVIEW_BAR, "leg": true, "sweep": REVIEW_SWEEP,
        })
    } else {
        let verdict = s(&nr, "verdict");
        let date = nr.get("date").and_then(Value::as_str).unwrap_or("?");
        let main12 = nr.get("export_main").and_then(Value::as_str).map(|x| clip(x, 12)).unwrap_or_else(|| "?".into());
        let majors = nr.get("majors_open").and_then(Value::as_u64).unwrap_or(0);
        let why = nr.get("why").and_then(Value::as_str);
        let summary = match verdict {
            "PASS" => format!("PASS: review {date} of export {main12}, majors_open 0"),
            "STALE" => format!("STALE: {} (review {date}, majors_open {majors})", why.unwrap_or("review behind export")),
            "UNKNOWN" => format!("UNKNOWN: {} (review {date} of export {main12}, majors_open {majors})", why.unwrap_or("export unread")),
            _ => format!("FAIL: {} (review {date} of export {main12}, majors_open {majors})", why.unwrap_or("naive review failed")),
        };
        let mut row = json!({
            "label": REVIEW_LABEL, "value": summary, "ok": nr["ok"], "basis": s(&nr, "basis"),
            "bar": REVIEW_BAR, "leg": true, "sweep": REVIEW_SWEEP,
        });
        if let Some(obj) = row.as_object_mut() {
            for k in [
                "verdict", "date", "export_main", "export_source", "majors_open", "minors_open",
                "matches_export_commit", "matches_export_source", "stale_vs_export",
            ] {
                obj.insert(k.into(), nr.get(k).cloned().unwrap_or(Value::Null));
            }
            if let Some(w) = why {
                obj.insert("why".into(), Value::from(w));
            }
        }
        row
    };

    let pub_flip = json!({
        "label": "public flip",
        "value": "owner's call",
        "ok": Value::Null,
        "basis": "not an automated gate; the owner flips public visibility once every gate passes",
        "bar": "the owner decides",
        "leg": true,
        "owner": true,
    });

    vec![ex_reading, nr_reading, pub_flip]
}

pub(crate) fn draw_export_summary(x: &Value) -> String {
    let verdict = x.get("verdict").and_then(Value::as_str).unwrap_or("UNKNOWN");
    let act = x.get("action").and_then(Value::as_str).unwrap_or("?");
    let src12 = x.get("last_exported_source").and_then(Value::as_str).map(|v| clip(v, 12)).unwrap_or_else(|| "none".into());
    let com12 = x.get("last_exported_commit").and_then(Value::as_str).map(|v| clip(v, 12)).unwrap_or_else(|| "none".into());
    let refs = x.get("refusals_n").and_then(Value::as_u64).unwrap_or(0);
    format!("{verdict} (action={act}, source {src12}, export {com12}, {refs} refusals)")
}

pub(crate) fn draw_naive_review_summary(x: &Value) -> String {
    let verdict = x.get("verdict").and_then(Value::as_str).unwrap_or("UNKNOWN");
    let date = x.get("date").and_then(Value::as_str).unwrap_or("?");
    let main12 = x.get("export_main").and_then(Value::as_str).map(|v| clip(v, 12)).unwrap_or_else(|| "?".into());
    let majors = x.get("majors_open").and_then(Value::as_u64).unwrap_or(0);
    format!("{verdict} ({date}, export {main12}, majors_open {majors})")
}

#[cfg(test)]
mod tests {
    use crate::backing::PageData;
    use crate::console_board::{CONFIG_FILE, ConsoleBoard, ConsoleSources};
    use crate::http::{Console, DomainWrite, WriteError, WriteOutcome};
    use crate::listen::ListenerKind;
    use crate::settings::ConsoleSettings;
    use serde_json::{json, Value};
    use std::io::Cursor;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;


    struct NoWriter;
    impl DomainWrite for NoWriter {
        fn write(&self, path: &str, _payload: Value) -> Result<WriteOutcome, WriteError> {
            Err(WriteError::unknown(format!("{path} unbound in test")))
        }
    }

    struct MemStream {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }
    impl std::io::Read for MemStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }
    impl std::io::Write for MemStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("g5b-g9-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn ok_health() -> PageData {
        let facts = json!({
            "status": "ok",
            "gauges": {
                "uptime_s": 100, "hook_p50_ms": 2.0, "hook_p95_ms": 10.0, "hook_samples": 1,
                "unanswered_calls": 0, "refused_calls": 0, "total_calls": 1
            },
            "bars": {}, "reasons": [], "notes": []
        });
        PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() }
    }

    fn plant_gate9(root: &Path, live_release: Option<&str>) -> ConsoleSources {
        let g = root.join("global");
        let journal = root.join("journal");
        let ps = root.join("proc/self");
        put(&g.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(&ps.join("stat"), "4242 (fleetd) S 1 4242");
        put(&ps.join("status"), "Name:\tfleetd\nRssAnon:\t 2048 kB\n");
        if let Some(rel) = live_release {
            std::os::unix::fs::symlink(
                format!("/x/artifacts/fleet/runtime/releases/{rel}/bin/fleetd"),
                ps.join("exe"),
            )
            .unwrap();
        }
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-14",
                "base_main": "abc1234",
                "gates": [{
                    "gate": 9,
                    "name": "clean public copy",
                    "verdict": "PARTIAL",
                    "measured": "m",
                    "items": 2,
                    "a_main": 0,
                    "a_lanes": 0,
                    "b": 0,
                    "c": 0,
                    "unclassified": 0,
                    "tips": []
                }]
            })
            .to_string(),
        );
        ConsoleSources {
            global: g,
            proc_root: root.join("proc"),
            proc_self: ps,
            cgroup_root: root.join("cg"),
            home: Some(root.join("home")),
        }
    }

    fn gate9_readings(facts: &Value) -> Vec<Value> {
        facts["gates"]["rows"]
            .as_array()
            .expect("gates.rows array")
            .iter()
            .find(|r| r["gate"] == json!(9))
            .expect("gate 9 row")["readings"]
            .as_array()
            .expect("gate 9 readings")
            .clone()
    }

    fn find_reading<'a>(readings: &'a [Value], label: &str) -> &'a Value {
        readings
            .iter()
            .find(|r| r["label"] == json!(label))
            .unwrap_or_else(|| panic!("missing reading {label:?} in {readings:?}"))
    }

    fn http_get(console: &Console, path: &str) -> (u16, String) {
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:7433\r\nCookie: fleet_owner=owner\r\n\r\n");
        let mut s = MemStream { input: Cursor::new(req.into_bytes()), output: Vec::new() };
        console
            .handle_stream(&mut s, IpAddr::V4(Ipv4Addr::LOCALHOST), ListenerKind::Loopback)
            .unwrap();
        let raw = String::from_utf8_lossy(&s.output).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (status, body.to_owned())
    }

    #[test]
    fn gate9_pass_through_http_endpoint_and_html() {
        let root = tmp("http-pass");
        let cand = "1111111111111111111111111111111111111111";
        let export_commit = "2222222222222222222222222222222222222222";
        let g = root.join("global");
        let journal = root.join("journal");
        put(&g.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-14",
                "base_main": "abc1234",
                "gates": [{
                    "gate": 9, "name": "clean public copy", "verdict": "PARTIAL", "measured": "m",
                    "items": 2, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []
                }]
            })
            .to_string(),
        );
        put(
            &g.join("settings.json"),
            &json!({
                "export.follow_enabled": true,
                "bones.goal.candidate": cand,
                "bones.goal.naive_review_file": "{global}/artifacts/clean/naive-review.json"
            })
            .to_string(),
        );
        put(
            &g.join(".state/export-follow/last-decision.json"),
            &json!({
                "action": "exported",
                "at": 1797200000u64,
                "why": "exported 111111111111 into /tmp/clean.git",
                "source": cand
            })
            .to_string(),
        );
        put(
            &g.join(".state/export-follow/state.json"),
            &json!({
                "last_exported_source": cand,
                "last_exported_commit": export_commit,
                "last_exported_at": 1797200000u64,
                "last_file_count": 412,
                "last_target": "/tmp/clean.git",
                "last_refused_source": null,
                "last_refused_at": null,
                "last_refusals": []
            })
            .to_string(),
        );
        put(
            &g.join("artifacts/clean/naive-review.json"),
            &json!({
                "agent_loop": {
                    "date": "2026-12-14",
                    "export": {
                        "at": "2026-12-14 01:00Z",
                        "files": 412,
                        "main": &export_commit[..12],
                        "source": &cand[..12]
                    },
                    "checks": [{"check": "f: LICENSE ships (AGPL-3.0)", "major": true, "ok": true, "detail": "ok"}],
                    "findings": [],
                    "majors_open": 0,
                    "minors_open": 0
                },
                "owner": {}
            })
            .to_string(),
        );

        let c = Console::try_new(g.clone(), ConsoleSettings::default(), None, Arc::new(crate::signed::SignedIn), Arc::new(NoWriter))
            .unwrap()
            .with_global_root(g.clone());

        let (status, body) = http_get(&c, "/progress?format=json");
        assert_eq!(status, 200, "{body}");
        let doc: Value = serde_json::from_str(&body).unwrap();
        let data = &doc["data"];
        assert_eq!(data["export"]["verdict"], json!("PASS"), "{}", data["export"]);
        assert_eq!(data["export"]["ok"], json!(true), "{}", data["export"]);
        assert_eq!(data["naive_review"]["verdict"], json!("PASS"), "{}", data["naive_review"]);
        assert_eq!(data["naive_review"]["ok"], json!(true), "{}", data["naive_review"]);

        let rs = gate9_readings(data);
        assert!(
            !body.contains("needs the network"),
            "placeholder text must be gone: {rs:?}"
        );
        let ex_r = find_reading(&rs, "export follow");
        assert_eq!(ex_r["ok"], json!(true), "{ex_r}");
        let nr_r = find_reading(&rs, "naive-agent review");
        assert_eq!(nr_r["ok"], json!(true), "{nr_r}");
        let pub_r = find_reading(&rs, "public flip");
        assert_eq!(pub_r["value"], json!("owner's call"), "{pub_r}");
        assert!(pub_r["ok"].is_null(), "{pub_r}");

        let (status_html, html) = http_get(&c, "/progress?tab=readings");
        assert_eq!(status_html, 200, "{html}");
        assert!(html.contains("export follow") && html.contains("naive review"), "{html}");
        assert!(html.contains("PASS"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate9_export_follow_off_and_refusals_and_stale_fail_closed() {
        let root = tmp("fail-closed");
        let rel = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let export_commit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let src = plant_gate9(&root, Some(rel));

        // 1) action == "off" + empty state.json + old naive-review.json -> both legs FAIL.
        put(
            &src.global.join(".state/export-follow/last-decision.json"),
            &json!({"action": "off", "at": 1797200000u64, "why": "export.follow_enabled is not true"}).to_string(),
        );
        put(&src.global.join(".state/export-follow/state.json"), "{}");
        put(
            &src.global.join("artifacts/fleet/naive-review.json"),
            &json!({
                "agent_loop": {
                    "date": "2026-11-28",
                    "export": {"main": "cccccccccccc", "source": "dddddddddddd"},
                    "majors_open": 0
                }
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(src.clone(), false);
        let d = Value::Object(board.read(&ok_health(), None).facts);
        let rs = gate9_readings(&d);
        assert_eq!(find_reading(&rs, "export follow")["ok"], json!(false), "{rs:?}");
        assert_eq!(find_reading(&rs, "naive-agent review")["ok"], json!(false), "{rs:?}");

        // 2) Refusals recorded in state.json -> Leg 1 FAIL.
        put(
            &src.global.join("settings.json"),
            &json!({"export.follow_enabled": true}).to_string(),
        );
        put(
            &src.global.join(".state/export-follow/last-decision.json"),
            &json!({"action": "refused", "at": 1797200010u64, "why": "1 path refused"}).to_string(),
        );
        put(
            &src.global.join(".state/export-follow/state.json"),
            &json!({
                "last_exported_source": rel,
                "last_exported_commit": export_commit,
                "last_exported_at": 1797200000u64,
                "last_file_count": 300,
                "last_refused_source": rel,
                "last_refused_at": 1797200010u64,
                "last_refusals": ["SECRET_PATTERN: sample.txt:1"]
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        let rs = gate9_readings(&d);
        assert_eq!(find_reading(&rs, "export follow")["ok"], json!(false), "{rs:?}");
        assert_eq!(d["export"]["refusals_n"], json!(1), "{}", d["export"]);

        // 3) Stale exported source vs live release -> Leg 1 STALE (ok: false).
        put(
            &src.global.join(".state/export-follow/last-decision.json"),
            &json!({"action": "none", "at": 1797200020u64, "why": "already exported"}).to_string(),
        );
        put(
            &src.global.join(".state/export-follow/state.json"),
            &json!({
                "last_exported_source": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                "last_exported_commit": export_commit,
                "last_exported_at": 1797200020u64,
                "last_file_count": 300,
                "last_refusals": []
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["export"]["verdict"], json!("STALE"), "{}", d["export"]);
        assert_eq!(d["export"]["ok"], json!(false), "{}", d["export"]);

        // 4) settings.json explicitly disabling follow_enabled fails even if last-decision was "exported".
        put(
            &src.global.join("settings.json"),
            &json!({"export.follow_enabled": false}).to_string(),
        );
        put(
            &src.global.join(".state/export-follow/last-decision.json"),
            &json!({"action": "exported", "at": 1797200020u64, "why": "exported"}).to_string(),
        );
        put(
            &src.global.join(".state/export-follow/state.json"),
            &json!({
                "last_exported_source": rel,
                "last_exported_commit": export_commit,
                "last_exported_at": 1797200020u64,
                "last_file_count": 300,
                "last_refusals": []
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["export"]["verdict"], json!("FAIL"), "{}", d["export"]);
        assert_eq!(d["export"]["ok"], json!(false), "{}", d["export"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate9_naive_review_majors_and_stale_commit_fail_closed() {
        let root = tmp("review-fail");
        let rel = "1234567890abcdef1234567890abcdef12345678";
        let exp_commit = "fedcba0987654321fedcba0987654321fedcba09";
        let src = plant_gate9(&root, Some(rel));
        put(
            &src.global.join("settings.json"),
            &json!({"export.follow_enabled": true}).to_string(),
        );
        put(
            &src.global.join(".state/export-follow/last-decision.json"),
            &json!({"action": "none", "at": 1797200000u64, "why": "already current"}).to_string(),
        );
        put(
            &src.global.join(".state/export-follow/state.json"),
            &json!({
                "last_exported_source": rel,
                "last_exported_commit": exp_commit,
                "last_exported_at": 1797200000u64,
                "last_file_count": 500,
                "last_refusals": []
            })
            .to_string(),
        );

        let board = ConsoleBoard::new(src.clone(), false);

        // Case A: majors_open > 0 -> FAIL.
        put(
            &src.global.join("artifacts/fleet/naive-review.json"),
            &json!({
                "agent_loop": {
                    "date": "2026-12-14",
                    "export": {"main": &exp_commit[..12], "source": &rel[..12]},
                    "majors_open": 2
                }
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["export"]["ok"], json!(true), "{}", d["export"]);
        assert_eq!(d["naive_review"]["verdict"], json!("FAIL"), "{}", d["naive_review"]);
        assert_eq!(d["naive_review"]["ok"], json!(false), "{}", d["naive_review"]);

        // Case B: majors_open == 0 but checks contains a failed major check -> FAIL.
        put(
            &src.global.join("artifacts/fleet/naive-review.json"),
            &json!({
                "agent_loop": {
                    "date": "2026-12-14",
                    "export": {"main": &exp_commit[..12], "source": &rel[..12]},
                    "checks": [{"check": "f: LICENSE ships (AGPL-3.0)", "major": true, "ok": false, "detail": "missing"}],
                    "majors_open": 0
                }
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["naive_review"]["verdict"], json!("FAIL"), "{}", d["naive_review"]);
        assert_eq!(d["naive_review"]["ok"], json!(false), "{}", d["naive_review"]);

        // Case C: majors_open == 0 but export.main mismatches last_exported_commit -> STALE.
        put(
            &src.global.join("artifacts/fleet/naive-review.json"),
            &json!({
                "agent_loop": {
                    "date": "2026-12-14",
                    "export": {"main": "999999999999", "source": &rel[..12]},
                    "majors_open": 0
                }
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["naive_review"]["verdict"], json!("STALE"), "{}", d["naive_review"]);
        assert_eq!(d["naive_review"]["ok"], json!(false), "{}", d["naive_review"]);

        // Case D: majors_open == 0, export.main matches, but export.source mismatches -> STALE.
        put(
            &src.global.join("artifacts/fleet/naive-review.json"),
            &json!({
                "agent_loop": {
                    "date": "2026-12-14",
                    "export": {"main": &exp_commit[..12], "source": "000000000000"},
                    "majors_open": 0
                }
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["naive_review"]["verdict"], json!("STALE"), "{}", d["naive_review"]);
        assert_eq!(d["naive_review"]["ok"], json!(false), "{}", d["naive_review"]);

        // Case E: majors_open == 0 and matching export.main/source -> PASS.
        put(
            &src.global.join("artifacts/fleet/naive-review.json"),
            &json!({
                "agent_loop": {
                    "date": "2026-12-14",
                    "export": {"main": &exp_commit[..12], "source": &rel[..12]},
                    "majors_open": 0
                }
            })
            .to_string(),
        );
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["naive_review"]["verdict"], json!("PASS"), "{}", d["naive_review"]);
        assert_eq!(d["naive_review"]["ok"], json!(true), "{}", d["naive_review"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate9_missing_corrupt_and_symlink_fail_closed_unknown() {
        let root = tmp("unknown");
        let rel = "abcdef0123456789abcdef0123456789abcdef01";
        let src = plant_gate9(&root, Some(rel));
        let board = ConsoleBoard::new(src.clone(), false);

        // Missing files -> UNKNOWN (value null, ok null).
        let d = Value::Object(board.read(&ok_health(), None).facts);
        let rs = gate9_readings(&d);
        let ex_r = find_reading(&rs, "export follow");
        let nr_r = find_reading(&rs, "naive-agent review");
        assert!(ex_r["value"].is_null() && ex_r["ok"].is_null(), "{ex_r}");
        assert!(nr_r["value"].is_null() && nr_r["ok"].is_null(), "{nr_r}");

        // Corrupt JSON -> UNKNOWN.
        put(&src.global.join(".state/export-follow/last-decision.json"), "{not json");
        put(&src.global.join("artifacts/fleet/naive-review.json"), "{not json");
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["export"]["state"], json!("UNKNOWN"), "{}", d["export"]);
        assert_eq!(d["naive_review"]["state"], json!("UNKNOWN"), "{}", d["naive_review"]);

        // Symlink -> rejected by read_no_follow -> UNKNOWN.
        let real_target = root.join("real.json");
        put(&real_target, &json!({"action": "exported", "at": 1797200000u64}).to_string());
        let dec_path = src.global.join(".state/export-follow/last-decision.json");
        std::fs::remove_file(&dec_path).unwrap();
        std::os::unix::fs::symlink(&real_target, &dec_path).unwrap();
        let nr_path = src.global.join("artifacts/fleet/naive-review.json");
        std::fs::remove_file(&nr_path).unwrap();
        std::os::unix::fs::symlink(&real_target, &nr_path).unwrap();
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["export"]["state"], json!("UNKNOWN"), "{}", d["export"]);
        assert_eq!(d["naive_review"]["state"], json!("UNKNOWN"), "{}", d["naive_review"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate9_fab_home_precedence_over_global_fallback() {
        let root = tmp("fabhome");
        let rel = "3333333333333333333333333333333333333333";
        let exp_commit = "4444444444444444444444444444444444444444";
        let home = root.join("userhome");
        let fleet_global = home.join(".fleet/_global");
        let fab_state = home.join(".fab/_global/.state/export-follow");
        let fleet_state = fleet_global.join(".state/export-follow");
        let journal = root.join("journal");
        let ps = root.join("proc/self");

        put(&fleet_global.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(&ps.join("stat"), "4242 (fleetd) S 1 4242");
        put(&ps.join("status"), "Name:\tfleetd\nRssAnon:\t 2048 kB\n");
        std::os::unix::fs::symlink(
            format!("/x/artifacts/fleet/runtime/releases/{rel}/bin/fleetd"),
            ps.join("exe"),
        )
        .unwrap();
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md", "measured": "12-14", "base_main": "abc1234",
                "gates": [{
                    "gate": 9, "name": "clean public copy", "verdict": "PARTIAL", "measured": "m",
                    "items": 2, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []
                }]
            })
            .to_string(),
        );
        put(&fleet_global.join("settings.json"), &json!({"export.follow_enabled": true}).to_string());
        // Stale/off record under ~/.fleet/_global/.state/export-follow:
        put(
            &fleet_state.join("last-decision.json"),
            &json!({"action": "off", "at": 1797190000u64, "why": "older off"}).to_string(),
        );
        put(&fleet_state.join("state.json"), "{}");
        // Fresh PASS record under ~/.fab/_global/.state/export-follow (must take precedence):
        put(
            &fab_state.join("last-decision.json"),
            &json!({"action": "exported", "at": 1797200000u64, "why": "exported"}).to_string(),
        );
        put(
            &fab_state.join("state.json"),
            &json!({
                "last_exported_source": rel,
                "last_exported_commit": exp_commit,
                "last_exported_at": 1797200000u64,
                "last_file_count": 200,
                "last_refusals": []
            })
            .to_string(),
        );

        let src = ConsoleSources {
            global: fleet_global,
            proc_root: root.join("proc"),
            proc_self: ps,
            cgroup_root: root.join("cg"),
            home: Some(home),
        };
        let board = ConsoleBoard::new(src, false);
        let d = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d["export"]["verdict"], json!("PASS"), "{}", d["export"]);
        assert_eq!(d["export"]["ok"], json!(true), "{}", d["export"]);

        // Removing ~/.fab state falls back to ~/.fleet/_global/.state/export-follow (which has action=off).
        std::fs::remove_dir_all(&fab_state).unwrap();
        let d2 = Value::Object(board.read(&ok_health(), None).facts);
        assert_eq!(d2["export"]["verdict"], json!("FAIL"), "{}", d2["export"]);
        assert_eq!(d2["export"]["action"], json!("off"), "{}", d2["export"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn export_max_commits_behind_allows_bounded_commit_lag_without_subprocesses() {
        let root = tmp("commits-behind");
        let c_new = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let c_prev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let c_old = "cccccccccccccccccccccccccccccccccccccccc";
        let exp_commit = "dddddddddddddddddddddddddddddddddddddddd";
        let global = root.join("global");
        let state_dir = global.join(".state/export-follow");
        put(&state_dir.join("last-decision.json"), &json!({"action": "exported", "at": 1797200000u64}).to_string());
        put(
            &state_dir.join("state.json"),
            &json!({
                "last_exported_source": c_prev,
                "last_exported_commit": exp_commit,
                "last_exported_at": 1797200000u64,
                "last_file_count": 100,
                "last_refusals": []
            })
            .to_string(),
        );
        let src = plant_gate9(&root, None);
        let recent = vec![c_new.to_owned(), c_prev.to_owned(), c_old.to_owned()];

        // Default (0 commits behind allowed): 1 commit behind reads STALE.
        put(&global.join("settings.json"), &json!({"export.follow_enabled": true}).to_string());
        let (ex0, _) = super::read_gate9(&src, None, None, Some(c_new), Some(c_new), &recent, 1797200100.0);
        assert_eq!(ex0["verdict"], json!("STALE"), "{ex0}");

        // bones.goal.export_max_commits_behind = 1: 1 commit behind reads PASS.
        put(
            &global.join("settings.json"),
            &json!({"export.follow_enabled": true, "bones.goal.export_max_commits_behind": 1}).to_string(),
        );
        let (ex1, _) = super::read_gate9(&src, None, None, Some(c_new), Some(c_new), &recent, 1797200100.0);
        assert_eq!(ex1["verdict"], json!("PASS"), "{ex1}");
        assert_eq!(ex1["commits_behind"], json!(1), "{ex1}");

        // Export at c_old (2 commits behind) still reads STALE under limit 1.
        put(
            &state_dir.join("state.json"),
            &json!({
                "last_exported_source": c_old,
                "last_exported_commit": exp_commit,
                "last_exported_at": 1797200000u64,
                "last_file_count": 100,
                "last_refusals": []
            })
            .to_string(),
        );
        let (ex2, _) = super::read_gate9(&src, None, None, Some(c_new), Some(c_new), &recent, 1797200100.0);
        assert_eq!(ex2["verdict"], json!("STALE"), "{ex2}");
        assert_eq!(ex2["commits_behind"], json!(2), "{ex2}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// While the release follower holds a new live release behind its post-flip watch, the export's target is the newest
    /// release whose watch passed; once the watch is over, or its bound is past, the target is the live release again.
    #[test]
    fn export_target_is_the_newest_passed_release_while_a_flip_or_watch_is_open() {
        let root = tmp("open-watch");
        let live = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let passed = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let older = "cccccccccccccccccccccccccccccccccccccccc";
        let commit = "dddddddddddddddddddddddddddddddddddddddd";
        let src = plant_gate9(&root, None);
        let estate = root.join("estate");
        put(
            &src.global.join("settings.json"),
            &json!({"export.follow_enabled": true, "release.follow.estate_root": estate, "release.follow.watch_s": 1200}).to_string(),
        );
        let exported = |source: &str| {
            put(
                &src.global.join(".state/export-follow/state.json"),
                &json!({"last_exported_source": source, "last_exported_commit": commit, "last_exported_at": 9_000u64,
                    "last_file_count": 100, "last_refusals": []})
                .to_string(),
            );
        };
        let wrote = |row: Value| put(&src.global.join(".state/export-follow/last-decision.json"), &row.to_string());
        // The export follow names the release it waits with when the open hold is all it waits for.
        let decided = |action: &str| match action {
            "deferred" => wrote(json!({"action": action, "at": 10_100u64, "why": "held", "held_current": passed})),
            _ => wrote(json!({"action": action, "at": 10_100u64, "why": "held"})),
        };
        let ended = |sha: &str, at: u64, outcome: &str| json!({"sha": sha, "armed_at": at - 1200, "ended_at": at, "outcome": outcome});
        let state = |watch: Value, tried: Value, ends: Vec<Value>| {
            put(
                &estate.join("follow-state.json"),
                &json!({"watch": watch, "tried": tried, "watch_ends": ends}).to_string(),
            );
        };
        let read = |now: f64| super::read_gate9(&src, None, None, Some(live), Some(live), &[], now).0;
        let ends = || vec![ended(older, 7_000, "passed"), ended(passed, 8_000, "passed")];
        let watch = json!({"sha": live, "armed_at": 10_000u64});
        exported(passed);
        decided("deferred");

        // An open watch on the live release: the export of the newest passed release is current.
        state(watch.clone(), json!([]), ends());
        let ex = read(10_200.0);
        assert_eq!(ex["verdict"], json!("PASS"), "{ex}");
        assert_eq!(ex["target_sha"], json!(passed), "{ex}");
        assert_eq!(ex["held_release"], json!(live), "{ex}");
        // A pass that ran before the flip recorded no deferral: the same target holds.
        decided("none");
        assert_eq!(read(10_200.0)["verdict"], json!("PASS"));
        decided("deferred");

        // A pass put off for any other reason is red, the hold open or not: the export's own trouble must show.
        for why in ["fleet settings unreadable: parse error", "release follow state unreadable (io)", "waiting for HARM-1"] {
            wrote(json!({"action": "deferred", "at": 10_100u64, "why": why}));
            let ex = read(10_200.0);
            assert_eq!(ex["ok"], json!(false), "{why}: {ex}");
            assert!(ex["why"].as_str().unwrap().contains(why), "{ex}");
        }
        wrote(json!({"action": "deferred", "at": 10_100u64, "why": "held", "held_current": older}));
        assert_eq!(read(10_200.0)["ok"], json!(false), "it waited with another release than the one owed");
        decided("deferred");
        // A hold that starts in the future is a clock or a record gone wrong.
        assert_eq!(read(9_000.0)["ok"], json!(false));

        // The export of an older passed release is behind, watch or not.
        exported(older);
        assert_eq!(read(10_200.0)["ok"], json!(false));
        exported(passed);
        // A later watch of the same release that was cut, or a release marked tried, is no target.
        state(watch.clone(), json!([]), [ends(), vec![ended(passed, 9_000, "cut")]].concat());
        assert_eq!(read(10_200.0)["ok"], json!(false));
        state(watch.clone(), json!([passed]), ends());
        assert_eq!(read(10_200.0)["ok"], json!(false));
        // A refusal is red whatever the follower holds.
        state(watch.clone(), json!([]), ends());
        decided("refused");
        assert_eq!(read(10_200.0)["ok"], json!(false));
        decided("deferred");
        // A watch no follower closes stops excusing the lag at twice its window.
        assert_eq!(read(12_401.0)["ok"], json!(false));
        // A watch on another release, an ended watch and an unreadable record excuse nothing.
        state(json!({"sha": older, "armed_at": 10_000u64}), json!([]), ends());
        assert_eq!(read(10_200.0)["ok"], json!(false));
        state(Value::Null, json!([]), ends());
        assert_eq!(read(10_200.0)["ok"], json!(false));
        put(&estate.join("follow-state.json"), "{not json");
        assert_eq!(read(10_200.0)["ok"], json!(false));

        // An activation to the live release holds it before its watch is armed, within the same bound.
        state(Value::Null, json!([]), ends());
        put(&estate.join("follow-activation.json"), &json!({"from": passed, "to": live, "at": 10_000u64}).to_string());
        assert_eq!(read(10_100.0)["verdict"], json!("PASS"));
        assert_eq!(read(12_401.0)["ok"], json!(false));
        put(&estate.join("follow-activation.json"), "null");
        assert_eq!(read(10_100.0)["ok"], json!(false));
        let _ = std::fs::remove_dir_all(&root);
    }
}
