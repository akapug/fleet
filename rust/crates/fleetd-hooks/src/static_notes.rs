//! A note whose words already stand in a static rules/guide file this seat actually loaded
//! (`rules/fleet-seat-guide.md`, `CLAUDE.md` + its `@imports` and ancestor `CLAUDE.md`s for Claude/proxy
//! seats, `devin/AGENTS.md` for Devin, `~/.gemini/config/rules/fleet-seat-guide.md` for agy, etc.) is
//! quieted before the session's next compaction; seats without that file on disk still get every note,
//! and a note whose gloss changed in the store fires again until the static file refreshes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

const STATIC_FILE_MAX_BYTES: u64 = 1 << 20;
const MIN_PROSE_MATCH_BYTES: usize = 16;
const MIN_CITED_ID_BYTES: usize = 8;

/// The non-alarm lines of every static instruction/guide file a seat actually loaded on disk.
#[derive(Debug, Clone, Default)]
pub(crate) struct StaticLoaded {
    #[cfg(test)]
    files: Vec<PathBuf>,
    lines: Vec<String>,
}

impl StaticLoaded {
    /// Resolve and read the static rules/guide files loaded by `seat` (or by harness env fallback
    /// when no seat record is present). Returns an empty set if no static files exist on disk, so
    /// seats without static files never have any note quieted.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn load(
        global_dir: &Path,
        front_state_root: &Path,
        settings: &BTreeMap<String, Value>,
        environ: &BTreeMap<String, String>,
        seat: Option<&str>,
        cwd: Option<&str>,
        is_agy: bool,
    ) -> Self {
        let mut settings_map = Map::with_capacity(settings.len() + 4);
        for (k, v) in settings {
            settings_map.insert(k.clone(), v.clone());
        }
        // Populate shipped defaults for guide target keys when the caller's settings map omits them.
        for key in [
            fleetd_seats::guide::RULES_IMPORTS_KEY,
            fleetd_seats::guide::VENDOR_GUIDE_KEY,
            fleetd_seats::seathooks::HOOK_HOMES_KEY,
            "seats.native_family",
        ] {
            if !settings_map.contains_key(key) {
                if let Some(def) = crate::facts::catalog_default(key) {
                    settings_map.insert(key.to_owned(), def.clone());
                }
            }
        }
        let reads = fleetd_seats::guide::Reads::for_target(&settings_map, global_dir);
        let user_home = environ
            .get("HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| reads.user_home.clone());

        let record = seat
            .filter(|s| !s.is_empty())
            .and_then(|name| {
                let reg = fleetd_seats::record::Register::new(
                    front_state_root.join("seats"),
                    global_dir.join("seats"),
                )
                .with_global_dir(global_dir.to_path_buf());
                reg.get_map(name).ok().flatten()
            });

        let mut paths: Vec<PathBuf> = Vec::new();
        let mut push_unique = |p: PathBuf| {
            if !p.as_os_str().is_empty() && !paths.contains(&p) {
                paths.push(p);
            }
        };

        let mut loads_claude_ancestors = false;
        let mut loads_devin_ancestors = false;

        if let Some(ref rec) = record {
            let harness = rec.get("harness").and_then(Value::as_str).map(str::trim).unwrap_or("");
            let is_claude = matches!(
                harness,
                fleetd_seats::recipe::CLAUDE_NATIVE | fleetd_seats::recipe::CLAUDE_PROXY
            );
            let is_devin = harness == fleetd_seats::recipe::VENDOR_CLI
                && (rec.get("cli").and_then(Value::as_str) == Some("devin")
                    || rec.get("family").and_then(Value::as_str) == Some("devin"));
            if let Ok(Some(target)) = reads.target(rec) {
                push_unique(target.path.clone());
                if is_claude {
                    let md = target.home.join("CLAUDE.md");
                    push_unique(md.clone());
                    for imp in imported_paths(&md, &user_home) {
                        push_unique(imp);
                    }
                    loads_claude_ancestors = true;
                } else if is_devin {
                    loads_devin_ancestors = true;
                }
            }
        } else if is_agy {
            push_unique(user_home.join(".gemini/config/rules/fleet-seat-guide.md"));
        } else {
            let harness_env = environ
                .get("FLEET_AGENT_HARNESS")
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if harness_env == "devin" {
                if let Some(xdg) = environ.get("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
                    push_unique(PathBuf::from(xdg).join("devin/AGENTS.md"));
                }
                loads_devin_ancestors = true;
            } else if environ.get("CLAUDE_CONFIG_DIR").is_some_and(|s| !s.is_empty())
                || environ.get("CLAUDE_CODE_ENTRYPOINT").is_some_and(|s| !s.is_empty())
                || harness_env == "claude"
            {
                if let Some(cfg) = environ.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
                    let home = PathBuf::from(cfg);
                    push_unique(home.join(fleetd_seats::guide::CLAUDE_GUIDE));
                    let md = home.join("CLAUDE.md");
                    push_unique(md.clone());
                    for imp in imported_paths(&md, &user_home) {
                        push_unique(imp);
                    }
                }
                loads_claude_ancestors = true;
            }
        }

        if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()).map(Path::new) {
            if dir.is_absolute() {
                if loads_claude_ancestors {
                    for anc in dir.ancestors() {
                        push_unique(anc.join("CLAUDE.md"));
                    }
                } else if loads_devin_ancestors {
                    push_unique(dir.join("AGENTS.md"));
                }
            }
        }

        #[cfg(test)]
        let mut loaded_files = Vec::new();
        let mut lines = Vec::new();
        for path in paths {
            let Ok(raw) = fleetd_infra::filecache::read_bounded(&path, STATIC_FILE_MAX_BYTES) else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&raw) else {
                continue;
            };
            #[cfg(test)]
            loaded_files.push(path);
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.contains("NOT delivered") {
                    continue;
                }
                lines.push(trimmed.to_owned());
            }
        }

        Self {
            #[cfg(test)]
            files: loaded_files,
            lines,
        }
    }

    #[cfg(test)]
    pub(crate) fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// True when the note's words stand in at least one static file this seat loaded:
    /// - If `gloss` is non-empty (>= 16B), exact `gloss` match (invalidates automatically when a
    ///   store gloss is edited before the static file refreshes).
    /// - Else if `statement` is non-empty (>= 16B), exact `statement` match.
    /// - Or an explicit store citation of `id` in hand-written static prose (`(store premise <id>)`,
    ///   `(store prior <id>)`, `(store heuristic <id>)`, `(store <id>)`, `(<id>)`, or `Store: <id>`).
    pub(crate) fn covers(&self, id: &str, gloss: &str, statement: &str) -> bool {
        if self.lines.is_empty() {
            return false;
        }
        let g = gloss.trim();
        let s = statement.trim();
        let prose_needle = if g.len() >= MIN_PROSE_MATCH_BYTES {
            Some(g)
        } else if g.is_empty() && s.len() >= MIN_PROSE_MATCH_BYTES {
            Some(s)
        } else {
            None
        };
        let cite_id = (id.len() >= MIN_CITED_ID_BYTES).then_some(id);
        let bounded_citations: Vec<String> = cite_id
            .map(|cid| {
                vec![
                    format!("store premise {cid}"),
                    format!("store prior {cid}"),
                    format!("store heuristic {cid}"),
                    format!("(store {cid})"),
                    format!("({cid})"),
                    format!("Store: {cid}"),
                    format!("Store: `{cid}`"),
                ]
            })
            .unwrap_or_default();

        for line in &self.lines {
            if let Some(needle) = prose_needle {
                if line.contains(needle) {
                    return true;
                }
            }
            if bounded_citations.iter().any(|c| contains_bounded(line, c)) {
                return true;
            }
        }
        false
    }
}

fn is_slug_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

fn contains_bounded(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let end = start + rel + needle.len();
        let after_ok = haystack.as_bytes().get(end).is_none_or(|b| !is_slug_char(*b));
        if after_ok {
            return true;
        }
        start += rel + 1;
    }
    false
}

/// Follow `@<path>` import lines in a Claude `CLAUDE.md` file (e.g. `@~/.claude/CLAUDE.md`).
fn imported_paths(md: &Path, user_home: &Path) -> Vec<PathBuf> {
    let Ok(raw) = fleetd_infra::filecache::read_bounded(md, STATIC_FILE_MAX_BYTES) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix('@') else {
            continue;
        };
        let target = rest.trim();
        if target.is_empty() || target.contains(char::is_whitespace) {
            continue;
        }
        let path = if let Some(rel) = target.strip_prefix("~/") {
            user_home.join(rel)
        } else if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else if let Some(parent) = md.parent() {
            parent.join(target)
        } else {
            continue;
        };
        out.push(path);
    }
    out
}

/// Return `true` when the agent recipe markdown file for `agent_type` carries `omitClaudeMd: true`
/// in its YAML frontmatter. Checks `<cwd>/.claude/agents/<agent_type>.md` first, then the seat's
/// resolved Claude config home (`<cdir>/agents/<agent_type>.md`), then `~/.claude/agents/`.
/// Returns `false` when no matching recipe exists on disk (fail-safe: treat guide as loaded).
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_omits_claude_md(
    global_dir: &Path,
    front_state_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    seat: Option<&str>,
    cwd: Option<&str>,
    agent_type: Option<&str>,
) -> bool {
    let Some(atype) = agent_type.map(str::trim).filter(|s| {
        !s.is_empty() && !s.contains('/') && !s.contains('\\') && !s.contains("..")
    }) else {
        return false;
    };
    let leaf = format!("{atype}.md");
    let mut settings_map = Map::with_capacity(settings.len() + 4);
    for (k, v) in settings {
        settings_map.insert(k.clone(), v.clone());
    }
    for key in [
        fleetd_seats::guide::RULES_IMPORTS_KEY,
        fleetd_seats::guide::VENDOR_GUIDE_KEY,
        fleetd_seats::seathooks::HOOK_HOMES_KEY,
        "seats.native_family",
    ] {
        if !settings_map.contains_key(key) {
            if let Some(def) = crate::facts::catalog_default(key) {
                settings_map.insert(key.to_owned(), def.clone());
            }
        }
    }
    let reads = fleetd_seats::guide::Reads::for_target(&settings_map, global_dir);
    let user_home = environ
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| reads.user_home.clone());

    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !candidates.contains(&p) {
            candidates.push(p);
        }
    };
    if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()).map(Path::new) {
        if dir.is_absolute() {
            push_unique(dir.join(".claude").join("agents").join(&leaf));
        }
    }
    if let Some(name) = seat.filter(|s| !s.is_empty()) {
        let reg = fleetd_seats::record::Register::new(
            front_state_root.join("seats"),
            global_dir.join("seats"),
        )
        .with_global_dir(global_dir.to_path_buf());
        if let Some(rec) = reg.get_map(name).ok().flatten() {
            if let Ok(Some(target)) = reads.target(&rec) {
                push_unique(target.home.join("agents").join(&leaf));
            }
        }
    }
    if let Some(cfg) = environ.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
        push_unique(PathBuf::from(cfg).join("agents").join(&leaf));
    }
    push_unique(user_home.join(".claude").join("agents").join(&leaf));

    for path in candidates {
        let Ok(raw) = fleetd_infra::filecache::read_bounded(&path, STATIC_FILE_MAX_BYTES) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        return frontmatter_omits_claude_md(text);
    }
    false
}

fn frontmatter_omits_claude_md(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) else {
        return false;
    };
    for line in rest.lines() {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim() == "omitClaudeMd" && v.trim().eq_ignore_ascii_case("true") {
                return true;
            }
        }
    }
    false
}

/// Locate a target git repository's own `<git_root>/CLAUDE.md` (if present) for `cwd`, stopping at
/// the first ancestor containing `.git`. Never walks above the git root (so ancestor `/dev/CLAUDE.md`
/// or `~/.claude/CLAUDE.md` are never matched).
pub(crate) fn repo_claude_md_for_cwd(cwd: Option<&str>) -> Option<PathBuf> {
    let dir = cwd.map(str::trim).filter(|s| !s.is_empty()).map(Path::new)?;
    if !dir.is_absolute() {
        return None;
    }
    for anc in dir.ancestors() {
        if anc.join(".git").exists() {
            let md = anc.join("CLAUDE.md");
            return md.is_file().then_some(md);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn covers_matches_exact_gloss_and_explicit_citations_but_never_not_delivered_alarms() {
        let root = std::env::temp_dir().join(format!("g5-static-notes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg = root.join("claude-home");
        fs::create_dir_all(cfg.join("rules")).unwrap();
        fs::write(
            cfg.join("rules/fleet-seat-guide.md"),
            "Pushing your own lane is standing-authorized (store premise lane-commits-are-standing-authorized-by-the-owner).\n\
             PREMISE alpha-rule: Verify live ground truth before claiming.\n\
             [fleet pinned] 1 always-on rule(s) did NOT fit and were NOT delivered: prior:dropped-rule\n",
        )
        .unwrap();
        let env = BTreeMap::from([
            ("HOME".to_owned(), root.to_string_lossy().into_owned()),
            ("CLAUDE_CONFIG_DIR".to_owned(), cfg.to_string_lossy().into_owned()),
        ]);
        let loaded = StaticLoaded::load(&root, &root, &BTreeMap::new(), &env, None, None, false);
        assert_eq!(loaded.files().len(), 1);
        assert!(loaded.covers(
            "lane-commits-are-standing-authorized-by-the-owner",
            "Commits on your own lane are pre-authorized.",
            "Standing auth."
        ));
        assert!(loaded.covers(
            "alpha-rule",
            "Verify live ground truth before claiming.",
            "Longer statement."
        ));
        // Edited gloss no longer matches stale guide text.
        assert!(!loaded.covers(
            "alpha-rule",
            "Updated gloss text not yet refreshed in guide.",
            "Longer statement."
        ));
        // NOT delivered alarm never suppresses a rule.
        assert!(!loaded.covers(
            "dropped-rule",
            "Some dropped rule gloss.",
            "Some dropped rule statement."
        ));
        let _ = fs::remove_dir_all(&root);
    }
}
