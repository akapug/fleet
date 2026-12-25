//! Claude Code restores recently invoked `Skill` tool bodies in `invoked_skills` up to its budget, silently
//! dropping earlier skills, omitting skills read via `Read .../SKILL.md`, and omitting standing skills never
//! invoked in the session. Antigravity (`agy`) drops `read_file` skill bodies at `CHECKPOINT`; OpenCode and
//! Devin drop invoked/read skill bodies at compaction.
//!
//! This module renders one bounded line for the compaction carry naming every skill in use before the compaction
//! and every standing skill from `skills.front` that is not already restored in `invoked_skills`, together with
//! how to reload it.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

const SKILLS_FRONT_KEY: &str = "skills.front";
const SKILLS_HUB_DIR: &str = "skills-hub";
/// Bounded tail read through `crate::transcript_tail` (progressive 1 MiB -> 4 MiB -> 16 MiB expansion stops
/// once two compaction boundaries fit, avoiding 16 MiB reads on every SessionStart(compact)).
const INITIAL_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 16 * 1024 * 1024;
/// Hard byte cap on the emitted one-line skills pointer so it never crowds owner words.
const MAX_LINE_BYTES: usize = 600;
const MAX_SKILLS_PER_LIST: usize = 24;

fn progressive_windows(max_bytes: u64) -> Vec<u64> {
    if max_bytes == 0 {
        return Vec::new();
    }
    let mut windows = Vec::with_capacity(4);
    let mut step = INITIAL_SCAN_BYTES.min(max_bytes);
    loop {
        if windows.last().copied() != Some(step) {
            windows.push(step);
        }
        if step >= max_bytes {
            break;
        }
        step = step.saturating_mul(4).min(max_bytes);
    }
    windows
}

fn valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
}

fn push_unique(list: &mut Vec<String>, name: &str) {
    if valid_skill_name(name) && !list.iter().any(|existing| existing == name) {
        list.push(name.to_string());
    }
}

fn skill_exists_in_hub(global_dir: &Path, name: &str) -> bool {
    if !valid_skill_name(name) || name.contains(':') {
        return false;
    }
    fs::metadata(global_dir.join(SKILLS_HUB_DIR).join(name).join("SKILL.md"))
        .is_ok_and(|m| m.is_file())
}

/// Standing skills configured via `skills.front` (live `settings.json`, else loaded `settings`, else catalog default)
/// whose `SKILL.md` exists under `<global_dir>/skills-hub/<name>/SKILL.md`.
pub(crate) fn standing_skills(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Vec<String> {
    let raw = super::live_settings_doc(global_dir)
        .and_then(|doc| doc.get(SKILLS_FRONT_KEY).cloned())
        .or_else(|| settings.get(SKILLS_FRONT_KEY).cloned())
        .or_else(|| crate::facts::catalog_default(SKILLS_FRONT_KEY).cloned());
    let Some(items) = raw.and_then(|v| v.as_array().cloned()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(name) = item.as_str().map(str::trim) {
            if skill_exists_in_hub(global_dir, name) {
                push_unique(&mut out, name);
            }
        }
    }
    out
}

fn tail_lines(tail: &crate::transcript_tail::TailRead) -> &[u8] {
    let raw = tail.as_slice();
    if !tail.truncated {
        return raw;
    }
    match raw.iter().position(|&b| b == b'\n') {
        Some(pos) => &raw[pos + 1..],
        None => &[],
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn skill_name_from_path(path: &str) -> Option<&str> {
    let trimmed = path.trim();
    let prefix = trimmed.strip_suffix("/SKILL.md")?;
    let name = prefix.rsplit('/').next()?;
    valid_skill_name(name).then_some(name)
}

fn skill_name_from_hub_path(path: &str) -> Option<&str> {
    let trimmed = path.trim().trim_matches('"').trim();
    let prefix = trimmed.strip_suffix("/SKILL.md")?;
    let slash = prefix.rfind('/')?;
    let name = &prefix[slash + 1..];
    let parent = &prefix[..slash];
    ((parent.ends_with("/skills-hub")
        || parent.ends_with("/skills")
        || parent == "skills-hub"
        || parent == "skills")
        && valid_skill_name(name))
    .then_some(name)
}

fn extract_agy_tool_call_skills(rec: &Value, out: &mut Vec<String>) {
    let Some(calls) = rec.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    for tc in calls {
        let Some(tname) = tc.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(args) = tc.get("args").and_then(Value::as_object) else {
            continue;
        };
        if matches!(tname, "read_file" | "Read") {
            let fp = args
                .get("Path")
                .or_else(|| args.get("path"))
                .or_else(|| args.get("file_path"))
                .or_else(|| args.get("filePath"))
                .and_then(Value::as_str);
            if let Some(sk) = fp.and_then(skill_name_from_hub_path) {
                push_unique(out, sk);
            }
        } else if matches!(tname, "Skill" | "skill") {
            let sk = args
                .get("skill")
                .or_else(|| args.get("name"))
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_matches('"').trim());
            if let Some(sk) = sk {
                push_unique(out, sk);
            }
        }
    }
}

fn extract_command_names(text: &str, global_dir: &Path, out: &mut Vec<String>) {
    let mut rest = text;
    while let Some(open) = rest.find("<command-name>") {
        let after_open = &rest[open + "<command-name>".len()..];
        let Some(close) = after_open.find("</command-name>") else {
            break;
        };
        let raw = after_open[..close].trim().trim_start_matches('/');
        if skill_exists_in_hub(global_dir, raw) {
            push_unique(out, raw);
        }
        rest = &after_open[close + "</command-name>".len()..];
    }
}

/// Scan the tail of a Claude Code `.jsonl` transcript (reusing `crate::transcript_tail`) for:
/// - `used_before`: skills active in the span before the latest `compact_boundary` (prior `invoked_skills`,
///   `Skill` tool calls, `Read`/`read_file` of `.../SKILL.md`, and hub `<command-name>` invocations);
/// - `restored_after`: skills present in `invoked_skills` attachment(s) after the latest `compact_boundary`.
pub(crate) fn scan_claude_transcript(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    scan_bytes: u64,
) -> (Vec<String>, HashSet<String>) {
    if transcript.is_empty() || scan_bytes == 0 {
        return (Vec::new(), HashSet::new());
    }
    let path = Path::new(transcript);
    for win in progressive_windows(scan_bytes) {
        let Ok(tail) = crate::transcript_tail::read_tail(path, win, settings) else {
            return (Vec::new(), HashSet::new());
        };
        let mut prev_span: Vec<String> = Vec::new();
        let mut cur_span: Vec<String> = Vec::new();
        let mut cur_restored: HashSet<String> = HashSet::new();
        let mut boundary_count = 0usize;

        for line in tail_lines(&tail).split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let interesting = contains_bytes(line, b"compact_boundary")
                || contains_bytes(line, b"invoked_skills")
                || contains_bytes(line, b"\"Skill\"")
                || contains_bytes(line, b"SKILL.md")
                || contains_bytes(line, b"<command-name>");
            if !interesting {
                continue;
            }
            let Ok(rec) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
            if rtype == "system" && rec.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
                prev_span = std::mem::take(&mut cur_span);
                cur_restored.clear();
                boundary_count += 1;
                continue;
            }
            if rtype == "attachment" {
                let Some(att) = rec.get("attachment").and_then(Value::as_object) else {
                    continue;
                };
                if att.get("type").and_then(Value::as_str) == Some("invoked_skills") {
                    if let Some(skills) = att.get("skills").and_then(Value::as_array) {
                        for s in skills {
                            let name = s
                                .as_object()
                                .and_then(|o| o.get("name"))
                                .and_then(Value::as_str)
                                .or_else(|| s.as_str())
                                .map(str::trim);
                            if let Some(name) = name.filter(|n| valid_skill_name(n)) {
                                cur_restored.insert(name.to_string());
                                push_unique(&mut cur_span, name);
                            }
                        }
                    }
                }
                continue;
            }
            let Some(content) = rec.get("message").and_then(|m| m.get("content")) else {
                continue;
            };
            if let Some(blocks) = content.as_array() {
                for blk in blocks {
                    if blk.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let tname = blk.get("name").and_then(Value::as_str).unwrap_or("");
                    let Some(input) = blk.get("input").and_then(Value::as_object) else {
                        continue;
                    };
                    if tname == "Skill" {
                        let sk = input
                            .get("skill")
                            .or_else(|| input.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim);
                        if let Some(sk) = sk {
                            push_unique(&mut cur_span, sk);
                        }
                    } else if matches!(tname, "Read" | "read_file") {
                        let fp = input
                            .get("file_path")
                            .or_else(|| input.get("Path"))
                            .and_then(Value::as_str);
                        if let Some(sk) = fp.and_then(skill_name_from_path) {
                            push_unique(&mut cur_span, sk);
                        }
                    }
                }
            } else if let Some(text) = content.as_str() {
                if text.contains("<command-name>") {
                    extract_command_names(text, global_dir, &mut cur_span);
                }
            }
        }

        if !tail.truncated || boundary_count >= 2 || win >= scan_bytes {
            return if boundary_count > 0 {
                (prev_span, cur_restored)
            } else {
                (cur_span, HashSet::new())
            };
        }
    }
    (Vec::new(), HashSet::new())
}

/// Scan the tail of an Antigravity (`agy`) `transcript.jsonl` (reusing `crate::transcript_tail`) for skills read
/// via `PLANNER_RESPONSE` `read_file` tool calls (`.../SKILL.md`) in the span immediately before `checkpoint_step`
/// (ignoring `SYSTEM_MESSAGE`, `GENERIC` tool outputs, and `run_command` arguments).
pub(crate) fn scan_agy_transcript(
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    checkpoint_step: i64,
    scan_bytes: u64,
) -> Vec<String> {
    if transcript.is_empty() || scan_bytes == 0 {
        return Vec::new();
    }
    let path = Path::new(transcript);
    for win in progressive_windows(scan_bytes) {
        let Ok(tail) = crate::transcript_tail::read_tail(path, win, settings) else {
            return Vec::new();
        };
        let mut prev_span: Vec<String> = Vec::new();
        let mut cur_span: Vec<String> = Vec::new();
        let mut checkpoint_count = 0usize;
        let mut hit_target = false;

        for line in tail_lines(&tail).split(|&b| b == b'\n') {
            if line.is_empty()
                || (!contains_bytes(line, b"CHECKPOINT")
                    && !contains_bytes(line, b"SKILL.md")
                    && !contains_bytes(line, b"\"Skill\"")
                    && !contains_bytes(line, b"\"skill\""))
            {
                continue;
            }
            let Ok(rec) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
            if rtype == "CHECKPOINT" {
                prev_span = std::mem::take(&mut cur_span);
                checkpoint_count += 1;
                if rec.get("step_index").and_then(Value::as_i64) == Some(checkpoint_step) {
                    hit_target = true;
                    break;
                }
                continue;
            }
            if rtype == "PLANNER_RESPONSE" {
                extract_agy_tool_call_skills(&rec, &mut cur_span);
            }
        }

        if !tail.truncated || checkpoint_count >= 2 || win >= scan_bytes {
            return if hit_target || checkpoint_count > 0 {
                prev_span
            } else {
                cur_span
            };
        }
    }
    Vec::new()
}

fn join_capped(names: &[String], max_bytes: usize) -> String {
    let total = names.len().min(MAX_SKILLS_PER_LIST);
    let mut out = String::new();
    let mut shown = 0usize;
    for (idx, name) in names.iter().take(total).enumerate() {
        let sep = if idx == 0 { "" } else { ", " };
        let remaining = names.len().saturating_sub(idx + 1);
        let suffix_reserve = if remaining > 0 { format!(", +{remaining} more").len() } else { 0 };
        if out.len() + sep.len() + name.len() + suffix_reserve > max_bytes {
            break;
        }
        out.push_str(sep);
        out.push_str(name);
        shown += 1;
    }
    let omitted = names.len().saturating_sub(shown);
    if omitted > 0 {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&format!("+{omitted} more"));
    }
    out
}

fn format_line(global_dir: &Path, missing_used: &[String], missing_standing: &[String], agy: bool) -> String {
    if missing_used.is_empty() && missing_standing.is_empty() {
        return String::new();
    }
    let hub = global_dir.join(SKILLS_HUB_DIR);
    let how = if agy {
        format!("read {}/<name>/SKILL.md", hub.display())
    } else {
        format!("Skill tool or read {}/<name>/SKILL.md", hub.display())
    };
    let head = "SKILLS (reload if needed): ";
    let tail = format!(" ({how}).");
    let body_budget = MAX_LINE_BYTES.saturating_sub(head.len() + tail.len());
    if body_budget < 24 {
        return String::new();
    }
    let body = match (missing_used.is_empty(), missing_standing.is_empty()) {
        (false, false) => {
            let p1 = "used before compaction: ";
            let p2 = "; standing: ";
            let avail = body_budget.saturating_sub(p1.len() + p2.len());
            let used_budget = avail / 2;
            let u = join_capped(missing_used, used_budget.max(40));
            let s_budget = avail.saturating_sub(u.len());
            let s = join_capped(missing_standing, s_budget.max(40));
            format!("{p1}{u}{p2}{s}")
        }
        (false, true) => {
            let p1 = "used before compaction: ";
            let u = join_capped(missing_used, body_budget.saturating_sub(p1.len()));
            format!("{p1}{u}")
        }
        (true, false) => {
            let p2 = "standing: ";
            let s = join_capped(missing_standing, body_budget.saturating_sub(p2.len()));
            format!("{p2}{s}")
        }
        (true, true) => return String::new(),
    };
    format!("{head}{body}{tail}")
}

/// One-line post-compaction skills pointer for Claude Code, OpenCode, Devin, and other `SessionStart(compact)`
/// harnesses. Empty when every skill in use before and every standing skill is already restored in `invoked_skills`.
pub(crate) fn carry_line(global_dir: &Path, settings: &BTreeMap<String, Value>, transcript: &str) -> String {
    carry_line_with_used(global_dir, settings, transcript, &[])
}

/// Same as [`carry_line`], additionally merging harness-reported pre-compaction skill names (e.g., OpenCode's
/// `payload.used_skills` where the harness has no JSONL `transcript_path`).
pub(crate) fn carry_line_with_used(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    extra_used: &[String],
) -> String {
    let standing = standing_skills(global_dir, settings);
    let (mut used_before, restored_after) = scan_claude_transcript(global_dir, settings, transcript, MAX_SCAN_BYTES);
    for sk in extra_used {
        push_unique(&mut used_before, sk.trim());
    }
    let missing_used: Vec<String> = used_before
        .into_iter()
        .filter(|s| !restored_after.contains(s))
        .collect();
    let missing_used_set: HashSet<&str> = missing_used.iter().map(String::as_str).collect();
    let missing_standing: Vec<String> = standing
        .into_iter()
        .filter(|s| !restored_after.contains(s) && !missing_used_set.contains(s.as_str()))
        .collect();
    format_line(global_dir, &missing_used, &missing_standing, false)
}

/// One-line post-`CHECKPOINT` skills pointer for Antigravity (`agy`). Since `agy` drops `read_file` skill bodies
/// at `CHECKPOINT`, names every skill read before the checkpoint and every standing skill from `skills.front`.
pub(crate) fn carry_line_agy(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    checkpoint_step: i64,
) -> String {
    let standing = standing_skills(global_dir, settings);
    let used_before = scan_agy_transcript(settings, transcript, checkpoint_step, MAX_SCAN_BYTES);
    let used_set: HashSet<&str> = used_before.iter().map(String::as_str).collect();
    let missing_standing: Vec<String> = standing
        .into_iter()
        .filter(|s| !used_set.contains(s.as_str()))
        .collect();
    format_line(global_dir, &used_before, &missing_standing, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("fleetd-hooks-skills-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_hub(global: &Path, names: &[&str]) {
        for name in names {
            let dir = global.join("skills-hub").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("# {name}\n")).unwrap();
        }
    }

    // danger: lost-data: post-compaction carry silently loses skills dropped by Claude's invoked_skills cap, Read SKILL.md skills, and standing skills
    #[test]
    fn claude_carry_names_dropped_read_and_standing_skills_and_omits_already_restored() {
        let dir = scratch("claude-dropped");
        seed_hub(&dir, &["away", "commonsense", "generalize", "learn", "meld", "read-only-skill", "fix"]);
        let tr = dir.join("sess.jsonl");
        let lines = [
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"learn"}}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"fix"}}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path": dir.join("skills-hub/read-only-skill/SKILL.md").to_string_lossy()}}]}}),
            json!({"type":"user","message":{"content":"<command-name>/compact</command-name>"}}),
            json!({"type":"system","subtype":"compact_boundary"}),
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"fix","content":"..."}]}}),
        ];
        fs::write(&tr, lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();

        let settings = BTreeMap::from([("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld", "fix", "retired-absent"]))]);
        let line = carry_line(&dir, &settings, tr.to_str().unwrap());
        assert!(line.starts_with("SKILLS (reload if needed): ") && !line.contains('\n'), "got: {line}");
        assert!(line.contains("used before compaction: away, learn, read-only-skill"), "got: {line}");
        assert!(line.contains("standing: commonsense, generalize, meld"), "got: {line}");
        assert!(!line.contains("fix") && !line.contains("compact,") && !line.contains("retired-absent"), "got: {line}");
        assert!(line.contains("Skill tool or read "), "got: {line}");

        let plain = carry_line(&dir, &settings, "");
        assert!(plain.contains("standing: away, commonsense, generalize, learn, meld, fix") && !plain.contains("retired-absent"), "got: {plain}");

        let tr_full = dir.join("full.jsonl");
        let full = [
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}}),
            json!({"type":"system","subtype":"compact_boundary"}),
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"away"},{"name":"commonsense"},{"name":"generalize"},{"name":"learn"},{"name":"meld"},{"name":"fix"}]}}),
        ];
        fs::write(&tr_full, full.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        assert_eq!(carry_line(&dir, &settings, tr_full.to_str().unwrap()), "");

        let link = dir.join("link.jsonl");
        symlink(&tr, &link).unwrap();
        let (used, restored) = scan_claude_transcript(&dir, &settings, link.to_str().unwrap(), MAX_SCAN_BYTES);
        assert!(used.is_empty() && restored.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: lost-data: agy post-checkpoint carry loses read_file skills and standing skills across CHECKPOINT,
    // and false-positives on GENERIC tool output or run_command paths crowd out real skills within MAX_LINE_BYTES
    #[test]
    fn agy_carry_names_read_skills_before_checkpoint_and_ignores_system_listing() {
        let dir = scratch("agy-checkpoint");
        seed_hub(&dir, &["away", "commonsense", "generalize", "learn", "meld", "fold", "rust"]);
        let tr = dir.join("transcript.jsonl");
        let lines = [
            json!({"type":"SYSTEM_MESSAGE","step_index":1,"content": format!("Available: {}/rust/SKILL.md", dir.join("skills-hub").display())}),
            json!({"type":"PLANNER_RESPONSE","step_index":2,"tool_calls":[
                {"name":"read_file","args":{"Path": format!("\"{}/fold/SKILL.md\"", dir.join("skills-hub").display())}},
                {"name":"run_command","args":{"CommandLine": "git add contrib/cultures/arc/skills/build/SKILL.md"}}
            ]}),
            json!({"type":"GENERIC","step_index":3,"content": format!("ls output: {}/courtroom/SKILL.md {}/dnd-party/SKILL.md", dir.join("skills-hub").display(), dir.join("skills-hub").display())}),
            json!({"type":"CHECKPOINT","step_index":4,"content":"summary without fold"}),
        ];
        fs::write(&tr, lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        let settings = BTreeMap::from([("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld"]))]);

        let line = carry_line_agy(&dir, &settings, tr.to_str().unwrap(), 4);
        assert!(line.contains("used before compaction: fold") && !line.contains("rust"), "got: {line}");
        assert!(
            !line.contains("courtroom") && !line.contains("dnd-party") && !line.contains("build"),
            "GENERIC outputs and run_command args must not pollute agy used skills: {line}"
        );
        assert!(line.contains("standing: away, commonsense, generalize, learn, meld"), "got: {line}");
        assert!(line.contains(&format!("read {}/<name>/SKILL.md", dir.join("skills-hub").display())), "got: {line}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: compaction-block reads 16 MiB unconditionally in skills::scan_claude_transcript on every
    /// compaction even when the last two compact_boundary markers fit inside 1 MiB.
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_claude_transcript_stops_at_small_tail_when_two_boundaries_fit() {
        let dir = scratch("claude-expanding-tail");
        seed_hub(&dir, &["away", "build", "fix", "old-before-prev"]);
        let tr = dir.join("big-sess.jsonl");
        let pad = "x".repeat(4000);
        let mut body = String::with_capacity(11 * 1024 * 1024);
        body.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"old-before-prev"}}]}})
        ));
        let user_line = format!("{}\n", json!({"type": "user", "message": {"content": pad}}));
        for _ in 0..2400 {
            body.push_str(&user_line);
        }
        // Two boundaries inside the final ~200 KiB: progressive scan must stop at 1 MiB and find only `build` + restored `fix`.
        body.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        body.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"build"}}]}}),
        ));
        for _ in 0..20 {
            body.push_str(&user_line);
        }
        body.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        body.push_str(&format!(
            "{}\n",
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"fix"}]}}),
        ));
        fs::write(&tr, &body).unwrap();
        let settings = BTreeMap::new();

        let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (used, restored) = scan_claude_transcript(&dir, &settings, tr.to_str().unwrap(), MAX_SCAN_BYTES);
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
        assert_eq!(used, vec!["build".to_string()]);
        assert!(restored.contains("fix"));
        assert!(
            d < 2 * 1024 * 1024,
            "progressive tail scan must stop at 1 MiB when two compact_boundary markers fit (< 2 MiB, got {d} B)"
        );

        // Expansion parity: when only one boundary fits inside 1 MiB and the skill lies ~2.5 MiB back,
        // progressive scan must expand to 4 MiB and still recover `away`.
        let tr2 = dir.join("expand-sess.jsonl");
        let mut body2 = String::with_capacity(4 * 1024 * 1024);
        body2.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}})
        ));
        for _ in 0..650 {
            body2.push_str(&format!("{}\n", json!({"type":"user","message":{"content": pad}})));
        }
        body2.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        fs::write(&tr2, &body2).unwrap();
        let (used2, _) = scan_claude_transcript(&dir, &settings, tr2.to_str().unwrap(), MAX_SCAN_BYTES);
        assert_eq!(used2, vec!["away".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }
}
