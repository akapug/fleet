//! The engine that keeps one program of `upgrades.dependencies` current by itself: find it, fetch the new release beside it,
//! try that copy aside, swap it in with one atomic rename, check it as an agent calls it, and put the former copy back
//! when it is worse. `upgrades.rs` asks it for the rows whose mode is `auto`; every row ships on `tell`, which files a row as
//! before. No agent is ever stopped: a rename leaves a running program the file it runs, and an agent moves to the new one
//! by the restart door that exists (fleetd-seats harnessver.rs, `seats.stale_binary_relaunch`).
//!
//! NO START LOCK EXISTS to wait for: a seat start takes only its own seat's custody fence (fleetd-seats record.rs
//! `enter_custody`), and a person types `codex` with none. None is needed: the program is one file, reached by one name, and a
//! start that races the rename gets the whole old file or the whole new one.
//!
//! WHERE A PROGRAM LIVES decides how it is swapped ([`Place`]). What none of them fits is only told. A package in an npm global
//! prefix is the one place with no rename: that prefix's own npm installs the version over the folder, so it waits while a
//! program runs from there, and its way back is npm installing the former version.

use std::collections::BTreeMap;
use crate::gc_retain::identity;
use std::ffi::OsString;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fleetd_infra::child::bounded;
use fleetd_infra::crypto;
use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::upgrades::{lead_seat, resolve_owner, DependencySpec};
use crate::CommandOutput;

/// A site's own words over the shipped rows, one per program: `cv=auto`, or `cv={"mode":"auto","program":"..."}` for more fields.
pub const SITE_KEY: &str = "upgrades.site";
/// Hours a release must have been out before it is installed by itself.
pub const MIN_AGE_KEY: &str = "upgrades.min_age_hours";
/// Timeout in seconds for one program download or npm install.
pub const DOWNLOAD_TIMEOUT_S: i64 = 300;
/// Maximum size in MiB of one downloaded release package.
const DOWNLOAD_MAX_MB: u64 = 600;
/// Timeout in seconds for one upstream release metadata fetch.
const FETCH_TIMEOUT_S: i64 = 45;
/// Maximum response size in bytes for one upstream release metadata fetch.
const FETCH_MAX_BYTES: usize = 2_097_152;

pub const USAGE: &str = "usage: fleet upgrades [--json] | fleet upgrades run NAME [VERSION] | fleet upgrades back NAME";
/// Our own folder beside the program: the same disk, so a rename out of it is atomic.
const OURS: &str = ".fleet-upgrades";
const RECORD_MAX: u64 = 4 * 1024 * 1024;
const RUN_S: Duration = Duration::from_secs(60);
const UNPACK_S: Duration = Duration::from_secs(300);
/// The daily pass does not start on the same second each day; a release is not held a second day for that.
const AGE_SLACK_S: i64 = 1800;
/// How a refusal begins when the name on PATH is not the row's program (`/usr/bin/orca` is a screen reader).
const OTHER: &str = "it is another program";
const KEPT_COPIES: usize = 2;
const SEEN_MAX: usize = 20;
/// Versions of one program whose changelog readings the book keeps at once.
const READINGS_MAX: usize = 16;
/// The longest the installed cv may take over the trial's own conversation, its wait for the hub's read lock included.
const FORMATS_S: Duration = Duration::from_secs(20);
/// Seconds one prompt of the aside trial may take before it is a named failure.
const TRIAL_CALL_S: Duration = Duration::from_secs(180);
const NO_ROUTE: &str = "no free model route; the program did start in a scratch HOME and answer its version, and nothing else was tried";

pub type Get<'a> = &'a dyn Fn(&str, i64, usize) -> Result<String, String>;
/// `(url, to, max bytes, timeout)`: writes one file, or says why not.
pub type Download<'a> = &'a dyn Fn(&str, &Path, u64, Duration) -> Result<(), String>;

/// `(text, key)`: files one row, and gives its id.
pub type Post<'a> = &'a dyn Fn(&str, &str) -> Result<Option<String>, String>;

/// Fetch one file over https only, bounded in size and time, with no credential.
pub fn curl_download(url: &str, to: &Path, max: u64, timeout: Duration) -> Result<(), String> {
    if !url.starts_with("https://") || url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!("{url} is not an https address"));
    }
    let mut cmd = Command::new("curl");
    cmd.args(["-q", "--silent", "--show-error", "--fail", "--globoff", "--proto", "=https", "--proto-redir", "=https"])
        .args(["--location", "--max-redirs", "5", "--max-time", &timeout.as_secs().max(1).to_string()])
        .args(["--max-filesize", &max.to_string(), "-H", "User-Agent: fleet-upstream-watch/0.1", "--output"])
        .arg(to)
        .args(["--", url]);
    let ran = bounded(&mut cmd, None, timeout + Duration::from_secs(10)).map_err(|e| format!("curl did not start ({e})"))?;
    if !ran.ok() {
        return Err(format!("{url} did not download ({})", one_line(&ran.err_text())));
    }
    Ok(())
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect()
}

// ---- versions -------------------------------------------------------------------------------------------------------

/// A plain release number as comparable parts: `1.2` and `1.2.0` are one. Anything with letters is none.
fn key(version: &str) -> Option<Vec<u64>> {
    let mut parts = fleetd_seats::harnessver::semver(version).filter(|p| p.len() > 1 && p.len() < 6)?;
    while parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

pub fn newer(a: &str, than: &str) -> bool {
    matches!((key(a), key(than)), (Some(a), Some(b)) if a > b)
}

/// What a program prints about itself: its release number, whether that is all of it (`0.20.0-1134e80b` is somebody's build),
/// and the commit it was built from, when it names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub version: String,
    pub plain: bool,
    pub commit: Option<String>,
}

pub fn version_in(text: &str) -> Option<Said> {
    let words = || text.split_whitespace().map(|w| w.trim_start_matches('(').trim_end_matches([',', ')', ';']));
    let commit = words().find(|w| (7..=40).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_hexdigit()) && w.bytes().any(|b| b.is_ascii_alphabetic())).map(str::to_owned);
    words().find_map(|word| {
        let word = word.trim_start_matches(['v', 'V']);
        let end = word.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(word.len());
        let number = word[..end].trim_end_matches('.');
        key(number).map(|_| Said { version: number.to_owned(), plain: number.len() == word.len(), commit: commit.clone() })
    })
}

/// Run `program` with `args`. `aside` is a scratch folder: its HOME and an own PATH, and nothing of this process's environment.
fn call(program: &Path, args: &str, aside: Option<&Path>) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args.split_whitespace());
    if let Some(scratch) = aside {
        let (home, bin, tmp) = (scratch.join("home"), scratch.join("bin"), scratch.join("tmp"));
        for dir in [&home, &bin, &tmp] {
            fs::create_dir_all(dir).map_err(|e| format!("make {} ({e})", dir.display()))?;
        }
        cmd.env_clear()
            .env("HOME", &home)
            .env("TMPDIR", &tmp)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LANG", "C.UTF-8")
            .current_dir(&home);
    }
    let ran = bounded(&mut cmd, None, RUN_S).map_err(|e| format!("it did not start ({e})"))?;
    match ran.code() {
        Some(0) => Ok(format!("{}\n{}", ran.out_text(), ran.err_text())),
        Some(code) => Err(format!("it ended with {code}: {}", one_line(&ran.err_text()))),
        None => Err(format!("it gave no answer in {} s", RUN_S.as_secs())),
    }
}

fn said(program: &Path, dep: &DependencySpec, aside: Option<&Path>) -> Result<Said, String> {
    let args = dep.version_args.as_deref().unwrap_or("--version");
    let text = call(program, args, aside)?;
    if let Some(word) = dep.says.as_deref().filter(|w| !text.contains(w)) {
        return Err(format!("{OTHER} of that name: it does not say \"{word}\""));
    }
    version_in(&text).ok_or_else(|| format!("it printed no version: {}", one_line(&text)))
}

/// `program` prints `version` and passes the row's own check, when it names one.
fn proves(program: &Path, dep: &DependencySpec, version: &str, aside: Option<&Path>) -> Result<(), String> {
    let seen = said(program, dep, aside)?;
    if key(&seen.version) != key(version) || !seen.plain {
        return Err(format!("it says {}, not {version}", seen.version));
    }
    match dep.try_args.as_deref() {
        Some(args) => call(program, args, aside).map(drop).map_err(|e| format!("its check \"{args}\": {e}")),
        None => Ok(()),
    }
}

// ---- where it lives ------------------------------------------------------------------------------------------------

/// How a program is reached, which is how it is swapped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// One plain file: the new one is renamed over it, the old one is held by a hard link in our folder.
    File(PathBuf),
    /// A link to a file or a folder named by its version: the new one goes beside the old one and the link is renamed.
    /// `inside` is the program's path within such a folder, empty for a file.
    Link { link: PathBuf, target: PathBuf, inside: PathBuf },
    /// A folder of files named by version, whose newest name is the one started.
    Newest(PathBuf),
    /// `package` in `prefix/lib/node_modules`, which `prefix/bin/npm` keeps; `program` is the file that is run.
    Npm { prefix: PathBuf, package: String, program: PathBuf },
}

const NODE_MODULES: &str = "lib/node_modules";

/// The one package manager the engine drives: `real` lies in an npm global prefix's package that the row's release source
/// names. Else what to add to the refusal, which is nothing for another manager.
fn npm_owned(real: &Path, dep: &DependencySpec) -> Result<Place, String> {
    let parts: Vec<_> = real.components().collect();
    let other = String::new;
    let at = parts.iter().position(|p| p.as_os_str() == "node_modules").filter(|at| *at > 0 && parts[at - 1].as_os_str() == "lib").ok_or_else(other)?;
    let prefix: PathBuf = parts[..at - 1].iter().collect();
    // `/usr` is the system's own (apt), and a Cellar folder is one brew formula's.
    if prefix == Path::new("/usr") || prefix.components().any(|p| p.as_os_str() == "Cellar") {
        return Err(other());
    }
    let mut names = parts[at + 1..].iter().map(|p| p.as_os_str().to_string_lossy());
    let mut package = names.next().ok_or_else(other)?.into_owned();
    if package.starts_with('@') {
        package = format!("{package}/{}", names.next().ok_or_else(other)?);
    }
    let asked = dep.release_source.as_deref().and_then(|s| s.strip_prefix("npm:")).map(|r| crate::upgrades::split_npm(r.trim()).0);
    if asked != Some(package.as_str()) || !crate::upgrades::valid_npm_pkg(&package) || package.starts_with('-') {
        return Err(format!(": its npm package is {package}, and the row's release_source is not npm:{package}"));
    }
    if !prefix.join("bin/npm").is_file() {
        return Err(format!(": {} has no npm of its own", prefix.display()));
    }
    Ok(Place::Npm { prefix, package, program: real.to_path_buf() })
}

pub struct Found {
    /// What an agent calls.
    pub command: PathBuf,
    /// The file that call ends in, with the last link before it.
    program: Result<(PathBuf, Option<PathBuf>), String>,
    newest_in: Option<PathBuf>,
    /// The text of a script that stands before the program and is not fleet's own shim. It is never called here: one on the
    /// hub looks up a login and writes it at every call, `--version` too.
    wrapper: Option<Result<String, String>>,
    pub have: Result<Said, String>,
}

/// Where programs also stand when the caller's PATH is a timer's short one.
fn search_path() -> OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    for dir in ["~/.local/bin", "~/.opencode/bin", "~/.grok/bin", "~/.config/orca/linux-orca-cli-shim", "/home/linuxbrew/.linuxbrew/bin", "/opt/homebrew/bin"] {
        dirs.push(expand_path(dir, None));
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// Whether a package manager owns the file: it is told, and that manager installs it.
fn managed(real: &Path) -> bool {
    let text = real.to_string_lossy();
    ["/usr/", "/bin/", "/sbin/", "/opt/", "/snap/", "/nix/", "/var/lib/"].iter().any(|p| text.starts_with(p))
        || ["/homebrew/", "/.linuxbrew/", "/Cellar/", "/node_modules/", "/.cargo/bin/", "/mise/installs/", "/.asdf/", "/.nix-profile/"]
            .iter()
            .any(|p| text.contains(p))
}

fn is_script(path: &Path) -> bool {
    let mut head = [0_u8; 2];
    // fail-open-allow: a file that does not read is followed as a program, whose own start then says why
    fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"#!"
}

/// Whether a script is one of fleet's entry shims (claude_shim.sh, vendor_shim.sh): both ask this one question of a resume,
/// and both run the program as typed for any other words.
fn is_our_shim(text: &str) -> bool {
    text.contains("fleet seat restore-launch --nul")
}

/// A version a wrapper names in its own commands: whoever moves the program must then move the wrapper too.
fn version_named(text: &str) -> Option<&str> {
    text.lines().filter(|l| !l.trim_start().starts_with('#')).flat_map(|l| l.split(|c: char| !c.is_ascii_digit() && c != '.')).map(|w| w.trim_matches('.')).find(|w| w.matches('.').count() > 1 && key(w).is_some())
}

/// Follow `path` to its file, keeping the last link on the way.
fn follow(path: &Path) -> Result<(PathBuf, Option<PathBuf>), String> {
    let (mut at, mut link) = (path.to_path_buf(), None);
    for _ in 0..16 {
        let meta = fs::symlink_metadata(&at).map_err(|e| format!("{} does not read ({e})", at.display()))?;
        if meta.is_file() {
            return Ok((at, link));
        }
        if !meta.is_symlink() {
            return Err(format!("{} is no file", at.display()));
        }
        let to = fs::read_link(&at).map_err(|e| format!("{} does not read ({e})", at.display()))?;
        let next = at.parent().unwrap_or(Path::new("/")).join(to);
        link = Some(std::mem::replace(&mut at, next));
    }
    Err(format!("{} is a chain of links with no end", path.display()))
}

/// The `version_asar` word that reads the release of the program that runs, not an install a link names.
const ASAR_RUNNING: &str = "running";

/// The row's program on this machine; None when it is not installed (or the row names no command).
pub fn find(dep: &DependencySpec, settings: &Settings) -> Option<Found> {
    let name = dep.command.as_deref()?;
    let cwd = Path::new("/");
    let command = fleetd_seats::recipe::executable_on_path(name, &search_path(), cwd)?;
    let real = fs::canonicalize(&command).unwrap_or_else(|_| command.clone());
    let mut newest_in = None;
    let program = if let Some(named) = dep.program.as_deref() {
        let at = expand_path(named, None);
        if at.is_dir() {
            if fs::canonicalize(&at).is_ok_and(|dir| real.starts_with(dir)) {
                // The vendor's own layout, with no shim before it: the command itself is the link into the folder.
                follow(&command)
            } else {
                newest_in = Some(at.clone());
                crate::upgrades::newest_semver_in_dir(&at).map(|v| (at.join(v), None)).ok_or_else(|| format!("{named} holds no version"))
            }
        } else {
            follow(&at)
        }
    } else if managed(&real) || !is_script(&real) {
        follow(&command)
    } else {
        // The vendor shim's own rule (fleetd/seats/vendor_shim.sh): ../libexec/fleet-vendor/NAME beside its bin folder.
        let bin = command.parent().and_then(|p| fs::canonicalize(p).ok()).unwrap_or_default();
        let vendor = bin.parent().map(|p| p.join("libexec/fleet-vendor").join(command.file_name().unwrap_or_default()));
        match vendor.filter(|v| v.exists()) {
            Some(vendor) => follow(&vendor),
            None => Err(format!("{} is a script; name the program behind it as \"program\" in {SITE_KEY}", command.display())),
        }
    };
    let have = if let Some(named) = dep.version_asar.as_deref() {
        if named.trim() == ASAR_RUNNING { running_version(dep, settings) } else { asar_version_at(&expand_path(named, None)) }
    } else if dep.version_args.as_deref() == Some("") {
        Err("its version is not asked (the row says so)".into())
    } else if dep.version_via.as_deref() == Some("command") {
        // The row says the command itself answers safely: a wrapper that execs the real program for `--version`.
        said(&command, dep, None)
    } else {
        match &program {
            Ok((program, _)) => said(program, dep, None),
            Err(why) => Err(why.clone()),
        }
    };
    if have.as_ref().is_err_and(|why| why.starts_with(OTHER)) {
        return None;
    }
    let is_it = program.as_ref().is_ok_and(|(p, _)| fs::canonicalize(p).is_ok_and(|p| p == real));
    // fail-open-allow: the error is carried, and a wrapper that does not read makes the program one that is only told
    let wrapper = (!is_it && is_script(&real)).then(|| fs::read(&real).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| e.to_string()));
    let wrapper = wrapper.filter(|text| !text.as_ref().is_ok_and(|t| is_our_shim(t)));
    Some(Found { command, program, newest_in, wrapper, have })
}

/// The version an Electron install's `resources/app.asar` `package.json` names, found from `named`: the archive
/// itself, its install folder, or any file inside it (a launcher link resolves to the program it starts). The same
/// header read `fleetd_seats::versionlag` makes of a running Orca's asar; nothing is ever started.
fn asar_version_at(named: &Path) -> Result<Said, String> {
    let real = fs::canonicalize(named).unwrap_or_else(|_| named.to_path_buf());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if real.is_dir() {
        candidates.push(real.join("resources").join("app.asar"));
        candidates.push(real.join("app.asar"));
    } else if real.file_name().is_some_and(|n| n == "app.asar") {
        candidates.push(real.clone());
    }
    for at in real.ancestors().skip(1) {
        if at.file_name().and_then(|n| n.to_str()) == Some("resources") {
            candidates.push(at.join("app.asar"));
        }
    }
    for at in candidates {
        if let Some(version) = fleetd_seats::versionlag::asar_version(&at) {
            return Ok(Said { version, plain: true, commit: None });
        }
    }
    Err(format!("{} names no Electron package version", named.display()))
}

/// The `version_asar: "running"` reading: the running Orca GUI's release first — the reader behind the board's
/// Orca row (`fleetd_seats::versionlag`: the pid Orca's own runtime file names, its exe, the `app.asar` beside
/// it). The install the row's `program` names is only a second reading: when both answer and differ the running
/// one shows; when neither reads, the running reader's own words say why ("Orca does not run: …").
fn running_version(dep: &DependencySpec, settings: &Settings) -> Result<Said, String> {
    let runtime = settings.text(fleetd_seats::versionlag::RUNTIME_KEY);
    let runtime = runtime.trim();
    let runtime = (!runtime.is_empty()).then(|| fleetd_infra::fs::configwrite::expand_path(runtime, None));
    let look = fleetd_seats::versionlag::OrcaLook {
        proc_root: Path::new("/proc"),
        uid: std::fs::metadata("/proc/self").ok().map(|m| m.uid()),
        runtime_file: runtime.as_deref(),
        release_tag_file: None,
    };
    match fleetd_seats::versionlag::gui_version(&look) {
        Ok(version) => Ok(Said { version, plain: true, commit: None }),
        Err(why) => match dep.program.as_deref().map(|named| asar_version_at(&expand_path(named, None))) {
            Some(Ok(said)) => Ok(said),
            _ => Err(why),
        },
    }
}

/// What the check after a swap calls: what an agent types, or the program behind a wrapper that is not fleet's.
fn live(dep: &DependencySpec, at: &Path, settings: &Settings) -> PathBuf {
    let Some(found) = find(dep, settings) else { return at.to_path_buf() };
    match (found.wrapper, found.program) {
        (None, _) => found.command,
        (Some(_), Ok((program, _))) => program,
        (Some(_), Err(_)) => at.to_path_buf(),
    }
}

impl Found {
    /// The place to swap, or why this program is only told.
    fn place(&self, dep: &DependencySpec, have: &str) -> Result<Place, String> {
        let (program, link) = self.program.as_ref().map_err(Clone::clone)?;
        let real = fs::canonicalize(program).map_err(|e| format!("{} does not read ({e})", program.display()))?;
        let npm = match managed(&real) {
            true => Some(npm_owned(&real, dep).map_err(|why| format!("a package manager keeps it ({}){why}", real.display()))?),
            false => None,
        };
        match &self.wrapper {
            None => {}
            Some(Ok(text)) => {
                if let Some(version) = version_named(text) {
                    return Err(format!("its wrapper {} names version {version} itself", self.command.display()));
                }
            }
            Some(Err(why)) => return Err(format!("its wrapper {} does not read ({why})", self.command.display())),
        }
        if let Some(npm) = npm {
            return Ok(npm);
        }
        if let Some(dir) = &self.newest_in {
            return Ok(Place::Newest(dir.clone()));
        }
        let versioned = |p: &Path| p.file_name().is_some_and(|n| n.to_string_lossy().contains(have));
        if let Some(link) = link.as_ref().filter(|_| versioned(&real)) {
            return Ok(Place::Link { link: link.clone(), target: real, inside: PathBuf::new() });
        }
        // `versions/current/bin/devin`, where `current` is a link to the folder of one version.
        for at in program.ancestors().skip(1) {
            if !fs::symlink_metadata(at).is_ok_and(|m| m.is_symlink()) {
                continue;
            }
            if let Some(target) = fs::canonicalize(at).ok().filter(|t| versioned(t)) {
                let inside = program.strip_prefix(at).unwrap_or(Path::new("")).to_path_buf();
                return Ok(Place::Link { link: at.to_path_buf(), target, inside });
            }
        }
        if real.ancestors().skip(1).any(versioned) {
            return Err(format!("its folder is named by the version and no link leads there ({})", real.display()));
        }
        Ok(Place::File(real))
    }
}

impl Place {
    /// The folder that holds the program, on whose disk everything of ours stays.
    fn folder(&self) -> &Path {
        match self {
            Place::File(p) | Place::Link { target: p, .. } => p.parent().unwrap_or(Path::new("/")),
            Place::Newest(dir) | Place::Npm { prefix: dir, .. } => dir,
        }
    }
    fn ours(&self, name: &str) -> PathBuf {
        self.folder().join(OURS).join(name)
    }
}

type Identity = (u64, u64, u32);

/// One swap as the record keeps it: enough to undo it after a power cut. `at` is the one name that is renamed.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Swap {
    kind: String,
    from: String,
    to: String,
    at: PathBuf,
    /// The former copy: a file to rename back (`file`), what the link named (`link`), the file that is newest again (`newest`).
    old: PathBuf,
    /// The new file, where it is one of its own.
    new: PathBuf,
    /// Only copies we made carry removal rights. Older records with version words alone grant none.
    #[serde(default)]
    new_id: Option<Identity>,
    #[serde(default)]
    old_id: Option<Identity>,
    when: i64,
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    // fail-open-allow: opened to sync, not read; the error goes out
    fs::File::open(dir).and_then(|d| d.sync_all()).map_err(|e| format!("sync {} ({e})", dir.display()))
}

fn sync_all(at: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(at)?.is_dir() {
        for entry in fs::read_dir(at)? {
            let entry = entry?;
            if !entry.file_type()?.is_symlink() {
                sync_all(&entry.path())?;
            }
        }
    }
    // fail-open-allow: opened to sync, not read; the error goes out
    fs::File::open(at)?.sync_all()
}

// writes: a program's own folder; named upgrades.site
fn rename(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to).map_err(|e| format!("rename {} to {} ({e})", from.display(), to.display()))?;
    sync_dir(to.parent().unwrap_or(Path::new("/")))
}

/// Name `to` by `link` in one step. The link is made in its own folder: a rename is atomic only there.
// writes: a program's own folder; named upgrades.site
fn point(link: &Path, to: &Path) -> Result<(), String> {
    let beside = link.with_file_name(format!(".fleet-upgrade-link-{}", std::process::id()));
    let _ = fs::remove_file(&beside);
    symlink(to, &beside).map_err(|e| format!("make a link beside {} ({e})", link.display()))?;
    rename(&beside, link)
}

/// Whether a program under `path` runs now: such a program may still load files from its folder days later. Where the system
/// does not say (no /proc), a folder counts as in use. Every desktop has own processes that show no program (ssh-agent,
/// gpg-agent, a user's systemd; the kernel hides them): such a one counts only when its command line or its name points into
/// the copy, else no copy would ever be taken away (the same rule as shared_ff.rs has for a lock's holder).
fn runs_from(path: &Path) -> bool {
    let Ok(path) = fs::canonicalize(path) else { return true };
    if fs::read_link("/proc/self/exe").is_err() {
        return path.is_dir();
    }
    let Ok(all) = fs::read_dir("/proc") else { return true };
    let uid = fleetd_infra::fs::current_uid();
    let mut hidden = Vec::new();
    for entry in all {
        let Ok(entry) = entry else { return true };
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        match fs::read_link(entry.path().join("exe")) {
            Ok(exe) if exe.starts_with(&path) => return true,
            Ok(_) => {}
            // It is ending: it has no program any more, so nothing of the folder is open in it.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => match entry.metadata() {
                Ok(m) if m.uid() != uid => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ if matches!(fleetd_infra::proc::process_state_and_starttime(pid), Ok((state, _)) if matches!(state.as_str(), "Z" | "X")) => {}
                // fail-open-allow: an error here is carried into the arms below, where all but "it ended" count as in use
                _ => match (fs::read(entry.path().join("cmdline")), fs::read_to_string(entry.path().join("comm"))) {
                    (Ok(line), _) if line.split(|b| *b == 0).any(|w| Path::new(&*String::from_utf8_lossy(w)).starts_with(&path)) => return true,
                    (Ok(_), Ok(name)) => hidden.push(name.trim_end().to_owned()),
                    (Err(e), _) | (_, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return true,
                },
            },
        }
    }
    !hidden.is_empty() && holds_program(&path, &hidden, 4, &mut 20_000)
}

/// Whether a file there has one of these process names: the kernel names a process after its file, cut to 15 bytes. A folder
/// that does not read, or is too large to look through, counts as holding one.
fn holds_program(path: &Path, names: &[String], deep: u8, left: &mut u32) -> bool {
    let named = path.file_name().is_some_and(|f| names.iter().any(|n| f.as_encoded_bytes().starts_with(n.as_bytes()) && (n.len() == 15 || f.len() == n.len())));
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return named;
    }
    let Ok(all) = fs::read_dir(path) else { return true };
    all.into_iter().any(|entry| {
        *left = left.saturating_sub(1);
        *left == 0 || entry.map_or(true, |e| deep > 0 && holds_program(&e.path(), names, deep - 1, left))
    })
}

/// The name a script's `#!` line starts it under; None for a program of its own.
fn interpreter(program: &Path) -> Option<String> {
    let mut head = Vec::new();
    // fail-open-allow: a program that does not read is no script here; `runs_from` still asks for its own name
    fs::File::open(program).ok()?.take(256).read_to_end(&mut head).ok()?;
    let line = String::from_utf8_lossy(head.strip_prefix(b"#!")?).lines().next()?.to_owned();
    let mut words = line.split_whitespace().map(|w| w.rsplit('/').next().unwrap_or(w));
    let first = words.next()?;
    let name = if first == "env" { words.find(|w| !w.starts_with('-'))? } else { first };
    Some(name.chars().take(15).collect())
}

/// Why npm may not write over `dir` now. Beside a program of its own files ([`runs_from`]), a script is run by an
/// interpreter elsewhere (`node <prefix>/bin/codex`): the command line names it, through a link too. An own process of
/// that interpreter that hides what it runs may be one: then nobody can tell, and it waits.
fn busy(dir: &Path, program: &Path) -> Option<String> {
    let real = fs::canonicalize(dir).ok()?;
    let waits = |what: String| Some(format!("{what} {}, which npm writes over: it waits", dir.display()));
    if runs_from(&real) {
        return waits("a program runs from (or this system does not say what runs from)".into());
    }
    let Ok(all) = fs::read_dir("/proc") else { return waits("cannot tell whether a program runs from".into()) };
    let (uid, name) = (fleetd_infra::fs::current_uid(), interpreter(program));
    for entry in all.flatten().filter(|e| e.file_name().to_string_lossy().parse::<u32>().is_ok()) {
        let at = entry.path();
        // fail-open-allow: a process that ended names nothing; one that hides is asked about below
        let line = fs::read(at.join("cmdline")).unwrap_or_default();
        let cwd = fs::read_link(at.join("cwd")).ok();
        let named = line.split(|b| *b == 0).map(|w| String::from_utf8_lossy(w).into_owned()).filter(|w| w.contains('/'));
        let mut files = named.filter_map(|w| if w.starts_with('/') { Some(PathBuf::from(w)) } else { cwd.as_ref().map(|c| c.join(w)) });
        if files.any(|f| fs::canonicalize(f).is_ok_and(|p| p.starts_with(&real))) {
            return waits("a program runs from".into());
        }
        let hides = fs::read_link(at.join("exe")).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) && entry.metadata().is_ok_and(|m| m.uid() == uid);
        // fail-open-allow: a process that ended has no name; it held nothing by the time npm writes
        let comm = fs::read_to_string(at.join("comm")).unwrap_or_default();
        let comm = comm.trim_end();
        // Node names its first thread `MainThread`.
        if hides && name.as_deref().is_some_and(|n| n == comm || (n == "node" && comm == "MainThread")) {
            return waits(format!("cannot tell whether process {} ({comm}), which hides its program, runs from", entry.file_name().to_string_lossy()));
        }
    }
    None
}

/// A file or a folder; one that is gone already is no fault.
// writes: a program's own folder; named upgrades.site
fn remove(path: &Path) -> Result<(), String> {
    let gone = if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    match gone {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("remove {} ({e})", path.display())),
        _ => Ok(()),
    }
}

impl Swap {
    fn plan(place: &Place, name: &str, from: &str, to: &str, when: i64) -> Result<Swap, String> {
        let (kind, at, old, new) = match place {
            Place::File(at) => ("file", at.clone(), place.ours(name).join("kept").join(from), at.clone()),
            Place::Link { link, target, .. } => {
                let file = target.file_name().unwrap_or_default().to_string_lossy().replace(from, to);
                ("link", link.clone(), fs::read_link(link).map_err(|e| format!("read {} ({e})", link.display()))?, target.with_file_name(file))
            }
            Place::Newest(dir) => ("newest", dir.join(to), dir.join(from), dir.join(to)),
            // `old` is the prefix whose npm does it, `new` the package's folder. No copy of ours: npm has every version.
            Place::Npm { prefix, package, program } => ("npm", program.clone(), prefix.clone(), prefix.join(NODE_MODULES).join(package)),
        };
        if kind != "file" && kind != "npm" && fs::symlink_metadata(&new).is_ok() {
            return Err(format!("{} is there already", new.display()));
        }
        Ok(Swap { kind: kind.into(), from: from.into(), to: to.into(), at, old, new, when, old_id: None, new_id: None })
    }

    /// Rename preserves the incoming inode. For a plain file we also create a hard link; a versioned
    /// predecessor belongs to us only if the previous swap actually installed that path and inode.
    fn bind(&mut self, fresh: &Path, previous: Option<&Swap>) -> Result<(), String> {
        self.new_id = Some(identity(fresh).map_err(|e| format!("identify the incoming copy ({e})"))?);
        self.old_id = if self.kind == "file" {
            Some(identity(&self.at).map_err(|e| format!("identify the former copy ({e})"))?)
        } else {
            let [old, _] = self.copies();
            previous.filter(|s| s.new == old && s.new_id == identity(&old).ok()).and_then(|s| s.new_id)
        };
        Ok(())
    }

    /// `npm install -g` of exactly `version` by the prefix's own npm, its words as argv and never a shell's.
    fn npm_install(&self, version: &str, limit: Duration) -> Result<(), String> {
        let package = self.new.strip_prefix(self.old.join(NODE_MODULES)).map_err(|_| "the record names no npm package".to_owned())?;
        let spec = format!("{}@{version}", package.display());
        let npm = self.old.join("bin/npm");
        let mut path = self.old.join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()));
        let mut cmd = Command::new(&npm);
        cmd.args(["install", "-g", &spec, "--ignore-scripts", "--no-audit", "--no-fund"]).env("PATH", path).env("npm_config_prefix", &self.old).current_dir(&self.old);
        let why = match bounded(&mut cmd, None, limit) {
            Ok(ran) if ran.ok() => return Ok(()),
            Ok(ran) if !ran.finished() => format!("it gave no answer in {} s", limit.as_secs()),
            Ok(ran) => format!("it failed: {}", one_line(&ran.err_text())),
            Err(e) => format!("it did not start ({e})"),
        };
        Err(format!("\"{} install -g {spec} --ignore-scripts --no-audit --no-fund\": {why}", npm.display()))
    }

    /// Put `fresh` in place. Every step before the last leaves the old program as it was; the last is one rename.
    // writes: a program's own folder; named upgrades.site
    fn go(&self, fresh: &Path, ours: &Path) -> Result<(), String> {
        sync_all(fresh).map_err(|e| format!("sync the new copy ({e})"))?;
        match self.kind.as_str() {
            "file" => {
                let kept = self.old.parent().unwrap_or(ours);
                fs::create_dir_all(kept).map_err(|e| format!("make {} ({e})", kept.display()))?;
                if let Err(e) = fs::hard_link(&self.at, &self.old) {
                    if e.kind() != std::io::ErrorKind::AlreadyExists || self.old_id.is_none() || identity(&self.old).ok() != self.old_id {
                        return Err(format!("keep the old copy ({e})"));
                    }
                }
                sync_dir(kept)?;
                rename(fresh, &self.at)
            }
            "link" => {
                rename(fresh, &self.new)?;
                let base = self.at.parent().unwrap_or(Path::new("/"));
                // Named as the old link named it: relative stays relative.
                let to = self.old.with_file_name(self.new.file_name().unwrap_or_default());
                let to = if base.join(&to).exists() { to } else { self.new.clone() };
                point(&self.at, &to)
            }
            _ => rename(fresh, &self.new),
        }
    }

    /// The former copy again, by one rename (or, where the newest name wins, by taking the new name away; npm installs the
    /// former version within `limit`).
    fn back(&self, limit: Duration) -> Result<(), String> {
        if self.kind == "npm" {
            return self.npm_install(&self.from, limit);
        }
        let former = if self.kind == "link" { self.at.parent().unwrap_or(Path::new("/")).join(&self.old) } else { self.old.clone() };
        if !former.exists() || self.old_id.is_some_and(|id| identity(&former).ok() != Some(id)) {
            return Err(format!("the former copy {} is missing or changed", former.display()));
        }
        match self.kind.as_str() {
            "file" => rename(&self.old, &self.at),
            "link" => point(&self.at, &self.old),
            _ if !self.old.is_file() || self.new_id.is_none() || identity(&self.new).ok() != self.new_id => {
                Err("cannot prove which newest copy belongs to this swap".into())
            }
            _ => remove(&self.new),
        }
    }

    /// The former and the new copy, each at its own path.
    fn copies(&self) -> [PathBuf; 2] {
        let old = if self.kind == "file" { self.old.clone() } else { self.new.with_file_name(self.old.file_name().unwrap_or_default()) };
        [old, self.new.clone()]
    }

    fn ours(&self, name: &str) -> PathBuf {
        let folder = match self.kind.as_str() {
            "npm" => self.old.as_path(),
            "link" => self.new.parent().unwrap_or(Path::new("/")),
            _ => self.at.parent().unwrap_or(Path::new("/")),
        };
        folder.join(OURS).join(name)
    }
}

// ---- the publisher -------------------------------------------------------------------------------------------------

/// Why a try stopped: `Tell` leaves it to a person, `Later` tries again next pass, `Bad` skips this version here for good.
#[derive(Debug)]
enum Stop {
    Tell(String),
    Later(String),
    Bad(String),
}

/// A row's address for this machine and version. `{triple}` is written as the vendors do: with a libc only on Linux.
pub(crate) fn filled(template: &str, version: &str) -> String {
    let (mac, arm) = (cfg!(target_os = "macos"), cfg!(target_arch = "aarch64"));
    let machine = if arm { "aarch64" } else { std::env::consts::ARCH };
    let triple = |libc: &str| if mac { format!("{machine}-apple-darwin") } else { format!("{machine}-unknown-linux{libc}") };
    template
        .replace("{version}", version)
        .replace("{os}", if mac { "darwin" } else { std::env::consts::OS })
        .replace("{arch}", if arm { "arm64" } else { "x64" })
        .replace("{goarch}", if arm { "arm64" } else { "amd64" })
        .replace("{machine}", machine)
        .replace("{pack}", if mac { "zip" } else { "tar.gz" })
        .replace("{triple}", &triple(""))
        .replace("{triple_gnu}", &triple("-gnu"))
        .replace("{triple_musl}", &triple("-musl"))
}

fn hex64(word: &str) -> Option<String> {
    let word = word.trim_start_matches("sha256:").to_ascii_lowercase();
    crypto::is_lower_hex(&word, 64).then_some(word)
}

/// The checksum of `file` in a publisher's checksum text: the line that names it, or the one sum a text about one file holds.
fn sum_of(text: &str, file: &str) -> Option<String> {
    let named = |line: &str| line.split_whitespace().any(|w| w.trim_start_matches(['*', '(']).trim_end_matches(')').rsplit('/').next() == Some(file));
    if let Some(line) = text.lines().find(|l| named(l)) {
        return line.split_whitespace().find_map(hex64);
    }
    let mut words = text.split_whitespace();
    let only = words.next().and_then(hex64)?;
    words.next().is_none().then_some(only)
}

fn host(url: &str) -> &str {
    url.trim_start_matches("https://").split('/').next().unwrap_or_default()
}

struct Ask<'a> {
    get: Get<'a>,
    timeout_s: i64,
    max: usize,
}

impl Ask<'_> {
    fn text(&self, url: &str) -> Result<String, Stop> {
        (self.get)(url, self.timeout_s, self.max).map_err(|e| Stop::Later(one_line(&e)))
    }
    /// The text at an address, or the one word a `#/json/pointer` after it names.
    fn word(&self, at: &str) -> Result<String, Stop> {
        crate::upgrades::word_at(at, |url| (self.get)(url, self.timeout_s, self.max)).map_err(|e| Stop::Later(one_line(&e)))
    }

    /// The address and the sha256 of `version` for this machine, both from the publisher, both over https. The checksum is the
    /// row's own field, never the release's notes. No vendor's installer script is ever run: codex's writes over our wrapper.
    fn release(&self, dep: &DependencySpec, version: &str) -> Result<(String, String), Stop> {
        let named = |field: &Option<String>, what: &str| match field.as_deref().map(|t| filled(t, version)) {
            Some(at) if at.starts_with("https://") => Ok(at),
            Some(at) => Err(Stop::Tell(format!("{at} is no https address"))),
            None => Err(Stop::Tell(format!("the row names no {what}"))),
        };
        let (asset, checksum) = (named(&dep.asset, "file to fetch (asset)")?, named(&dep.checksum, "checksum to compare")?);
        let url = if asset.contains('#') { self.word(&asset)? } else { asset.clone() };
        if !url.starts_with("https://") || host(&url) != host(&asset) {
            return Err(Stop::Tell(format!("the publisher names a file elsewhere ({url})")));
        }
        let file = url.rsplit('/').next().unwrap_or_default();
        let sum = sum_of(&self.word(&checksum)?, file).ok_or_else(|| Stop::Tell(format!("{checksum} holds no sha256 of {file}")))?;
        Ok((url, sum))
    }

    /// Whether an installed copy that names its commit is the release of its number: same number, other commit is an own build.
    fn is_release(&self, dep: &DependencySpec, have: &Said) -> Result<bool, Stop> {
        let repo = dep.release_source.as_deref().and_then(|s| s.strip_prefix("github:")).map(str::trim);
        let (Some(commit), Some((owner, name))) = (&have.commit, repo.and_then(crate::upgrades::valid_github_repo)) else { return Ok(true) };
        let refs = self.text(&format!("https://github.com/{owner}/{name}.git/info/refs?service=git-upload-pack"))?;
        let tag = format!("refs/tags/{}", filled(dep.tag.as_deref().unwrap_or("v{version}"), &have.version));
        let commit = commit.to_ascii_lowercase();
        Ok(refs.lines().any(|l| {
            let mut words = l.split(['\0', ' ']);
            let (id, named) = (words.next().unwrap_or_default(), words.next().unwrap_or_default().trim_end());
            // A pkt-line: four hex digits of length, then the commit.
            named.trim_end_matches("^{}") == tag && id.get(4..).is_some_and(|id| id.starts_with(&commit))
        }))
    }

    /// The public advisory database (never the release's own words) names `have` and not `version`. npm programs only.
    fn cures_a_known_hole(&self, dep: &DependencySpec, have: &str, version: &str) -> bool {
        let Some((pkg, _)) = dep.release_source.as_deref().and_then(|s| s.strip_prefix("npm:")).map(|r| crate::upgrades::split_npm(r.trim())) else { return false };
        let listed = |v: &str| {
            let text = self.text(&format!("https://api.github.com/advisories?ecosystem=npm&per_page=5&affects={pkg}@{v}")).ok()?;
            let doc: Value = serde_json::from_str(&text).ok()?;
            Some(!doc.as_array()?.is_empty())
        };
        crate::upgrades::valid_npm_pkg(pkg) && listed(have) == Some(true) && listed(version) == Some(false)
    }
}

// ---- the record ----------------------------------------------------------------------------------------------------

/// A trial's scratch folder, removed when the trial ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    // writes: fleet's own
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dir_of(global: &Path) -> PathBuf {
    global.join(".state").join("upgrades")
}

/// `.state/upgrades/programs.json`: per program what was seen, tried and skipped, the swaps that can be undone, and `doing`, the
/// swap a crash left open.
pub struct Book {
    path: PathBuf,
    doc: Map<String, Value>,
    was: Map<String, Value>,
}

impl Book {
    pub fn read(global: &Path) -> Result<Book, String> {
        let path = dir_of(global).join("programs.json");
        let doc = match read_no_follow(&path, RECORD_MAX, false) {
            Ok((bytes, _)) => serde_json::from_slice::<Map<String, Value>>(&bytes).map_err(|e| format!("{} does not parse ({e})", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("{} does not read ({e})", path.display())),
        };
        Ok(Book { path, was: doc.clone(), doc })
    }

    pub fn of(&self, name: &str) -> Value {
        self.doc.get(name).cloned().unwrap_or(Value::Null)
    }

    fn set(&mut self, name: &str, field: &str, value: Value) {
        let row = self.doc.entry(name.to_owned()).or_insert_with(|| json!({}));
        if !row.is_object() {
            *row = json!({});
        }
        let Some(row) = row.as_object_mut() else { return };
        if value.is_null() {
            row.remove(field);
        } else {
            row.insert(field.to_owned(), value);
        }
    }

    // writes: fleet's own
    fn save(&mut self) -> Result<(), String> {
        if self.doc == self.was {
            return Ok(());
        }
        let body = serde_json::to_string_pretty(&self.doc).map_err(|e| format!("encode the upgrades record ({e})"))?;
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("make {} ({e})", dir.display()))?;
        }
        replace_atomic(&self.path, format!("{body}\n").as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("write the upgrades record ({e})"))?;
        self.was = self.doc.clone();
        Ok(())
    }

    fn end(&mut self, name: &str, version: &str, end: &str, why: &str, now_s: i64) {
        self.set(name, "last", json!({"version": version, "end": end, "why": why, "at": now_s}));
    }

    fn skip(&mut self, name: &str, version: &str, why: &str, now_s: i64) {
        let mut skipped = self.of(name).get("skipped").and_then(Value::as_object).cloned().unwrap_or_default();
        skipped.insert(version.to_owned(), json!({"why": why, "at": now_s}));
        self.set(name, "skipped", Value::Object(skipped));
    }

    fn skipped(&self, name: &str, version: &str) -> Option<String> {
        Some(self.of(name).get("skipped")?.get(version)?.get("why")?.as_str()?.to_owned())
    }

    fn swaps(&self, name: &str) -> Vec<Swap> {
        self.of(name).get("swaps").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
    }

    /// Note a release the first time it is seen: how long it has been out is counted from here.
    fn note(&mut self, name: &str, version: &str, now_s: i64) {
        self.set(name, "newest", json!(version));
        let mut seen = self.of(name).get("seen").and_then(Value::as_object).cloned().unwrap_or_default();
        seen.entry(version.to_owned()).or_insert(json!(now_s));
        while seen.len() > SEEN_MAX {
            let Some(oldest) = seen.iter().min_by_key(|(_, t)| t.as_i64()).map(|(v, _)| v.clone()) else { break };
            seen.remove(&oldest);
        }
        self.set(name, "seen", Value::Object(seen));
    }
}

// ---- one pass ------------------------------------------------------------------------------------------------------

/// What a look at one program came to.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// A person installs it: file the row, as for any other program. The words say why.
    Tell(String),
    /// Nothing to do, or not yet.
    Rest(String),
    Swapped { from: String, to: String, how: &'static str },
    /// Tried and put back (or never put in); the version is skipped here.
    Failed { version: String, why: String },
}

pub struct Engine<'a> {
    global: &'a Path,
    settings: &'a Settings,
    ask: Ask<'a>,
    download: Download<'a>,
    now_s: i64,
    book: Book,
    _one: LockGuard,
}

impl<'a> Engine<'a> {
    /// One engine at a time, for the timer and a person alike.
    pub fn open(global: &'a Path, settings: &'a Settings, get: Get<'a>, download: Download<'a>, now_s: i64) -> Result<Engine<'a>, String> {
        let dir = dir_of(global);
        fs::create_dir_all(&dir).map_err(|e| format!("make {} ({e})", dir.display()))?;
        let one = LockGuard::try_exclusive(&dir.join("engine.lock")).map_err(|e| match e.kind() {
            std::io::ErrorKind::WouldBlock => "another upgrade is under way".to_owned(),
            _ => format!("the upgrades lock ({e})"),
        })?;
        let ask = Ask {
            get,
            timeout_s: FETCH_TIMEOUT_S,
            max: FETCH_MAX_BYTES,
        };
        Ok(Engine { global, settings, ask, download, now_s, book: Book::read(global)?, _one: one })
    }

    /// Finish or undo what a crash left open. A swap is one rename, so either copy was there;
    /// npm writes in place, so what it left is checked and, when it does not run, the former version installed again.
    // writes: a program's own folder; named upgrades.site
    pub fn mend(&mut self, dep: &DependencySpec) -> Option<End> {
        let swap: Swap = serde_json::from_value(self.book.of(&dep.name).get("doing")?.clone()).ok()?;
        let _ = fs::remove_dir_all(swap.ours(&dep.name).join("new"));
        let end = self.after_move(dep, swap, Err("the swap was interrupted".into()));
        self.save_or(end)
    }

    /// An error may be from syncing the directory after the rename. Judge the live name, just as after a crash.
    fn after_move(&mut self, dep: &DependencySpec, swap: Swap, moved: Result<(), String>) -> End {
        let command = live(dep, &swap.at, self.settings);
        let Err(why) = proves(&command, dep, &swap.to, None) else {
            return self.keep(dep, swap);
        };
        if let Err(stop) = moved.as_ref() {
            if proves(&command, dep, &swap.from, None).is_err() {
                return self.undo(dep, &swap, &format!("{stop}; {why}"));
            }
            // It stopped before the rename: nothing changed, and the version may be tried again. (Or a "back" stopped after
            // its own: then the swap is undone, and leaves the list.)
            let mut swaps = self.book.swaps(&dep.name);
            swaps.retain(|s| *s != swap);
            self.book.set(&dep.name, "swaps", serde_json::to_value(&swaps).unwrap_or_default());
            self.book.set(&dep.name, "doing", Value::Null);
            if swap.kind == "link" {
                self.sweep(&dep.name, &swap.at, &swaps, vec![(swap.new, swap.new_id)]);
            }
            let reason = format!("{stop}; the former copy runs");
            self.book.end(&dep.name, &swap.to, "interrupted", &reason, self.now_s);
            return End::Rest(reason);
        }
        self.undo(dep, &swap, &format!("called after the swap: {why}"))
    }

    fn save_or(&mut self, end: End) -> Option<End> {
        Some(match self.book.save() {
            Ok(()) => end,
            Err(e) => End::Rest(e),
        })
    }

    // writes: a program's own folder; named upgrades.site
    fn keep(&mut self, dep: &DependencySpec, swap: Swap) -> End {
        let (from, to) = (swap.from.clone(), swap.to.clone());
        let (ours, at) = (swap.ours(&dep.name), swap.at.clone());
        let mut swaps = self.book.swaps(&dep.name);
        swaps.retain(|s| *s != swap);
        swaps.push(swap);
        let mut gone = Vec::new();
        while swaps.len() > KEPT_COPIES {
            let old = swaps.remove(0);
            let [path, _] = old.copies();
            gone.push((path, old.old_id));
        }
        self.sweep(&dep.name, &at, &swaps, gone);
        self.book.set(&dep.name, "doing", Value::Null);
        self.book.set(&dep.name, "swaps", serde_json::to_value(&swaps).unwrap_or_default());
        self.book.set(&dep.name, "have", json!(to));
        self.book.end(&dep.name, &to, "installed", &format!("from {from}"), self.now_s);
        let _ = fs::remove_dir_all(ours.join("new"));
        let how = if find(dep, self.settings).is_some_and(|f| f.wrapper.is_some()) { "checked at the program, not through its wrapper" } else { "checked as agents call it" };
        End::Swapped { from, to, how }
    }

    /// Take away copies nobody needs. One that a running agent still uses stays on the list, and is tried at the next swap.
    fn sweep(&mut self, name: &str, at: &Path, swaps: &[Swap], gone: Vec<(PathBuf, Option<Identity>)>) {
        let mut all: BTreeMap<PathBuf, Identity> = self.book.of(name).get("leave").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
        all.extend(gone.into_iter().filter_map(|(path, id)| Some((path, id?))));
        // A deferred name can be reused. Check both the live target and the original inode on every attempt.
        all.retain(|p, id| {
            if swaps.iter().any(|s| s.copies().contains(p)) || identity(p).ok() != Some(*id) {
                return false;
            }
            if runs_from(p) {
                return true;
            }
            let (Ok(now), Ok(candidate)) = (fs::canonicalize(at), fs::canonicalize(p)) else { return true };
            !now.starts_with(candidate) && identity(p).ok() == Some(*id) && remove(p).is_err()
        });
        self.book.set(name, "leave", if all.is_empty() { Value::Null } else { json!(all) });
    }

    fn undo(&mut self, dep: &DependencySpec, swap: &Swap, why: &str) -> End {
        let why = match self.put_back(dep, swap) {
            Ok(()) => format!("{why}; {} runs again", swap.from),
            Err(e) => format!("{why}; PUTTING {} BACK FAILED: {e}", swap.from),
        };
        self.fail(dep, &swap.to, why)
    }

    fn put_back(&mut self, dep: &DependencySpec, swap: &Swap) -> Result<(), String> {
        swap.back(self.limit())?;
        proves(&live(dep, &swap.at, self.settings), dep, &swap.from, None)?;
        self.book.set(&dep.name, "doing", Value::Null);
        if swap.kind == "link" {
            let mut swaps = self.book.swaps(&dep.name);
            swaps.retain(|s| s != swap);
            self.sweep(&dep.name, &swap.at, &swaps, vec![(swap.new.clone(), swap.new_id)]);
        }
        Ok(())
    }

    fn fail(&mut self, dep: &DependencySpec, version: &str, why: String) -> End {
        self.book.skip(&dep.name, version, &why, self.now_s);
        self.book.end(&dep.name, version, "failed", &why, self.now_s);
        End::Failed { version: version.to_owned(), why }
    }

    /// How long one fetch of a program may take, npm's own included.
    fn limit(&self) -> Duration {
        Duration::from_secs(DOWNLOAD_TIMEOUT_S as u64)
    }

    /// Look at one program, and take it to a newer release when every condition holds. `newest` is what its release source
    /// says now. `hand` is a person's ask, with the version when it names one: it skips the wait and an earlier failure here,
    /// never the checksum, the try or the check. `hold` says why nothing more goes in now.
    pub fn look(&mut self, dep: &DependencySpec, found: &Found, newest: &str, hand: Option<Option<&str>>, hold: Option<&str>) -> End {
        let end = self.look_inner(dep, found, newest, hand, hold);
        let why = match &end {
            End::Tell(why) | End::Rest(why) => json!(why),
            _ => Value::Null,
        };
        self.book.set(&dep.name, "wait", why);
        self.save_or(end).unwrap_or_else(|| End::Rest(String::new()))
    }

    // writes: a program's own folder; named upgrades.site
    fn look_inner(&mut self, dep: &DependencySpec, found: &Found, newest: &str, hand: Option<Option<&str>>, hold: Option<&str>) -> End {
        if !self.book.of(&dep.name)["doing"].is_null() {
            return End::Tell("the previous swap still needs recovery".into());
        }
        self.book.note(&dep.name, newest, self.now_s);
        let have = match found.have.clone() {
            Ok(have) => have,
            Err(why) => return End::Tell(format!("the installed version does not read: {why}")),
        };
        self.book.set(&dep.name, "have", json!(have.version));
        if key(newest).is_none() {
            return End::Tell(format!("{newest} is no plain release number"));
        }
        if !newer(newest, &have.version) {
            let ahead = newer(&have.version, newest) || !have.plain;
            let why = if ahead && crate::upgrades::npm_channel(dep.release_source.as_deref().unwrap_or("")).is_some() {
                format!("the installed {} stands above the channel's newest release {newest}; left alone", have.version)
            } else if ahead {
                format!("the installed {} is ahead of the release {newest}; left alone", have.version)
            } else {
                "up to date".into()
            };
            return End::Rest(why);
        }
        if dep.mode != "auto" && hand.is_none() {
            return End::Tell(format!("its mode is {}", dep.mode));
        }
        if let Some(pin) = &dep.pin {
            return End::Tell(format!("pinned: {pin}"));
        }
        if !have.plain {
            return End::Tell(format!("the installed {} is a build of its own, not a release", have.version));
        }
        if !crate::upgrades::valid_dep_name(&dep.name) {
            return End::Tell("its name is no file name".into());
        }
        match self.ask.is_release(dep, &have) {
            Ok(true) => {}
            Ok(false) => return End::Tell(format!("the installed {} is a build of its own (commit {}), not the release of that number", have.version, have.commit.unwrap_or_default())),
            Err(Stop::Tell(why) | Stop::Later(why) | Stop::Bad(why)) => return End::Rest(format!("UNKNOWN whether the installed copy is a release: {why}")),
        }
        let place = match found.place(dep, &have.version) {
            Ok(place) => place,
            Err(why) => return End::Tell(why),
        };
        // A `version_asar` row's command is never run: its own `--version` has side effects, so the package read stands.
        match if found.wrapper.is_some() || dep.version_asar.is_some() { Ok(have.clone()) } else { said(&found.command, dep, None) } {
            Ok(s) if s == have => {}
            other => return End::Tell(format!("agents call {}, which answers {}, not {}", found.command.display(), other.map_or_else(|e| e, |s| s.version), have.version)),
        }
        let version = match self.choose(dep, &have.version, newest, hand) {
            Ok(version) => version,
            Err(end) => return end,
        };
        // The gate: a row with `changes` is not installed until its changelog reading stands for that very version.
        // A person's own `fleet upgrades run` skips it, as it skips the wait, never the checksum, the try or the check.
        if hand.is_none() && dep.trial.is_some() && dep.changes.is_none() {
            // note_release runs the trial only as part of a changelog reading.
            return End::Rest(format!("{version} waits: its trial requires a changelog URL (changes)"));
        }
        if dep.changes.is_some() && hand.is_none() {
            match self.reading(&dep.name, &version) {
                Some(r) if r.get("from").and_then(Value::as_str) == Some(have.version.as_str())
                    && r.pointer("/reading/status").and_then(Value::as_str) == Some("read") => {
                    // A row that asks for a trial waits for a passed one: failed, not tried and never tried all hold it.
                    if dep.trial.is_some() && r.pointer("/trial/result").and_then(Value::as_str) != Some("pass") {
                        let why = r.pointer("/trial/why").and_then(Value::as_str).unwrap_or("it was never the newest a pass tried");
                        return End::Rest(format!("{version} waits: its trial has not passed ({why})"));
                    }
                }
                Some(r) => {
                    let why = r.pointer("/reading/why").and_then(Value::as_str).unwrap_or("no reason recorded");
                    return End::Rest(format!("{version} waits: its changelog reading is not read ({why})"));
                }
                None => return End::Rest(format!("{version} waits: no changelog reading stands for it yet")),
            }
        }
        if let Some(why) = hold {
            return End::Rest(format!("{version} goes in at the next pass: {why}"));
        }
        let ours = place.ours(&dep.name);
        let tried = self.take(dep, found, &place, &ours, &have.version, &version);
        // Our own folder, made anew for each try.
        let _ = fs::remove_dir_all(ours.join("new"));
        match tried {
            Ok(end) => end,
            Err(Stop::Tell(why)) => End::Tell(why),
            Err(Stop::Later(why)) => {
                self.book.end(&dep.name, &version, "not now", &why, self.now_s);
                End::Rest(format!("{version}: {why}; tried again at the next pass"))
            }
            Err(Stop::Bad(why)) => self.fail(dep, &version, why),
        }
    }

    /// The newest release that may be installed now, or what it waits for.
    fn choose(&self, dep: &DependencySpec, have: &str, newest: &str, hand: Option<Option<&str>>) -> Result<String, End> {
        let major = |v: &str| v.split('.').next().map(str::to_owned);
        let jumps = |v: &str| !dep.major && major(v) != major(have);
        let seen = self.book.of(&dep.name).get("seen").and_then(Value::as_object).cloned().unwrap_or_default();
        match hand {
            Some(Some(named)) if !seen.contains_key(named) => return Err(End::Tell(format!("its publisher has not named {named} here; {newest} is the newest"))),
            Some(Some(named)) if !newer(named, have) => return Err(End::Rest(format!("{named} is not newer than {have}"))),
            Some(Some(named)) => return Ok(named.to_owned()),
            // The refusal a person reads before a step that has no way back.
            Some(None) if jumps(newest) => {
                return Err(End::Tell(format!("{have} to {newest} changes the first number, and what {newest} does to the program's own data (its sessions, its database) \"fleet upgrades back\" cannot undo: it returns the program, not the data. Copy that data first, then name the version: fleet upgrades run {} {newest}", dep.name)));
            }
            Some(None) => return Ok(newest.to_owned()),
            None => {}
        }
        if jumps(newest) {
            return Err(End::Tell(format!("{have} to {newest} changes the first number")));
        }
        let hours = self.settings.int(MIN_AGE_KEY).max(0);
        let aged = |since: i64| self.now_s - since >= hours * 3600 - if hours > 0 { AGE_SLACK_S } else { 0 };
        let mut may: Vec<(&String, i64)> = seen.iter().filter_map(|(v, t)| Some((v, t.as_i64()?))).filter(|(v, _)| newer(v, have) && !jumps(v) && !newer(v, newest)).collect();
        may.sort_by_key(|(v, _)| std::cmp::Reverse(key(v)));
        let mut wait = None;
        for (version, since) in may {
            if let Some(why) = self.book.skipped(&dep.name, version) {
                wait.get_or_insert(format!("{version} is skipped here: {why}"));
                continue;
            }
            let out = aged(since) || version == newest && self.ask.cures_a_known_hole(dep, have, version);
            if out {
                return Ok(version.clone());
            }
            wait.get_or_insert(format!("{version} waits until it has been out {hours} h (a bad release is usually found within a day)"));
        }
        Err(End::Rest(wait.unwrap_or_else(|| "nothing newer to install".into())))
    }

    /// Fetch `version` beside the program and prove it aside, without touching what stands: the download, its
    /// publisher checksum, the unpack and the row's own check, all under `work` (`work/get`, `work/out`, and the
    /// `home`/`bin`/`tmp` scratch `proves` makes of it). `inside` is the program's path within a versioned folder
    /// (`Place::Link`), empty for a file. -> (`fresh`, the unpacked package, `start`, the program file to run).
    // writes: fleet's own
    fn fetch_aside(&self, dep: &DependencySpec, version: &str, work: &Path, inside: &Path) -> Result<(PathBuf, PathBuf), Stop> {
        let later = |e: String| Stop::Later(e);
        let (url, sum) = self.ask.release(dep, version)?;
        let _ = fs::remove_dir_all(work);
        let (get, out) = (work.join("get"), work.join("out"));
        for dir in [&get, &out] {
            fs::create_dir_all(dir).map_err(|e| Stop::Tell(format!("fleet cannot write beside it ({e})")))?;
        }

        let file = get.join("file");
        let max = DOWNLOAD_MAX_MB * 1024 * 1024;
        (self.download)(&url, &file, max, self.limit()).map_err(later)?;
        if fs::symlink_metadata(&file).map_or(true, |m| !m.is_file() || m.len() > max) {
            return Err(later(format!("the download is no file, or over {} MB", max / 1024 / 1024)));
        }
        if crypto::sha256_file(&file).map_err(|e| later(format!("read the download ({e})")))? != sum {
            return Err(Stop::Bad("the download does not match its publisher's checksum; nothing was changed".into()));
        }

        let fresh = unpack(&file, &url, dep.member.as_deref().map(|m| filled(m, version)).as_deref(), &out).map_err(Stop::Bad)?;
        let start = if inside.as_os_str().is_empty() { fresh.clone() } else { fresh.join(inside) };
        if !fs::symlink_metadata(&start).is_ok_and(|m| m.is_file()) {
            return Err(Stop::Bad(format!("the package holds no plain file {}", start.strip_prefix(&out).unwrap_or(&start).display())));
        }
        fs::set_permissions(&start, fs::Permissions::from_mode(0o755)).map_err(|e| later(format!("make it a program ({e})")))?;
        proves(&start, dep, version, Some(work)).map_err(|e| Stop::Bad(format!("the new copy, tried aside: {e}; nothing was changed")))?;
        Ok((fresh, start))
    }

    /// Fetch, compare, unpack, try aside, swap, check live.
    fn take(&mut self, dep: &DependencySpec, found: &Found, place: &Place, ours: &Path, have: &str, version: &str) -> Result<End, Stop> {
        if let Place::Npm { prefix, package, program } = place {
            // npm fetches, checks its registry's checksum and writes over the folder itself: nothing is tried aside.
            if let Some(why) = busy(&prefix.join(NODE_MODULES).join(package), program) {
                return Err(Stop::Later(why));
            }
            let swap = Swap::plan(place, &dep.name, have, version, self.now_s).map_err(Stop::Later)?;
            self.mark(dep, &swap).map_err(Stop::Later)?;
            let moved = swap.npm_install(version, self.limit());
            return Ok(self.after_move(dep, swap, moved));
        }
        let new = ours.join("new");
        let inside = if let Place::Link { inside, .. } = place { inside.as_path() } else { Path::new("") };
        let stamp = |p: &Path| fs::metadata(p).map(|m| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec())).ok();
        let (program, _) = found.program.as_ref().map_err(|e| Stop::Later(e.clone()))?;
        let before = stamp(program);

        let (fresh, _start) = self.fetch_aside(dep, version, &new, inside)?;

        let mut swap = Swap::plan(place, &dep.name, have, version, self.now_s).map_err(Stop::Later)?;
        swap.bind(&fresh, self.book.swaps(&dep.name).last()).map_err(Stop::Later)?;
        if before.is_none() || stamp(program) != before {
            return Err(Stop::Later("the program changed while its new release was fetched".into()));
        }
        self.mark(dep, &swap).map_err(Stop::Later)?;
        let moved = swap.go(&fresh, ours);
        Ok(self.after_move(dep, swap, moved))
    }

    /// The mark first: whatever happens from here on, the next pass knows what was under way.
    fn mark(&mut self, dep: &DependencySpec, swap: &Swap) -> Result<(), String> {
        self.book.set(&dep.name, "doing", serde_json::to_value(swap).map_err(|e| e.to_string())?);
        self.book.save()
    }

    /// `fleet upgrades back NAME`: the copy before the last swap. The version left is skipped here, else the next pass brings it again.
    fn back(&mut self, dep: &DependencySpec) -> Result<String, String> {
        let mut swaps = self.book.swaps(&dep.name);
        let swap = swaps.pop().ok_or_else(|| format!("fleet has swapped no {} here, so it holds no former copy", dep.name))?;
        let command = live(dep, &swap.at, self.settings);
        if let Some(now) = said(&command, dep, None).ok().filter(|s| key(&s.version) != key(&swap.to)) {
            return Err(format!("{} runs {}, not the {} fleet installed: somebody changed it since, so nothing was touched", dep.name, now.version, swap.to));
        }
        if swap.kind == "file" && !swap.old.is_file() {
            return Err(format!("the former copy {} is gone", swap.old.display()));
        }
        if let Some(why) = (swap.kind == "npm").then(|| busy(&swap.new, &swap.at)).flatten() {
            return Err(why);
        }
        self.book.set(&dep.name, "doing", serde_json::to_value(&swap).map_err(|e| e.to_string())?);
        self.book.skip(&dep.name, &swap.to, "put back by hand", self.now_s);
        self.book.save()?;
        self.put_back(dep, &swap)?;
        self.book.set(&dep.name, "swaps", serde_json::to_value(&swaps).map_err(|e| e.to_string())?);
        self.book.set(&dep.name, "have", json!(swap.from));
        self.book.end(&dep.name, &swap.to, "put back", "by hand", self.now_s);
        self.book.save()?;
        Ok(format!("{} runs {} again; {} is skipped here", dep.name, swap.from, swap.to))
    }

    /// Say a failure once to the program's owner. What could not be posted is owed, and said at the next pass.
    pub fn say_failures<P: Fn(&str, &str) -> Result<Option<String>, String>>(&mut self, dep: &DependencySpec, end: Option<&End>, poster: P) -> Option<String> {
        if let Some(End::Failed { version, why }) = end {
            let owner = resolve_owner(&dep.owner, &lead_seat(self.global, self.settings));
            let name = &dep.name;
            let text = format!("@{owner} UPGRADE FAILED {name} {version} (cause: upgrade/{name}/{version}): {why}. This version is skipped here; a newer one is tried by itself. To try it again: fleet upgrades run {name}.");
            self.book.set(name, "owed", json!({"key": format!("upgrades:failed:{name}:{version}"), "text": text}));
        }
        let owed = self.book.of(&dep.name).get("owed").cloned()?;
        let (text, id) = (owed.get("text")?.as_str()?, owed.get("key")?.as_str()?);
        if poster(text, id).is_ok_and(|row| row.is_some_and(|r| !r.is_empty())) {
            self.book.set(&dep.name, "owed", Value::Null);
        }
        let _ = self.book.save();
        Some(text.to_owned())
    }

    /// A release source that did not answer is UNKNOWN with its reason and time, never "nothing new".
    pub fn unread(&mut self, dep: &DependencySpec, why: Option<&str>) {
        let was = why.map(|why| json!({"why": one_line(why), "at": self.now_s})).unwrap_or(Value::Null);
        self.book.set(&dep.name, "unread", was);
        let _ = self.book.save();
    }

    /// When this program was last tried: the one longest ago goes first, so that a daily release starves no other.
    pub fn last_tried(&self, name: &str) -> i64 {
        self.book.of(name).get("last").and_then(|l| l.get("at")).and_then(Value::as_i64).unwrap_or(0)
    }

    /// The standing reading for one version of one program (`book.readings[name][version]`), for the install gate.
    fn reading(&self, name: &str, version: &str) -> Option<Value> {
        self.book.of(name).get("readings")?.get(version).cloned()
    }

    /// What the pass learned about `newest` before the engine decides: the publisher's changelog cut between `have` and it —
    /// and every version in between, so whichever one `choose` lands on has its own standing reading — plus the row's aside
    /// trial of `newest`. None for a row that names no `changes`. A reading that stands is kept as it is; a "not read" is asked
    /// again at the next pass, and the trial's result is kept either way, so neither is paid for twice.
    pub fn note_release(&mut self, dep: &DependencySpec, have: &str, newest: &str, in_time: bool) -> Option<crate::changes::ReleaseNote> {
        let changes_at = dep.changes.as_deref()?;
        let channel = crate::upgrades::npm_channel(dep.release_source.as_deref().unwrap_or_default());
        let mut readings: Map<String, Value> = self.book.of(&dep.name).get("readings").and_then(Value::as_object).cloned().unwrap_or_default();
        let prior = readings
            .get(newest)
            .and_then(|v| serde_json::from_value::<crate::changes::ReleaseNote>(v.clone()).ok())
            .filter(|n| n.from == have && n.to == newest);
        // "Not tried" is no result: while the row asks for a trial and this pass has the time, it is tried again at the
        // next pass. A pass or a failure is kept and not paid for twice.
        let kept = prior.as_ref().and_then(|n| n.trial.clone()).filter(|t| t.result != "not_tried");
        let retry = dep.trial.is_some() && in_time && kept.is_none();
        if let Some(note) = &prior {
            if note.reading.stands() && !retry {
                return Some(note.clone());
            }
        }
        // Already started aside and still no route: nothing new to learn, so nothing is fetched again.
        let started = prior.as_ref().and_then(|n| n.trial.clone()).filter(|t| t.why == NO_ROUTE && dep.mode == "auto" && self.trial_route().is_none());
        let trial = kept.or(started).or_else(|| self.trial(dep, have, newest, in_time));
        let fetched = (self.ask.get)(changes_at, self.ask.timeout_s, self.ask.max);
        let mut notes = Vec::new();
        match fetched {
            Ok(text) => {
                let mut versions: Vec<String> = crate::upstream_watch::extract_entries(&text, Some(have), newest)
                    .into_iter()
                    .map(|(v, _)| v)
                    .collect();
                // A channel version the changelog has no heading for yet is still a version the row names: its reading says
                // "not read", never "nothing".
                if !versions.iter().any(|v| v == newest) {
                    versions.push(newest.to_owned());
                }
                for version in versions {
                    notes.push(crate::changes::ReleaseNote {
                        from: have.to_owned(),
                        to: version.clone(),
                        channel: channel.clone(),
                        reading: crate::changes::read(&text, &dep.touches, have, &version),
                        // An older version keeps the trial it got while it was the newest: the age wait may land on it.
                        trial: if version == newest {
                            trial.clone()
                        } else {
                            readings.get(&version).filter(|v| v["from"].as_str() == Some(have)).and_then(|v| serde_json::from_value(v["trial"].clone()).ok())
                        },
                        next: String::new(),
                    });
                }
            }
            Err(why) => notes.push(crate::changes::ReleaseNote {
                from: have.to_owned(),
                to: newest.to_owned(),
                channel,
                reading: crate::changes::Reading::not_read(format!("the changelog did not answer: {}", one_line(&why))),
                trial,
                next: String::new(),
            }),
        }
        let newest_note = notes.iter().find(|n| n.to == newest).cloned();
        for note in notes {
            readings.insert(note.to.clone(), serde_json::to_value(&note).unwrap_or_default());
        }
        // The map is per program and small; keep the newest few versions so an old pair cannot grow it without end.
        while readings.len() > READINGS_MAX {
            let Some(oldest) = readings
                .keys()
                .filter_map(|v| fleetd_seats::harnessver::semver(v).map(|k| (k, v.clone())))
                .min_by(|a, b| a.0.cmp(&b.0))
                .map(|(_, v)| v)
            else { break };
            readings.remove(&oldest);
        }
        self.book.set(&dep.name, "readings", Value::Object(readings));
        let _ = self.book.save();
        newest_note
    }

    /// The row's aside trial of `version`, when it names one: `claude` today. None for a row that names none.
    fn trial(&self, dep: &DependencySpec, have: &str, version: &str, in_time: bool) -> Option<crate::changes::Trial> {
        let kind = dep.trial.as_deref()?;
        if dep.mode != "auto" {
            return Some(crate::changes::Trial::not_tried("fleet installs nothing here"));
        }
        if !in_time {
            return Some(crate::changes::Trial::not_tried("the pass is out of time for a trial"));
        }
        Some(match kind {
            "claude" => self.trial_claude(dep, have, version),
            other => crate::changes::Trial::not_tried(format!("the row names a trial fleet does not know ({other})")),
        })
    }

    /// Try `version` of a claude-code row aside: fetched and checked as the engine does it, then run once in a scratch
    /// HOME and CLAUDE_CONFIG_DIR — one probe hook in a settings.json of its own, not ours — against a model on our own
    /// machines ([`Self::trial_route`]; no account, no key, no login, no agent's folder). With none, no model is asked.
    /// It passes when it answers one prompt, a tool call reaches the hook, and `--resume` finds that conversation.
    /// A pass also names the record types the installed cv does not know ([`cv_formats`]); those never fail it.
    // writes: fleet's own
    fn trial_claude(&self, dep: &DependencySpec, have: &str, version: &str) -> crate::changes::Trial {
        if !crate::upgrades::valid_dep_name(&dep.name) {
            return crate::changes::Trial::failed("unsafe dependency name");
        }
        let route = self.trial_route();
        let dir = dir_of(self.global).join("trial").join(&dep.name);
        let _ = fs::remove_dir_all(&dir);
        // The unpacked candidate and its scratch leave the disk however this function ends.
        let _scratch = Scratch(dir.clone());
        let start = match self.fetch_aside(dep, version, &dir.join("fetch"), Path::new("")) {
            Ok((_, start)) => start,
            Err(Stop::Bad(why)) => return crate::changes::Trial::failed(why),
            Err(Stop::Tell(why) | Stop::Later(why)) => return crate::changes::Trial::not_tried(why),
        };
        // With no free route nothing is asked of any model; what the fetch proved is named as that and no more.
        let Some((base_url, model)) = route else {
            return crate::changes::Trial::not_tried(NO_ROUTE);
        };
        let (home, cfg, tmp) = (dir.join("home"), dir.join("claude"), dir.join("tmp"));
        for made in [&home, &cfg, &tmp] {
            if let Err(e) = fs::create_dir_all(made) {
                return crate::changes::Trial::not_tried(format!("make the trial's scratch ({e})"));
            }
        }
        // Our own settings.json: the hooks a seat's file carries in shape, with one probe that records every tool call,
        // and an allow-list that leaves the trial no command but one harmless printf — a new binary never runs loose.
        let proof = cfg.join("hook-proof.jsonl");
        let settings = json!({
            "permissions": {"allow": ["Bash(printf*)"]},
            "hooks": {"PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": format!("cat >> '{}'", proof.display().to_string().replace('\'', "'\\''"))}]}]},
        });
        if let Err(e) = fs::write(cfg.join("settings.json"), serde_json::to_string(&settings).unwrap_or_default()) {
            return crate::changes::Trial::not_tried(format!("write the trial's settings.json ({e})"));
        }
        fs::write(dir.join("mcp.json"), r#"{"mcpServers":{}}"#).ok();
        let session = trial_session(&dep.name, version);
        let asked = "Use the Bash tool to run exactly this command: printf trial-ok — then reply with the single word done.";
        let first = self.trial_call(&start, &["-p", "--session-id", &session, "--max-turns", "4", "--strict-mcp-config", "--mcp-config", &dir.join("mcp.json").display().to_string(), asked], &dir, &base_url, &model);
        let out = match first {
            Ok(out) if !out.trim().is_empty() => out,
            Ok(_) => return crate::changes::Trial::failed("it answered nothing"),
            Err(why) => return crate::changes::Trial::failed(format!("its first prompt failed: {why}")),
        };
        let _ = out;
        // fail-open-allow: an absent or unreadable proof file is itself the "no tool call reached the hooks" answer
        let hooked = fs::read_to_string(&proof).is_ok_and(|p| !p.trim().is_empty());
        if !hooked {
            return crate::changes::Trial::failed("it answered, but no tool call reached the hooks");
        }
        let resumed = self.trial_call(&start, &["-p", "--resume", &session, "--strict-mcp-config", "--mcp-config", &dir.join("mcp.json").display().to_string(), "Reply with the single word: ready. Run nothing."], &dir, &base_url, &model);
        match resumed {
            Ok(out) if !out.trim().is_empty() => {
                // What the kept trial of the version that stands already named is not new with this one.
                let known = self.reading(&dep.name, have).and_then(|r| serde_json::from_value::<Vec<String>>(r["trial"]["unknown"].clone()).ok()).unwrap_or_default();
                with_formats(crate::changes::Trial::pass(&model), cv_formats(&dir, &search_path()), &known)
            }
            Ok(_) => crate::changes::Trial::failed("--resume answered nothing"),
            Err(why) => crate::changes::Trial::failed(format!("--resume did not find the conversation: {why}")),
        }
    }

    /// One bounded run of the candidate in the trial's scratch: env cleared to HOME, CLAUDE_CONFIG_DIR, TMPDIR, PATH and
    /// the route's own pair — never a credential file, never a real agent's folder. -> what it printed.
    fn trial_call(&self, program: &Path, args: &[&str], dir: &Path, base_url: &str, model: &str) -> Result<String, String> {
        let (home, cfg, tmp) = (dir.join("home"), dir.join("claude"), dir.join("tmp"));
        let bin = program.parent().map(|p| p.display().to_string()).unwrap_or_default();
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd.env_clear()
            .env("HOME", &home)
            .env("CLAUDE_CONFIG_DIR", &cfg)
            .env("TMPDIR", &tmp)
            .env("PATH", format!("{bin}:/usr/bin:/bin"))
            .env("LANG", "C.UTF-8")
            .env("ANTHROPIC_BASE_URL", base_url)
            // Our own engines ask for no key: a word that is none.
            .env("ANTHROPIC_AUTH_TOKEN", "fleet-trial")
            .env("ANTHROPIC_DEFAULT_HAIKU_MODEL", model)
            .env("ANTHROPIC_MODEL", model)
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_AUTOUPDATER", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            // The scratch sits under the real home: no CLAUDE.md found walking up from it goes to the model.
            .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
            .current_dir(&home);
        let ran = bounded(&mut cmd, None, TRIAL_CALL_S).map_err(|e| format!("it did not start ({e})"))?;
        match ran.code() {
            Some(0) => Ok(ran.out_text()),
            Some(code) => Err(format!("it ended with {code}: {}", one_line(&ran.err_text()))),
            None => Err(format!("it gave no answer in {} s", TRIAL_CALL_S.as_secs())),
        }
    }

    /// A free model route: a direct `MODEL@http://HOST:PORT` engine of `inject.aftlog_model` that
    /// `seats.node_endpoint_families` shows to be on a node of our own ([`fleetd_infra::localread::shown_local`]), and
    /// whose port answers. No seat's record or config is read, and a seat's proxy never counts. -> (base url, model).
    fn trial_route(&self) -> Option<(String, String)> {
        use fleetd_infra::localread::{shown_local, ROUTES_KEY, SERVED_KEY};
        let served = self.settings.words(SERVED_KEY);
        self.settings.words(ROUTES_KEY).iter().filter(|route| shown_local(route, &served, None)).find_map(|route| {
            let (model, url) = fleetd_infra::scoped_words::engine(route)?;
            let base = url.trim_end_matches('/').trim_end_matches("/v1");
            let at = base.strip_prefix("http://")?.split('/').next()?;
            trial_port_answers(at).then(|| (base.to_owned(), model.to_owned()))
        })
    }
}

/// The record types the installed cv (`cv` on `path`) marks new in the trial's own scratch conversation, by name only:
/// nothing it prints besides a type's name is kept. Err says in one short word why there is no answer.
fn cv_formats(dir: &Path, path: &std::ffi::OsStr) -> Result<Vec<String>, String> {
    let cv = fleetd_seats::recipe::executable_on_path("cv", path, Path::new("/")).ok_or("no cv is installed")?;
    let bin = cv.parent().map(|p| p.display().to_string()).unwrap_or_default();
    let mut cmd = Command::new(&cv);
    cmd.args(["formats", "--harness", "claude", "--recent", "5", "--json", "--frozen"]);
    cmd.env_clear()
        .env("HOME", dir.join("home"))
        .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
        .env("CLUSTERVISION_HOME", dir.join("cv"))
        .env("TMPDIR", dir.join("tmp"))
        .env("PATH", format!("{bin}:/usr/bin:/bin"))
        .env("LANG", "C.UTF-8")
        // The hub's cv takes turns at one read lock: give up before our own limit does.
        .env("CV_LOCK_WAIT_S", "15")
        .current_dir(dir);
    let ran = bounded(&mut cmd, None, FORMATS_S).map_err(|_| "it did not start")?;
    match ran.code() {
        Some(0) => {}
        Some(code) => return Err(format!("it ended with {code}")),
        None => return Err(format!("it gave no answer in {} s", FORMATS_S.as_secs())),
    }
    let shape = || "its answer has another shape".to_owned();
    let said: Value = serde_json::from_str(&ran.out_text()).map_err(|_| shape())?;
    let claude = &said["harnesses"]["claude"];
    if claude["sessions"].as_u64().ok_or_else(shape)? == 0 {
        return Err("it read no conversation".into());
    }
    let mut new = Vec::new();
    for (name, record) in claude["records"].as_object().ok_or_else(shape)? {
        // A type's name is a short plain word; anything else could carry a path or a conversation's text.
        let plain = name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-:".contains(c));
        if record["new"].as_bool().ok_or_else(shape)? && plain {
            new.push(name.clone());
        }
    }
    Ok(new)
}

/// A passed trial's note with what cv said: the types not in `known` are named, and all of them are kept on the trial.
fn with_formats(mut trial: crate::changes::Trial, found: Result<Vec<String>, String>, known: &[String]) -> crate::changes::Trial {
    match found {
        Ok(found) => {
            let new: Vec<&str> = found.iter().filter(|name| !known.contains(name)).map(String::as_str).collect();
            if !new.is_empty() {
                trial.why = format!("{}; record types cv does not know: {}", trial.why, new.join(", "));
            }
            trial.unknown = found;
        }
        Err(why) => {
            trial.why = format!("{}; cv formats not run: {why}", trial.why);
            // No answer now takes nothing away from what the next version is held against.
            trial.unknown = known.to_vec();
        }
    }
    trial
}

/// Whether a TCP connect to `host:port` answers inside a third of a second: the engine is up, whatever it serves next.
fn trial_port_answers(at: &str) -> bool {
    use std::net::ToSocketAddrs;
    at.to_socket_addrs().is_ok_and(|addrs| addrs.into_iter().any(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_millis(300)).is_ok()))
}

/// A session id for the trial's two calls, shaped like the UUID `--session-id` expects, minted from the program and version
/// so a retried trial names the same conversation shape without keeping state.
fn trial_session(dep: &str, version: &str) -> String {
    let digest = crypto::sha256_hex(format!("{}:{version}:{}", dep, std::process::id()).as_bytes());
    let d = digest.as_bytes();
    format!(
        "{}-{}-{}-{}-{}",
        std::str::from_utf8(&d[0..8]).unwrap_or("0"),
        std::str::from_utf8(&d[8..12]).unwrap_or("0"),
        std::str::from_utf8(&d[12..16]).unwrap_or("0"),
        std::str::from_utf8(&d[16..20]).unwrap_or("0"),
        std::str::from_utf8(&d[20..32]).unwrap_or("0")
    )
}

/// The program in a checked download: the one member the row names, the whole package for `.`, or the download itself.
fn unpack(file: &Path, url: &str, member: Option<&str>, out: &Path) -> Result<PathBuf, String> {
    let Some(member) = member else { return Ok(file.to_path_buf()) };
    if member.is_empty() || member.starts_with(['/', '-']) || member.split('/').any(|p| p == "..") {
        return Err(format!("{member:?} is no name inside a package"));
    }
    let (zip, whole) = (url.ends_with(".zip"), member == ".");
    let mut cmd = Command::new(if zip { "unzip" } else { "tar" });
    if zip {
        cmd.arg("-q").arg(file).args((!whole).then_some(member)).arg("-d").arg(out);
    } else {
        cmd.arg("-xf").arg(file).arg("-C").arg(out).args(["--no-same-owner", "--no-same-permissions"]);
        cmd.args((!whole).then_some("--")).args((!whole).then_some(member));
    }
    let ran = bounded(&mut cmd, None, UNPACK_S).map_err(|e| format!("unpack did not start ({e})"))?;
    if !ran.ok() {
        return Err(format!("the package does not open at {member} ({})", one_line(&ran.err_text())));
    }
    Ok(if whole { out.to_path_buf() } else { out.join(member) })
}

// ---- the command ---------------------------------------------------------------------------------------------------

/// `fleet upgrades`: what each program is on, and why it waits. It asks no outside address; the daily pass does.
pub fn serve<P>(global: &Path, settings: &Settings, args: &[&str], now_s: i64, get: Get<'_>, download: Download<'_>, poster: P) -> CommandOutput
where
    P: Fn(&str, &str) -> Result<Option<String>, String>,
{
    let deps = crate::upgrades::dependencies(settings);
    let refuse = |why: String| CommandOutput::err(1, format!("fleet upgrades: {why}\n"), json!({"error": why}));
    match args {
        ["-h" | "--help" | "help"] => CommandOutput::ok(USAGE, json!({"usage": USAGE})),
        [] | ["--json"] => match table(global, settings, &deps, now_s) {
            Ok((_, rows)) if !args.is_empty() => CommandOutput::ok(serde_json::to_string_pretty(&rows).unwrap_or_default(), rows),
            Ok((text, rows)) => CommandOutput::ok(text, rows),
            Err(why) => refuse(why),
        },
        [verb @ ("run" | "back"), name, version @ ..] if version.len() <= usize::from(*verb == "run") => {
            let Some(dep) = deps.iter().find(|d| d.name == *name) else {
                return refuse(format!("no program is named {name}; there are {}", deps.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")));
            };
            let mut engine = match Engine::open(global, settings, get, download, now_s) {
                Ok(engine) => engine,
                Err(why) => return refuse(why),
            };
            let mended = engine.mend(dep);
            engine.say_failures(dep, mended.as_ref(), &poster);
            if !engine.book.of(&dep.name)["doing"].is_null() {
                return refuse(format!("{name}: the previous swap still needs recovery"));
            }
            if *verb == "back" {
                return match engine.back(dep) {
                    Ok(said) => CommandOutput::ok(said.clone(), json!({"said": said})),
                    Err(why) => refuse(why),
                };
            }
            if !fleetd_infra::parts::watch_releases(Some(&settings.text(fleetd_infra::parts::RELEASE))) {
                return refuse("release.watch is none, so no release is asked for".into());
            }
            let Some(found) = find(dep, settings) else {
                return refuse(format!("{name} is not installed here{}", dep.get.as_ref().map(|how| format!(". To get it: {how}")).unwrap_or_default()));
            };
            let newest = match crate::upgrades::observed_release(global, settings, dep, &get) {
                Ok(Some(newest)) => newest,
                // The program was found one step above: its row names no place to ask for a newer release, so there is
                // nothing to fetch. Answer where it is and end well, rather than refuse a computer that has it.
                Ok(None) => {
                    let said = format!("{name} is installed at {}; its row names no place for newer releases, so there is nothing to fetch: use it", found.command.display());
                    return CommandOutput::ok(said, json!({"name": name, "end": "nothing", "why": "its row names no place for newer releases"}));
                }
                Err(why) => return refuse(format!("the newest release of {name} is UNKNOWN: {why}")),
            };
            engine.unread(dep, None);
            let end = engine.look(dep, &found, &newest, Some(version.first().map(|v| v.trim_start_matches('v'))), None);
            engine.say_failures(dep, Some(&end), &poster);
            let payload = |end: &str, why: &str| json!({"name": name, "end": end, "why": why});
            match end {
                End::Swapped { from, to, how } => CommandOutput::ok(format!("{name}: {from} to {to}, {how}. An agent that runs keeps {from} until its next start. Back: fleet upgrades back {name}"), payload("installed", &to)),
                End::Rest(why) => CommandOutput::ok(format!("{name}: nothing was changed: {why}"), payload("nothing", &why)),
                End::Tell(why) => refuse(format!("{name} {newest} is not installed by fleet: {why}")),
                End::Failed { version, why } => refuse(format!("{name} {version}: {why}")),
            }
        }
        _ => CommandOutput::err(2, format!("{USAGE}\n"), json!({"usage": USAGE})),
    }
}

fn table(global: &Path, settings: &Settings, deps: &[DependencySpec], now_s: i64) -> Result<(String, Value), String> {
    let book = Book::read(global)?;
    let asks = fleetd_infra::parts::watch_releases(Some(&settings.text(fleetd_infra::parts::RELEASE)));
    let mut rows = Vec::new();
    let mut to_get = Vec::new();
    for dep in deps {
        let found = find(dep, settings);
        if dep.command.is_some() && found.is_none() {
            if dep.get.is_some() {
                to_get.push(format!("\nNot installed: {0}. How to get it: fleet upgrades run {0}", dep.name));
            }
            continue;
        }
        let row = book.of(&dep.name);
        let field = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let have = found.as_ref().map_or(Err("the row names no command".into()), |f| f.have.clone());
        let newest = field("newest");
        let unread = row.get("unread").map(|u| {
            let ago = fleetd_infra::time::age_dh((now_s - u.get("at").and_then(Value::as_i64).unwrap_or(now_s)) as f64);
            format!("newest UNKNOWN, asked {ago} ago: {}", u.get("why").and_then(Value::as_str).unwrap_or_default())
        });
        let waits = match (&have, newest.is_empty()) {
            _ if !asks => "release.watch is none: nothing is asked".to_owned(),
            _ if dep.mode == "off" => "off".to_owned(),
            _ if unread.is_some() => unread.unwrap_or_default(),
            (Err(why), _) => why.clone(),
            (Ok(_), true) => "no pass has read its newest release yet".to_owned(),
            (Ok(have), false) if !newer(&newest, &have.version) => {
                // The pass's own words stand first: an npm channel names why the standing version stays above it.
                let said = field("wait");
                if !said.is_empty() {
                    said
                } else if newer(&have.version, &newest) || !have.plain {
                    "ahead of the release; left alone".to_owned()
                } else {
                    "up to date".to_owned()
                }
            }
            _ => field("wait"),
        };
        let last = row.get("last").map(|l| {
            let part = |k: &str| l.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            let ago = fleetd_infra::time::age_dh((now_s - l.get("at").and_then(Value::as_i64).unwrap_or(now_s)) as f64);
            format!("{} {}, {ago} ago", part("version"), part("end"))
        });
        let stale_rules: Vec<String> = have
            .as_ref()
            .map(|h| crate::upgrades::stale_rules_for_dep(global, &dep.name, &h.version, now_s).into_iter().map(|r| r.id).collect())
            .unwrap_or_default();
        let waits = if stale_rules.is_empty() {
            waits
        } else {
            let n = stale_rules.len();
            let note = format!("{n} rule{} seen on older version", if n == 1 { "" } else { "s" });
            if waits.is_empty() { note } else { format!("{waits}; {note}") }
        };
        rows.push(json!({
            "name": dep.name, "have": have.as_ref().map(|h| h.version.clone()).unwrap_or_else(|_| "not read".into()),
            "newest": if newest.is_empty() { "not read".to_owned() } else { newest }, "mode": dep.mode,
            "last": last.unwrap_or_else(|| "none".into()), "waits": waits,
            "can_go_back": book.swaps(&dep.name).last().map(|s| s.from.clone()),
            "stale_rules": stale_rules,
        }));
    }
    let heads = ["name", "have", "newest", "mode", "last", "waits"];
    let cell = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let names = ["PROGRAM", "HAVE", "NEWEST", "MODE", "LAST TRY", "WHY IT WAITS"].map(str::to_owned).to_vec();
    let lines: Vec<Vec<String>> = std::iter::once(names).chain(rows.iter().map(|r| heads.iter().map(|k| cell(r, k)).collect())).collect();
    let wide: Vec<usize> = (0..heads.len()).map(|i| lines.iter().map(|l| l[i].chars().count()).max().unwrap_or(0)).collect();
    let text = if rows.is_empty() {
        "None of the programs fleet knows is installed here.".to_owned()
    } else {
        lines.iter().map(|l| l.iter().zip(&wide).map(|(c, w)| format!("{c:<w$}")).collect::<Vec<_>>().join("  ").trim_end().to_owned()).collect::<Vec<_>>().join("\n")
    };
    Ok((text + &to_get.concat(), Value::Array(rows)))
}

// danger: lost-data: a directory sync error after moving the live link must not leave it pointing into an empty slot.
#[test]
fn sync_error_after_the_link_moved_restores_a_working_target() {
    let dir = std::env::temp_dir().join(format!("upgrade-link-sync-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let link = dir.join("current");
    let old = dir.join("1.2");
    let fresh = dir.join("fresh");
    fs::write(&old, "#!/bin/sh\necho 'tool 1.2'\n").unwrap();
    fs::write(&fresh, "#!/bin/sh\nexit 9\n").unwrap();
    for path in [&old, &fresh] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    symlink("1.2", &link).unwrap();
    let row = json!({"command":link,"program":link,"new_version":"v","what_to_read":"r","rehearsal":"r","act":"a","check":"c","way_back":"w"});
    let dep = crate::upgrades::parse_dependencies(&[format!("tool={row}")]).pop().unwrap();
    let settings = Settings::load(&dir);
    let mut engine = Engine::open(&dir, &settings, &|_, _, _| unreachable!(), &|_, _, _, _| unreachable!(), 1).unwrap();
    let place = Place::Link { link: link.clone(), target: old, inside: PathBuf::new() };
    let mut swap = Swap::plan(&place, &dep.name, "1.2", "1.3", 1).unwrap();
    swap.bind(&fresh, None).unwrap();
    engine.book.set(&dep.name, "doing", json!(swap));
    swap.go(&fresh, &place.ours(&dep.name)).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("1.3"));
    let _ = engine.after_move(&dep, swap, Err("sync after rename".into()));
    proves(&link, &dep, "1.2", None).unwrap();
    assert!(engine.book.of("tool")["doing"].is_null());

    // The same late error with a good target must leave a recorded way back.
    fs::write(&fresh, "#!/bin/sh\necho 'tool 1.4'\n").unwrap();
    fs::set_permissions(&fresh, fs::Permissions::from_mode(0o755)).unwrap();
    let mut swap = Swap::plan(&place, &dep.name, "1.2", "1.4", 2).unwrap();
    swap.bind(&fresh, None).unwrap();
    engine.book.set(&dep.name, "doing", json!(swap));
    swap.go(&fresh, &place.ours(&dep.name)).unwrap();
    assert!(matches!(engine.after_move(&dep, swap, Err("sync after rename".into())), End::Swapped { .. }));
    engine.back(&dep).unwrap();
    proves(&link, &dep, "1.2", None).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(test)]
mod note_release_tests {
    use super::*;
    use std::cell::Cell;

    const LOG: &str = "## 2.0.1\n- Fixed the hook payload.\n\n## 2.0.0\n- The standing version.\n";

    fn row(name: &str) -> String {
        let body = json!({"owner": "keeper", "new_version": "v", "what_to_read": "r", "rehearsal": "r", "act": "a", "check": "c", "way_back": "w",
            "mode": "auto", "changes": "https://pub.example/CHANGELOG.md", "touches": ["hook"], "trial": "claude"});
        format!("{name}={body}")
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("note-release-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    // danger: lost-data: a name from a settings row reaches `fs::remove_dir_all` before the engine ever looks at it
    #[test]
    fn a_dependency_name_that_escapes_the_trial_folder_deletes_nothing_outside_it() {
        let global = scratch("escape");
        let victim = dir_of(&global).join("escape");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("marker"), "keep").unwrap();
        let mut dep = crate::upgrades::parse_dependencies(&[row("tool")]).remove(0);
        dep.name = "../escape".into();
        let settings = Settings::default();
        let downloads = Cell::new(0);
        let get = |_: &str, _: i64, _: usize| Ok(LOG.to_owned());
        let download = |_: &str, _: &Path, _: u64, _: Duration| {
            downloads.set(downloads.get() + 1);
            Err("no".to_owned())
        };
        let mut engine = Engine::open(&global, &settings, &get, &download, 1_797_400_000).unwrap();
        let note = engine.note_release(&dep, "2.0.0", "2.0.1", true).unwrap();
        assert!(victim.join("marker").is_file(), "a name with `..` removed a folder outside trial/");
        let trial = note.trial.unwrap();
        assert_eq!((trial.result.as_str(), trial.why.as_str()), ("fail", "unsafe dependency name"));
        assert_eq!(downloads.get(), 0);
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn a_row_whose_name_is_no_file_name_is_dropped_at_parse() {
        for bad in ["../escape", "a/b", ".hidden", "sp ace"] {
            assert!(crate::upgrades::parse_dependencies(&[row(bad)]).is_empty(), "{bad} parsed");
        }
        assert_eq!(crate::upgrades::parse_dependencies(&[row("claude-code_1.x")]).len(), 1);
    }

    // A "not_tried" trial is an answer for this pass only: the next pass that has time asks again.
    #[test]
    fn a_trial_not_tried_for_want_of_time_is_tried_again_by_the_next_in_time_pass() {
        let global = scratch("retry");
        let dep = crate::upgrades::parse_dependencies(&[row("tool")]).remove(0);
        let settings = Settings::default();
        let downloads = Cell::new(0);
        let get = |_: &str, _: i64, _: usize| Ok(LOG.to_owned());
        let download = |_: &str, _: &Path, _: u64, _: Duration| {
            downloads.set(downloads.get() + 1);
            Err("no".to_owned())
        };
        let mut engine = Engine::open(&global, &settings, &get, &download, 1_797_400_000).unwrap();
        let first = engine.note_release(&dep, "2.0.0", "2.0.1", false).unwrap();
        assert!(first.reading.stands());
        assert_eq!(first.trial.as_ref().unwrap().result, "not_tried");
        assert!(first.trial.as_ref().unwrap().why.contains("out of time"));
        let second = engine.note_release(&dep, "2.0.0", "2.0.1", true).unwrap();
        let second_why = &second.trial.as_ref().unwrap().why;
        assert!(!second_why.contains("out of time"), "pass 2 reused the not_tried trial: {second_why}");
        assert!(second_why.contains("no file to fetch"), "pass 2 must reach trial_claude: {second_why}");
        assert_eq!(downloads.get(), 0, "no package downloaded without asset");
        // Out of time again keeps the standing answer without re-fetching.
        let third = engine.note_release(&dep, "2.0.0", "2.0.1", false).unwrap();
        assert_eq!(third.trial.as_ref().unwrap().result, "not_tried");
        assert_eq!(third.trial.as_ref().unwrap().why, *second_why);
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn a_passed_trial_names_the_record_types_new_since_the_installed_version() {
        let dir = scratch("formats");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let answer = json!({"harnesses": {"claude": {"sessions": 1, "records": {
            "old-one": {"new": true, "first_seen": "/a/path"}, "zz-new": {"new": true}, "known-by-cv": {"new": false}, "has/a/path": {"new": true}}}}});
        fs::write(bin.join("cv"), format!("#!/bin/sh\necho '{answer}'\n")).unwrap();
        fs::set_permissions(bin.join("cv"), fs::Permissions::from_mode(0o755)).unwrap();
        let pass = crate::changes::Trial::pass("m");
        let trial = with_formats(pass.clone(), cv_formats(&dir, bin.as_os_str()), &["old-one".to_owned()]);
        assert_eq!(trial.result, "pass");
        assert_eq!(trial.why, format!("{}; record types cv does not know: zz-new", pass.why));
        assert_eq!(trial.unknown, ["old-one", "zz-new"]);
        let none = with_formats(pass.clone(), cv_formats(&dir, dir.join("empty").as_os_str()), &[]);
        assert_eq!((none.result.as_str(), none.why), ("pass", format!("{}; cv formats not run: no cv is installed", pass.why)));
        let _ = fs::remove_dir_all(&dir);
    }
}
