//! Which transcript is a seat's, and the one floor measurement read beside it. The finder is the one fleet already has
//! ([`transcript::in_folder`], the one-folder probe [`transcript::newest_transcript`] walks); a stamp is read by the one
//! reader fleet already has ([`UtcTimestamp::parse_iso_utc`], through [`stamp`]).
//!

use super::*;

/// Every `projects` folder a seat's transcript may stand in: each config home's, and every minted seat's, deduped and
/// real. The proxy seats under the estate's own `seats` dir are found by [`seat_projects`], which names them.
pub(super) fn project_dirs(mount: &LoopEstate, fleet_global: &Path, fleet_home: &Path) -> Vec<String> {
    let patterns = words_setting(mount, "seatconfig.claude_homes").unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for home in fleetd_seats::home::config_homes(&patterns, fleet_home) {
        let projects = home.join("projects");
        if projects.is_dir() {
            let spelled = projects.display().to_string();
            if !out.contains(&spelled) {
                out.push(spelled);
            }
        }
    }
    for root in seat_projects(fleet_global) {
        if !out.contains(&root) {
            out.push(root);
        }
    }
    out
}

/// `sessioncatalog.seat_claude_roots`: every minted seat's Claude projects root, family and instance.
fn seat_projects(fleet_global: &Path) -> Vec<String> {
    let root = fleet_global.join("seats");
    let Ok(families) = fs::read_dir(&root) else { return Vec::new() };
    let mut out = std::collections::BTreeSet::new();
    for family in families.flatten() {
        let mut found = vec![family.path().join("claude").join("projects")];
        if let Ok(names) = fs::read_dir(family.path().join("instances")) {
            found.extend(names.flatten().map(|n| n.path().join("claude").join("projects")));
        }
        for path in found {
            if path.is_dir() {
                if let Ok(real) = fs::canonicalize(&path) {
                    out.insert(real.display().to_string());
                }
            }
        }
    }
    out.into_iter().collect()
}

/// `locate(session, cwd, dirs)`: a seat's transcript, the newest of every `projects` folder's, the cwd's own project
/// folder probed first. A session id is one path component ([`transcript::session_id`]) and a link is never followed
/// ([`transcript::in_folder`]).
pub(super) fn locate(session: Option<&str>, cwd: Option<&str>, dirs: &[String]) -> (Option<PathBuf>, String) {
    let Some(session) = session.filter(|s| !s.is_empty() && transcript::session_id(s)) else {
        return (
            None,
            match session {
                None | Some("") => "no session is bound to this seat yet".to_owned(),
                _ => "the session bound to this seat is no session id fleet reads".to_owned(),
            },
        );
    };
    let slug = cwd.unwrap_or("").replace(['/', '.'], "-");
    let mut found: Vec<PathBuf> = Vec::new();
    for d in dirs {
        let dir = Path::new(d);
        if !slug.is_empty() {
            if let Some((p, _)) = transcript::in_folder(&dir.join(&slug), session) {
                found.push(p);
                continue;
            }
        }
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            if let Some((p, _)) = transcript::in_folder(&entry.path(), session) {
                found.push(p);
            }
        }
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for p in found {
        let t = fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(bt, bp)| t > *bt || (t == *bt && p > *bp)) {
            best = Some((t, p));
        }
    }
    match best {
        Some((_, p)) => (Some(p), String::new()),
        None => (
            None,
            format!(
                "no Claude transcript for session {session} under {} config homes; a seat on another harness records no \
                 per-request context",
                dirs.len()
            ),
        ),
    }
}

/// What [`exact_index`] read: (part key to exact tokens, part key to chars as written, the file).
#[derive(Default)]
pub(super) struct Exact {
    pub counts: HashMap<String, i64>,
    pub counted: HashMap<String, JsonValue>,
    pub source: Option<String>,
}

/// `exact_index(fleet_home)`: the newest floor measurement under the fleet home, or empties.
pub(super) fn exact_index(fleet_home: &Path) -> Exact {
    let mut best = (std::time::SystemTime::UNIX_EPOCH, String::new());
    let Ok(estates) = fs::read_dir(fleet_home) else { return Exact::default() };
    for estate in estates.flatten() {
        let Ok(reviews) = fs::read_dir(estate.path().join("reviews")) else { continue };
        for review in reviews.flatten() {
            let p = review.path().join("floor").join("parts_index.json");
            let Ok(meta) = fs::metadata(&p) else { continue };
            let t = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let spelled = p.display().to_string();
            if t > best.0 || (t == best.0 && spelled > best.1) {
                best = (t, spelled);
            }
        }
    }
    if best.1.is_empty() {
        return Exact::default();
    }
    let Ok(bytes) = fs::read(&best.1) else { return Exact { source: Some(best.1), ..Exact::default() } };
    let Ok(text) = String::from_utf8(bytes) else { return Exact { source: Some(best.1), ..Exact::default() } };
    let doc: JsonValue = match serde_json::from_str(&text) {
        Ok(doc) => doc,
        Err(_) => return Exact { source: Some(best.1), ..Exact::default() },
    };
    let mut out = Exact { source: Some(best.1), ..Exact::default() };
    for (k, v) in doc.as_object().and_then(|o| o.get("parts")).and_then(JsonValue::as_object).into_iter().flatten() {
        if let Some(tokens) = v.get("tokens_exact").and_then(JsonValue::as_i64) {
            out.counts.insert(k.clone(), tokens);
        }
        out.counted.insert(k.clone(), v.get("chars").cloned().unwrap_or(JsonValue::Null));
    }
    out
}