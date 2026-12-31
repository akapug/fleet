//! EMPTY AS SHIPPED, and then nothing here is read but the list. A NAMED PROJECT'S AGENT NEVER STARTS UNWALLED: what is
//! missing or does not read refuses the start with one sentence that names the way out.
//!
//! THE REPOSITORY'S `.git` IS READ ONLY but for [`GIT_WRITES`]: a program outside runs what its `config` and
//! `hooks` name, and a mount over the one file `config` is gone from the box the moment a git outside writes it
//! anew. For the same reason every lane that stands at the start keeps its `.git` file and what git holds of where
//! it leads ([`lanes`]), and each folder on the way there is a mount itself: a folder that only holds one can be
//! moved off and laid anew.
//!
//! WHAT STAYS OPEN. A lane that comes AFTER the start is made of what the agent writes, and so is a repository it makes in a
//! folder of its own: a git that somebody runs there from outside reads its config, which can name a program. The landing
//! door asks such a lane before its git does (fleetd-land right.rs); any other git outside does not. Fleet's and Fab's own doors answer
//! by the agent's rights. The box has its own network; `project-net` lays in the one socket for its listed destinations.

use super::*;

/// The projects that are walled off, as `<project>=bwrap` words.
pub(super) const KEY: &str = "seats.sandbox_projects";
/// What of the owner's home an agent's programs stand in, as Fab keeps it for a job (fleetd-fab node_runner.rs
/// DEFAULT_SANDBOX_HOME_KEEP), and Claude Code's own versions.
const HOME_KEEP: [&str; 13] = [
    ".local/bin", ".local/lib", ".local/opt", ".local/share/claude/versions", ".local/share/uv/python", ".opencode/bin",
    ".cargo/bin", ".rustup/toolchains", ".rustup/settings.toml", ".elan/bin", ".elan/toolchains", ".nvm", ".pyenv",
];
/// The folders of a repository that a commit, a new lane and a fetch write.
const GIT_WRITES: [&str; 6] = ["objects", "refs", "logs", "worktrees", "lfs", "rr-cache"];
/// The most lanes one start shuts.
const LANES: usize = 100;
/// The folders a start names for scratch and caches, shared by every project of this computer.
const SHARED: [&str; 8] = [
    "TMPDIR", "CLAUDE_CODE_TMPDIR", "FAB_SCRATCH_DIR", "FAB_SCRATCH_ARCHIVE", "FAB_CACHE_DIR", "npm_config_cache",
    "npm_config_store_dir", "pnpm_config_store_dir",
];
/// What the box takes over from the shell that starts it, beside the start's own words: a pane's shell also holds tokens
/// (Orca's, Claude Code's, the ssh agent's). The last two are the ones a helper's start adds late.
const SHELL_WORDS: [&str; 17] = [
    "HOME", "PATH", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TERM", "COLORTERM", "TERM_PROGRAM",
    "ORCA_TERMINAL_HANDLE", "HERDR_PANE_ID", "TMUX_PANE", start_env::HELPER_AGENT_ENV, start_env::CUSTOM_HEADERS_ENV,
];

/// One walled start: its project's name in the list, what bwrap lays in, and the folders a real start makes first.
#[derive(Debug)]
pub(super) struct ProjectBox {
    name: String,
    pub(super) mounts: crate::recipe::Listed,
    make: Vec<String>,
    bwrap: String,
    network: [String; 5],
}

/// The same wall names for a launch and for a read of the host census.
fn walls<'a>(global: &Path, settings: &'a Map<String, Value>) -> Result<Vec<(&'a str, &'a str)>, String> {
    let list = match settings.get(KEY) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) if list.is_empty() => return Ok(Vec::new()),
        Some(Value::Array(list)) => list.iter().map(|word| {
            let (name, mode) = word.as_str().map(|w| w.split_once('=').unwrap_or((w, "")))?;
            crate::ownaccount::folder(global, name.trim()).map(|_| (name.trim(), mode.trim()))
        }).collect::<Option<Vec<_>>>(),
        Some(_) => None,
    };
    list.ok_or_else(|| format!("{KEY} does not read, so whether this agent's project is walled off is not known: `fleet settings get {KEY}` shows it, and its words look like shop=bwrap"))
}

/// A census row names its seat from the process environment, not a trusted project binding.
/// Neither who view can safely trim those rows. Decide before opening even the target record.
pub(crate) fn allow_who(duty: &SeatsDuty, call: Option<&Call<'_>>) -> Result<(), CliAnswer> {
    let unknown = || CliAnswer::refuse(1, "Cannot show the host census: the caller's project or its isolation rules could not be confirmed.".into());
    let global = &duty.global_dir;
    let settings = read_settings_cached(global).map_err(|_| unknown())?;
    let list = walls(global, &settings).map_err(|_| unknown())?;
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
    if list.iter().any(|(name, _)| names.contains(&name.to_lowercase())) {
        return Err(CliAnswer::refuse(1, "This project is isolated. The host census cannot be limited to its agents, so this view is unavailable.".into()))
    }
    Ok(())
}

/// The project of the list that the agent of `record` is of, with its checkout; None: it is walled off by no word.
fn named(duty: &SeatsDuty, record: &Map<String, Value>, cwd: &Path, settings: &Map<String, Value>) -> Result<Option<(String, String)>, String> {
    let global = &duty.global_dir;
    let list = walls(global, settings)?;
    if list.is_empty() { return Ok(None) }
    let unread = |why: String| format!("whether this agent's project is walled off ({KEY}) is not known: {why}");
    let said = record.get("project").and_then(Value::as_str).map(str::trim).unwrap_or_default();
    let (mut names, mut paths) = crate::ownaccount::known(global, said).map_err(unread)?;
    if paths.is_empty() {
        // No project, or one Fleet does not know: the folder says whose it is.
        let here = super::addfill::project_of_folder(global, &cwd.to_string_lossy()).map_err(unread)?.unwrap_or_default();
        let (more, at) = crate::ownaccount::known(global, &here).map_err(unread)?;
        (names, paths) = (names.into_iter().chain(more).collect(), at);
    }
    let hits: Vec<_> = list.into_iter().filter(|(name, _)| names.contains(&name.to_lowercase())).collect();
    let Some((name, _)) = hits.first() else { return Ok(None) };
    if let Some((name, mode)) = hits.iter().find(|(_, mode)| *mode != "bwrap") {
        return Err(format!("{KEY} says {name}={mode}, and the one word it takes is {name}=bwrap: write that, or take the word out"));
    }
    let [path] = paths.as_slice() else { return Err(format!("project {name} is walled off ({KEY}), and which checkout is its own is not known: `fleet projects` lists them")) };
    Ok(Some(((*name).to_owned(), path.clone())))
}

const UNKNOWN: &str = "cannot confirm project isolation";

/// The record is the authority for the next launch, not the caller's requested project or cwd.
fn require_unboxed(duty: &SeatsDuty, record: &Map<String, Value>, settings: &Map<String, Value>) -> Result<(), String> {
    let project = record.get("project").and_then(Value::as_str).unwrap_or_default().trim();
    let cwd = record.get("worktree").and_then(Value::as_str).map(Path::new);
    if let Some((name, _)) = named(duty, record, cwd.unwrap_or(Path::new("/")), settings)? {
        return Err(format!("project {name} is isolated"));
    }
    if crate::ownaccount::known(&duty.global_dir, project)?.1.len() != 1 { return Err(UNKNOWN.into()) }
    Ok(())
}

pub(super) fn allow_self_change(duty: &SeatsDuty, seat: &str) -> Result<(), String> {
    let settings = read_settings_cached(&duty.global_dir)?;
    if walls(&duty.global_dir, &settings)?.is_empty() { return Ok(()) }
    let record = duty.register().peek_map(seat).map_err(|_| UNKNOWN)?.ok_or(UNKNOWN)?;
    require_unboxed(duty, &record, &settings)
}

/// A bare pane has no project sandbox. Check caller and both saved paths independently:
/// an unowned session id does not make a seat's config home safe to open on the host.
pub(super) fn allow_bare_resume(duty: &SeatsDuty, call: &Call<'_>, row: &Value, home: Option<&Path>) -> Result<(), String> {
    let global = &duty.global_dir;
    let settings = read_settings_cached(global)?;
    let list = walls(global, &settings)?;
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
    for (name, mode) in list {
        let (_, paths) = crate::ownaccount::known(global, name)?;
        let [path] = paths.as_slice() else { return Err(UNKNOWN.into()) };
        if mode != "bwrap" { return Err(format!("invalid {KEY} mode for {name}")) }
        let root = real(Path::new(path))?;
        let rooms = PathBuf::from(format!("{}-wt", root.display()));
        let linked = lanes(&root.join(".git"))?;
        let account = crate::ownaccount::of(global, path)?;
        if [&cwd, &home].iter().any(|p| p.starts_with(&root) || p.starts_with(&rooms) || linked.iter().any(|(lane, _)| p.starts_with(lane))
            || account.as_ref().is_some_and(|own| p.starts_with(&own.home))) {
            return Err(format!("session uses an isolated project ({name})"));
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
fn lanes(git: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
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
        lanes.push((real(room.to_path_buf()), admin));
    }
    Ok(lanes)
}

/// The box the agent `seat` starts in, with the start's `env` set on what is its own; None: its project is walled off by no word.
/// `which` finds bwrap.
pub(super) fn of(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, settings: &Map<String, Value>, env: &mut BTreeMap<String, String>, which: &dyn Fn(&str) -> Option<String>) -> Result<Option<ProjectBox>, String> {
    let Some((name, path)) = named(duty, record, cwd, settings)? else { return Ok(None) };
    let path = std::fs::canonicalize(&path).map_or(path, |real| real.to_string_lossy().into_owned());
    let refuse = |why: String| Err(format!("project {name} is walled off ({KEY}), and {why}; no session was started"));
    let text = |path: &Path| path.to_string_lossy().into_owned();
    if ["ANTHROPIC_BASE_URL", "OPENAI_BASE_URL", "OPENAI_API_BASE"].iter().any(|key| {
        env.get(*key).and_then(|url| url.trim_start().split_once(':')).is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http"))
    }) {
        return refuse("the model URL uses plain HTTP: configure an HTTPS model URL listed in seats.sandbox_destinations".into());
    }
    if super::observations::is_remote_node(record) {
        return refuse("this agent runs on another computer, where nothing walls it in: give it a place on this one".into());
    }
    let Ok(Some(bwrap)) = crate::recipe::resolve_bwrap("bwrap", std::env::consts::OS, which) else {
        return refuse(format!("this computer has no bwrap to do it with: install bubblewrap (Linux alone has it), or take {name}=bwrap out of the list"));
    };
    // Validate the whole setting, but never put a neighbour's destinations on this launch line.
    let words = settings.get("seats.sandbox_destinations").unwrap_or(&Value::Null);
    if let Err(why) = crate::boxnet::Policy::for_project(&name, words) { return refuse(why); }
    let rules = Value::Array(words.as_array().into_iter().flatten().filter(|word| {
        word.as_str().and_then(|w| w.split_once('=')).is_some_and(|(project, _)| project == name)
    }).cloned().collect());
    let absolute = |p: &Path| p.is_absolute().then(|| p.to_str().map(str::to_owned)).flatten();
    let Some(front) = std::env::current_exe().ok().and_then(|p| absolute(&p)) else {
        return refuse("the running Fleet program has no usable absolute path".into());
    };
    let Some(state) = absolute(&duty.state_root) else { return refuse("Fleet's state folder has no usable absolute path".into()) };
    let network = [front, "project-net".into(), name.clone(), rules.to_string(), state];
    let Some(home) = std::env::var("HOME").ok().filter(|h| h.starts_with('/')) else { return refuse("Fleet does not know this user's home: start fleetd with HOME set".into()) };
    let (global, fleet_home) = (&duty.global_dir, duty.global_dir.parent().unwrap_or(&duty.global_dir));
    let mut listed = crate::recipe::Listed::default();
    let mut make = Vec::new();

    // Its folder: the checkout itself where that is no repository, else a lane whose git stands in the checkout's.
    let lane = format!("a lane of its own: `fleet seat set {seat} --cwd {path}-wt/{seat} --move`");
    let no_place = |what: &str| refuse(format!("{} is {what} {path}: give the agent {lane}", cwd.display()));
    if !std::fs::canonicalize(cwd).is_ok_and(|real| real == cwd) { return no_place("reached through a link, not as it stands, for"); }
    let git = Path::new(&path).join(".git");
    if git.symlink_metadata().is_err() {
        if !cwd.starts_with(&path) { return no_place("no folder of its checkout"); }
    } else {
        let lanes = match lanes(&git) { Ok(lanes) => lanes, Err(why) => return refuse(why) };
        if !lanes.iter().any(|(room, _)| room == cwd) { return no_place("no lane of the repository"); }
        // The start is one line of a shell, which holds 128 KiB.
        if lanes.len() > LANES { return refuse(format!("its repository has {} lanes, of which a start can shut {LANES}: `fab work gc --apply` drops those that are done", lanes.len())); }
        let git = text(&git);
        let rooms = PathBuf::from(format!("{path}-wt"));
        for (room, admin) in &lanes {
            let way = room.ancestors().take_while(|dir| *dir != rooms).filter(|dir| dir.starts_with(&rooms));
            listed.write.extend(way.chain([admin.as_path()]).map(text));
            listed.shut.push(text(&room.join(".git")));
            listed.shut.extend(["gitdir", "commondir", "config.worktree"].map(|f| text(&admin.join(f))));
        }
        make.extend([format!("{path}-wt"), format!("{git}/logs")]);
        listed.write.push(format!("{path}-wt"));
        listed.write.extend(GIT_WRITES.iter().filter(|d| !matches!(**d, "lfs" | "rr-cache") || Path::new(&git).join(d).is_dir()).map(|d| format!("{git}/{d}")));
        listed.read.push(path);
    }

    // Its sign-in: the project's own account, or a folder of this agent alone, and no link to another.
    let own = crate::ownaccount::of(global, record.get("project").and_then(Value::as_str).unwrap_or_default())?.map(|own| own.home);
    let config = record.get("config_home").and_then(Value::as_str).and_then(crate::recipe::norm).unwrap_or_default();
    let alone = own.into_iter().chain([global.join("seats").join(seat).join("claude")])
        .any(|its| its == Path::new(&config) && std::fs::canonicalize(&its).is_ok_and(|real| real == its));
    if !alone {
        let on = if config.is_empty() { "no sign-in folder of its own".to_owned() } else { format!("a sign-in folder that others share ({config})") };
        return refuse(format!("this agent has {on}: `fleet projects account {name} --sign-in --apply` gives the project its own"));
    }
    listed.write.push(config);

    // Fleet: its socket by a second name, in a folder with nothing else (fleetd-front listen.rs lay_box_folder), and its release.
    let socket = duty.state_root.join(crate::recipe::BOX_SOCKET);
    let Some(door) = socket.parent().filter(|_| socket.exists()) else {
        return refuse(format!("the Fleet that runs has laid no socket for such an agent ({}): restart Fleet", socket.display()));
    };
    env.insert("FLEETD_SOCK".into(), text(&socket));
    listed.read.push(text(door));
    listed.read.extend(HOME_KEEP.iter().map(|keep| format!("{home}/{keep}")));
    listed.read.extend([global.join("artifacts/fleet"), crate::identity::state_dir_of(global).join(start_env::PLUGIN_COPY_DIR)].iter().map(|p| text(p)));
    listed.read.extend(crate::identity::running_release_root().map(|p| text(&p)));

    // Of what every project shares, a part of its own.
    let mut parts: Vec<(&str, String)> = SHARED.iter().filter_map(|key| {
        let whole = env.get(*key).filter(|v| v.starts_with('/'))?;
        Some((*key, format!("{}/boxed/{name}", whole.trim_end_matches('/'))))
    }).collect();
    if env.contains_key("FLEET_CARRY_DIR") { parts.push(("FLEET_CARRY_DIR", text(&crate::carry::boxed_dir(global, seat)))); }
    let fab = super::start::fab_home(fleet_home).join(&name).join("fabd-client");
    if fab.join("fabd-client.json").is_file() { parts.push(("FABD_CLIENT_ROOT", text(&fab))); }
    for (key, own) in parts {
        env.insert(key.to_owned(), own.clone());
        listed.write.push(own.clone());
        make.push(own);
    }
    Ok(Some(ProjectBox { name, mounts: listed, make, bwrap, network }))
}

impl ProjectBox {
    /// Make what a start binds and nobody made yet. An empty `config.worktree` says nothing to git, and one that is there cannot
    /// be written from inside.
    // writes: <repository>-wt, <repository>/.git/logs and a lane's own config.worktree; named seats.sandbox_projects
    pub(super) fn prepare(&self) -> Result<(), String> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let fail = |at: &str, e: std::io::Error| format!("project {} is walled off ({KEY}), and {at} was not made ({e}); no session was started", self.name);
        for dir in &self.make { std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| fail(dir, e))?; }
        for file in self.mounts.shut.iter().filter(|f| f.ends_with("/config.worktree")) {
            // fail-open-allow: one that stands is what is wanted, and any other error stops the start
            match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(fail(file, e)),
                _ => {}
            }
        }
        Ok(())
    }

    /// `argv` started with the words of [`SHELL_WORDS`] and the start's own (`names`) and no other of the shell it starts in.
    pub(super) fn bare<'a>(&self, argv: Vec<String>, names: impl Iterator<Item = &'a String>) -> Result<Vec<String>, String> {
        if argv.first() != Some(&self.bwrap) {
            return Err(format!("project {} requires the resolved bwrap; no session was started", self.name));
        }
        let names: BTreeSet<&str> = names.map(String::as_str).chain(SHELL_WORDS).filter(|n| crate::recipe::valid_env_name(n)).collect();
        let words: String = names.iter().map(|n| format!(" ${{{n}+\"{n}=${n}\"}}")).collect();
        let shell = ["sh".to_owned(), "-c".into(), format!("exec env -i{words} \"$@\""), "sh".into()];
        Ok(shell.into_iter().chain(self.network.iter().cloned()).chain(argv).collect())
    }
}
