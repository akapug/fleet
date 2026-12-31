//! One source of truth for the console Settings page ("Programs Fleet can use") and CLI diagnostics:
//! probes local binary/version facts in parallel with bounded timeouts (never network calls), caches
//! probe facts for 300 seconds keyed by `(root, PATH, configured paths)` in [`list_cached`], and
//! always computes opt-out flags (`off`) fresh from the caller's settings map.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use fleetd_infra::assistant::is_executable_file as is_executable;
use serde::Serialize;
use serde_json::{Map, Value};

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const PROBE_MAX_BYTES: usize = 4096;
const CACHE_TTL: Duration = Duration::from_secs(300);
const CACHE_CAP: usize = 32;
const VERSION_MAX_CHARS: usize = 36;

/// `SeatsDuty` read-only op returning `{"programs": Vec<OptionalProgram>}`.
pub const PROGRAMS_LIST_OP: &str = "optional_programs.list";

/// Setting keys that influence [`list`] and [`list_cached`].
pub const SETTINGS_KEYS: &[&str] = &[
    "assistant.command",
    "sessions.cv_exe",
    "seats.pane_host",
    "computer.use",
    "proxy.provider",
    "console.tailnet_bind",
    "seats.sandbox_mode",
    "carry.plugin_dir",
    "console.voice_stt_url",
];

/// The jobs, and who can do each: the order of the list, and the heads the Settings page draws it under.
const JOBS: [(&str, &[&str]); 6] = [
    ("Windows for agents", &["orca", "herdr", "tmux"]),
    ("Web, screen and phone apps", &["browser", "computer_use", "adb"]),
    ("Past work", &["cv", "carry"]),
    ("Code and builds", &["assistant", "sccache", "docker", "bwrap"]),
    ("Models and voice", &["cli_proxy_api", "voice"]),
    ("Network and secrets", &["tailscale", "gh", "age"]),
];

/// One optional program Fleet can integrate with when installed on this host.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OptionalProgram {
    pub key: String,
    /// The job it does, one of [`JOBS`]; two programs with one job can stand in for each other.
    pub job: String,
    pub name: String,
    pub does: String,
    pub found: Option<bool>,
    pub version: String,
    pub missing: String,
    pub link: String,
    pub off: bool,
    pub setting: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    root: PathBuf,
    path_env: OsString,
    assistant_bin: String,
    cv_bin: String,
    computer_bin: String,
    carry_dir: String,
}

#[derive(Debug, Clone)]
struct ProbedFacts {
    found: Option<bool>,
    version: String,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    at: Instant,
    facts: HashMap<&'static str, ProbedFacts>,
}

fn probe_cache() -> &'static Mutex<HashMap<CacheKey, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Probe all optional programs freshly using the current process `PATH` and `settings`.
pub fn list(root: &Path, settings: &Map<String, Value>) -> Vec<OptionalProgram> {
    let path_env = std::env::var_os("PATH");
    let orca_reg = orca_registered_path();
    list_with_path_and_orca(root, path_env.as_deref(), &orca_reg, browser_cache().as_deref(), settings)
}

/// Return optional programs using a 300-second process-wide cache for binary/version probes
/// keyed by `(root, PATH, configured paths)`, while always computing `off` and live
/// `computer.use` state fresh from `settings` and `.state/computer-use.json`.
pub fn list_cached(root: &Path, settings: &Map<String, Value>) -> Vec<OptionalProgram> {
    let path_env = std::env::var_os("PATH");
    let orca_reg = orca_registered_path();
    list_cached_with_path_and_orca(root, path_env.as_deref(), &orca_reg, browser_cache().as_deref(), settings)
}

fn orca_registered_path() -> String {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".local/bin/orca-ide").to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
fn list_with_path(root: &Path, path_env: Option<&OsStr>, settings: &Map<String, Value>) -> Vec<OptionalProgram> {
    list_with_path_and_orca(root, path_env, "", None, settings)
}

fn list_with_path_and_orca(root: &Path, path_env: Option<&OsStr>, orca_registered: &str, browsers: Option<&Path>, settings: &Map<String, Value>) -> Vec<OptionalProgram> {
    let facts = probe_all(root, path_env, orca_registered, browsers, settings);
    assemble(root, settings, &facts)
}

#[cfg(test)]
fn list_cached_with_path(root: &Path, path_env: Option<&OsStr>, settings: &Map<String, Value>) -> Vec<OptionalProgram> {
    list_cached_with_path_and_orca(root, path_env, "", None, settings)
}

fn list_cached_with_path_and_orca(root: &Path, path_env: Option<&OsStr>, orca_registered: &str, browsers: Option<&Path>, settings: &Map<String, Value>) -> Vec<OptionalProgram> {
    let key = CacheKey {
        root: root.to_path_buf(),
        path_env: path_env.unwrap_or_default().to_os_string(),
        assistant_bin: configured_assistant_bin(settings).unwrap_or_default(),
        cv_bin: configured_cv_bin(settings).unwrap_or_default(),
        computer_bin: configured_computer_bin(settings).unwrap_or_default(),
        carry_dir: str_setting(settings, "carry.plugin_dir").unwrap_or_default().to_owned(),
    };
    let now = Instant::now();
    if let Some(facts) = {
        let guard = probe_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&key)
            .filter(|entry| now.saturating_duration_since(entry.at) < CACHE_TTL)
            .map(|entry| entry.facts.clone())
    } {
        return assemble(root, settings, &facts);
    }

    let facts = probe_all(root, path_env, orca_registered, browsers, settings);
    {
        let mut guard = probe_cache().lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= CACHE_CAP {
            guard.retain(|_, entry| now.saturating_duration_since(entry.at) < CACHE_TTL);
            if guard.len() >= CACHE_CAP {
                guard.clear();
            }
        }
        guard.insert(key, CacheEntry { at: now, facts: facts.clone() });
    }
    assemble(root, settings, &facts)
}

struct ExecProbe {
    key: &'static str,
    exe: PathBuf,
    args: &'static [&'static str],
    parser: Option<fn(&str) -> Option<String>>,
}

fn probe_all(root: &Path, path_env: Option<&OsStr>, orca_registered: &str, browsers: Option<&Path>, settings: &Map<String, Value>) -> HashMap<&'static str, ProbedFacts> {
    let mut out = HashMap::with_capacity(16);
    let mut jobs: Vec<ExecProbe> = Vec::with_capacity(14);

    let lookup_path = {
        let mut dirs: Vec<PathBuf> = path_env.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
        if let Some(home) = root.parent().and_then(Path::parent) {
            dirs.extend(crate::recipe::maker_bin_dirs(home));
        }
        Some(std::env::join_paths(dirs).unwrap_or_default())
    };
    let lookup = lookup_path.as_deref();

    let mut queue = |key: &'static str, exe: Option<PathBuf>, args: &'static [&'static str], parser: Option<fn(&str) -> Option<String>>| {
        if let Some(exe) = exe {
            jobs.push(ExecProbe { key, exe, args, parser });
        } else {
            out.insert(key, ProbedFacts { found: Some(false), version: String::new() });
        }
    };

    // 1. code assistant (assistant.command, else `pa` on PATH)
    let assistant_bin = configured_assistant_bin(settings);
    let assistant_exe = assistant_bin
        .as_deref()
        .and_then(|bin| which_exec(lookup, bin))
        .or_else(|| assistant_bin.is_none().then(|| which_exec(lookup, "pa")).flatten());
    queue("assistant", assistant_exe, &["--version"], None);

    // 2. cv (sessions.cv_exe, else `cv` on PATH)
    let cv_bin = configured_cv_bin(settings);
    let cv_exe = cv_bin
        .as_deref()
        .and_then(|bin| which_exec(lookup, bin))
        .or_else(|| cv_bin.is_none().then(|| which_exec(lookup, "cv")).flatten());
    queue("cv", cv_exe, &["--version"], None);

    // 3-5. window hosts: orca (reuses host::orca::program_in to refuse GNOME's screen reader), herdr, tmux
    let orca_exe = crate::host::orca::program_in(orca_registered, lookup, "orca")
        .ok()
        .map(PathBuf::from);
    queue("orca", orca_exe, &["--version"], None);
    queue("herdr", which_exec(lookup, "herdr"), &["--version"], None);
    queue("tmux", which_exec(lookup, "tmux"), &["-V"], None);

    // 6. age
    queue("age", which_exec(lookup, "age"), &["--version"], None);

    // 7. gh
    queue("gh", which_exec(lookup, "gh"), &["--version"], None);

    // 8. cli_proxy_api (uses pre-config `-h` banner matching proxy.rs; never dials network)
    let proxy_exe = which_exec(lookup, "cli-proxy-api")
        .or_else(|| which_exec(lookup, "cliproxyapi"))
        .or_else(|| {
            let local = root.join("bin/cli-proxy-api");
            is_executable(&local).then_some(local)
        });
    queue("cli_proxy_api", proxy_exe, &["-h"], Some(parse_cliproxy_version));

    // 9. tailscale (local `--version` only; never `tailscale status` over network)
    queue("tailscale", which_exec(lookup, "tailscale"), &["--version"], None);

    // 10. bwrap (Linux only)
    #[cfg(target_os = "linux")]
    queue("bwrap", which_exec(lookup, "bwrap"), &["--version"], None);

    // 11. sccache
    queue("sccache", which_exec(lookup, "sccache"), &["--version"], None);

    // containers, Android's own tool (`--version` starts no server) and a browser without a window
    queue("docker", which_exec(lookup, "docker"), &["--version"], None);
    queue("adb", which_exec(lookup, "adb"), &["--version"], None);
    queue("browser", browser_binary(browsers, lookup, None).map(|(exe, _)| exe), &["--version"], None);

    drop(queue);

    #[cfg(not(target_os = "linux"))]
    {
        out.insert("bwrap", ProbedFacts { found: None, version: String::new() });
        // The finder knows Linux's places of a browser only: elsewhere a miss is no "not here".
        if out.get("browser").is_some_and(|b| b.found == Some(false)) {
            out.insert("browser", ProbedFacts { found: None, version: String::new() });
        }
    }

    // 15. computer_use (never run `--version` on JSON-stdin plugin binaries)
    let cu_found = if let Some(cu_target) = configured_computer_bin(settings) {
        which_exec(lookup, &cu_target)
            .or_else(|| {
                let shipped = root.join("plugins/computer-use/computer-use-ours");
                (cu_target == "computer-use-ours" && is_executable(&shipped)).then_some(shipped)
            })
            .is_some()
    } else {
        ["computer-use-ours", "computer-use-skydrive", "computer-use-omarchy"]
            .iter()
            .any(|name| which_exec(lookup, name).is_some())
            || is_executable(&root.join("plugins/computer-use/computer-use-ours"))
    };
    out.insert("computer_use", ProbedFacts { found: Some(cu_found), version: String::new() });

    // 16. carry plugin (pure filesystem check, read-only)
    let carry_src = crate::duty::start_env::carry_source(root, settings);
    let carry_found = !carry_src.is_empty() && Path::new(&carry_src).join(".claude-plugin/plugin.json").is_file();
    out.insert("carry", ProbedFacts { found: Some(carry_found), version: String::new() });

    // Run all found-binary version probes concurrently so cold page load takes max(probe), not sum(probes).
    let probed: Vec<(&'static str, ProbedFacts)> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .into_iter()
            .map(|job| {
                scope.spawn(move || {
                    let facts = probe_exe(job.key, &job.exe, path_env, job.args, job.parser);
                    (job.key, facts)
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });
    for (key, facts) in probed {
        out.insert(key, facts);
    }

    out
}

fn assemble(root: &Path, settings: &Map<String, Value>, facts: &HashMap<&'static str, ProbedFacts>) -> Vec<OptionalProgram> {
    let pane_host = str_setting(settings, "seats.pane_host").map(|s| s.split('@').next().unwrap_or(s).to_ascii_lowercase());
    let pane_off = |adapter: &str| -> bool {
        match pane_host.as_deref() {
            Some("headless") => true,
            Some("auto") => false,
            Some(other) if !other.is_empty() && other != adapter => true,
            _ => false,
        }
    };

    let assistant_off = assistant_is_off(settings);
    let cv_off = cv_is_off(settings);
    let computer_off = str_setting(settings, "computer.use")
        .is_some_and(|v| v.is_empty() || v.eq_ignore_ascii_case("none"));
    let proxy_off = str_setting(settings, "proxy.provider").is_some_and(|v| v.eq_ignore_ascii_case("none"));
    let tailnet_off = str_setting(settings, "console.tailnet_bind").is_some_and(str::is_empty);
    let bwrap_off = str_setting(settings, "seats.sandbox_mode")
        .is_some_and(|v| v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("none"));
    let carry_off = crate::duty::start_env::carry_off(settings);
    let voice_url = str_setting(settings, "console.voice_stt_url");

    let row = |key: &'static str, name: &str, does: &str, missing: &str, link: &str, off: bool, setting: &str| {
        let probed = facts.get(key);
        let found = if key == "voice" { Some(voice_url.is_some_and(|u| !u.is_empty())) } else { probed.and_then(|p| p.found) };
        let version = probed.map(|p| p.version.clone()).unwrap_or_default();
        let missing = if found == Some(true) { String::new() } else { missing.to_owned() };
        OptionalProgram {
            key: key.to_owned(),
            job: JOBS.iter().find(|(_, who)| who.contains(&key)).map(|(job, _)| (*job).to_owned()).unwrap_or_default(),
            name: name.to_owned(),
            does: does.to_owned(),
            found,
            version,
            missing,
            link: link.to_owned(),
            off,
            setting: setting.to_owned(),
        }
    };

    let mut items = vec![
        row(
            "assistant",
            "Code assistant",
            "Checks code, looks up symbols, and runs snippets in a sandbox.",
            "Install a code assistant program and put it on your PATH.",
            "",
            assistant_off,
            "assistant.command",
        ),
        row(
            "cv",
            "Session search (cv)",
            "Searches past work and carries long sessions forward.",
            "Install cv and run cv index once.",
            "https://github.com/emberian/cv",
            cv_off,
            "sessions.cv_exe",
        ),
        row(
            "orca",
            "Orca",
            "Shows each agent in its own desktop window and workspace.",
            "Install Orca and turn on its command-line launcher.",
            "https://github.com/stablyai/orca",
            pane_off("orca"),
            "seats.pane_host",
        ),
        row(
            "herdr",
            "herdr",
            "Shows each agent in a lightweight terminal window.",
            "Install herdr and start it before launching agents.",
            "https://github.com/herdrdev/herdr",
            pane_off("herdr"),
            "seats.pane_host",
        ),
        row(
            "tmux",
            "tmux",
            "Keeps agent terminals running in background sessions.",
            "Install tmux with your system package manager.",
            "https://github.com/tmux/tmux",
            pane_off("tmux"),
            "seats.pane_host",
        ),
        row(
            "age",
            "age",
            "Encrypts and unlocks secret bundles and backups.",
            "Install age with your system package manager.",
            "https://github.com/FiloSottile/age",
            false,
            "",
        ),
        row(
            "computer_use",
            "Browser and screen control",
            "Lets an agent read and click web pages or desktop apps when allowed.",
            "Install the computer-use helper on your PATH.",
            "",
            computer_off,
            "computer.use",
        ),
        row(
            "gh",
            "GitHub CLI (gh)",
            "Opens pull requests, reads issues, and checks build status on GitHub.",
            "Install gh and sign in with gh auth login.",
            "https://cli.github.com/",
            false,
            "",
        ),
        row(
            "cli_proxy_api",
            "Model proxy (CLIProxyAPI)",
            "Shares model calls across accounts and switches over when one hits a limit.",
            "Install cli-proxy-api on your PATH.",
            "https://github.com/router-for-me/CLIProxyAPI",
            proxy_off,
            "proxy.provider",
        ),
        row(
            "tailscale",
            "Tailscale",
            "Lets your phone, laptop, and other machines reach Fleet privately.",
            "Install Tailscale and sign in to the same network on each machine.",
            "https://tailscale.com",
            tailnet_off,
            "console.tailnet_bind",
        ),
        row(
            "bwrap",
            "Bubblewrap (bwrap)",
            "Keeps agents and build jobs in their own isolated folder view on Linux.",
            "Install bubblewrap with your Linux package manager.",
            "https://github.com/containers/bubblewrap",
            bwrap_off,
            "seats.sandbox_mode",
        ),
        row(
            "sccache",
            "sccache",
            "Reuses compiled Rust and C++ work so repeated builds finish faster.",
            "Install sccache on your PATH.",
            "https://github.com/mozilla/sccache",
            false,
            "",
        ),
        row(
            "carry",
            "Session carry plugin",
            "Keeps key context when a long agent session compacts.",
            "Point Fleet at a carry plugin folder or leave it off.",
            "",
            carry_off,
            "carry.plugin_dir",
        ),
        row(
            "browser",
            "Browser without a window",
            "Lets an agent open web pages and look at them.",
            "Install Chromium, or run npx playwright install chromium.",
            "https://playwright.dev/docs/browsers",
            false,
            "",
        ),
        row(
            "adb",
            "Android tools (adb)",
            "Lets an agent try a phone app on an emulator or on a phone on a cable.",
            "Install Android's platform tools and put adb on your PATH.",
            "https://developer.android.com/tools/releases/platform-tools",
            false,
            "",
        ),
        row(
            "docker",
            "Docker",
            "Runs builds and services in containers.",
            "Install Docker and let your user run it.",
            "https://docs.docker.com/get-started/get-docker/",
            false,
            "",
        ),
        row(
            "voice",
            "Speech servers",
            "Hear and speak on the Voice page and in calls.",
            "Give Fleet the address of a server that writes down speech, and of one that speaks.",
            "",
            voice_url.is_some_and(str::is_empty),
            "console.voice_stt_url",
        ),
    ];
    let place = |key: &str| JOBS.iter().flat_map(|(_, who)| who.iter()).position(|k| *k == key);
    items.sort_by_key(|p| place(&p.key));

    // Overlay live computer.use status from the front's 15s pass (.state/computer-use.json) so the page
    // shows on / acts without asking / comes with this release / chosen, but not here / broken / not installed
    // with its real reason.
    if !computer_off {
        if let Some(cu_word) = str_setting(settings, fleetd_infra::computer_use::KEY).filter(|w| !w.is_empty()) {
            let (live_state, live_why) = fleetd_infra::computer_use::said(
                cu_word,
                fleetd_infra::computer_use::record(root).as_ref(),
            );
            if let (Some(cu), Some(state)) = (items.iter_mut().find(|p| p.key == "computer_use"), live_state) {
                if state.starts_with("on:") || state.starts_with("acts without asking:") || state == "comes with this release" {
                    cu.found = Some(true);
                    cu.version = state;
                    cu.missing = live_why.unwrap_or_default();
                } else {
                    cu.found = Some(false);
                    cu.version = state;
                    if let Some(why) = live_why.filter(|w| !w.is_empty()) {
                        cu.missing = why;
                    }
                }
            }
        }
    }

    items
}

fn str_setting<'a>(settings: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    settings.get(key).and_then(Value::as_str).map(str::trim)
}

fn assistant_is_off(settings: &Map<String, Value>) -> bool {
    match settings.get("assistant.command") {
        Some(Value::String(s)) => {
            let t = s.trim();
            t.is_empty() || t.eq_ignore_ascii_case("none")
        }
        Some(Value::Array(arr)) => {
            arr.is_empty()
                || arr
                    .first()
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.trim().is_empty() || s.trim().eq_ignore_ascii_case("none"))
        }
        _ => false,
    }
}

fn configured_assistant_bin(settings: &Map<String, Value>) -> Option<String> {
    let first = match settings.get("assistant.command") {
        Some(Value::Array(arr)) => arr.first().and_then(Value::as_str),
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }?;
    let trimmed = first.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    Some(trimmed.to_owned())
}

fn cv_is_off(settings: &Map<String, Value>) -> bool {
    str_setting(settings, "sessions.cv_exe")
        .is_some_and(|v| v.is_empty() || v.eq_ignore_ascii_case("none"))
}

fn configured_cv_bin(settings: &Map<String, Value>) -> Option<String> {
    let word = str_setting(settings, "sessions.cv_exe")?;
    if word.is_empty() || word.eq_ignore_ascii_case("none") {
        return None;
    }
    Some(word.to_owned())
}

fn configured_computer_bin(settings: &Map<String, Value>) -> Option<String> {
    let word = str_setting(settings, "computer.use")?;
    if word.is_empty() || word.eq_ignore_ascii_case("none") || word.eq_ignore_ascii_case("auto") {
        return None;
    }
    if word.contains('/') {
        return Some(word.to_owned());
    }
    Some(format!("computer-use-{word}"))
}

fn which_exec(path_env: Option<&OsStr>, exe: &str) -> Option<PathBuf> {
    if exe.is_empty() {
        return None;
    }
    let direct = Path::new(exe);
    if direct.is_absolute() {
        return is_executable(direct).then(|| direct.to_path_buf());
    }
    if exe.contains('/') {
        return None;
    }
    let path_env = path_env?;
    std::env::split_paths(path_env)
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .map(|dir| dir.join(exe))
        .find(|candidate| is_executable(candidate))
}

/// Where Playwright keeps the browsers it installed for this user.
pub fn browser_cache() -> Option<PathBuf> {
    let named = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    named("PLAYWRIGHT_BROWSERS_PATH").or_else(|| named("HOME").map(|h| h.join(".cache/ms-playwright")))
}

/// A Chromium that runs without a window, and its build: the build `want` names, else the newest Playwright installed in
/// `cache`, else one on `path_env`.
pub fn browser_binary(cache: Option<&Path>, path_env: Option<&OsStr>, want: Option<&str>) -> Option<(PathBuf, String)> {
    const RELS: [&str; 5] = [
        "chrome-linux/headless_shell",
        "chrome-linux/chrome-headless-shell",
        "chrome-headless-shell-linux64/chrome-headless-shell",
        "chrome-linux/chrome",
        "chrome-linux64/chrome",
    ];
    let inside = |dir: &Path| RELS.iter().map(|rel| dir.join(rel)).find(|exe| is_executable(exe));
    if let Some(cache) = cache {
        if let Some((exe, want)) = want.and_then(|w| Some((inside(&cache.join(w))?, w))) {
            return Some((exe, want.to_owned()));
        }
        let mut builds: Vec<(u64, String)> = std::fs::read_dir(cache).into_iter().flatten().flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let num = name.strip_prefix("chromium_headless_shell-").or_else(|| name.strip_prefix("chromium-"))?.parse().ok()?;
                Some((num, name))
            })
            .collect();
        builds.sort_by_key(|b| std::cmp::Reverse(b.0));
        if let Some(got) = builds.into_iter().find_map(|(_, name)| Some((inside(&cache.join(&name))?, name))) {
            return Some(got);
        }
    }
    ["chromium-headless-shell", "chromium", "chromium-browser", "google-chrome"].iter()
        .find_map(|name| Some((which_exec(path_env, name)?, want.unwrap_or(name).to_owned())))
}

fn probe_exe(
    key: &str,
    exe: &Path,
    path_env: Option<&OsStr>,
    args: &[&str],
    parser: Option<fn(&str) -> Option<String>>,
) -> ProbedFacts {
    let mut cmd = Command::new(exe);
    cmd.args(args).env_clear().current_dir("/");
    if let Some(p) = path_env {
        cmd.env("PATH", p);
    }
    let Ok(out) = fleetd_infra::child::capped(&mut cmd, None, PROBE_TIMEOUT, PROBE_MAX_BYTES) else {
        return ProbedFacts { found: Some(true), version: String::new() };
    };
    let code = out.status.and_then(|s| s.code());
    if matches!(code, Some(126 | 127)) {
        return ProbedFacts { found: Some(false), version: String::new() };
    }
    let stdout = out.out_text();
    let stderr = out.err_text();
    // Defense in depth behind host::orca::program_in: even a shell wrapper around GNOME's screen reader
    // prints AT-SPI2 in its --version banner and must never report as Orca IDE.
    if key == "orca"
        && (stdout.to_ascii_lowercase().contains("at-spi") || stderr.to_ascii_lowercase().contains("at-spi"))
    {
        return ProbedFacts { found: Some(false), version: String::new() };
    }
    let version = if let Some(parse) = parser {
        let text = if !stdout.trim().is_empty() { &stdout } else { &stderr };
        parse(text).unwrap_or_default()
    } else if code == Some(0) {
        let text = if !stdout.trim().is_empty() { &stdout } else { &stderr };
        first_clean_line(text).unwrap_or_default()
    } else {
        String::new()
    };
    ProbedFacts { found: Some(true), version }
}

fn parse_cliproxy_version(banner: &str) -> Option<String> {
    for line in banner.lines() {
        if let Some(rest) = line.trim().strip_prefix("CLIProxyAPI Version: ") {
            let ver = rest.split(',').next().unwrap_or(rest).trim();
            return first_clean_line(ver);
        }
    }
    None
}

fn first_clean_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if line.starts_with('/') || line.contains(": line ") || line.contains("No such file") || line.contains("not found") {
        return None;
    }
    let clean: String = line
        .chars()
        .filter(|c| !c.is_control())
        .take(VERSION_MAX_CHARS)
        .collect();
    let clean = clean.trim().to_owned();
    (!clean.is_empty()).then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("fleet-opt-prog-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir scratch");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn probes_path_opt_outs_json_shape_and_cache_refresh() {
        let root = ScratchDir::new("root");
        let empty = Map::new();

        // 1. Empty PATH -> local binaries report found: Some(false) with non-empty plain missing,
        //    exact 10 JSON keys, verified URLs, no phone_call duplicate, and no setting keys in prose.
        let empty_path = list_with_path(root.path(), Some(OsStr::new("")), &empty);
        assert_eq!(empty_path.len(), 17);
        let keys: Vec<&str> = empty_path.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "orca",
                "herdr",
                "tmux",
                "browser",
                "computer_use",
                "adb",
                "cv",
                "carry",
                "assistant",
                "sccache",
                "docker",
                "bwrap",
                "cli_proxy_api",
                "voice",
                "tailscale",
                "gh",
                "age",
            ]
        );
        let link_of = |k: &str| empty_path.iter().find(|p| p.key == k).unwrap().link.as_str();
        assert_eq!(link_of("orca"), "https://github.com/stablyai/orca");
        assert_eq!(link_of("herdr"), "https://github.com/herdrdev/herdr");
        assert_eq!(link_of("cv"), "https://github.com/emberian/cv");
        assert_eq!(link_of("tailscale"), "https://tailscale.com");
        for item in &empty_path {
            let val = serde_json::to_value(item).expect("serialize");
            let obj = val.as_object().expect("json object");
            let mut field_names: Vec<&str> = obj.keys().map(String::as_str).collect();
            field_names.sort_unstable();
            assert_eq!(
                field_names,
                vec!["does", "found", "job", "key", "link", "missing", "name", "off", "setting", "version"],
                "exact 10 JSON keys for {}",
                item.key
            );
            assert!(!item.name.is_empty() && !item.does.is_empty() && !item.job.is_empty(), "{}", item.key);
            for setting_key in SETTINGS_KEYS {
                assert!(!item.does.contains(setting_key), "setting key {setting_key} in does of {}", item.key);
                assert!(!item.missing.contains(setting_key), "setting key {setting_key} in missing of {}", item.key);
            }
            if item.key != "carry" {
                assert_eq!(item.found, Some(false), "empty PATH must report missing for {}", item.key);
                assert!(!item.missing.is_empty(), "missing text required when absent for {}", item.key);
                assert!(item.version.is_empty(), "absent binary must have empty version for {}", item.key);
            }
            assert!(!item.off, "empty settings must not mark {} off", item.key);
        }

        // 2. Fake executables in temp PATH -> found: Some(true), version captured, missing == "".
        let bin = ScratchDir::new("bin");
        let write_exe = |name: &str, body: &str| {
            let tmp = bin.path().join(format!(".{name}.tmp"));
            let p = bin.path().join(name);
            std::fs::write(&tmp, body).expect("write exe");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            }
            std::fs::rename(&tmp, &p).expect("rename exe");
        };
        write_exe("pa", "#!/bin/sh\necho 'pa 0.9.1'\n");
        write_exe("cli-proxy-api", "#!/bin/sh\necho 'CLIProxyAPI Version: 6.2.0, Commit: abcdef'\n");
        write_exe("orca", "#!/bin/sh\necho '/usr/local/bin/orca: line 2: /Applications/orca: No such file' >&2\nexit 127\n");

        let found_list = list_with_path(root.path(), Some(bin.path().as_os_str()), &empty);
        let assistant = found_list.iter().find(|p| p.key == "assistant").unwrap();
        assert_eq!(assistant.found, Some(true));
        assert_eq!(assistant.version, "pa 0.9.1");
        assert_eq!(assistant.missing, "");
        assert!(!assistant.off);

        let proxy = found_list.iter().find(|p| p.key == "cli_proxy_api").unwrap();
        assert_eq!(proxy.found, Some(true));
        assert_eq!(proxy.version, "6.2.0");
        assert_eq!(proxy.missing, "");

        let broken_orca = found_list.iter().find(|p| p.key == "orca").unwrap();
        assert_eq!(broken_orca.found, Some(false), "exit-127 broken wrapper must report missing, not found");
        assert_eq!(broken_orca.version, "", "broken wrapper stderr must never appear as version");

        // GNOME's screen reader (/usr/bin/orca on Ubuntu) must never be reported as Orca IDE,
        // whether identified by its Python shebang (host::orca::program_in) or its AT-SPI2 version line.
        let gnome_bin = ScratchDir::new("gnome-orca");
        let write_gnome = |body: &str| {
            let p = gnome_bin.path().join("orca");
            std::fs::write(&p, body).expect("write gnome orca");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            }
        };
        write_gnome("#!/usr/bin/python3\nprint('Orca version 50.3, AT-SPI2 version: 2.60.4')\n");
        let gnome_py = list_with_path(root.path(), Some(gnome_bin.path().as_os_str()), &empty);
        let gnome_py_orca = gnome_py.iter().find(|p| p.key == "orca").unwrap();
        assert_eq!(gnome_py_orca.found, Some(false), "GNOME python /usr/bin/orca must not report found");
        assert_eq!(gnome_py_orca.version, "");

        write_gnome("#!/bin/sh\necho 'Orca version 50.3, AT-SPI2 version: 2.60.4'\n");
        let gnome_sh = list_with_path(root.path(), Some(gnome_bin.path().as_os_str()), &empty);
        let gnome_sh_orca = gnome_sh.iter().find(|p| p.key == "orca").unwrap();
        assert_eq!(gnome_sh_orca.found, Some(false), "AT-SPI2 screen reader stub must not report found");
        assert_eq!(gnome_sh_orca.version, "");

        // 3. Explicit opt-outs and list_cached reusing cached probe facts while refreshing `off`.
        let cached_before = list_cached_with_path(root.path(), Some(bin.path().as_os_str()), &empty);
        assert_eq!(cached_before, found_list);
        std::fs::remove_file(bin.path().join("pa")).expect("remove pa to prove cache hit");

        let mut opt_out = Map::new();
        opt_out.insert("assistant.command".into(), json!(["none"]));
        opt_out.insert("sessions.cv_exe".into(), json!("none"));
        opt_out.insert("computer.use".into(), json!("none"));
        opt_out.insert("seats.pane_host".into(), json!("headless"));
        opt_out.insert("proxy.provider".into(), json!("none"));
        opt_out.insert("console.tailnet_bind".into(), json!(""));
        opt_out.insert("seats.sandbox_mode".into(), json!("off"));
        opt_out.insert("carry.plugin_dir".into(), json!("none"));

        let cached_after = list_cached_with_path(root.path(), Some(bin.path().as_os_str()), &opt_out);
        let is_off = |k: &str| cached_after.iter().find(|p| p.key == k).unwrap().off;
        assert!(is_off("assistant"));
        assert!(is_off("cv"));
        assert!(is_off("computer_use"));
        assert!(is_off("orca") && is_off("herdr") && is_off("tmux"));
        assert!(is_off("cli_proxy_api"));
        assert!(is_off("tailscale"));
        assert!(is_off("bwrap"));
        assert!(is_off("carry"));
        assert!(!is_off("gh") && !is_off("age") && !is_off("sccache"));
        // Cached binary probe facts stay consistent while `off` refreshed (note carry_dir changed key so re-probed;
        // verify pa stays cached when only non-path opt-outs like seats.pane_host change).
        let mut pane_only = Map::new();
        pane_only.insert("seats.pane_host".into(), json!("headless"));
        let cached_pane = list_cached_with_path(root.path(), Some(bin.path().as_os_str()), &pane_only);
        let assistant_cached = cached_pane.iter().find(|p| p.key == "assistant").unwrap();
        assert_eq!(assistant_cached.found, Some(true));
        assert_eq!(assistant_cached.version, "pa 0.9.1");
        assert_eq!(assistant_cached.missing, "");
        assert!(cached_pane.iter().find(|p| p.key == "orca").unwrap().off);

        // 4. seats.pane_host="auto" keeps all pane hosts enabled, and computer.use="auto" finds computer-use-skydrive.
        write_exe("computer-use-skydrive", "#!/bin/sh\nexit 0\n");
        let mut auto_cfg = Map::new();
        auto_cfg.insert("seats.pane_host".into(), json!("auto"));
        auto_cfg.insert("computer.use".into(), json!("auto"));
        let auto_list = list_with_path(root.path(), Some(bin.path().as_os_str()), &auto_cfg);
        assert!(!auto_list.iter().find(|p| p.key == "orca").unwrap().off);
        assert!(!auto_list.iter().find(|p| p.key == "herdr").unwrap().off);
        assert!(!auto_list.iter().find(|p| p.key == "tmux").unwrap().off);
        let cu_auto = auto_list.iter().find(|p| p.key == "computer_use").unwrap();
        assert_eq!(cu_auto.found, Some(true));
        assert!(!cu_auto.off);

        // 4b. Live .state/computer-use.json overrides cached probe immediately (on, acts without asking, broken, absent).
        let state_dir = root.path().join(".state");
        std::fs::create_dir_all(&state_dir).expect("mkdir .state");
        let write_cu = |val: Value| std::fs::write(state_dir.join("computer-use.json"), val.to_string()).expect("write cu");
        write_cu(json!({"word": "auto", "state": "on", "name": "ours", "version": "1", "asks": true}));
        let cu_live = list_cached_with_path(root.path(), Some(bin.path().as_os_str()), &auto_cfg);
        let cu_on = cu_live.iter().find(|p| p.key == "computer_use").unwrap();
        assert_eq!(cu_on.found, Some(true));
        assert_eq!(cu_on.version, "on: ours 1");
        assert_eq!(cu_on.missing, "");

        write_cu(json!({"word": "auto", "state": "shipped"}));
        let cu_live_shipped = list_cached_with_path(root.path(), Some(bin.path().as_os_str()), &auto_cfg);
        let cu_shipped = cu_live_shipped.iter().find(|p| p.key == "computer_use").unwrap();
        assert_eq!(cu_shipped.found, Some(true));
        assert!(!cu_shipped.off);
        assert_eq!(cu_shipped.version, "comes with this release");
        assert_eq!(cu_shipped.missing, "it starts when an agent first uses it");

        write_cu(json!({"word": "auto", "state": "broken", "why": "it did not answer in 1 s"}));
        let cu_live_broken = list_cached_with_path(root.path(), Some(bin.path().as_os_str()), &auto_cfg);
        let cu_broken = cu_live_broken.iter().find(|p| p.key == "computer_use").unwrap();
        assert_eq!(cu_broken.found, Some(false));
        assert_eq!(cu_broken.version, "broken");
        assert!(cu_broken.missing.contains("did not answer"), "{}", cu_broken.missing);
        let _ = std::fs::remove_file(state_dir.join("computer-use.json"));

        // 5. Measure cold vs warm host-PATH probe latency.
        let timing_root = ScratchDir::new("timing");
        let t0 = Instant::now();
        let cold = list_cached(timing_root.path(), &empty);
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = Instant::now();
        let warm = list_cached(timing_root.path(), &empty);
        let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(cold, warm);
        eprintln!("optional_programs host probe: cold={cold_ms:.2}ms warm={warm_ms:.3}ms found={}", cold.iter().filter(|p| p.found == Some(true)).count());
    }

    #[test]
    fn a_program_in_a_makers_bin_folder_reads_installed() {
        let base = ScratchDir::new("makers");
        let global = base.path().join("home/.fleet/_global");
        let exe = base.path().join("home/.opencode/bin/age");
        std::fs::create_dir_all(exe.parent().unwrap()).expect("mkdir");
        std::fs::write(&exe, "#!/bin/sh\necho 'age 1.2.3'\n").expect("write");
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).expect("chmod"); }
        // An empty PATH leaves only the makers' folders to find it in.
        let age = list_with_path(&global, Some(OsStr::new("")), &Map::new()).into_iter().find(|p| p.key == "age").unwrap();
        assert_eq!(age.found, Some(true), "{age:?}");
        assert!(age.version.contains("1.2.3"), "{age:?}");
    }
}
