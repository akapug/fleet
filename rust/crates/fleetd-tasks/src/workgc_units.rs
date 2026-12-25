//! A stopped service still owns its checkout. Inspect the same unit files as release GC,
//! plus literal EnvironmentFile and launcher references, without executing any of them.
use fleetd_infra::{fabhome::process_env, fs::{current_uid, open_no_follow}, shell, unit_census};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

// Do not put file bodies (especially environment values) into any output or error.
/// One blob per reference: the unit's file name when the blob is a unit file's own (`c1-night.service`), and empty
/// for a launcher or environment file a unit points at, whose name says nothing about the unit that reads it.
pub(super) struct Holds(Vec<(String, String)>);

impl Holds {
    pub(super) fn read() -> io::Result<Self> {
        let home = process_env("HOME").filter(|v| !v.is_empty())
            .ok_or_else(|| io::Error::other("no user home for systemd census"))?;
        let expand = |s: &str| s.replace("%h/", &format!("{home}/"))
            .replace("${HOME}/", &format!("{home}/")).replace("$HOME/", &format!("{home}/"))
            .replace("~/", &format!("{home}/"));
        let mut out = Vec::new();
        let mut launchers = BTreeSet::new();
        let mut env_files = BTreeSet::new();
        for dir in dirs(&expand) {
            for (real, blob) in unit_census::blobs(&dir)? {
                let unit = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                out.push((unit.clone(), real.to_string_lossy().into_owned()));
                let body = expand(&blob.replace("\\\n", " "));
                for line in body.lines() {
                    let Some((key, value)) = line.split_once('=') else { continue };
                    let value = value.trim();
                    match key.trim() {
                        "EnvironmentFile" => {
                            let name = value.trim_start_matches('-').trim_matches(['\'', '"']);
                            if name.starts_with('/') { env_files.insert(PathBuf::from(name)); }
                        }
                        "ExecStart" | "ExecStartPre" | "ExecStartPost" | "ExecReload" | "ExecStop" | "ExecStopPost" => {
                            let argv = value.trim_start_matches(['-', '@', ':', '+', '!', '|']);
                            let parsed = shell::read_with_config(argv, None, &Default::default(), Default::default())
                                .map_err(|_| io::Error::other("unit command exceeds census bounds"))?;
                            for command in parsed.commands {
                                let Some((prog, args)) = command.words.split_first() else { continue };
                                let interpreter = matches!(shell::basename(&prog.text), "sh" | "bash" | "dash" | "zsh" | "ksh" | "python" | "python3" | "perl" | "ruby" | "node");
                                let script = if interpreter {
                                    args.iter().find(|w| !w.text.starts_with('-'))
                                } else { Some(prog) };
                                if let Some(w) = script.filter(|w| w.text.starts_with('/') && !w.dynamic) {
                                    launchers.insert(PathBuf::from(&w.text));
                                }
                            }
                        }
                        _ => (),
                    }
                }
                out.push((unit, body));
            }
        }
        for path in env_files {
            if let Some((real, body)) = unit_census::source(&path)? {
                out.push((String::new(), real.to_string_lossy().into_owned()));
                out.push((String::new(), expand(&body)));
            }
        }
        for path in launchers {
            let real = match fs::canonicalize(path) {
                Ok(p) => p,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            out.push((String::new(), real.to_string_lossy().into_owned()));
            let meta = fs::metadata(&real)?;
            if !meta.is_file() { continue; }
            if meta.len() <= unit_census::MAX_CENSUS_BYTES {
                let bytes = fleetd_infra::filecache::read_bounded(&real, unit_census::MAX_CENSUS_BYTES)?;
                let head = &bytes[..bytes.len().min(4)];
                if head == b"\x7fELF" || head.contains(&0) { continue; }
                out.push((String::new(), expand(&String::from_utf8_lossy(&bytes))));
            } else {
                let mut file = open_no_follow(&real, OpenOptions::new().read(true), true)?;
                let mut prefix = [0; 4];
                let n = file.read(&mut prefix)?;
                if prefix == *b"\x7fELF" || prefix[..n].contains(&0) { continue; }
                return Err(io::Error::other("unit launcher exceeds census bounds"));
            }
        }
        Ok(Self(out))
    }

    pub(super) fn names(&self, room: &Path) -> bool {
        let path = room.to_string_lossy();
        self.0.iter().any(|(_, body)| mentions(body, &path))
    }

    pub(super) fn named(&self, room: &Path) -> Vec<String> {
        let path = room.to_string_lossy();
        let mut out = Vec::new();
        for (unit, body) in &self.0 {
            if mentions(body, &path) && !unit.is_empty() && !out.contains(unit) { out.push(unit.clone()); }
        }
        out
    }
}

/// Whether `body` names `room`: the room's path appears, followed by a word break. The old check's match, byte for
/// byte, so every room it kept stays kept.
fn mentions(body: &str, path: &str) -> bool {
    body.match_indices(path).any(|(i, _)| {
        body[i + path.len()..].chars().next().is_none_or(|c| c.is_whitespace() || "/\"';:),|&".contains(c))
    })
}

/// The user manager's runtime dir.
fn runtime_dir() -> PathBuf {
    process_env("XDG_RUNTIME_DIR").filter(|s| !s.is_empty())
        .map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", current_uid())))
}

fn dirs(expand: &impl Fn(&str) -> String) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::from([PathBuf::from(process_env("HOME").unwrap_or_default()).join(".config/systemd/user")]);
    if let Some(xdg) = process_env("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        dirs.insert(PathBuf::from(xdg).join("systemd/user"));
    }
    dirs.insert(runtime_dir().join("systemd/transient"));
    if let Some(dir) = process_env("FLEET_USER_UNIT_DIR").filter(|s| !s.is_empty()) {
        dirs.insert(PathBuf::from(expand(&dir)));
    }
    dirs.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: lost-data: without it the room of a stopped service goes, and the service with it.
    #[test]
    fn a_room_named_only_by_a_launcher_or_env_file_is_kept() {
        let room = Path::new("/home/op/project-wt/room-1224");
        let launcher = Holds(vec![(String::new(), format!("cd {} && ./night.sh", room.display()))]);
        assert!(launcher.names(room), "a launcher's own body naming the room keeps it");
        let env = Holds(vec![(String::new(), room.display().to_string())]);
        assert!(env.names(room), "an EnvironmentFile inside the room keeps it");
        let unit = Holds(vec![("c1-night.service".to_owned(), format!("ExecStart=/usr/bin/bash {}/night.sh", room.display()))]);
        assert_eq!((unit.names(room), unit.named(room)), (true, vec!["c1-night.service".to_owned()]));
    }
}
