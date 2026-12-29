//! 1. `fleetd seat-exec --uid <uid> [--chdir <abs_dir>] [--env K=V ...] -- <cmd> [args...]`
//!    Single narrow sudoers entrypoint replacing `/usr/bin/env -i` + `/bin/sh -c` in sudoers.
//!    Verifies `geteuid() == uid != 0`, pins `HOME`/`USER`/`LOGNAME` strictly from the kernel's
//!    passwd record for `euid`, clears ambient env, changes directory inside the target user,
//!    and `execvp`s `<cmd>` in-place so TTY/stdin/stdout/stderr/PID belong directly to the agent.
//!
//! 2. `fleetd seat-prepare-home --stdin`
//!    Prepares an enrolled isolated OS user's `0700` home AS that OS user from a JSON plan
//!    computed by `fleetd-front` (which owns the server's `~/.fleet` and never needs access to
//!    the isolated user's home). Verifies `geteuid() == plan.uid != 0`, verifies `plan.home` is a real
//!    directory owned by `euid`, and verifies every target path stays inside `plan.home` with
//!    no `..` or symlink escape.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::guide::Seed;
use crate::home::ClaudePrefs;
use crate::recipe::{valid_env_name, ISOLATED_DEFAULT_PATH};

/// Pre-rendered guide instructions computed by the front from its own global dir so the isolated
/// user never needs read access to the server's `~/.fleet`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IsolatedGuidePlan {
    pub path: PathBuf,
    pub home: PathBuf,
    pub front: String,
    pub guide: Option<Option<String>>,
    pub seed: Option<Seed>,
    pub clear_claude_md: bool,
    pub is_claude: bool,
}

/// Pre-rendered role recipe computed by the front from its culture dir.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IsolatedRolePlan {
    pub name: String,
    pub former_names: Vec<String>,
    pub body: String,
}

/// JSON payload piped from `fleetd-front` into `sudo -n -u <user> -- <fleetd> seat-prepare-home --stdin`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IsolatedHomePrepPlan {
    pub uid: u32,
    pub home: PathBuf,
    pub seat: String,
    pub label: String,
    pub ask: bool,
    pub no_install: bool,
    pub is_start_mode: bool,
    pub is_launch_mode: bool,
    pub record: Map<String, Value>,
    pub cwd: PathBuf,
    pub moving_to: Option<PathBuf>,
    pub lock_wait_ms: u64,
    pub fleet_home: PathBuf,
    pub global_dir: PathBuf,
    pub skills_hub: Option<PathBuf>,
    pub hook_settings: Map<String, Value>,
    pub guide: Option<IsolatedGuidePlan>,
    pub roles: Vec<IsolatedRolePlan>,
    pub claude_prefs: Option<ClaudePrefs>,
    pub minted_cwd: Option<PathBuf>,
    pub resume_session: Option<String>,
    pub code_mode_seat: bool,
    pub idle_compaction_roles: Vec<String>,
    pub start_env: BTreeMap<String, String>,
    pub start_argv: Vec<String>,
    pub vendor_settings: Map<String, Value>,
    #[serde(default)]
    pub fabd_socket: Option<PathBuf>,
    #[serde(default)]
    pub seat_key_path: Option<PathBuf>,
    #[serde(default)]
    pub plugin_sources: Vec<String>,
}

/// Parsed arguments for `fleetd seat-exec`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatExecArgs {
    pub uid: u32,
    pub chdir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub argv: Vec<String>,
}

/// Parse `seat-exec` arguments (`args[0]` is `"seat-exec"`).
pub fn parse_seat_exec_args(args: &[String]) -> Result<SeatExecArgs, String> {
    let mut uid: Option<u32> = None;
    let mut chdir: Option<PathBuf> = None;
    let mut env = BTreeMap::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                i += 1;
                break;
            }
            "--uid" => {
                let raw = args.get(i + 1).ok_or("--uid requires a numeric uid")?;
                let parsed: u32 = raw.parse().map_err(|_| format!("invalid --uid {raw:?}"))?;
                if parsed == 0 {
                    return Err("refusing --uid 0 (root) for isolated seat-exec".to_owned());
                }
                uid = Some(parsed);
                i += 2;
            }
            "--chdir" => {
                let raw = args.get(i + 1).ok_or("--chdir requires an absolute path")?;
                let p = PathBuf::from(raw);
                if !p.is_absolute() || raw.contains('\0') {
                    return Err(format!("--chdir must be an absolute path without NUL: {raw:?}"));
                }
                chdir = Some(p);
                i += 2;
            }
            "--env" => {
                let raw = args.get(i + 1).ok_or("--env requires K=V")?;
                let (k, v) = raw.split_once('=').ok_or_else(|| format!("--env expects K=V, got {raw:?}"))?;
                if !valid_env_name(k) {
                    return Err(format!("invalid env var name {k:?}"));
                }
                if !matches!(k, "HOME" | "USER" | "LOGNAME") {
                    env.insert(k.to_owned(), v.to_owned());
                }
                i += 2;
            }
            other => return Err(format!("unknown seat-exec flag {other:?}")),
        }
    }
    let uid = uid.ok_or("seat-exec requires --uid <uid>")?;
    let argv: Vec<String> = args[i..].to_vec();
    if argv.is_empty() {
        return Err("seat-exec requires a command after --".to_owned());
    }
    Ok(SeatExecArgs { uid, chdir, env, argv })
}

/// Build the exact clean environment for `seat-exec` from the verified kernel passwd record.
pub fn build_exec_env(
    entry: &fleetd_infra::account::PasswdEntry,
    requested: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    if entry.uid == 0 {
        return Err("refusing to exec isolated seat as root (uid 0)".to_owned());
    }
    if !entry.home.is_absolute() {
        return Err(format!("passwd home for uid {} is not absolute: {}", entry.uid, entry.home.display()));
    }
    let mut env = BTreeMap::new();
    for (k, v) in requested {
        if !valid_env_name(k) || matches!(k.as_str(), "HOME" | "USER" | "LOGNAME") {
            continue;
        }
        env.insert(k.clone(), v.clone());
    }
    env.insert("HOME".to_owned(), entry.home.to_string_lossy().into_owned());
    env.insert("USER".to_owned(), entry.name.clone());
    env.insert("LOGNAME".to_owned(), entry.name.clone());
    env.entry("PATH".to_owned()).or_insert_with(|| ISOLATED_DEFAULT_PATH.to_owned());
    env.entry("FAB_HOME".to_owned()).or_insert_with(|| entry.home.join(".fab").to_string_lossy().into_owned());
    Ok(env)
}

/// Entry point for `fleetd seat-exec`.
pub fn cli_exec(args: &[String]) -> i32 {
    let parsed = match parse_seat_exec_args(args) {
        Ok(p) => p,
        Err(why) => {
            eprintln!("fleetd seat-exec: {why}");
            return 2;
        }
    };
    let euid = match crate::home::effective_uid() {
        Some(u) => u,
        None => {
            eprintln!("fleetd seat-exec: cannot read effective uid on this host");
            return 1;
        }
    };
    if euid == 0 {
        eprintln!("fleetd seat-exec: refusing to run as root (uid 0)");
        return 1;
    }
    if euid != parsed.uid {
        eprintln!("fleetd seat-exec: effective uid {euid} does not match expected --uid {}", parsed.uid);
        return 1;
    }
    let entry = match fleetd_infra::account::lookup(fleetd_infra::account::Account::Uid(euid)) {
        Ok(Some(e)) => e,
        Ok(None) => {
            eprintln!("fleetd seat-exec: no passwd entry for effective uid {euid}");
            return 1;
        }
        Err(err) => {
            eprintln!("fleetd seat-exec: passwd lookup for uid {euid} failed: {err}");
            return 1;
        }
    };
    let env = match build_exec_env(&entry, &parsed.env) {
        Ok(e) => e,
        Err(why) => {
            eprintln!("fleetd seat-exec: {why}");
            return 1;
        }
    };
    if let Some(dir) = &parsed.chdir {
        if let Err(err) = std::env::set_current_dir(dir) {
            eprintln!("fleetd seat-exec: chdir {}: {err}", dir.display());
            return 1;
        }
    }
    let mut cmd = Command::new(&parsed.argv[0]);
    cmd.args(&parsed.argv[1..]).env_clear().envs(&env);
    let err = cmd.exec();
    eprintln!("fleetd seat-exec: exec {}: {err}", parsed.argv[0]);
    127
}

/// Verify `home` is an absolute existing real directory owned by `euid`, and return its canonical path.
fn verify_principal_home(home: &Path, euid: u32) -> Result<PathBuf, String> {
    if !home.is_absolute() || home.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("principal home '{}' must be an absolute path without '..'", home.display()));
    }
    let md = std::fs::symlink_metadata(home)
        .map_err(|e| format!("cannot inspect principal home '{}': {e}", home.display()))?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err(format!("principal home '{}' must be a real directory", home.display()));
    }
    if md.uid() != euid {
        return Err(format!("principal home '{}' is owned by uid {}, not uid {euid}", home.display(), md.uid()));
    }
    std::fs::canonicalize(home)
        .map_err(|e| format!("cannot canonicalize principal home '{}': {e}", home.display()))
}

/// Ensure `target` lies strictly inside `home_real` with no `..` and no symlink pointing outside `home_real`.
fn verify_inside_home(target: &Path, home_real: &Path, what: &str) -> Result<(), String> {
    if !target.is_absolute() || target.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{what} '{}' must be an absolute path without '..'", target.display()));
    }
    // Walk up to the deepest existing ancestor and confirm its canonical path stays under home_real.
    let mut probe = target.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&probe) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    return Err(format!("{what} '{}' crosses symlink '{}'", target.display(), probe.display()));
                }
                let canon = std::fs::canonicalize(&probe)
                    .map_err(|e| format!("cannot canonicalize {what} ancestor '{}': {e}", probe.display()))?;
                if !canon.starts_with(home_real) {
                    return Err(format!(
                        "{what} '{}' resolves outside principal home '{}'",
                        target.display(),
                        home_real.display()
                    ));
                }
                let mut rebuilt = canon;
                for seg in tail.into_iter().rev() {
                    rebuilt.push(seg);
                }
                if !rebuilt.starts_with(home_real) {
                    return Err(format!("{what} '{}' escapes principal home '{}'", target.display(), home_real.display()));
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = probe.file_name() else {
                    return Err(format!("{what} '{}' has no existing ancestor inside '{}'", target.display(), home_real.display()));
                };
                tail.push(name.to_os_string());
                if !probe.pop() {
                    return Err(format!("{what} '{}' is outside '{}'", target.display(), home_real.display()));
                }
            }
            Err(e) => return Err(format!("cannot inspect {what} '{}': {e}", probe.display())),
        }
    }
}

/// Settings view backed by an in-memory map for `vendor_trust` inside `seat-prepare-home`.
struct MapSettings<'a>(&'a Map<String, Value>);

impl crate::recipe::Settings for MapSettings<'_> {
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        match self.0.get(key) {
            Some(v) => crate::recipe::Lookup::Value(v.clone()),
            None => crate::recipe::Lookup::Absent,
        }
    }
}

/// Execute `plan` inside the isolated OS user process (verifying `euid == plan.uid != 0`).
// writes: <isolated principal home>/{.cache/fleet-config-backups,cfg/settings.json,cfg/CLAUDE.md,cfg/agents/*.md,cfg/.claude.json}; named seats.os_user_map
pub fn run_isolated_home_prep(plan: &IsolatedHomePrepPlan, euid: u32) -> Result<(), String> {
    if euid == 0 || plan.uid == 0 {
        return Err("refusing to prepare isolated home as root (uid 0)".to_owned());
    }
    if euid != plan.uid {
        return Err(format!("effective uid {euid} does not match plan uid {}", plan.uid));
    }
    let home_real = verify_principal_home(&plan.home, euid)?;
    let label = &plan.label;
    let seat = &plan.seat;
    let is_claude = matches!(
        plan.record.get("harness").and_then(Value::as_str),
        None | Some("claude") | Some(crate::recipe::CLAUDE_NATIVE) | Some(crate::recipe::CLAUDE_PROXY)
    );

    let config_home = plan
        .record
        .get("config_home")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| crate::home::expand_tilde(s, &plan.home));

    if let Some(cdir) = &config_home {
        verify_inside_home(cdir, &home_real, "config_home")?;
    }
    if let Some(g) = &plan.guide {
        verify_inside_home(&g.path, &home_real, "guide target")?;
        verify_inside_home(&g.home, &home_real, "guide home")?;
    }

    // 1. Check config_home links AS the target user (cures Fault 1: EACCES examining <config_home>/agents).
    if is_claude {
        if let Some(cdir) = &config_home {
            let fleet_allowed: Vec<&Path> = [&plan.fleet_home, &plan.global_dir]
                .into_iter()
                .map(PathBuf::as_path)
                .chain(plan.skills_hub.as_deref())
                .collect();
            crate::home::check_links(cdir, &plan.home, &fleet_allowed)
                .map_err(|why| format!("{label}: REFUSED - {seat}'s home: {why}. No session was started"))?;
        }
    }

    // 2. Private backups dir owned by this principal (never under the server's ~/.fleet).
    let backups_dir = plan.home.join(".cache/fleet-config-backups");
    if !plan.ask {
        crate::home::create_private_dir(&backups_dir)
            .map_err(|e| format!("{label}: the config writer's backups: {e}"))?;
    }
    let backups = (!plan.ask).then_some(backups_dir.as_path());

    // 3. Unpack packed Claude transcript on resume (when resuming as the isolated user).
    if !plan.ask {
        if let (true, Some(cdir), Some(sess)) = (is_claude, config_home.as_deref(), plan.resume_session.as_deref()) {
            fleetd_infra::transcript::restore(&cdir.to_string_lossy(), sess).map_err(|why| {
                format!("{seat}: the packed transcript of session {sess} could not be put back ({why}), and Claude Code cannot resume it packed. No session was started")
            })?;
        }
    }

    // 4. Hooks installation / check.
    if !plan.no_install && (plan.is_start_mode || crate::recipe::program_row(&plan.record).is_some_and(|f| f.hooks.is_some())) {
        let mut hmap = plan.hook_settings.clone();
        hmap.insert(crate::seathooks::BACKUPS_KEY.to_owned(), json!(backups_dir.to_string_lossy()));
        let hook_res = if plan.ask {
            crate::seathooks::seat_hooks(seat, &plan.record, &plan.global_dir.join("seats"), &plan.fleet_home, &hmap, false).map(|_| ())
        } else {
            crate::seathooks::ensure_for_seat(seat, &plan.record, &plan.fleet_home, &hmap)
        };
        if let Err(why) = hook_res {
            return Err(format!("{label}: REFUSED - {why}; no session was started"));
        }
    }

    // 5. Pre-rendered guide file (rules-dir check runs here AS the isolated principal, never from the server process).
    if !plan.no_install {
        if let Some(g) = &plan.guide {
            let guide_ref = g.guide.as_ref().map(|inner| inner.as_deref());
            let md = g.home.join("CLAUDE.md");
            let rules_ok = !g.is_claude
                || std::fs::symlink_metadata(g.home.join("rules")).map_or_else(
                    |e| e.kind() == std::io::ErrorKind::NotFound,
                    |m| !m.file_type().is_symlink() && m.is_dir(),
                );
            let target_path = if g.is_claude && !rules_ok { md.clone() } else { g.path.clone() };
            let write_one = |path: &Path, text: Option<Option<&str>>, seed: Option<&Seed>, front: &str| -> Result<(), String> {
                let absent = matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
                if seed.is_none() && text.is_none_or(|x| x.is_none() && absent) {
                    return Ok(());
                }
                if let Some(parent) = path.parent().filter(|p| !p.exists()) {
                    if backups.is_none() {
                        return Ok(());
                    }
                    verify_inside_home(parent, &home_real, "guide parent")?;
                    crate::home::create_private_dir(parent).map_err(|e| format!("seat guide: {e}"))?;
                }
                crate::guide::render_file(path, text, seed, front, backups).map(|_| ())
            };
            if !g.is_claude || md == target_path {
                write_one(&target_path, guide_ref, g.seed.as_ref(), &g.front)
                    .map_err(|why| format!("{label}: REFUSED - {why}; no session was started"))?;
            } else {
                write_one(&target_path, guide_ref, None, &g.front)
                    .map_err(|why| format!("{label}: REFUSED - {why}; no session was started"))?;
                if g.clear_claude_md {
                    verify_inside_home(&md, &home_real, "guide CLAUDE.md")?;
                    write_one(&md, guide_ref.map(|_| None), g.seed.as_ref(), "")
                        .map_err(|why| format!("{label}: REFUSED - {}: {why}; no session was started", md.display()))?;
                }
            }
        }
    }

    // 6. Claude-specific prep: roles, folder trust, code-mode, idle compaction, retire compaction words.
    if is_claude {
        if let Some(cdir) = config_home.as_deref() {
            if !plan.no_install && !plan.ask && !plan.roles.is_empty() {
                let dir = cdir.join("agents");
                if verify_inside_home(&dir, &home_real, "agents dir").is_ok()
                    && crate::home::create_private_dir(&dir).is_ok()
                {
                    for role in &plan.roles {
                        let target = dir.join(format!("{}.md", role.name));
                        if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
                            continue;
                        }
                        match std::fs::read_to_string(&target) { // fail-open-allow: absent or unreadable custom role recipe left untouched
                            Ok(prev) => {
                                let unmarked = role.body.replacen(&format!("{}\n", crate::roles::MARKER), "", 1);
                                if !crate::roles::marked(&prev) && prev != role.body && prev != unmarked {
                                    continue;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => continue,
                        }
                        for old in &role.former_names {
                            let old_path = dir.join(format!("{old}.md"));
                            if !std::fs::symlink_metadata(&old_path).is_ok_and(|m| m.file_type().is_symlink()) {
                                match std::fs::read_to_string(&old_path) { // fail-open-allow: absent or unreadable former role file left untouched
                                    Ok(prev) if crate::roles::marked(&prev) => {
                                        let _ = std::fs::remove_file(&old_path);
                                    }
                                    Ok(_) => {}
                                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(_) => {}
                                }
                            }
                        }
                        let _ = std::fs::write(&target, &role.body);
                    }
                }
            }

            let trust_res: Result<(), crate::Error> = (|| match (&plan.moving_to, plan.ask) {
                (None, false) => {
                    let wait = Duration::from_millis(plan.lock_wait_ms);
                    crate::home::seed_claude_state(
                        cdir,
                        &plan.cwd,
                        plan.minted_cwd.as_deref(),
                        plan.claude_prefs.as_ref(),
                        wait,
                        3,
                    )?;
                    if let Some(why) = crate::home::claude_trust_held(cdir, &plan.cwd, plan.minted_cwd.as_deref())? {
                        Err(crate::Error::refused(why))
                    } else if !plan.is_launch_mode {
                        if let Some(why) = crate::home::start_trust_refusal(cdir, &plan.cwd, plan.minted_cwd.as_deref())? {
                            Err(crate::Error::refused(why))
                        } else {
                            Ok(())
                        }
                    } else {
                        Ok(())
                    }
                }
                (None, true) => match crate::home::claude_trust_would_refuse(cdir, &plan.cwd, plan.minted_cwd.as_deref())? {
                    Some(why) => Err(crate::Error::refused(why)),
                    None => Ok(()),
                },
                (Some(to), true) => match crate::home::claude_trust_would_refuse_pending(cdir, to, plan.minted_cwd.is_some())? {
                    Some(why) => Err(crate::Error::refused(why)),
                    None => Ok(()),
                },
                (Some(_), false) => Ok(()),
            })();
            if let Err(err) = trust_res {
                return Err(format!("{label}: REFUSED - its folder trust: {err}; no session was started"));
            }

            if !plan.no_install {
                let mut rec = plan.record.clone();
                rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
                if plan.code_mode_seat {
                    crate::seathooks::converge_code_mode_file(cdir, true, true, backups)
                        .map_err(|err| format!("{label}: code-mode render failed: {err}"))?;
                }
                if plan.ask {
                    return Ok(());
                }
                crate::home::apply_idle_compaction(
                    &plan.global_dir,
                    &rec,
                    &plan.idle_compaction_roles,
                    backups,
                )
                .map_err(|e| format!("{label}: idleCompaction render failed: {e}"))?;
                crate::home::retire_compaction_words(&rec, &plan.start_env, backups)
                    .map_err(|e| format!("{label}: compaction-word retire failed: {e}"))?;
            }
        }
    } else if !plan.ask {
        let mut vsettings = plan.vendor_settings.clone();
        vsettings.insert(crate::seathooks::BACKUPS_KEY.to_owned(), json!(backups_dir.to_string_lossy()));
        let view = MapSettings(&vsettings);
        let vhome = crate::vendor_trust::VendorHome {
            settings: &view,
            fleet_home: &plan.fleet_home,
            isolation_root: Some(&plan.home),
        };
        let stub_start = crate::recipe::Start {
            argv: plan.start_argv.clone(),
            env: plan.start_env.clone(),
            cwd: plan.cwd.to_string_lossy().into_owned(),
            title: String::new(),
            session: None,
            minted: None,
            node: None,
            unset: Vec::new(),
            path_prefix: None,
            folder: None,
            overlay: Vec::new(),
            prepend: Vec::new(),
            first_turn: None,
            typed_turn: None,
            helpers: None,
            mode_said: None,
            own_rules: false,
            antigravity_model: None,
            order_second: false,
        };
        let res = crate::vendor_trust::vendor_trust_at_launch(&plan.record, &vhome, &stub_start)
            .and_then(|_| if plan.no_install { Ok(None) } else { crate::vendor_trust::ensure_agy_workspace(&plan.record, &vhome) });
        if let Err(err) = res {
            return Err(format!("{label}: REFUSED - its folder trust: {err}; no session was started"));
        }
    }

    // 7. Best-effort skills link when the hub is readable by this isolated user.
    if !plan.ask {
        if let Some(hub) = plan.skills_hub.as_deref().filter(|h| h.is_dir()) {
            let vwords: Vec<String> = plan
                .vendor_settings
                .get(crate::home::VENDOR_SKILLS_KEY)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            let _ = crate::home::seat_skills_link(&plan.record, &vwords, &plan.home, Some(hub), true);
        }
    }

    // 8. Isolated writable copies of external sealed plugins and carry directory inside principal home.
    if !plan.ask {
        if !plan.plugin_sources.is_empty() {
            let iso_global = plan.home.join(".cache/fleet");
            verify_inside_home(&iso_global, &home_real, "isolated fleet cache")?;
            crate::home::create_private_dir(&iso_global)
                .map_err(|e| format!("{label}: isolated plugin cache: {e}"))?;
            for src in &plan.plugin_sources {
                if let Err(why) = crate::duty::plugin_copy::ensure(&iso_global, src) {
                    eprintln!("{seat}: isolated plugin copy for {src} skipped: {why}");
                }
            }
        }
        if let Some(carry_dir) = plan.start_env.get("FLEET_CARRY_DIR").filter(|s| !s.is_empty()) {
            let cpath = Path::new(carry_dir);
            if verify_inside_home(cpath, &home_real, "carry dir").is_ok() {
                let _ = crate::home::create_private_dir(cpath);
            }
        }
        if let Some(ledger) = plan.start_env.get(crate::duty::start_env::LSP_LEDGER_ENV).filter(|s| !s.is_empty()) {
            if let Some(parent) = Path::new(ledger).parent() {
                if verify_inside_home(parent, &home_real, "lsp ledger dir").is_ok() {
                    let _ = crate::home::create_private_dir(parent);
                }
            }
        }
    }

    if !plan.ask {
        if let (Some(sock), Some(key_path)) = (plan.fabd_socket.as_deref(), plan.seat_key_path.as_deref()) {
            ensure_isolated_fabd_client_root(&plan.home, &home_real, key_path, sock)
                .map_err(|why| format!("{label}: isolated fabd client root: {why}"))?;
        }
    }

    Ok(())
}

// writes: <isolated principal home>/.fab/_global/fabd-client/{id_ed25519,id_ed25519.pub,fabd-client.json}; named seats.os_user_map
fn ensure_isolated_fabd_client_root(
    home: &Path,
    home_real: &Path,
    seat_key: &Path,
    fabd_socket: &Path,
) -> Result<(), String> {
    if !fabd_socket.is_absolute() || fabd_socket.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("fabd_socket '{}' must be an absolute path without '..'", fabd_socket.display()));
    }
    verify_inside_home(seat_key, home_real, "seat key")?;
    let raw = match fleetd_infra::fs::read_regular(seat_key) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("read {}: {e}", seat_key.display())),
    };
    let (seed, public) = fleetd_infra::crypto::derive_seat_ed25519(&raw)
        .map_err(|e| format!("{}: {e}", seat_key.display()))?;
    let fab_root = home.join(".fab");
    let global_root = fab_root.join("_global");
    let client_dir = global_root.join("fabd-client");
    verify_inside_home(&client_dir, home_real, "fabd client root")?;
    for dir in [&fab_root, &global_root, &client_dir] {
        crate::home::create_private_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let id_path = client_dir.join("id_ed25519");
    let pub_path = client_dir.join("id_ed25519.pub");
    let want_pub = fleetd_infra::crypto::openssh_ed25519_public_line(&public);
    let key_current = id_path.is_file()
        && fleetd_infra::fs::read_regular(&pub_path)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .is_some_and(|s| s.trim() == want_pub);
    if !key_current {
        let priv_pem = fleetd_infra::crypto::openssh_ed25519_private(&seed, &public, b"fleet-seat");
        fleetd_infra::fs::replace_atomic(
            &id_path,
            priv_pem.as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .map_err(|e| format!("write {}: {e}", id_path.display()))?;
        fleetd_infra::fs::replace_atomic(
            &pub_path,
            format!("{want_pub}\n").as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o644 },
        )
        .map_err(|e| format!("write {}: {e}", pub_path.display()))?;
    }
    let conf_path = client_dir.join("fabd-client.json");
    let mut conf = match fleetd_infra::fs::read_regular(&conf_path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        Err(_) => Map::new(),
    };
    let sock_str = fabd_socket.to_string_lossy().into_owned();
    let unchanged = conf.get("socket").and_then(Value::as_str) == Some(sock_str.as_str())
        && conf.get("identity").and_then(Value::as_str) == Some("id_ed25519");
    if !unchanged {
        conf.insert("socket".to_owned(), json!(sock_str));
        conf.insert("identity".to_owned(), json!("id_ed25519"));
        let encoded = serde_json::to_vec_pretty(&Value::Object(conf))
            .map_err(|e| format!("encode fabd-client.json: {e}"))?;
        fleetd_infra::fs::replace_atomic(
            &conf_path,
            &encoded,
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .map_err(|e| format!("write {}: {e}", conf_path.display()))?;
    }
    Ok(())
}

/// Entry point for `fleetd seat-prepare-home --stdin`.
pub fn cli_prepare_home(args: &[String]) -> i32 {
    if args.get(1).map(String::as_str) != Some("--stdin") || args.len() != 2 {
        eprintln!("usage: fleetd seat-prepare-home --stdin");
        return 2;
    }
    let mut raw = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut raw) {
        println!("{}", json!({"ok": false, "error": format!("reading stdin: {err}")}));
        return 1;
    }
    let plan: IsolatedHomePrepPlan = match serde_json::from_str(&raw) {
        Ok(p) => p,
        Err(err) => {
            println!("{}", json!({"ok": false, "error": format!("invalid isolated home prep JSON: {err}")}));
            return 1;
        }
    };
    let euid = match crate::home::effective_uid() {
        Some(u) => u,
        None => {
            println!("{}", json!({"ok": false, "error": "cannot read effective uid on this host"}));
            return 1;
        }
    };
    match run_isolated_home_prep(&plan, euid) {
        Ok(()) => {
            println!("{}", json!({"ok": true}));
            0
        }
        Err(why) => {
            println!("{}", json!({"ok": false, "error": why}));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "g5-isolated-exec-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // danger: refusal: seat-exec must reject uid 0, non-absolute chdir, and HOME/USER/LOGNAME overrides.
    #[test]
    fn seat_exec_parses_and_pins_passwd_identity() {
        let args: Vec<String> = [
            "seat-exec", "--uid", "2001", "--chdir", "/home/op/wt",
            "--env", "HOME=/evil", "--env", "USER=root", "--env", "FLEET_CHAT_NAME=seat-a",
            "--", "/usr/bin/env",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_seat_exec_args(&args).unwrap();
        assert_eq!(parsed.uid, 2001);
        assert_eq!(parsed.chdir, Some(PathBuf::from("/home/op/wt")));
        assert!(!parsed.env.contains_key("HOME"));
        assert!(!parsed.env.contains_key("USER"));
        assert_eq!(parsed.env.get("FLEET_CHAT_NAME").map(String::as_str), Some("seat-a"));

        let entry = fleetd_infra::account::PasswdEntry {
            name: "op".into(),
            uid: 2001,
            gid: 2001,
            home: PathBuf::from("/home/op"),
        };
        let env = build_exec_env(&entry, &parsed.env).unwrap();
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/op"));
        assert_eq!(env.get("USER").map(String::as_str), Some("op"));
        assert_eq!(env.get("LOGNAME").map(String::as_str), Some("op"));
        assert_eq!(env.get("FAB_HOME").map(String::as_str), Some("/home/op/.fab"));

        // Reject root uid 0 and relative chdir.
        let root_args: Vec<String> = ["seat-exec", "--uid", "0", "--", "/bin/true"].into_iter().map(str::to_owned).collect();
        assert!(parse_seat_exec_args(&root_args).is_err());
        let rel_args: Vec<String> = ["seat-exec", "--uid", "2001", "--chdir", "rel/dir", "--", "/bin/true"].into_iter().map(str::to_owned).collect();
        assert!(parse_seat_exec_args(&rel_args).is_err());
    }

    // danger: refusal: seat-prepare-home must fail closed on uid mismatch, root, and paths escaping principal home.
    #[test]
    fn seat_prepare_home_enforces_uid_containment_and_prepares_private_home() {
        let me = crate::home::effective_uid().expect("unix euid");
        if me == 0 {
            fleetd_infra::not_run_here!("needs a user other than root");
            return;
        }
        let root = tmp_dir("prep");
        let home = root.join("home_a");
        let cfg = home.join("cfg");
        let wt = home.join("wt");
        let outside = root.join("outside");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();

        let base_plan = |config_home: &Path| IsolatedHomePrepPlan {
            uid: me,
            home: home.clone(),
            seat: "app-qwen".into(),
            label: "fleet seat spawn".into(),
            ask: false,
            no_install: false,
            is_start_mode: true,
            is_launch_mode: false,
            record: json!({
                "seat": "app-qwen",
                "harness": crate::recipe::CLAUDE_NATIVE,
                "family": "claude",
                "config_home": config_home.to_string_lossy(),
                "worktree": wt.to_string_lossy(),
                "approved_cwd": wt.to_string_lossy(),
            })
            .as_object()
            .unwrap()
            .clone(),
            cwd: wt.clone(),
            moving_to: None,
            lock_wait_ms: 2_000,
            fleet_home: root.join("server/.fleet"),
            global_dir: root.join("server/.fleet/_global"),
            skills_hub: None,
            hook_settings: json!({
                "release.follow.estate_root": root.join("estate").to_string_lossy(),
                "release.follow.hook_sock": root.join("hook.sock").to_string_lossy(),
                "release.follow.artifact_root": root.join("artifacts").to_string_lossy(),
            })
            .as_object()
            .unwrap()
            .clone(),
            guide: Some(IsolatedGuidePlan {
                path: cfg.join("CLAUDE.md"),
                home: cfg.clone(),
                front: String::new(),
                guide: Some(Some("# Isolated seat guide\n".into())),
                seed: None,
                clear_claude_md: false,
                is_claude: true,
            }),
            roles: vec![IsolatedRolePlan {
                name: "helper".into(),
                former_names: Vec::new(),
                body: format!("{}\nhelper body\n", crate::roles::MARKER),
            }],
            claude_prefs: Some(ClaudePrefs { theme: "dark".into(), pr_status_footer: false }),
            minted_cwd: Some(wt.clone()),
            resume_session: None,
            code_mode_seat: false,
            idle_compaction_roles: vec!["lead".into()],
            start_env: BTreeMap::new(),
            start_argv: vec!["claude".into()],
            vendor_settings: Map::new(),
            fabd_socket: None,
            seat_key_path: None,
            plugin_sources: Vec::new(),
        };

        // 1. Mismatched euid refused.
        let mut wrong_uid = base_plan(&cfg);
        wrong_uid.uid = me.saturating_add(1);
        assert!(run_isolated_home_prep(&wrong_uid, me).unwrap_err().contains("does not match"));

        // 2. config_home outside principal home refused.
        let escape_plan = base_plan(&outside);
        assert!(run_isolated_home_prep(&escape_plan, me).unwrap_err().contains("outside principal home"));

        // 3. Valid 0700 home prepares hooks, guide, roles, folder trust, and fabd-client box root cleanly.
        let key_dir = home.join(".fleet/keys");
        std::fs::create_dir_all(&key_dir).unwrap();
        let master = [7u8; 64];
        let seed = fleetd_infra::crypto::dregg_seed_key(&master, fleetd_infra::crypto::SDK_KEY_PATH);
        let pub_bytes = fleetd_infra::crypto::ed25519_public_key(&seed);
        let seat_key = key_dir.join("seat-a.json");
        std::fs::write(
            &seat_key,
            json!({
                "seed_hex": fleetd_infra::crypto::hex_encode(&master),
                "public_key_hex": fleetd_infra::crypto::hex_encode(&pub_bytes),
            })
            .to_string(),
        )
        .unwrap();
        let fabd_sock = root.join("runtime-sockets/fabd.sock");
        let mut ok_plan = base_plan(&cfg);
        ok_plan.fabd_socket = Some(fabd_sock.clone());
        ok_plan.seat_key_path = Some(seat_key.clone());
        run_isolated_home_prep(&ok_plan, me).expect("valid isolated home prep must succeed");
        assert!(cfg.join("settings.json").is_file(), "hooks settings.json written");
        assert!(std::fs::read_to_string(cfg.join("CLAUDE.md")).unwrap().contains("Isolated seat guide"));
        assert!(cfg.join("agents/helper.md").is_file(), "role recipe written");
        assert!(cfg.join(".claude.json").is_file(), "trust seeded");

        // Verify fabd-client root provisioned with 0700 dir, 0600 id_ed25519, matching pubkey, and fabd-client.json.
        let client_dir = home.join(".fab/_global/fabd-client");
        assert_eq!(std::fs::symlink_metadata(&client_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::symlink_metadata(client_dir.join("id_ed25519")).unwrap().permissions().mode() & 0o777, 0o600);
        let pub_txt = std::fs::read_to_string(client_dir.join("id_ed25519.pub")).unwrap();
        assert_eq!(pub_txt.trim(), fleetd_infra::crypto::openssh_ed25519_public_line(&pub_bytes));
        let conf: Value = serde_json::from_str(&std::fs::read_to_string(client_dir.join("fabd-client.json")).unwrap()).unwrap();
        assert_eq!(conf["socket"].as_str(), Some(fabd_sock.to_string_lossy().as_ref()));
        assert_eq!(conf["identity"].as_str(), Some("id_ed25519"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
