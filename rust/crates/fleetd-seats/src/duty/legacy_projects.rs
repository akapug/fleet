use super::*;

const KEY: &str = "seats.sandbox_projects";
const NEXT: &str = "use the separate project box instead";

fn projects(global: &Path, settings: &Map<String, Value>) -> Result<Vec<String>, String> {
    let Some(raw) = settings.get(KEY) else { return Ok(Vec::new()) };
    let invalid = || format!("invalid {KEY}: cannot confirm project isolation; {NEXT}");
    let words = raw.as_array().ok_or_else(invalid)?;
    words.iter().map(|word| {
        let (name, mode) = word.as_str().and_then(|s| s.split_once('=')).ok_or_else(invalid)?;
        if mode.trim() != "bwrap" || crate::ownaccount::folder(global, name.trim()).is_none() { return Err(invalid()) }
        Ok(name.trim().to_owned())
    }).collect()
}

/// A census row names its seat from the process environment, not a trusted project binding.
/// Neither who view can safely trim those rows. Decide before opening even the target record.
pub(crate) fn allow_who(duty: &SeatsDuty, call: Option<&Call<'_>>) -> Result<(), CliAnswer> {
    let unknown = || CliAnswer::refuse(1, "Cannot show the host census: the caller's project or its isolation rules could not be confirmed.".into());
    let global = &duty.global_dir;
    let settings = read_settings_cached(global).map_err(|_| unknown())?;
    let list = projects(global, &settings).map_err(|_| unknown())?;
    if list.is_empty() { return Ok(()) }
    let call = call.ok_or_else(unknown)?;
    let caller = call.caller.ok_or_else(unknown)?;
    // The front serializes a proved non-seat principal (e.g. the administrator) with a null seat_id.
    if caller.get("seat_id") == Some(&Value::Null) && call.caller_text("principal_id").is_some_and(|p| !p.is_empty()) {
        return Ok(())
    }
    let seat = call.seat().ok_or_else(unknown)?;
    if !call.roster.current_seat(caller) { return Err(unknown()) }
    let record = duty.register().get_map(seat).ok().flatten().ok_or_else(unknown)?;
    // Only a launch has a trustworthy folder fallback. A request's cwd proves nothing.
    let project = record.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or_else(unknown)?;
    let (names, paths) = crate::ownaccount::known(global, project).map_err(|_| unknown())?;
    if paths.len() != 1 { return Err(unknown()) }
    if list.iter().any(|name| names.contains(&name.to_lowercase())) {
        return Err(CliAnswer::refuse(1, "This project is isolated. The host census cannot be limited to its agents, so this view is unavailable.".into()))
    }
    Ok(())
}

/// Match the old launcher, including a project named by its checkout or inferred from a lane.
pub(super) fn allow_start(duty: &SeatsDuty, record: &Map<String, Value>, cwd: &Path, settings: &Map<String, Value>) -> Result<(), String> {
    let global = &duty.global_dir;
    let list = projects(global, settings)?;
    if list.is_empty() { return Ok(()) }
    let unread = |why: String| format!("cannot confirm project isolation ({KEY}): {why}; {NEXT}");
    let said = record.get("project").and_then(Value::as_str).map(str::trim).unwrap_or_default();
    let (mut names, paths) = crate::ownaccount::known(global, said).map_err(unread)?;
    if paths.is_empty() {
        let here = super::addfill::project_of_folder(global, &cwd.to_string_lossy()).map_err(unread)?.unwrap_or_default();
        names.extend(crate::ownaccount::known(global, &here).map_err(unread)?.0);
    }
    if let Some(name) = list.iter().find(|name| names.contains(&name.to_lowercase())) {
        let saved = settings.get("seats.sandbox_destinations").and_then(Value::as_array).is_some_and(|entries| {
            entries.iter().filter_map(|v| v.as_str()?.split_once('=')).any(|(p, _)| names.contains(&p.trim().to_lowercase()))
        });
        let review = if saved { "; review its saved seats.sandbox_destinations there" } else { "" };
        return Err(format!("project {name} is marked isolated in {KEY}; the hub no longer provides that isolation; {NEXT}{review}"));
    }
    Ok(())
}

const UNKNOWN: &str = "cannot confirm project isolation";

/// The record is the authority for the next launch, not the caller's requested project or cwd.
fn require_unboxed(duty: &SeatsDuty, record: &Map<String, Value>, settings: &Map<String, Value>) -> Result<(), String> {
    let project = record.get("project").and_then(Value::as_str).unwrap_or_default().trim();
    let cwd = record.get("worktree").and_then(Value::as_str).map(Path::new);
    allow_start(duty, record, cwd.unwrap_or(Path::new("/")), settings)?;
    if crate::ownaccount::known(&duty.global_dir, project)?.1.len() != 1 { return Err(UNKNOWN.into()) }
    Ok(())
}

pub(super) fn allow_self_change(duty: &SeatsDuty, seat: &str) -> Result<(), String> {
    let settings = read_settings_cached(&duty.global_dir)?;
    if projects(&duty.global_dir, &settings)?.is_empty() { return Ok(()) }
    let record = duty.register().peek_map(seat).map_err(|_| UNKNOWN)?.ok_or(UNKNOWN)?;
    require_unboxed(duty, &record, &settings)
}

/// A bare pane has no project sandbox. Check caller and both saved paths independently:
/// an unowned session id does not make a seat's config home safe to open on the host.
pub(super) fn allow_bare_resume(duty: &SeatsDuty, call: &Call<'_>, row: &Value, home: Option<&Path>) -> Result<(), String> {
    let global = &duty.global_dir;
    let settings = read_settings_cached(global)?;
    let list = projects(global, &settings)?;
    if list.is_empty() { return Ok(()) }
    let caller = call.caller.ok_or(UNKNOWN)?;
    let principal = caller.get("seat_id") == Some(&Value::Null) && call.caller_text("principal_id").is_some_and(|p| !p.is_empty());
    if !principal {
        let seat = call.seat().ok_or(UNKNOWN)?;
        if !call.roster.current_seat(caller) { return Err(UNKNOWN.into()) }
        let record = duty.register().peek_map(seat).map_err(|_| UNKNOWN)?.ok_or(UNKNOWN)?;
        require_unboxed(duty, &record, &settings)?;
    }
    let real = |p: &Path| std::fs::canonicalize(p).ok().filter(|r| p.is_absolute() && r.is_dir()).ok_or(UNKNOWN);
    let cwd = real(Path::new(row.get("cwd").and_then(Value::as_str).ok_or(UNKNOWN)?))?;
    let home = real(home.ok_or(UNKNOWN)?)?;
    for name in &list {
        let (_, paths) = crate::ownaccount::known(global, name)?;
        let [path] = paths.as_slice() else { return Err(UNKNOWN.into()) };
        let root = real(Path::new(path))?;
        let rooms = PathBuf::from(format!("{}-wt", root.display()));
        let linked = lanes(&root.join(".git"))?;
        let account = crate::ownaccount::of(global, path)?;
        if [&cwd, &home].iter().any(|p| p.starts_with(&root) || p.starts_with(&rooms) || linked.iter().any(|lane| p.starts_with(lane))
            || account.as_ref().is_some_and(|own| p.starts_with(&own.home))) {
            return Err(format!("session uses an isolated project ({name}); {NEXT}"));
        }
    }
    let register = duty.register();
    for seat in register.names().map_err(|_| UNKNOWN)? {
        let record = register.peek_map(&seat).map_err(|_| UNKNOWN)?.ok_or(UNKNOWN)?;
        let uses = |path: &Path| [&home, &cwd].iter().any(|p| p.starts_with(path) || crate::rehome::same_dir(p, path));
        if uses(&global.join("seats").join(&seat)) || ["config_home", "worktree"].iter().any(|key| {
            record.get(*key).and_then(Value::as_str).map(Path::new).filter(|p| p.is_absolute()).is_some_and(uses)
        }) {
            require_unboxed(duty, &record, &settings)?;
        }
    }
    Ok(())
}

/// The lanes of the repository `git` that stand: each folder, with git's own folder for it. A git outside reads both to learn
/// which config is a lane's, so one that leads elsewhere, or says more than a lane's own words, is an Err: an agent that was
/// walled off can have written it.
fn lanes(git: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = git.join("worktrees");
    let unread = |e: std::io::Error| format!("the lanes of {} do not read ({e})", git.display());
    let entries = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.map_err(unread)?,
    };
    let said = |file: PathBuf| fleetd_infra::fs::read_regular(&file).map(|b| String::from_utf8_lossy(&b).trim().to_owned());
    let real = |path: PathBuf| std::fs::canonicalize(path).unwrap_or_default();
    let mut lanes = Vec::new();
    for entry in entries {
        let admin = entry.map_err(unread)?.path();
        // One with no folder is no lane any more, and git drops it.
        let Ok(dot) = said(admin.join("gitdir")).map(|to| admin.join(to)) else { continue };
        let Some(room) = dot.parent().filter(|_| dot.symlink_metadata().is_ok()) else { continue };
        let leads = |to: &str| to.strip_prefix("gitdir: ").is_some_and(|to| real(room.join(to)) == admin);
        if !said(dot.clone()).is_ok_and(|to| leads(&to)) || !said(admin.join("commondir")).is_ok_and(|to| real(admin.join(to)) == *git) {
            return Err(format!("its lane {} says that its git is somewhere else than {}: look at it, then take it away with `fab work release`", room.display(), admin.display()));
        }
        crate::recipe::plain_lane_config(&admin)?;
        lanes.push(real(room.to_path_buf()));
    }
    Ok(lanes)
}
