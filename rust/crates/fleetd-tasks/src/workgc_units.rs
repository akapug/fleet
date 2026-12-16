//! A stopped service still owns its checkout. Inspect the same unit files as release GC,
//! plus literal EnvironmentFile and launcher references, without executing any of them.
use fleetd_infra::{fabhome::process_env, fs::open_no_follow, shell, unit_census};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

// Do not put file bodies (especially environment values) into any output or error.
pub(super) struct Holds(Vec<String>);

impl Holds {
    pub(super) fn read() -> io::Result<Self> {
        let home = process_env("HOME").filter(|v| !v.is_empty())
            .ok_or_else(|| io::Error::other("no user home for systemd census"))?;
        let expand = |s: &str| s.replace("%h/", &format!("{home}/"))
            .replace("${HOME}/", &format!("{home}/")).replace("$HOME/", &format!("{home}/"))
            .replace("~/", &format!("{home}/"));
        let mut dirs = BTreeSet::from([PathBuf::from(&home).join(".config/systemd/user")]);
        if let Some(xdg) = process_env("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            dirs.insert(PathBuf::from(xdg).join("systemd/user"));
        }
        if let Some(dir) = process_env("FLEET_USER_UNIT_DIR").filter(|s| !s.is_empty()) {
            dirs.insert(PathBuf::from(expand(&dir)));
        }
        let mut out = Vec::new();
        let mut launchers = BTreeSet::new();
        let mut env_files = BTreeSet::new();
        for dir in dirs {
            for (real, blob) in unit_census::blobs(&dir)? {
                out.push(real.to_string_lossy().into_owned());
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
                out.push(body);
            }
        }
        for path in env_files {
            if let Some((real, body)) = unit_census::source(&path)? {
                out.push(real.to_string_lossy().into_owned());
                out.push(expand(&body));
            }
        }
        for path in launchers {
            let real = match fs::canonicalize(path) {
                Ok(p) => p,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            out.push(real.to_string_lossy().into_owned());
            if !fs::metadata(&real)?.is_file() { continue; }
            let mut file = open_no_follow(&real, OpenOptions::new().read(true), true)?;
            let mut prefix = [0; 4];
            let n = file.read(&mut prefix)?;
            if prefix == *b"\x7fELF" || prefix[..n].contains(&0) { continue; }
            let mut bytes = prefix[..n].to_vec();
            file.take(unit_census::MAX_CENSUS_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > unit_census::MAX_CENSUS_BYTES {
                return Err(io::Error::other("unit launcher exceeds census bounds"));
            }
            out.push(expand(&String::from_utf8_lossy(&bytes)));
        }
        Ok(Self(out))
    }

    pub(super) fn names(&self, room: &Path) -> bool {
        let path = room.to_string_lossy();
        self.0.iter().any(|body| body.match_indices(path.as_ref()).any(|(i, _)| {
            body[i + path.len()..].chars().next().is_none_or(|c| c.is_whitespace() || "/\"';:),|&".contains(c))
        }))
    }
}
