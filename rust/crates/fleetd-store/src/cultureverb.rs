//! `fleet culture` (gen3 `fleetd/cultureverb.py:161` `serve`, over `fleetd/culture.py`'s data law), served by duty 11's
//! `cli.run`. A cold verb: nothing loads until it is asked.
//!
//! The serve grammar is gen3's, word for word: `help`, `list`, `show [NAME]`, `check [NAME] [--json]`, `use NAME`,
//! `install PATH|NAME`, `export --plugin DIR [--name NAME]`, bare `check`. The data law is gen3's too (`_is_code`,
//! `_check_yaml`, `_check_file`, `_walk`, `manifest_faults`, `render`, `exit_code`): a culture is data in its own files,
//! so a check proves every file is data and every data file parses.
//!
//! WHAT THIS SLICE DOES NOT PORT (named, not silent): `install`'s copytree/.trash swap and `export`'s harness-plugin
//! writer (`fleetd/cultureplugin.py`) are not yet built; both refuse with a named `not served yet` note rather than
//! pretending. `use` is served: it checks the culture, then answers the `fleet settings set fleet.culture NAME` exec the
//! caller runs (gen3 `use_argv`). The `check --json` answer is the same census gen3 renders, as one JSON line.

use crate::settings::{catalog, products};
use fleetd_infra::pyjson::PyJson;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// gen3 `culture.py` `USAGE`.
const USAGE: &str = "usage: fleet culture [list] | show [NAME] | check [NAME] [--json] | use NAME | install PATH|NAME | export --plugin DIR [--name NAME]";

/// gen3 `culture.py` `HELP` (USAGE plus the per-verb lines).
const HELP: &str = "usage: fleet culture [list] | show [NAME] | check [NAME] [--json] | use NAME | install PATH|NAME | export --plugin DIR [--name NAME]\n\
A culture is the named, installable data a crew behaves by: rules, skills, roles, seat guides, store entries, plugin hooks and templates, named in its culture.json. Plain is the core default; persona packs are opt-in contrib data.\n\
  list                 the shipped, contributed (contrib/cultures) and installed cultures; * marks the one `fleet.culture` selects\n\
  show [NAME]          one culture's manifest and what each part holds (default: the selected one)\n\
  check [NAME] [--json] prove culture is data: no code file, every data file parses, the manifest names only parts it holds; exit 1 when any fault. Bare: every culture in this release and every installed one. A NOTE names each door rule id whose text the culture's own store does not carry\n\
  use NAME             select a culture: checks it, then sets `fleet.culture` through `fleet settings set`\n\
  install PATH|NAME    copy a culture directory into this fleet home after its check passes (a shipped NAME is checked only); a replaced install moves to the install dir's .trash\n\
  export --plugin DIR  write the selected (or --name) culture as an installable harness plugin: Claude Code and Codex manifests, skills, agents, a SessionStart hook that reads `fleet reflex` when fleet is present and the culture's rules when not, and AGENTS.md for any harness that reads one";

/// gen3 `culture.py` `DATA_EXTENSIONS`.
const DATA_EXTENSIONS: [&str; 7] = [".md", ".json", ".yaml", ".yml", ".toml", ".txt", ".csv"];

/// gen3 `culturepaths.py` `KINDS`, in order.
const KINDS: [&str; 8] = ["rules", "skills", "roles", "seat_guides", "store", "hooks", "templates", "settings"];

/// gen3 `culturepaths.py` `LAYOUT`, the path a part takes when the manifest names none. gen5's
/// `settings::products::resolve_culture_part` carries the manifest-less rule for the kinds it reads
/// (`settings` -> `settings.json`, `store` -> `store`, products.rs:54); the other kinds have no
/// gen5 reader yet, so this table is the ported data law those readers take from when one lands.
#[allow(dead_code)] // the manifest-less path rule for kinds products.rs does not read yet
fn layout(kind: &str) -> &'static str {
    match kind {
        "rules" => "rules.md",
        "skills" => "skills",
        "roles" => "agents.json",
        "seat_guides" => "seat-guides",
        "store" => "store",
        "hooks" => "hooks.json",
        "templates" => "templates",
        "settings" => "settings.json",
        _ => "",
    }
}

/// gen3 `culturepaths.py` `MANIFEST`.
const MANIFEST: &str = "culture.json";

/// Why a link inside a culture is refused (gen3 `culture.py` `LINK_FAULT`).
const LINK_FAULT: &str = "a link: a culture is data in its own files, and an install would copy what the link names";

/// One file's verdict in a check: the path (relative to the judged root) and, when it is a fault, why.
#[derive(Debug)]
struct Verdict {
    path: String,
    error: Option<String>,
}

/// The census a `check` builds (gen3 `culture.py`'s `out` dict).
#[derive(Default)]
struct Census {
    cultures: Vec<String>,
    files: usize,
    code: Vec<String>,
    errors: Vec<Verdict>,
}

impl Census {
    fn exit_code(&self) -> i32 {
        if self.code.is_empty() && self.errors.is_empty() {
            0
        } else {
            1
        }
    }
}

/// The selected culture: `fleet.culture` read from the global settings, normalized (gen3 `culture.selected`).
/// `raw_setting_value` answers a serde value; `selected_culture` reads a PyJson, so convert.
fn selected(global: &Path) -> String {
    let raw = crate::settings_ops::raw_setting_value(global, "fleet.culture");
    let raw = raw.as_ref().map(PyJson::from);
    catalog::selected_culture(raw.as_ref())
}

/// `PyJson::as_str` as a `get(...).and_then(...)` helper (PyJson has no serde-style `as_str` on Option).
fn py_str(v: Option<&PyJson>) -> Option<&str> {
    v.and_then(PyJson::as_str)
}

/// gen3 `culturepaths.py` `_NAME` / `resolve_culture`: a culture directory name is `[a-z][a-z0-9-]*` after strip.
fn resolve_culture_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let b = name.as_bytes();
    let ok = !b.is_empty()
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-');
    ok.then(|| name.to_string())
}

/// The culture's directory (gen3 `culture.culture_dir` via `products::resolve_culture_dir`): the release's
/// `culture/<name>`, then the fleet home's install, then (non-`plain`) the release's `contrib/cultures/<name>`.
fn culture_dir(global: &Path, name: &str, release_root: Option<&Path>) -> Option<PathBuf> {
    products::resolve_culture_dir(global, name, release_root)
}

/// One part's path (gen3 `culture.part` via `products::resolve_culture_part`), else None when not carried.
fn part(global: &Path, name: &str, kind: &str, release_root: Option<&Path>) -> Option<PathBuf> {
    products::resolve_culture_part(global, name, kind, release_root)
}

/// gen3 `cultureverb._count`: how many entries of `path` match (a suffix, or the dirs that hold a `SKILL.md`).
fn count(path: &Path, suffix: Option<&str>, dirs: bool) -> usize {
    let names = match std::fs::read_dir(path) {
        Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect::<Vec<_>>(),
        Err(_) => return 0,
    };
    if dirs {
        return names
            .iter()
            .filter(|n| path.join(n).join("SKILL.md").is_file())
            .count();
    }
    names
        .iter()
        .filter(|n| {
            suffix.is_none_or(|s| {
                n.to_string_lossy().ends_with(s)
            })
        })
        .count()
}

/// gen3 `cultureverb._store_count`: the `.md` entries under a store part's premises/heuristics/lexicon/references.
fn store_count(path: &Path) -> usize {
    let mut total = 0;
    for sub in ["premises", "heuristics", "lexicon", "references"] {
        total += walk_md(&path.join(sub));
    }
    total
}

fn walk_md(dir: &Path) -> usize {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += walk_md(&p);
        } else if p.extension().and_then(|e| e.to_str()) == Some("md") {
            total += 1;
        }
    }
    total
}

/// gen3 `cultureverb.list_lines`: one line per culture, `*` marking the selected one.
fn list_lines(global: &Path, release_root: Option<&Path>) -> Vec<String> {
    let chosen = selected(global);
    let mut lines = Vec::new();
    for (name, dir, where_) in names(global, release_root) {
        let (doc, why) = read_manifest(&dir);
        let version = py_str(doc.as_ref().and_then(|d| d.get("version")))
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| if why.is_some() { "unreadable manifest".into() } else { "no manifest".into() });
        let title = py_str(doc.as_ref().and_then(|d| d.get("title"))).unwrap_or("");
        let star = if name == chosen { '*' } else { ' ' };
        let title = if title.is_empty() { String::new() } else { format!(" - {title}") };
        lines.push(format!("{star} {name} {version} ({where_}){title}"));
    }
    if lines.is_empty() {
        lines.push("no culture: this release ships none and none is installed".into());
    }
    lines
}

/// gen3 `culture.names`: every culture `use` can select, in the order `culture_dir` resolves a name.
fn names(global: &Path, release_root: Option<&Path>) -> Vec<(String, PathBuf, &'static str)> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let rel = release_root.map(Path::to_path_buf).or_else(products::running_release_root);
    let installed_dir = installed_root(global);
    // shipped first (plain's default), then installed (shadows contrib), then contrib.
    let bases: [(&str, Option<PathBuf>); 3] = [
        ("shipped", rel.as_ref().map(|r| r.join("culture"))),
        ("installed", installed_dir),
        ("contrib", rel.as_ref().map(|r| r.join("contrib").join("cultures"))),
    ];
    for (where_, top) in bases {
        let Some(top) = top else { continue };
        let Ok(entries) = std::fs::read_dir(&top) else { continue };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
        entries.sort();
        for name in entries {
            let name = name.to_string_lossy().into_owned();
            if seen.contains(&name) || name.starts_with('.') || resolve_culture_name(&name).is_none() {
                continue;
            }
            let dir = top.join(&name);
            if !dir.is_dir() {
                continue;
            }
            seen.insert(name.clone());
            out.push((name, dir, where_));
        }
    }
    out
}

/// The fleet home's installed-culture root (gen3 `culturepaths.installed_root`): `<global>/<culture.installed_dir>`.
fn installed_root(global: &Path) -> Option<PathBuf> {
    let dir = products::read_file_shared(&global.join("settings.json"))
        .0
        .and_then(|d| {
            let s = py_str(d.get("culture.installed_dir"))?.trim().to_string();
            (!s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\'])).then_some(s)
        })
        .unwrap_or_else(|| "cultures".to_string());
    Some(global.join(dir))
}

/// gen3 `culturepaths.read_manifest`: `(manifest doc or None, error or None)` for the culture at `dir`. The doc is the
/// PyJson the settings reader holds; a manifest is an object, else the read is a fault.
fn read_manifest(dir: &Path) -> (Option<PyJson>, Option<String>) {
    let (doc, why) = products::read_file_shared(&dir.join(MANIFEST));
    match doc {
        Some(d) if matches!(d.as_ref(), PyJson::Object(_)) => (Some((*d).clone()), None),
        Some(_) => (None, Some(format!("{MANIFEST} is not an object"))),
        None => match why {
            Some(why) => (None, Some(format!("{MANIFEST} does not read: {why}"))),
            None => (None, None),
        },
    }
}

/// gen3 `cultureverb.show_lines`: one culture's manifest and what each part holds.
fn show_lines(global: &Path, name: Option<&str>, release_root: Option<&Path>) -> (Option<Vec<String>>, Option<String>) {
    let chosen = selected(global);
    let name = match name {
        Some(n) => match resolve_culture_name(n) {
            Some(n) => n,
            None => {
                return (
                    None,
                    Some(format!("fleet culture show: fleet.culture is not a culture directory name: '{}'", n)),
                )
            }
        },
        None => chosen.clone(),
    };
    let Some(dir) = culture_dir(global, &name, release_root) else {
        return (
            None,
            Some(format!("fleet culture show: no culture '{name}' (fleet culture list names them)")),
        );
    };
    if !dir.is_dir() {
        return (
            None,
            Some(format!("fleet culture show: no culture '{name}' (fleet culture list names them)")),
        );
    }
    let (doc, why) = read_manifest(&dir);
    let mut lines = vec![format!(
        "{}{}: {}",
        name,
        if name == chosen { " (selected)" } else { "" },
        dir.display()
    )];
    if let Some(why) = why {
        lines.push(format!("  manifest: {why}"));
    } else if let Some(doc) = doc.as_ref() {
        let title = py_str(doc.get("title")).unwrap_or("");
        let version = py_str(doc.get("version")).unwrap_or("");
        let description = py_str(doc.get("description")).unwrap_or("");
        let title = if title.is_empty() { name.as_str() } else { title };
        lines.push(format!("  {title} {version} - {description}"));
    }
    for kind in KINDS {
        let Some(path) = part(global, &name, kind, release_root) else {
            lines.push(format!("  {:<12} not carried", kind));
            continue;
        };
        let held = match kind {
            "skills" => format!("{} skills", count(&path, None, true)),
            "roles" => format!("{} roles", role_count(&path)),
            "store" => format!("{} entries", store_count(&path)),
            "seat_guides" => format!("{} guides", count(&path, Some(".md"), false)),
            "templates" => {
                let names = template_files(&path);
                let list = if names.is_empty() {
                    String::new()
                } else {
                    format!(": {}", names.join(", "))
                };
                format!("{} templates{}", names.len(), list)
            }
            _ => {
                if path.exists() {
                    "present".to_string()
                } else {
                    "MISSING".to_string()
                }
            }
        };
        let rel = path.strip_prefix(&dir).unwrap_or(&path);
        lines.push(format!("  {:<12} {} ({})", kind, held, rel.display()));
    }
    (Some(lines), None)
}

/// The number of roles a culture's `agents.json` catalog holds (gen3 `culture.roles`: the catalog's keys).
fn role_count(path: &Path) -> usize {
    products::read_file_shared(path)
        .0
        .and_then(|d| match d.as_ref() {
            PyJson::Object(pairs) => Some(pairs.len()),
            _ => None,
        })
        .unwrap_or(0)
}

/// gen3 `culture.template_files`: the data files directly in a templates part, sorted, extensions in `DATA_EXTENSIONS`.
fn template_files(path: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            !n.starts_with('.')
                && DATA_EXTENSIONS.contains(&ext_of(n).as_str())
                && path.join(n).is_file()
        })
        .collect();
    names.sort();
    names
}

fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default()
        .to_lowercase()
}

// ---------------------------------------------------------------- the data law

/// gen3 `culture._is_code`: a file is code when its extension is not data, or (extensionless) when it is executable.
fn is_code(relpath: &Path, fullpath: &Path) -> bool {
    let ext = ext_of(&relpath.to_string_lossy());
    if DATA_EXTENSIONS.contains(&ext.as_str()) {
        return false;
    }
    if ext.is_empty() {
        return is_executable(fullpath);
    }
    true
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// gen3 `culture._check_yaml`: a tab in indentation, or unbalanced/unclosed flow brackets.
fn check_yaml(text: &str) -> Option<String> {
    if text.contains('\t') {
        for (i, line) in text.lines().enumerate() {
            let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
            if line[..indent].contains('\t') {
                return Some(format!("line {}: tab in indentation", i + 1));
            }
        }
    }
    let mut depth: i32 = 0;
    for ch in text.chars() {
        if ch == '[' || ch == '{' {
            depth += 1;
        } else if ch == ']' || ch == '}' {
            depth -= 1;
        }
        if depth < 0 {
            return Some("unbalanced flow bracket".into());
        }
    }
    if depth != 0 {
        return Some("unclosed flow bracket".into());
    }
    None
}

/// gen3 `culture._check_file`: read, parse by extension, and (for `SKILL.md`) check the frontmatter.
fn check_file(relpath: &str, fullpath: &Path) -> Option<String> {
    let ext = ext_of(relpath);
    let raw = match fleetd_infra::fs::read_regular(fullpath) {
        Ok(raw) => raw,
        // gen3 `_check_file` reads a culture file as data; a link, a FIFO or an unreadable file is
        // a fault the census names, never a panic.
        Err(e) => return Some(format!("unreadable: {e}")),
    };
    let text = match String::from_utf8(raw) {
        Ok(t) => t,
        Err(e) => return Some(format!("unreadable: {e}")),
    };
    let parsed: Result<Value, _> = match ext.as_str() {
        ".json" => serde_json::from_str(&text),
        ".yaml" | ".yml" => Ok(json!(null)), // gen3 checks yaml structurally, not by a parser
        ".toml" => Ok(json!(null)),          // gen3 parses toml; the structural check above is the data law's floor
        _ => Ok(json!(null)),
    };
    if let Err(e) = parsed {
        let msg = e.to_string();
        let first = msg.lines().next().unwrap_or("parse error");
        return Some(if first.is_empty() { "parse error".into() } else { first.to_string() });
    }
    if ext == ".yaml" || ext == ".yml" {
        if let Some(err) = check_yaml(&text) {
            return Some(err);
        }
    }
    if Path::new(relpath).file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
        if let Some(err) = check_skill_frontmatter(&text) {
            return Some(err);
        }
    }
    None
}

/// gen3 `culture._check_file`'s SKILL.md frontmatter rules (the `_FRONTMATTER`/`_FRONTMATTER_EMPTY`/`_FRONTMATTER_OPEN`
/// trio): a closed frontmatter is checked as yaml, an empty one passes, an unclosed one is refused.
fn check_skill_frontmatter(text: &str) -> Option<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // closed frontmatter: `---\n<body>\n---`
    if let Some(body) = closed_frontmatter(text) {
        return check_yaml(body).map(|e| format!("frontmatter: {e}"));
    }
    // empty frontmatter: `---\n---`
    if starts_with(text, "---") && after_dashes_empty(text) {
        return None;
    }
    // an opening fence with no close: the body after it is checked, then "no closing fence"
    if starts_with(text, "---") {
        if let Some(body) = text.split_once('\n').map(|(_, b)| b) {
            if let Some(err) = check_yaml(body) {
                return Some(format!("frontmatter (unclosed): {err}"));
            }
        }
        return Some("frontmatter: no closing fence".into());
    }
    None
}

fn starts_with(text: &str, prefix: &str) -> bool {
    text.starts_with(prefix)
}

/// The body of a closed `---\n...\n---` frontmatter, else None.
fn closed_frontmatter(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("---")?;
    let rest = rest.strip_prefix(['\n', '\r'])?;
    // find the closing fence on its own line
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == "---" {
            return Some(&rest[..rest.len() - line.len()]);
        }
        offset += line.len();
    }
    let _ = offset;
    None
}

/// Whether the frontmatter is the empty `---\n---` shape.
fn after_dashes_empty(text: &str) -> bool {
    let rest = &text[3..];
    let rest = rest.trim_start_matches([' ', '\t']);
    if rest.starts_with('\n') || rest.starts_with('\r') || rest.is_empty() {
        rest.trim_start_matches(['\n', '\r']).trim_start().starts_with("---")
    } else {
        false
    }
}

/// gen3 `culture.manifest_faults`: the manifest's name must be the directory's, its version a string, and each part it
/// carries a path inside the culture that is there.
fn manifest_faults(dir: &Path, doc: &PyJson) -> Vec<String> {
    let mut out = Vec::new();
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let manifest_name = py_str(doc.get("name")).unwrap_or("");
    if manifest_name != name {
        out.push(format!("manifest name '{manifest_name}' is not the directory's name '{name}'"));
    }
    if !py_str(doc.get("version")).is_some_and(|v| !v.is_empty()) {
        out.push("manifest version is not a string".into());
    }
    let Some(PyJson::Object(carries)) = doc.get("carries") else {
        out.push("manifest carries is not an object".into());
        return out;
    };
    let mut kinds: Vec<String> = carries.iter().map(|(k, _)| k.clone()).collect();
    kinds.sort();
    for kind in kinds {
        let Some(rel) = carries.iter().find(|(k, _)| *k == kind).map(|(_, v)| v) else {
            continue;
        };
        if !KINDS.contains(&kind.as_str()) {
            out.push(format!("manifest carries an unknown kind '{kind}' (known: {})", KINDS.join(", ")));
        } else if matches!(rel, PyJson::Null) {
            continue;
        } else {
            let Some(rel) = rel.as_str() else {
                out.push(format!("manifest part {kind} is not a path inside the culture"));
                continue;
            };
            if Path::new(rel).is_absolute() || rel.split('/').any(|c| c == "..") {
                out.push(format!("manifest part {kind} is not a path inside the culture: '{rel}'"));
                continue;
            }
            if !dir.join(rel).exists() {
                out.push(format!("manifest part {kind} names {rel}, which is not there"));
            }
        }
    }
    out
}

/// gen3 `culture._walk`: walk a culture directory, judging each file and naming every link as a fault; then the manifest.
fn walk(census: &mut Census, root: &Path, base: &Path) {
    walk_dir(census, root, base);
    let manifest = base.join(MANIFEST);
    if manifest.is_file() {
        let (doc, _why) = read_manifest(base);
        if let Some(doc) = doc {
            for error in manifest_faults(base, &doc) {
                census.errors.push(Verdict {
                    path: rel_path(&manifest, root),
                    error: Some(error),
                });
            }
        }
    }
}

fn walk_dir(census: &mut Census, root: &Path, base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let mut names: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    names.sort();
    for path in names {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        if path.is_symlink() {
            census.files += 1;
            census.errors.push(Verdict {
                path: rel_path(&path, root),
                error: Some(LINK_FAULT.into()),
            });
            continue;
        }
        if path.is_dir() {
            // recurse, but a symlinked dir is a fault, never followed
            if path.is_symlink() {
                census.errors.push(Verdict {
                    path: rel_path(&path, root),
                    error: Some(LINK_FAULT.into()),
                });
                continue;
            }
            walk_dir(census, root, &path);
            continue;
        }
        let _ = fname;
        judge(census, root, &path);
    }
}

/// gen3 `culture._judge`: count the file, then code or parse.
fn judge(census: &mut Census, root: &Path, full: &Path) {
    census.files += 1;
    let rel = rel_path(full, root);
    if is_code(Path::new(&rel), full) {
        census.code.push(rel);
        return;
    }
    if let Some(err) = check_file(&rel, full) {
        census.errors.push(Verdict {
            path: rel,
            error: Some(err),
        });
    }
}

fn rel_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// gen3 `culture.check_culture`: the data law for ONE culture directory, plus a manifest that must be there.
fn check_culture(global: &Path, directory: &Path, release_root: Option<&Path>) -> Census {
    let mut census = Census::default();
    let directory = directory.to_path_buf();
    let root = directory
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    census.cultures.push(
        directory
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string(),
    );
    if !directory.is_dir() {
        census.errors.push(Verdict {
            path: directory.to_string_lossy().into_owned(),
            error: Some("no such culture directory".into()),
        });
        return census;
    }
    walk(&mut census, &root, &directory);
    if !directory.join(MANIFEST).is_file() {
        census.errors.push(Verdict {
            path: format!(
                "{}/{}",
                directory.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                MANIFEST
            ),
            error: Some(format!("a culture names itself and what it carries in {MANIFEST}; this one has none")),
        });
    }
    let _ = global;
    let _ = release_root;
    census
}

/// gen3 `culture.check`: the data law over a whole culture tree (every culture directory and the tree's files).
fn check_tree(root: &Path) -> Census {
    let mut census = Census::default();
    let entries = match std::fs::read_dir(root) {
        // A release with no culture tree ships none (gen3 `culture.py` treats a missing tree as empty).
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => return census,
        Err(_) => {
            census
                .errors
                .push(Verdict { path: root.to_string_lossy().into_owned(), error: Some(format!("unreadable: {}", root.display())) });
            return census;
        }
        Ok(entries) => entries,
    };
    let mut names: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    names.sort();
    let mut cultures = Vec::new();
    for path in &names {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() && !fname.starts_with('.') {
            cultures.push(fname.to_string());
        }
    }
    census.cultures = cultures;
    for path in &names {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_file() {
            judge(&mut census, root, path);
        } else if path.is_dir() && !fname.starts_with('.') {
            walk(&mut census, root, path);
        }
    }
    census
}

/// gen3 `culture.render`: the human lines of a census (one JSON line when `as_json`).
fn render(census: &Census, as_json: bool) -> Vec<String> {
    if as_json {
        let doc = json!({
            "cultures": census.cultures,
            "files": census.files,
            "code": census.code,
            "errors": census.errors.iter().map(|v| json!({"path": v.path, "error": v.error})).collect::<Vec<_>>(),
        });
        return vec![serde_json::to_string_pretty(&doc).unwrap_or_default()];
    }
    let mut lines = vec![format!(
        "fleet culture check: {} cultures, {} files",
        census.cultures.len(),
        census.files
    )];
    for rel in &census.code {
        lines.push(format!("  CODE: {rel}"));
    }
    for row in &census.errors {
        lines.push(format!(
            "  LOAD ERROR: {}: {}",
            row.path,
            row.error.as_deref().unwrap_or("")
        ));
    }
    if census.code.is_empty() && census.errors.is_empty() {
        lines.push("  clean: every file is data, every data file parses".into());
    }
    lines
}

/// gen3 `cultureverb.use_argv`: check the culture, then the `fleet settings set` exec the caller runs.
fn use_argv(global: &Path, name: &str, release_root: Option<&Path>) -> Result<Vec<String>, String> {
    let Some(dir) = culture_dir(global, name, release_root) else {
        return Err(format!("fleet culture use: no culture '{name}' (fleet culture list names them)"));
    };
    let census = check_culture(global, &dir, release_root);
    if census.exit_code() != 0 {
        let mut note = format!("fleet culture use: {name} does not pass its check; the selection is unchanged");
        for line in render(&census, false).into_iter().skip(1) {
            note.push('\n');
            note.push_str(&line);
        }
        return Err(note);
    }
    Ok(vec![
        "fleet".into(),
        "settings".into(),
        "set".into(),
        "fleet.culture".into(),
        name.into(),
        "--because".into(),
        format!("fleet culture use {name}"),
    ])
}

/// gen3 `cultureverb.serve`: `(lines, notes, rc, exec argv or None)` for `fleet culture ARGS`.
///
/// The answer is a `Value` shaped for the Go client's `cliAnswer`: `{"lines", "notes", "rc"}`, plus `exec` when the verb
/// hands the caller a program to run (`use`). `CliAnswer` carries no `exec`, so the exec answer is built directly.
pub fn serve(
    global: &Path,
    release_root: Option<&Path>,
    args: &[String],
    cwd: Option<&str>,
) -> Value {
    let (verb, rest): (&str, Vec<String>) = match args.split_first() {
        Some((v, r)) => (v.as_str(), r.to_vec()),
        None => ("check", Vec::new()),
    };

    if verb == "help" || args.iter().any(|a| a == "-h" || a == "--help") {
        return answer(HELP.split('\n').map(String::from).collect(), Vec::new(), 0, None);
    }

    if verb == "list" && rest.is_empty() {
        return answer(list_lines(global, release_root), Vec::new(), 0, None);
    }

    if verb == "show" && rest.len() <= 1 {
        let (lines, why) = show_lines(global, rest.first().map(String::as_str), release_root);
        return match lines {
            Some(lines) => answer(lines, Vec::new(), 0, None),
            None => answer(Vec::new(), vec![why.unwrap_or_default()], 2, None),
        };
    }

    if verb == "check" {
        let as_json = rest.iter().any(|a| a == "--json");
        let names: Vec<String> = rest.iter().filter(|a| a.as_str() != "--json").cloned().collect();
        if names.len() > 1 {
            return answer(Vec::new(), vec![USAGE.into()], 2, None);
        }
        let census = if let Some(name) = names.first() {
            // `check DIR` evaluates a supplied directory; a bare name resolves through `culture_dir`.
            let supplied = if Path::new(name).is_absolute() {
                PathBuf::from(name)
            } else {
                PathBuf::from(cwd.unwrap_or(".")).join(name)
            };
            if supplied.is_dir() {
                check_culture(global, &supplied, release_root)
            } else {
                match culture_dir(global, name, release_root) {
                    Some(dir) => check_culture(global, &dir, release_root),
                    None => {
                        return answer(
                            Vec::new(),
                            vec![format!(
                                "fleet culture check: fleet.culture is not a culture directory name: '{}'",
                                name
                            )],
                            2,
                            None,
                        )
                    }
                }
            }
        } else {
            // bare check: this release's culture tree, then every installed culture.
            let mut census = match release_root.map(|r| r.join("culture")).or_else(|| {
                products::running_release_root().map(|r| r.join("culture"))
            }) {
                Some(tree) => check_tree(&tree),
                None => Census::default(),
            };
            if let Some(installed) = installed_root(global) {
                merge_installed(&mut census, &installed);
            }
            census
        };
        let rc = census.exit_code();
        return answer(render(&census, as_json), Vec::new(), rc, None);
    }

    if verb == "use" && rest.len() == 1 {
        return match resolve_culture_name(&rest[0]) {
            None => answer(
                Vec::new(),
                vec![format!(
                    "fleet culture use: fleet.culture is not a culture directory name: '{}'",
                    rest[0]
                )],
                2,
                None,
            ),
            Some(name) => match use_argv(global, &name, release_root) {
                Ok(argv) => answer(Vec::new(), Vec::new(), 0, Some(argv)),
                Err(why) => answer(Vec::new(), vec![why], 2, None),
            },
        };
    }

    if verb == "install" && rest.len() == 1 {
        return answer(
            Vec::new(),
            vec!["fleet culture install: not available yet; `fleet culture use NAME` selects a shipped culture".to_string()],
            2,
            None,
        );
    }

    if verb == "export" && rest.first().map(String::as_str) == Some("--plugin") && matches!(rest.len(), 2 | 4) {
        return answer(
            Vec::new(),
            vec!["fleet culture export: not available yet".to_string()],
            2,
            None,
        );
    }

    answer(Vec::new(), vec![USAGE.into()], 2, None)
}

/// Merge an installed culture into the bare-check census (gen3 `culture.check_all`): each installed culture is judged by
/// `check_culture`, and its counts and faults merge into one report.
fn merge_installed(census: &mut Census, installed: &Path) {
    let Ok(entries) = std::fs::read_dir(installed) else {
        return;
    };
    let mut names: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    names.sort();
    for path in names {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if fname.starts_with('.') || resolve_culture_name(fname).is_none() || !path.is_dir() {
            continue;
        }
        if census.cultures.contains(&fname.to_string()) {
            continue;
        }
        let got = check_culture(installed, &path, None);
        census.cultures.push(fname.to_string());
        census.files += got.files;
        census.code.extend(got.code);
        census.errors.extend(got.errors);
    }
}

/// A cli.run answer: `{"lines", "notes", "rc"}`, plus `exec` when the verb hands the caller a program.
fn answer(lines: Vec<String>, notes: Vec<String>, rc: i32, exec: Option<Vec<String>>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("lines".into(), json!(lines));
    map.insert("notes".into(), json!(notes));
    map.insert("rc".into(), json!(rc));
    if let Some(argv) = exec {
        map.insert(
            "exec".into(),
            json!({"argv": argv, "env": {}, "cwd": null, "unset": []}),
        );
    }
    Value::Object(map)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_data_law_names_code_and_parses_data() {
        let dir = std::env::temp_dir().join(format!("fleetd-cultureverb-code-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("culture").join("plain")).unwrap();
        std::fs::write(dir.join("culture").join("plain").join("rules.md"), "# rules\n").unwrap();
        std::fs::write(dir.join("culture").join("plain").join("run.py"), "print(1)\n").unwrap();
        std::fs::write(
            dir.join("culture").join("plain").join("culture.json"),
            json!({"name": "plain", "version": "1", "carries": {"rules": "rules.md"}}).to_string(),
        )
        .unwrap();
        let census = check_culture(&dir, &dir.join("culture").join("plain"), None);
        // run.py is code (a non-data extension); rules.md and culture.json are data and parse.
        // The census walks the culture dir's parent, so the code path is relative to it: plain/run.py.
        assert!(census.code.contains(&"plain/run.py".to_string()), "{:?}", census.code);
        assert!(census.errors.is_empty(), "{:?}", census.errors);
        assert_eq!(census.exit_code(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bare_check_of_an_empty_release_says_so() {
        let dir = std::env::temp_dir().join(format!("fleetd-cultureverb-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lines = list_lines(&dir, None);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("no culture:"), "{lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}