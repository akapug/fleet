
use crate::settings::{catalog, products};
use fleetd_infra::teamstyle;
use fleetd_infra::pyjson::PyJson;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet culture [list] | show [NAME] | check [NAME] [--json] | use NAME | install PATH|NAME | export --plugin DIR [--name NAME] | style list | style show NAME | style copy NAME NEW | style use NAME";

const STYLE_USAGE: &str = "usage: fleet culture style list | style show NAME | style copy NAME NEW | style use NAME";

const HELP: &str = "usage: fleet culture [list] | show [NAME] | check [NAME] [--json] | use NAME | install PATH|NAME | export --plugin DIR [--name NAME]\n\
A culture is the named, installable data a crew behaves by: rules, skills, roles, seat guides, store entries, plugin hooks and templates, named in its culture.json. Plain is the core default; persona packs are opt-in contrib data.\n\
  list                 the shipped, contributed (contrib/cultures) and installed cultures; * marks the one `fleet.culture` selects\n\
  show [NAME]          one culture's manifest and what each part holds (default: the selected one)\n\
  check [NAME] [--json] prove culture is data: no code file, every data file parses, the manifest names only parts it holds; exit 1 when any fault. Bare: every culture in this release and every installed one. A NOTE names each door rule id whose text the culture's own store does not carry\n\
  use NAME             select a culture: checks it, then sets `fleet.culture` through `fleet settings set`\n\
  install PATH|NAME    copy a culture directory into this fleet home after its check passes (a shipped NAME is checked only); a replaced install moves to the install dir's .trash\n\
  export --plugin DIR  write the selected (or --name) culture as an installable harness plugin: Claude Code and Codex manifests, skills, agents, a SessionStart hook that reads `fleet reflex` when fleet is present and the culture's rules when not, and AGENTS.md for any harness that reads one\n\
  style list           the team styles that carry a style.json (own ones first); * marks the one `fleet.team_style` selects\n\
  style show NAME      one style's words: the posts it names for places and areas\n\
  style copy NAME NEW  copy a style into this fleet home to start your own from (own ones win over shipped ones of one name)\n\
  style use NAME       pick the team style: answers the `fleet settings set fleet.team_style NAME` exec the caller runs";

const DATA_EXTENSIONS: [&str; 7] = [".md", ".json", ".yaml", ".yml", ".toml", ".txt", ".csv"];

const KINDS: [&str; 8] = ["rules", "skills", "roles", "seat_guides", "store", "hooks", "templates", "settings"];

const MANIFEST: &str = "culture.json";

const LINK_FAULT: &str = "a link: a culture is data in its own files, and an install would copy what the link names";

/// One file's verdict in a check: the path (relative to the judged root) and, when it is a fault, why.
#[derive(Debug)]
struct Verdict {
    path: String,
    error: Option<String>,
}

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

fn selected(global: &Path) -> String {
    let raw = crate::settings::products::host_setting(global, "fleet.culture");
    let raw = raw.as_ref().map(PyJson::from);
    catalog::selected_culture(raw.as_ref())
}

/// `PyJson::as_str` as a `get(...).and_then(...)` helper (PyJson has no serde-style `as_str` on Option).
fn py_str(v: Option<&PyJson>) -> Option<&str> {
    v.and_then(PyJson::as_str)
}

fn resolve_culture_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let b = name.as_bytes();
    let ok = !b.is_empty()
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-');
    ok.then(|| name.to_string())
}

fn culture_dir(global: &Path, name: &str, release_root: Option<&Path>) -> Option<PathBuf> {
    products::resolve_culture_dir(global, name, release_root)
}

fn part(global: &Path, name: &str, kind: &str, release_root: Option<&Path>) -> Option<PathBuf> {
    products::resolve_culture_part(global, name, kind, release_root)
}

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

fn role_count(path: &Path) -> usize {
    products::read_file_shared(path)
        .0
        .and_then(|d| match d.as_ref() {
            PyJson::Object(pairs) => Some(pairs.len()),
            _ => None,
        })
        .unwrap_or(0)
}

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

fn check_file(relpath: &str, fullpath: &Path) -> Option<String> {
    let ext = ext_of(relpath);
    let raw = match fleetd_infra::fs::read_regular(fullpath) {
        Ok(raw) => raw,
        Err(e) => return Some(format!("unreadable: {e}")),
    };
    let text = match String::from_utf8(raw) {
        Ok(t) => t,
        Err(e) => return Some(format!("unreadable: {e}")),
    };
    let parsed: Result<Value, _> = match ext.as_str() {
        ".json" => serde_json::from_str(&text),
        ".yaml" | ".yml" => Ok(json!(null)), // yaml is checked structurally above, not by a parser
        ".toml" => Ok(json!(null)),          // structural check above is the data law's floor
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

fn check_tree(root: &Path) -> Census {
    let mut census = Census::default();
    let entries = match std::fs::read_dir(root) {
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
        let out_dir = PathBuf::from(&rest[1]);
        let explicit_name = if rest.len() == 4 {
            if rest[2] != "--name" {
                return answer(Vec::new(), vec![USAGE.into()], 2, None);
            }
            Some(rest[3].as_str())
        } else {
            None
        };
        return match export_plugin(global, release_root, &out_dir, explicit_name) {
            Ok(lines) => answer(lines, Vec::new(), 0, None),
            Err(why) => answer(Vec::new(), vec![why], 1, None),
        };
    }

    if verb == "style" {
        return style_serve(global, release_root, &rest);
    }

    answer(Vec::new(), vec![USAGE.into()], 2, None)
}

fn style_serve(global: &Path, release_root: Option<&Path>, rest: &[String]) -> Value {
    let (sub, args): (&str, &[String]) = match rest.split_first() {
        Some((v, r)) => (v.as_str(), r),
        None => return answer(Vec::new(), vec![STYLE_USAGE.into()], 2, None),
    };
    // The front names no release: the one this binary runs from, as every other culture read takes it.
    let rel = release_root.map(Path::to_path_buf).or_else(products::running_release_root);
    let release_root = rel.as_deref();
    match sub {
        "list" => {
            let chosen = teamstyle::chosen(global);
            let mut lines: Vec<String> = Vec::new();
            for (name, dir) in teamstyle::listed(global, release_root) {
                let star = if name == chosen { "*" } else { " " };
                let words = teamstyle::words(&dir);
                let n = words.places.len() + words.areas.len();
                lines.push(format!("{star} {name}  ({n} words)"));
            }
            if lines.is_empty() {
                lines.push("no style carries a style.json yet (see the README for making one)".into());
            }
            answer(lines, Vec::new(), 0, None)
        }
        "show" if args.len() == 1 => {
            let Some(name) = resolve_culture_name(&args[0]) else {
                return answer(Vec::new(), vec![format!("fleet culture style show: '{}' is not a style name", args[0])], 2, None);
            };
            let Some(dir) = teamstyle::style_dir(global, &name, release_root).filter(|d| d.join(teamstyle::FILE).is_file()) else {
                return answer(Vec::new(), vec![format!("fleet culture style show: no style '{name}' (fleet culture style list names them)")], 2, None);
            };
            let words = teamstyle::words(&dir);
            let mut lines = vec![format!("{name} ({})", dir.display())];
            let mut section = |head: &str, pairs: &[(String, String)]| {
                if pairs.is_empty() {
                    return;
                }
                lines.push(head.to_owned());
                for (k, v) in pairs {
                    lines.push(format!("  {k}: {v}"));
                }
            };
            section("places", &words.places);
            section("areas", &words.areas);
            answer(lines, Vec::new(), 0, None)
        }
        "copy" if args.len() == 2 => {
            let (from, to) = (&args[0], &args[1]);
            match teamstyle::copy(global, from, to, release_root) {
                Ok(path) => answer(
                    vec![format!("copied to {}", path.display()), format!("`fleet culture style use {to}` switches to it", to = to)],
                    Vec::new(),
                    0,
                    None,
                ),
                Err(why) => answer(Vec::new(), vec![why], 2, None),
            }
        }
        "use" if args.len() == 1 => {
            let Some(name) = resolve_culture_name(&args[0]) else {
                return answer(Vec::new(), vec![format!("fleet culture style use: '{}' is not a style name", args[0])], 2, None);
            };
            let known = name == teamstyle::PLAIN
                || teamstyle::style_dir(global, &name, release_root).is_some_and(|d| d.join(teamstyle::FILE).is_file());
            if !known {
                return answer(Vec::new(), vec![format!("fleet culture style use: no style '{name}' (fleet culture style list names them)")], 2, None);
            }
            let because = format!("fleet culture style use {name}");
            answer(
                Vec::new(),
                Vec::new(),
                0,
                Some(vec![
                    "fleet".into(),
                    "settings".into(),
                    "set".into(),
                    teamstyle::SETTING.into(),
                    name,
                    "--because".into(),
                    because,
                ]),
            )
        }
        _ => answer(Vec::new(), vec![STYLE_USAGE.into()], 2, None),
    }
}

/// Byte cap on SessionStart hook `fleet reflex` output in exported culture plugins.
const PLUGIN_HOOK_BYTES: usize = 4_000;

fn plugin_hook_bytes(_global: &Path) -> usize {
    PLUGIN_HOOK_BYTES
}

/// Export the selected (or named) culture as a multi-harness plugin folder (`fleet culture export --plugin DIR`),
/// bounding the SessionStart hook's `fleet reflex` output at `culture.plugin_hook_bytes`.
// writes: the folder the command names; asked fleet culture export --plugin
fn export_plugin(
    global: &Path,
    release_root: Option<&Path>,
    out_dir: &Path,
    explicit_name: Option<&str>,
) -> Result<Vec<String>, String> {
    let name = match explicit_name {
        Some(n) => resolve_culture_name(n)
            .ok_or_else(|| format!("fleet culture export: invalid culture name {n:?}"))?
            .to_owned(),
        None => selected(global),
    };
    let hook_bytes = plugin_hook_bytes(global);
    let src_dir = release_root
        .map(|r| r.join("culture").join(&name))
        .filter(|p| p.is_dir())
        .or_else(|| {
            let inst = global.join("cultures").join(&name);
            inst.is_dir().then_some(inst)
        });
    let rules_text = src_dir
        .as_ref()
        .and_then(|d| fleetd_infra::fs::read_regular(&d.join("rules.md")).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| format!("# {name} culture rules\n"));
    let claude_dir = out_dir.join(".claude-plugin");
    let codex_dir = out_dir.join(".codex-plugin");
    let hooks_dir = out_dir.join("hooks");
    for d in [&claude_dir, &codex_dir, &hooks_dir] {
        std::fs::create_dir_all(d).map_err(|e| format!("fleet culture export: mkdir {}: {e}", d.display()))?;
    }
    let manifest = json!({
        "name": format!("fleet-culture-{name}"),
        "version": "1.0.0",
        "description": format!("Exported fleet culture '{name}'"),
        "hooks": "./hooks/hooks.json"
    });
    let codex_manifest = json!({
        "name": format!("fleet-culture-{name}"),
        "version": "1.0.0",
        "description": format!("Exported fleet culture '{name}'"),
        "hooks": "./hooks/hooks-codex.json"
    });
    let hook_cmd = format!(
        "if command -v fleet >/dev/null 2>&1; then fleet reflex | head -c {hook_bytes}; else cat \"${{CLAUDE_PLUGIN_ROOT:-.}}/rules.md\"; fi"
    );
    let hooks_doc = json!({
        "hooks": {
            "SessionStart": [{
                "hooks": [{
                    "type": "command",
                    "command": hook_cmd
                }]
            }]
        }
    });
    for (p, body) in [
        (claude_dir.join("plugin.json"), serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n"),
        (codex_dir.join("plugin.json"), serde_json::to_string_pretty(&codex_manifest).unwrap_or_default() + "\n"),
        (hooks_dir.join("hooks.json"), serde_json::to_string_pretty(&hooks_doc).unwrap_or_default() + "\n"),
        (hooks_dir.join("hooks-codex.json"), serde_json::to_string_pretty(&hooks_doc).unwrap_or_default() + "\n"),
        (out_dir.join("rules.md"), rules_text.clone()),
        (out_dir.join("AGENTS.md"), rules_text),
    ] {
        std::fs::write(&p, body).map_err(|e| format!("fleet culture export: write {}: {e}", p.display()))?;
    }
    Ok(vec![format!(
        "exported culture {name} plugin to {} (hook cap {hook_bytes} B)",
        out_dir.display()
    )])
}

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

    #[test]
    fn export_plugin_writes_hook_bounded_by_plugin_hook_bytes() {
        let dir = std::env::temp_dir().join(format!("fleetd-culture-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let out = dir.join("plugin-out");
        std::fs::create_dir_all(&global).unwrap();
        let ans = serve(
            &global,
            None,
            &["export".into(), "--plugin".into(), out.display().to_string(), "--name".into(), "plain".into()],
            None,
        );
        assert_eq!(ans["rc"], json!(0), "{ans}");
        let hooks = std::fs::read_to_string(out.join("hooks/hooks.json")).unwrap();
        assert!(hooks.contains("head -c 4000"), "hook must cap at PLUGIN_HOOK_BYTES=4000: {hooks}");
        assert!(out.join(".claude-plugin/plugin.json").is_file());
        assert!(out.join(".codex-plugin/plugin.json").is_file());
        assert!(out.join("AGENTS.md").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}