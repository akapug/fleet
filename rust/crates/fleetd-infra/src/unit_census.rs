//! Shared user-unit file census for release and worktree custody. Read files, never run them; the one exception is
//! [`user_units`], the user manager's live unit list, which the estate doctor and the seat-exemption review both read.
use crate::filecache;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const MAX_CENSUS_BYTES: u64 = 8 << 20;
const UNIT_SUFFIXES: [&str; 6] = [".service", ".timer", ".socket", ".path", ".target", ".mount"];

fn absent(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

pub fn text(path: &Path) -> io::Result<Option<String>> {
    Ok(source(path)?.map(|(_, body)| body))
}

/// Keep the file's own location distinct from the references parsed from its contents.
pub fn source(path: &Path) -> io::Result<Option<(PathBuf, String)>> {
    let real = match fs::canonicalize(path) {
        Ok(r) => r,
        Err(e) if absent(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    // A masked unit (systemctl mask) is an empty reference set, not an unreadable device.
    if real == Path::new("/dev/null") {
        return Ok(Some((real, String::new())));
    }
    match filecache::read_bounded(&real, MAX_CENSUS_BYTES) {
        Ok(bytes) => Ok(Some((real, String::from_utf8_lossy(&bytes).into_owned()))),
        Err(e) if absent(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Include dormant units, drop-ins and enabled links to out-of-tree units. Deduplicate by target.
pub fn blobs(dir: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    let names = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let is_unit = |name: &str| UNIT_SUFFIXES.iter().any(|s| name.ends_with(s));
    let mut paths = BTreeSet::new();
    let mut add = |path: PathBuf| -> io::Result<()> {
        match fs::canonicalize(path) {
            Ok(real) => { paths.insert(real); }
            Err(e) if absent(&e) => (), // dangling enablement link
            Err(e) => return Err(e),
        }
        Ok(())
    };
    for entry in names {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_unit(&name) {
            add(entry.path())?;
            continue;
        }
        let drop_in = name.strip_suffix(".d").is_some_and(is_unit);
        if drop_in || name.ends_with(".wants") || name.ends_with(".requires") {
            for leaf in fs::read_dir(entry.path())? {
                let leaf = leaf?;
                let n = leaf.file_name();
                let n = n.to_string_lossy();
                if if drop_in { n.ends_with(".conf") } else { is_unit(&n) } {
                    add(leaf.path())?;
                }
            }
        }
    }
    let mut out = Vec::new();
    for path in paths {
        if let Some((real, raw)) = source(&path)? {
            let joined = raw.lines().filter(|l| {
                let t = l.trim_start();
                !t.starts_with('#') && !t.starts_with(';')
            }).collect::<Vec<_>>().join("\n");
            out.push((real, joined));
        }
    }
    Ok(out)
}

pub type Units = Result<BTreeMap<String, (String, String, String)>, String>;

pub const LIVE_UNIT: [&str; 3] = ["active", "activating", "reloading"];

pub fn io_class(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::NotFound => "FileNotFoundError",
        io::ErrorKind::PermissionDenied => "PermissionError",
        io::ErrorKind::IsADirectory => "IsADirectoryError",
        io::ErrorKind::NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
}

/// Why the census is empty where there is none to take: systemd is not installed, or not what this machine booted (a
/// container, macOS). A reader that finds this word failed to read nothing.
pub const NO_USER_MANAGER: &str = "no systemd user manager runs here";

pub fn user_units() -> Units {
    let argv = ["--user", "list-units", "--all", "--plain", "--no-legend", "--no-pager"];
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(argv);
    let got = match crate::child::bounded(&mut cmd, None, std::time::Duration::from_secs(20)) {
        Ok(got) => got,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(NO_USER_MANAGER.into()),
        Err(e) => return Err(format!("the user manager did not answer ({})", io_class(&e))),
    };
    let Some(status) = got.status else { return Err("the user manager did not answer (TimeoutExpired)".into()) };
    let code = status.code().unwrap_or(-1);
    // sd_booted(3): the folder systemd makes when it is the init this machine runs.
    if code != 0 && std::fs::symlink_metadata("/run/systemd/system").is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return Err(NO_USER_MANAGER.into());
    }
    if code != 0 {
        return Err(format!("systemctl --user list-units exited {code}"));
    }
    let mut units = BTreeMap::new();
    for line in String::from_utf8_lossy(&got.out).lines() {
        let fields: Vec<&str> = line.split_whitespace().take(4).collect();
        if fields.len() >= 4 {
            let name = fields[0].trim_start_matches(['\u{25cf}', '*', ' ']);
            units.insert(name.to_string(), (fields[1].into(), fields[2].into(), fields[3].into()));
        }
    }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// danger: stuck: repeat unit_census::blobs calls during work-gc per-room rechecks re-read every systemd unit file off disk
    #[test]
    fn unit_census_blobs_reuses_stat_cache_on_repeat_calls() {
        let dir = std::env::temp_dir().join(format!("unit-census-cache-{}-{}", std::process::id(), crate::time::unix_now_ns().unwrap_or(0)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pad = "X".repeat(3800);
        for i in 0..40 {
            fs::write(dir.join(format!("u{i:02}.service")), format!("[Service]\nExecStart=/bin/true {pad}\n")).unwrap();
        }
        let _clk = crate::time::advance_test_clock(Duration::from_secs(3));
        let warm = blobs(&dir).unwrap();
        assert_eq!(warm.len(), 40);
        let mark = crate::proc::thread_read_mark();
        for _ in 0..10 {
            assert_eq!(blobs(&dir).unwrap().len(), 40);
        }
        let delta = crate::proc::thread_read_delta(mark).unwrap_or(0);
        // Edit one unit and ensure the updated content is observed immediately.
        fs::write(dir.join("u00.service"), "[Service]\nExecStart=/bin/echo updated-marker\n").unwrap();
        let after = blobs(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(after.iter().any(|(_, body)| body.contains("updated-marker")), "edited unit must invalidate");
        assert!(delta < 32 * 1024, "10 warm unit_census::blobs passes should hit filecache (< 32 KiB, got {delta} B)");
    }
}
