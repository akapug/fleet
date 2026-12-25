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
//! WHERE A PROGRAM LIVES decides how it is swapped ([`Place`]). What none of them fits is only told.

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
use crate::upgrades::{resolve_owner, DependencySpec, LEAD_SEAT_KEY};
use crate::CommandOutput;

/// A site's own words over the shipped rows, one per program: `cv=auto`, or `cv={"mode":"auto","program":"..."}` for more fields.
pub const SITE_KEY: &str = "upgrades.site";
/// Hours a release must have been out before it is installed by itself.
pub const MIN_AGE_KEY: &str = "upgrades.min_age_hours";
pub const DOWNLOAD_MB_KEY: &str = "upgrades.download_max_mb";
pub const DOWNLOAD_S_KEY: &str = "upgrades.download_timeout_s";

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
    for dir in ["~/.local/bin", "~/.opencode/bin", "~/.grok/bin", "~/.config/orca/linux-orca-cli-shim"] {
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

/// The row's program on this machine; None when it is not installed (or the row names no command).
pub fn find(dep: &DependencySpec) -> Option<Found> {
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
    let have = match &program {
        _ if dep.version_args.as_deref() == Some("") => Err("its version is not asked (the row says so)".into()),
        Ok((program, _)) => said(program, dep, None),
        Err(why) => Err(why.clone()),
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

/// What the check after a swap calls: what an agent types, or the program behind a wrapper that is not fleet's.
fn live(dep: &DependencySpec, at: &Path) -> PathBuf {
    let Some(found) = find(dep) else { return at.to_path_buf() };
    match (found.wrapper, found.program) {
        (None, _) => found.command,
        (Some(_), Ok((program, _))) => program,
        (Some(_), Err(_)) => at.to_path_buf(),
    }
}

impl Found {
    /// The place to swap, or why this program is only told.
    fn place(&self, have: &str) -> Result<Place, String> {
        let (program, link) = self.program.as_ref().map_err(Clone::clone)?;
        let real = fs::canonicalize(program).map_err(|e| format!("{} does not read ({e})", program.display()))?;
        if managed(&real) {
            return Err(format!("a package manager keeps it ({})", real.display()));
        }
        match &self.wrapper {
            None => {}
            Some(Ok(text)) => {
                if let Some(version) = version_named(text) {
                    return Err(format!("its wrapper {} names version {version} itself", self.command.display()));
                }
            }
            Some(Err(why)) => return Err(format!("its wrapper {} does not read ({why})", self.command.display())),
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
            Place::Newest(dir) => dir,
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
        };
        if kind != "file" && fs::symlink_metadata(&new).is_ok() {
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

    /// The former copy again, by one rename (or, where the newest name wins, by taking the new name away).
    fn back(&self) -> Result<(), String> {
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
        let folder = if self.kind == "link" { &self.new } else { &self.at };
        folder.parent().unwrap_or(Path::new("/")).join(OURS).join(name)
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
        let Some(pkg) = dep.release_source.as_deref().and_then(|s| s.strip_prefix("npm:")).map(str::trim) else { return false };
        let listed = |v: &str| {
            let text = self.text(&format!("https://api.github.com/advisories?ecosystem=npm&per_page=5&affects={pkg}@{v}")).ok()?;
            let doc: Value = serde_json::from_str(&text).ok()?;
            Some(!doc.as_array()?.is_empty())
        };
        crate::upgrades::valid_npm_pkg(pkg) && listed(have) == Some(true) && listed(version) == Some(false)
    }
}

// ---- the record ----------------------------------------------------------------------------------------------------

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
            timeout_s: settings.int("upstream_watch.fetch_timeout_s").clamp(1, 600),
            max: settings.int("upstream_watch.fetch_max_bytes").clamp(4096, 16_777_216) as usize,
        };
        Ok(Engine { global, settings, ask, download, now_s, book: Book::read(global)?, _one: one })
    }

    /// Finish or undo what a crash left open. The program worked all along: a swap is one rename, so either copy was there.
    // writes: a program's own folder; named upgrades.site
    pub fn mend(&mut self, dep: &DependencySpec) -> Option<End> {
        let swap: Swap = serde_json::from_value(self.book.of(&dep.name).get("doing")?.clone()).ok()?;
        let _ = fs::remove_dir_all(swap.ours(&dep.name).join("new"));
        let end = self.after_move(dep, swap, Err("the swap was interrupted".into()));
        self.save_or(end)
    }

    /// An error may be from syncing the directory after the rename. Judge the live name, just as after a crash.
    fn after_move(&mut self, dep: &DependencySpec, swap: Swap, moved: Result<(), String>) -> End {
        let command = live(dep, &swap.at);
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
        let how = if find(dep).is_some_and(|f| f.wrapper.is_some()) { "checked at the program, not through its wrapper" } else { "checked as agents call it" };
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
        swap.back()?;
        proves(&live(dep, &swap.at), dep, &swap.from, None)?;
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
            return End::Rest(if ahead { format!("the installed {} is ahead of the release {newest}; left alone", have.version) } else { "up to date".into() });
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
        if !dep.name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) || dep.name.starts_with('.') {
            return End::Tell("its name is no file name".into());
        }
        match self.ask.is_release(dep, &have) {
            Ok(true) => {}
            Ok(false) => return End::Tell(format!("the installed {} is a build of its own (commit {}), not the release of that number", have.version, have.commit.unwrap_or_default())),
            Err(Stop::Tell(why) | Stop::Later(why) | Stop::Bad(why)) => return End::Rest(format!("UNKNOWN whether the installed copy is a release: {why}")),
        }
        let place = match found.place(&have.version) {
            Ok(place) => place,
            Err(why) => return End::Tell(why),
        };
        match if found.wrapper.is_some() { Ok(have.clone()) } else { said(&found.command, dep, None) } {
            Ok(s) if s == have => {}
            other => return End::Tell(format!("agents call {}, which answers {}, not {}", found.command.display(), other.map_or_else(|e| e, |s| s.version), have.version)),
        }
        let version = match self.choose(dep, &have.version, newest, hand) {
            Ok(version) => version,
            Err(end) => return end,
        };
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
        let mut may: Vec<(&String, i64)> = seen.iter().filter_map(|(v, t)| Some((v, t.as_i64()?))).filter(|(v, _)| newer(v, have) && !jumps(v)).collect();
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

    /// Fetch, compare, unpack, try aside, swap, check live.
    // writes: a program's own folder; named upgrades.site
    fn take(&mut self, dep: &DependencySpec, found: &Found, place: &Place, ours: &Path, have: &str, version: &str) -> Result<End, Stop> {
        let later = |e: String| Stop::Later(e);
        let (url, sum) = self.ask.release(dep, version)?;
        let new = ours.join("new");
        let _ = fs::remove_dir_all(&new);
        let (get, out) = (new.join("get"), new.join("out"));
        for dir in [&get, &out] {
            fs::create_dir_all(dir).map_err(|e| Stop::Tell(format!("fleet cannot write beside it ({e})")))?;
        }
        let stamp = |p: &Path| fs::metadata(p).map(|m| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec())).ok();
        let (program, _) = found.program.as_ref().map_err(|e| later(e.clone()))?;
        let before = stamp(program);

        let file = get.join("file");
        let max = self.settings.int(DOWNLOAD_MB_KEY).clamp(1, 4096) as u64 * 1024 * 1024;
        let limit = Duration::from_secs(self.settings.int(DOWNLOAD_S_KEY).clamp(1, 3000) as u64);
        (self.download)(&url, &file, max, limit).map_err(later)?;
        if fs::symlink_metadata(&file).map_or(true, |m| !m.is_file() || m.len() > max) {
            return Err(later(format!("the download is no file, or over {} MB", max / 1024 / 1024)));
        }
        if crypto::sha256_file(&file).map_err(|e| later(format!("read the download ({e})")))? != sum {
            return Err(Stop::Bad("the download does not match its publisher's checksum; nothing was changed".into()));
        }

        let fresh = unpack(&file, &url, dep.member.as_deref().map(|m| filled(m, version)).as_deref(), &out).map_err(Stop::Bad)?;
        let inside = if let Place::Link { inside, .. } = place { inside.as_path() } else { Path::new("") };
        let start = if inside.as_os_str().is_empty() { fresh.clone() } else { fresh.join(inside) };
        if !fs::symlink_metadata(&start).is_ok_and(|m| m.is_file()) {
            return Err(Stop::Bad(format!("the package holds no plain file {}", start.strip_prefix(&out).unwrap_or(&start).display())));
        }
        fs::set_permissions(&start, fs::Permissions::from_mode(0o755)).map_err(|e| later(format!("make it a program ({e})")))?;
        proves(&start, dep, version, Some(&new)).map_err(|e| Stop::Bad(format!("the new copy, tried aside: {e}; nothing was changed")))?;

        let mut swap = Swap::plan(place, &dep.name, have, version, self.now_s).map_err(later)?;
        swap.bind(&fresh, self.book.swaps(&dep.name).last()).map_err(later)?;
        if before.is_none() || stamp(program) != before {
            return Err(later("the program changed while its new release was fetched".into()));
        }
        // The mark first: whatever happens from here on, the next pass knows what was under way.
        self.book.set(&dep.name, "doing", serde_json::to_value(&swap).map_err(|e| later(e.to_string()))?);
        self.book.save().map_err(later)?;
        let moved = swap.go(&fresh, ours);
        Ok(self.after_move(dep, swap, moved))
    }

    /// `fleet upgrades back NAME`: the copy before the last swap. The version left is skipped here, else the next pass brings it again.
    fn back(&mut self, dep: &DependencySpec) -> Result<String, String> {
        let mut swaps = self.book.swaps(&dep.name);
        let swap = swaps.pop().ok_or_else(|| format!("fleet has swapped no {} here, so it holds no former copy", dep.name))?;
        let command = live(dep, &swap.at);
        if let Some(now) = said(&command, dep, None).ok().filter(|s| key(&s.version) != key(&swap.to)) {
            return Err(format!("{} runs {}, not the {} fleet installed: somebody changed it since, so nothing was touched", dep.name, now.version, swap.to));
        }
        if swap.kind == "file" && !swap.old.is_file() {
            return Err(format!("the former copy {} is gone", swap.old.display()));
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
            let owner = resolve_owner(&dep.owner, &self.settings.text(LEAD_SEAT_KEY));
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

    pub fn global(&self) -> &Path {
        self.global
    }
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
            let Some(found) = find(dep) else { return refuse(format!("{name} is not installed here")) };
            let newest = match crate::upgrades::observed_release(global, settings, dep, &get) {
                Ok(Some(newest)) => newest,
                Ok(None) => return refuse(format!("the row of {name} names no release source")),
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
    for dep in deps {
        let found = find(dep);
        if dep.command.is_some() && found.is_none() {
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
                if newer(&have.version, &newest) || !have.plain { "ahead of the release; left alone".to_owned() } else { "up to date".to_owned() }
            }
            _ => field("wait"),
        };
        let last = row.get("last").map(|l| {
            let part = |k: &str| l.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
            let ago = fleetd_infra::time::age_dh((now_s - l.get("at").and_then(Value::as_i64).unwrap_or(now_s)) as f64);
            format!("{} {}, {ago} ago", part("version"), part("end"))
        });
        rows.push(json!({
            "name": dep.name, "have": have.as_ref().map(|h| h.version.clone()).unwrap_or_else(|_| "not read".into()),
            "newest": if newest.is_empty() { "not read".to_owned() } else { newest }, "mode": dep.mode,
            "last": last.unwrap_or_else(|| "none".into()), "waits": waits,
            "can_go_back": book.swaps(&dep.name).last().map(|s| s.from.clone()),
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
    Ok((text, Value::Array(rows)))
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
