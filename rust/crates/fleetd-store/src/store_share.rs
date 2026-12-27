//! `fleet store share` — promote a project-agnostic lesson parked in one project's harness memory
//! (`~/.claude/projects/<slug>/memory/*.md`) into the fleet-global store every seat reads (task/2729).
//!
//! No new read path: `scoped_roots` already hands `fleet-global` to every project's seat. This verb
//! provides the one gated promotion door (reusing `store_scope::names_fleet_artifact` and
//! `store_cmd_write::cmd_add`), plus `--census` over the exact same classifier.

use crate::store_cmd_argv::ParsedArgs;
use crate::store_cmd_read::parse_typed_id;
use crate::store_cmd_write::cmd_add;
use crate::store_model::{
    host_generic_words, load_all_rows_shared, parse_frontmatter, slug, StoreEntry, TYPE_ORDER,
};
use crate::store_obs::fleet_home;
use crate::store_scope::names_fleet_artifact;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const AGNOSTIC_TYPES: &[&str] = &["feedback", "class_of_bug", "class-of-bug", "user"];
const MIN_PROBE_LEN: usize = 5;

const SHARE_USAGE: &str = "usage: fleet store share <memory-lesson|path> [--as prior|heuristic|reference] [--keywords CSV] [--force --because \"why it holds in every project\"] [--fires CASE] [--quiet CASE]\n       fleet store share --census [--folder SLUG] [--json]\n";

#[derive(Clone, Debug)]
struct MemoryLesson {
    path: PathBuf,
    folder: String,
    filename: String,
    id: String,
    statement: String,
    memory_type: String,
}

fn slug_path(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect()
}

fn user_home_for(state_root: &Path) -> Option<PathBuf> {
    let fh = fleet_home(state_root);
    fh.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

/// Every harness memory folder on this box, adopted root first, deduplicated by real path.
fn memory_dirs(state_root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut add = |dir: PathBuf| {
        if let Ok(real) = fs::canonicalize(&dir) {
            if real.is_dir() && seen.insert(real) {
                out.push(dir);
            }
        }
    };

    let Some(home) = user_home_for(state_root) else {
        return out;
    };
    let projects = home.join(".claude").join("projects");
    let adopted = projects
        .join(slug_path(&home.to_string_lossy()))
        .join("memory");
    add(adopted);

    let Ok(entries) = fs::read_dir(&projects) else {
        return out;
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    for name in names {
        let mem = projects.join(name).join("memory");
        if mem.is_dir() {
            add(mem);
        }
    }
    out
}

fn folder_of(dir: &Path) -> String {
    dir.parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("?")
        .to_string()
}

fn parse_memory_lesson(path: &Path) -> Option<MemoryLesson> {
    let filename = path.file_name()?.to_str()?.to_string();
    if !filename.ends_with(".md") || filename == "MEMORY.md" || filename.starts_with("reflex-") {
        return None;
    }
    let stem = filename.strip_suffix(".md")?.to_string();
    let bytes = fleetd_infra::fs::read_regular(path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (fm, _body) = parse_frontmatter(&text);
    if fm.is_empty() {
        return None;
    }
    // Already a typed store entry, not an episodic harness memory file.
    if fm.contains_key("statement") || fm.contains_key("definition") || fm.contains_key("move") {
        return None;
    }
    let name = fm.get("name").map(|s| s.trim()).unwrap_or("");
    let desc = fm.get("description").map(|s| s.trim()).unwrap_or("");
    if name.is_empty() && desc.is_empty() {
        return None;
    }
    let id = if !name.is_empty() {
        name.to_string()
    } else {
        stem.clone()
    };
    let statement = if !desc.is_empty() {
        desc.to_string()
    } else {
        id.clone()
    };
    let memory_type = fm
        .get("type")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let folder = path.parent().map(folder_of).unwrap_or_else(|| "?".into());
    Some(MemoryLesson {
        path: path.to_path_buf(),
        folder,
        filename,
        id,
        statement,
        memory_type,
    })
}

fn slug_match(stem: &str, want: &str) -> bool {
    want.len() >= 8 && stem.starts_with(&format!("{want}-"))
}

fn find_memory(state_root: &Path, reference: &str) -> Result<MemoryLesson, String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err("name a memory lesson (its file stem, id, or absolute path)".into());
    }
    let dirs = memory_dirs(state_root);
    let mut candidates: Vec<PathBuf> = Vec::new();
    let ref_path = Path::new(reference);
    if ref_path.is_absolute() && ref_path.is_file() {
        candidates.push(ref_path.to_path_buf());
    } else {
        let base = ref_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(reference);
        let want = base.strip_suffix(".md").unwrap_or(base);
        let want_slug = slug(want);
        for dir in &dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect();
            names.sort();
            for name in names {
                if !name.ends_with(".md") || name == "MEMORY.md" || name.starts_with("reflex-") {
                    continue;
                }
                let stem = &name[..name.len() - 3];
                if stem == want
                    || slug_match(stem, want)
                    || (!want_slug.is_empty() && slug(stem) == want_slug)
                {
                    candidates.push(dir.join(name));
                }
            }
        }
    }

    let mut found: Vec<MemoryLesson> = candidates
        .iter()
        .filter_map(|p| parse_memory_lesson(p))
        .collect();
    if found.is_empty() {
        return Err(format!(
            "no memory lesson named '{reference}' in any of {} memory folders",
            dirs.len()
        ));
    }
    if found.len() > 1 {
        let listed = found
            .iter()
            .map(|l| l.path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n  ");
        return Err(format!(
            "'{reference}' matches {} memory lessons; pass the path of the one you mean:\n  {listed}",
            found.len()
        ));
    }
    Ok(found.remove(0))
}

/// Three-signal classification: fleet artifact test wins over class; agnostic classes pass;
/// untyped or project-specific classes fail closed.
fn classify(lesson: &MemoryLesson) -> (bool, String) {
    if names_fleet_artifact(&lesson.statement) {
        return (
            false,
            "its statement names an artifact that exists only inside this fleet's own rows \
             (a lane room, a task row, a dispatch id or a package path), so it is a fact about \
             the fleet project, not a lesson every project can use"
                .into(),
        );
    }
    if AGNOSTIC_TYPES.contains(&lesson.memory_type.as_str()) {
        return (
            true,
            format!(
                "type: {} names a capability or discipline that holds in every project",
                lesson.memory_type
            ),
        );
    }
    if lesson.memory_type.is_empty() {
        return (
            false,
            "it carries no `type:` in its frontmatter, so nothing records it as general — an \
             untyped lesson fails closed to project-specific"
                .into(),
        );
    }
    (
        false,
        format!(
            "type: {} names a fact OF a project (its codebase, its references, its decisions), \
             not a way of working that crosses",
            lesson.memory_type
        ),
    )
}

fn probes(id: &str, generic: &HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for word in id
        .to_ascii_lowercase()
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
    {
        if word.len() < MIN_PROBE_LEN
            || generic.contains(word)
            || !word.chars().all(|c| c.is_ascii_alphabetic())
        {
            continue;
        }
        let w = word.to_string();
        if !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

fn id_of(lesson: &MemoryLesson) -> String {
    let s = slug(&lesson.id);
    if s.is_empty() {
        lesson.id.clone()
    } else {
        s
    }
}

fn escape_pipe(s: &str) -> String {
    s.replace('|', r"\|")
}

const STATEMENT_PREFIX_MIN: usize = 8;

/// Pre-indexed view of one `load_all_rows_shared` snapshot matching `find_typed(..., None, None, now).is_some()`.
struct LiveIndex<'a> {
    by_slug: HashSet<&'a str>,
    by_type_slug: HashSet<(&'a str, &'a str)>,
    ws_rows: Vec<(&'a str, String, bool)>,
}

impl<'a> LiveIndex<'a> {
    fn from_rows(rows: &'a [Arc<StoreEntry>]) -> Self {
        let mut by_slug = HashSet::with_capacity(rows.len());
        let mut by_type_slug = HashSet::with_capacity(rows.len());
        let mut ws_rows = Vec::new();
        for e in rows {
            let in_order = TYPE_ORDER.contains(&e.entry_type.as_str());
            if in_order {
                by_slug.insert(e.slug.as_str());
                by_type_slug.insert((e.entry_type.as_str(), e.slug.as_str()));
            }
            if e.id.chars().any(char::is_whitespace) {
                ws_rows.push((e.entry_type.as_str(), slug(&e.id), in_order));
            }
        }
        Self { by_slug, by_type_slug, ws_rows }
    }

    fn contains(&self, eid: &str) -> bool {
        let (want_type, want_slug) = parse_typed_id(eid);
        if let Some(wt) = want_type {
            if self.by_type_slug.contains(&(wt, want_slug.as_str())) {
                return true;
            }
        } else if self.by_slug.contains(want_slug.as_str()) {
            return true;
        }
        let want = slug(eid);
        if want.len() < STATEMENT_PREFIX_MIN {
            return false;
        }
        let prefix = format!("{want}-");
        let mut only_slug: Option<&str> = None;
        let mut only_in_order = false;
        for (etype, eslug, in_order) in &self.ws_rows {
            if let Some(wt) = want_type {
                if *etype != wt {
                    continue;
                }
            }
            if !eslug.starts_with(&prefix) {
                continue;
            }
            match only_slug {
                None => {
                    only_slug = Some(eslug.as_str());
                    only_in_order = *in_order;
                }
                Some(prev) if prev == eslug.as_str() => {
                    only_in_order |= *in_order;
                }
                Some(_) => return false,
            }
        }
        only_slug.is_some() && only_in_order
    }
}

fn cmd_census(state_root: &Path, ns: &ParsedArgs, now: f64) -> (String, String, u8) {
    let folder_filter = ns.get("--folder").map(str::trim).filter(|s| !s.is_empty());
    let dirs = memory_dirs(state_root);
    let rows = load_all_rows_shared(state_root, None, now);
    let live_index = LiveIndex::from_rows(&rows);
    let mut total = 0usize;
    let mut agnostic_total = 0usize;
    let mut already_live = 0usize;
    let mut by_folder: BTreeMap<String, usize> = BTreeMap::new();
    let mut lessons_json: Vec<Value> = Vec::new();

    for dir in &dirs {
        let folder = folder_of(dir);
        if let Some(want) = folder_filter {
            if folder != want {
                continue;
            }
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            let path = dir.join(&name);
            let Some(lesson) = parse_memory_lesson(&path) else {
                continue;
            };
            total += 1;
            let (is_agnostic, _) = classify(&lesson);
            if !is_agnostic {
                continue;
            }
            agnostic_total += 1;
            let eid = id_of(&lesson);
            let live = live_index.contains(&eid);
            if live {
                already_live += 1;
            }
            *by_folder.entry(lesson.folder.clone()).or_insert(0) += 1;
            if ns.has("--json") {
                lessons_json.push(json!({
                    "folder": lesson.folder,
                    "id": eid,
                    "live": live,
                    "path": lesson.path.display().to_string(),
                }));
            }
        }
    }

    let shareable = agnostic_total.saturating_sub(already_live);
    let specific = total.saturating_sub(agnostic_total);

    if ns.has("--json") {
        let doc = json!({
            "folders": dirs.len(),
            "total": total,
            "agnostic": agnostic_total,
            "shareable": shareable,
            "already_live": already_live,
            "specific": specific,
            "by_folder": by_folder,
            "lessons": lessons_json,
        });
        return (format!("{doc}\n"), String::new(), 0);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "memory lessons: {total} total across {} folders, {agnostic_total} project-agnostic \
         ({shareable} shareable, {already_live} already live), {specific} project-specific (stay put)",
        dirs.len()
    );
    let mut ranked: Vec<(&String, &usize)> = by_folder.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    for (folder, count) in ranked {
        let _ = writeln!(out, "  {count:5}  {folder}");
    }
    (out, String::new(), 0)
}

pub(crate) fn cmd_share(
    state_root: &Path,
    ns: &ParsedArgs,
    actor: &str,
    now: f64,
) -> (String, String, u8) {
    if ns.has("--census") {
        return cmd_census(state_root, ns, now);
    }
    let reference = ns.at(0);
    if reference.is_empty() {
        return (String::new(), SHARE_USAGE.to_string(), 2);
    }
    let lesson = match find_memory(state_root, reference) {
        Ok(l) => l,
        Err(why) => return (String::new(), format!("fleet store share: {why}\n"), 1),
    };
    let (agnostic, class_why) = classify(&lesson);
    let because = ns.get("--because").map(str::trim).unwrap_or("");
    if !agnostic {
        if !ns.has("--force") {
            let err = format!(
                "fleet store share: REFUSING '{}' — {class_why}.\n\
                 \x20 A lesson that is genuinely project-specific stays in its project's memory. \
                 If this one does hold in every project, record why and cross it:\n\
                 \x20   fleet store share {} --force --because \"<why it holds in every project>\"\n",
                lesson.id, lesson.id
            );
            return (String::new(), err, 1);
        }
        if because.is_empty() {
            return (
                String::new(),
                "fleet store share: --force needs --because \"<why it holds in every project>\" — \
                 an override with no reason on it is the wallpaper this door exists to stop.\n"
                    .into(),
                2,
            );
        }
    }
    let etype = ns.get("--as").map(str::trim).unwrap_or("prior");
    if !matches!(etype, "prior" | "heuristic" | "reference") {
        return (
            String::new(),
            "fleet store share: --as takes prior, heuristic or reference (a premise is certain \
             canon and needs a warrant this door cannot invent).\n"
                .into(),
            2,
        );
    }
    if lesson.statement.trim().is_empty() {
        return (
            String::new(),
            format!(
                "fleet store share: '{}' carries no description to mint a statement from.\n",
                lesson.id
            ),
            1,
        );
    }
    let eid = id_of(&lesson);
    let kws = match ns.get("--keywords").map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) => k.to_string(),
        None => {
            let generic: HashSet<String> = host_generic_words(state_root).into_iter().collect();
            let ps = probes(&lesson.id, &generic);
            if ps.is_empty() {
                return (
                    String::new(),
                    format!(
                        "fleet store share: '{}' yields no probe word (its id is all function \
                         words and short tokens), so a minted entry could never fire. Name its \
                         symptom words:\n  fleet store share {} --keywords \"<2-3 word phrases>\"\n",
                        lesson.id, lesson.id
                    ),
                    1,
                );
            }
            ps.into_iter().take(6).collect::<Vec<_>>().join(", ")
        }
    };
    let mut source = format!("memory:{}/{}", lesson.folder, lesson.filename);
    if !because.is_empty() {
        let _ = write!(source, " (shared: {because})");
    }
    let rationale = format!(
        "shared from {}'s harness memory by `fleet store share` (task/2729); the memory file stays where it was",
        lesson.folder
    );
    let esc_id = escape_pipe(&eid);
    let esc_stmt = escape_pipe(&lesson.statement);
    let payload = match etype {
        "heuristic" => format!("{esc_id} | {esc_stmt} | {kws}"),
        "reference" => format!("{esc_id} | {esc_stmt} | | {kws}"),
        _ => format!("{esc_id} | {esc_stmt} | 0.7 | {kws}"),
    };
    let mut owned: Vec<String> = vec![
        etype.to_string(),
        payload,
        "--source".into(),
        source,
        "--rationale".into(),
        rationale,
    ];
    if let Some(fires) = ns.get("--fires").map(str::trim).filter(|s| !s.is_empty()) {
        owned.push("--fires".into());
        owned.push(fires.to_string());
    }
    if let Some(quiet) = ns.get("--quiet").map(str::trim).filter(|s| !s.is_empty()) {
        owned.push("--quiet".into());
        owned.push(quiet.to_string());
    }
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    // Single mint path: project=None writes to the fleet-global root every seat reads.
    cmd_add(state_root, &refs, None, actor, now)
}
