//! `push BRANCH`: a branch that comes as a git bundle on stdin, for a guest that cannot reach the project's remote. It goes into
//! the gate's own clone as SEAT/BRANCH and nowhere else: nothing is checked out, no hook runs, and the project's own refs stay.

use super::{work, Gate, Reply};
use crate::duty::settings::setting_or_shipped;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The most one push brings, in megabytes. A day brings at most [DAY] times that.
pub const PUSH_KEY: &str = "seats.guest_push_mb";
const DAY: u64 = 8;
const DAY_S: u64 = 86_400;
const HEADER: u64 = 1 << 20;
/// The first git whose fetch checks the objects of a bundle.
const GIT: (u32, u32) = (2, 46);

/// Removes the bundle on every way out.
pub(super) struct Landed<'a>(pub(super) &'a Path);
impl Drop for Landed<'_> {
    fn drop(&mut self) {
        drop(std::fs::remove_file(self.0)); // fail-open-allow: the next push writes over it
    }
}

/// Whether the bundle holds refs/heads/NAME whole. One with a filter leaves objects out and would pass as whole.
fn header(file: &Path, name: &str) -> Result<(), String> {
    let kept = File::open(file).map_err(|e| format!("the bundle did not read ({e})"))?; // fail-open-allow: the error goes out with ?, and refuses
    // The header ends at its first empty line, and it is text; what follows it is not.
    let mut lines = BufReader::new(kept.take(HEADER)).split(b'\n').map(|l| l.map_err(|e| e.to_string()).and_then(|l| String::from_utf8(l).map_err(|e| e.to_string())));
    let first = lines.next().and_then(Result::ok); // fail-open-allow: a first line that does not read refuses
    if !matches!(first.as_deref(), Some("# v2 git bundle" | "# v3 git bundle")) {
        return Err("stdin holds no git bundle; make it with: git bundle create - BRANCH".into());
    }
    let (mut found, mut ended) = (false, false);
    for line in lines {
        let line = line.map_err(|why| format!("the bundle's header did not read ({why})"))?;
        if line.is_empty() {
            ended = true;
            break;
        }
        if line.starts_with('@') && line != "@object-format=sha1" {
            return Err("a bundle with a filter or another object format is not taken".into());
        }
        found |= line.split_once(' ').is_some_and(|(_, at)| at.strip_prefix("refs/heads/") == Some(name));
    }
    // What lies past the part read here is unread: a filter could stand there.
    if !ended {
        return Err("the bundle's header does not end within 1 MB".into());
    }
    if found { Ok(()) } else { Err(format!("the bundle holds no branch {name}")) }
}

fn new_enough(said: &str) -> bool {
    let mut parts = said.trim().trim_start_matches("git version ").split('.').map_while(|p| p.parse::<u32>().ok());
    matches!((parts.next(), parts.next()), (Some(major), Some(minor)) if (major, minor) >= GIT)
}

impl Gate {
    pub(super) fn push(&self, name: &str, stdin: &mut dyn Read) -> Result<Reply, String> {
        let name = work::branch(name)?;
        let own = self.own_name(name);
        let (clone, _held) = self.clone_of()?;
        if !new_enough(&self.git(&clone, &["version"], super::LIMIT)?.1) {
            return Err(format!("the git of this machine does not check what a bundle holds; it takes git {}.{} or newer", GIT.0, GIT.1));
        }
        let cap = setting_or_shipped(&self.global, PUSH_KEY)?.as_u64().ok_or(format!("{PUSH_KEY} does not read"))? << 20;
        let (now, book) = (fleetd_infra::time::now_epoch() as u64, self.base.with_extension("pushed"));
        let mut day: Vec<(u64, u64)> = String::from_utf8_lossy(&read_regular(&book).unwrap_or_default()).lines() // fail-open-allow: no note yet, nothing pushed yet
            .filter_map(|l| l.split_once(' ')).filter_map(|(at, n)| Some((at.parse().ok()?, n.parse().ok()?))).filter(|(at, _)| at + DAY_S > now).collect();
        if day.iter().map(|(_, n)| n).sum::<u64>() >= DAY * cap {
            return Err(format!("this seat pushed {} MB in a day already; ask again tomorrow", DAY * (cap >> 20)));
        }
        let path = self.base.with_extension("bundle");
        let _gone = Landed(&path);
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path).map_err(|e| format!("the bundle was not kept ({e})"))?; // fail-open-allow: a write, never a read; its error goes out with ?
        let size = std::io::copy(&mut stdin.take(cap + 1), &mut file).and_then(|n| file.flush().map(|()| n)).map_err(|e| format!("the bundle did not arrive ({e})"))?;
        day.push((now, size.min(cap)));
        let note: String = day.iter().map(|(at, n)| format!("{at} {n}\n")).collect();
        replace_atomic(&book, note.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        if size > cap {
            return Err(format!("a bundle is at most {} MB ({PUSH_KEY})", cap >> 20));
        }
        header(&path, name)?;
        // The bundle leaves out what the project's trunk has; so the trunk comes first, from the project's own remote.
        // A remote that does not answer now may have answered before: git says below what is missing, if anything is.
        let declared = self.git(self.cwd.as_ref(), &["config", "--get", "fab.trunkRef"], super::LIMIT)?.1;
        let trunk = declared.strip_prefix("refs/heads/").and_then(|name| work::branch(name).ok()).map_or("HEAD".to_owned(), |name| format!("refs/heads/{name}"));
        self.git(&clone, &["fetch", "-q", "--no-tags", "--no-recurse-submodules", "origin", &format!("+{trunk}:refs/remotes/origin/trunk")], work::FETCH)?;
        let bundle = path.to_str().ok_or("the gate's folder is not valid UTF-8")?;
        let refs = format!("+refs/heads/{name}:refs/heads/{own}");
        let (code, _, why) = self.git_said(&clone, &["-c", "fetch.fsckObjects=true", "fetch", "-q", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head", "--", bundle, &refs], work::FETCH)?;
        if code != 0 {
            let why = why.replace(bundle, "the bundle").replace(clone.to_str().unwrap_or("?"), "the clone");
            return Err(format!("git did not take it: {}", why.trim().chars().take(600).collect::<String>()));
        }
        let commit = self.git(&clone, &["rev-parse", "--verify", &format!("refs/heads/{own}^{{commit}}")], super::LIMIT)?.1;
        // Who sees the branch after a push: only this gate's clone. Its folder is named from the fleet home on ($FLEET_HOME/...),
        // never as the host's whole path, so the line an agent on the hub reads holds no path of this machine.
        let gates = super::gates_dir(&self.global);
        let fleet = gates.ancestors().nth(2).unwrap_or(self.global.as_path());
        let shown = clone.strip_prefix(fleet).ok().map(|rest| format!("git fetch $FLEET_HOME/{} refs/heads/{own}", rest.display()));
        let see = match shown {
            Some(fetch) => format!("Nobody else sees it yet: land it yourself with land {name}. To show it before that, name this to an agent on the hub: {fetch}."),
            None => format!("Nobody else sees it yet: land it yourself with land {name}."), // fail-open-allow: the folder does not read from the fleet home; the line that matters stands
        };
        Ok(Reply::said(0, format!("{own} at {commit}\ntest {name} and land {name} take it from here. Nothing of the project changed.\n{see}\n")))
    }

    /// The one name a branch of this seat has in the gate's clone, with or without the seat before it.
    pub(super) fn own_name(&self, name: &str) -> String {
        format!("{}/{}", self.seat, name.strip_prefix(self.seat.as_str()).and_then(|n| n.strip_prefix('/')).unwrap_or(name))
    }
}
