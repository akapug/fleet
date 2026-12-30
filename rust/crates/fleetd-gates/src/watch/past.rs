//! A push past the landing engine: told once in the project's room, with the seats whose paths it touches.
//!
//! The engine follows main itself and writes a row for each commit others pushed, under the commit's own name instead of a
//! change's (fleetd-land enter.rs, `write_down`). Its own landings, undos and take-outs name their change. So the log answers,
//! and no second reader of git stands beside it. Where the engine or its log does not answer, `land-still` and
//! `fleet q lands` say so.

use super::stand::Watch;
use fleetd_land::heads::PastPush;
use std::collections::BTreeMap;
use std::path::Path;

/// Without a mark a project's rows count from so long ago: a change of the release falls into it.
const FIRST_LOOK_MS: u64 = 3_600_000;
const COMMITS: usize = 12;
const PATHS: usize = 8;

type MarksRead = (BTreeMap<String, u64>, Option<Vec<u8>>);

/// By project: the time of the newest row that was told, plus the raw bytes read so unchanged ticks skip re-reading.
fn marks(at: &Path) -> Result<MarksRead, String> {
    match std::fs::read(at) { // fail-open-allow: every error but "not there" goes out
        Ok(text) => {
            let parsed = serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", at.display()))?;
            Ok((parsed, Some(text)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((BTreeMap::new(), None)),
        Err(e) => Err(format!("{}: {e}", at.display())),
    }
}

/// Tells what is newer than each project's mark and moves the mark once the room has it.
pub(super) fn tell(at: &Path, all: &[(String, Vec<PastPush>)], seats: &[(String, String)], now_ms: u64, post: &dyn Fn(&str, &str, &str) -> Result<(), String>) -> Result<(), String> {
    let (mut marks, existing_bytes) = marks(at).map_err(|e| format!("pushes past the landing systems UNKNOWN: {e}"))?;
    let mut failed = Vec::new();
    for (project, pushes) in all {
        let mark = *marks.entry(project.clone()).or_insert(now_ms.saturating_sub(FIRST_LOOK_MS));
        let new: Vec<&PastPush> = pushes.iter().filter(|p| p.at_ms > mark).collect();
        let (Some(first), Some(last)) = (new.first(), new.last()) else { continue };
        let mut text: String = owners_of(new.iter().flat_map(|p| &p.paths), seats).iter().map(|seat| format!("@{seat} ")).collect();
        text += &format!("UNKNOWN: {} commit(s) on main of {project} came past fleet land enter:", new.len());
        for p in new.iter().take(COMMITS) {
            let paths: Vec<&str> = p.paths.iter().take(PATHS).map(String::as_str).collect();
            text += &format!(" {} by {} ({} files: {});", &p.commit[..12.min(p.commit.len())], p.author, p.paths.len(), paths.join(" ")).replace('@', "(at)");
        }
        match post(project, &text, &format!("land-past/{project}/{}/{}", first.commit, last.commit)) {
            Ok(()) => drop(marks.insert(project.clone(), last.at_ms)),
            Err(why) => failed.push(format!("{project}: {why}")),
        }
    }
    let text = serde_json::to_vec(&marks).map_err(|e| e.to_string())?;
    if existing_bytes.as_ref() != Some(&text) {
        fleetd_infra::fs::replace_atomic(at, &text, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", at.display()))?;
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("nobody was told of a push past the landing system: {}", failed.join("; "))) }
}

impl Watch {
    pub(super) fn tell_past(&self, all: &[(String, Vec<PastPush>)], now_ms: u64) -> Result<(), String> {
        let conf = self.conf.now();
        if !conf.main_watch_enabled {
            return Ok(());
        }
        let home = &self.binds.fleet_home;
        tell(&home.join("_global/land.past.json"), all, &conf.main_watch_seat_paths, now_ms, &|project, text, key| {
            // Where people keep main every commit comes by their hand, and that is no alarm.
            if crate::land::kept_main::keeps(home, &self.binds.fab_home, project).unwrap_or(false) { // fail-open-allow: unread, the room is told as before
                return Ok(());
            }
            let door = self.room.as_ref().ok_or("this front has no way into a room")?;
            door.post(&crate::land::stand::room_of(home, &self.binds.fab_home, project)?, text, key)
        })
    }
}

/// `fnmatch.fnmatchcase`: `*` any run (slashes included), `?` one character, `[...]` a set (`!` negates).
fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    fn set(p: &[char], c: char) -> Option<(bool, usize)> {
        let mut i = 1;
        let neg = p.get(i) == Some(&'!');
        if neg {
            i += 1;
        }
        let first = i;
        let mut hit = false;
        while i < p.len() && (p[i] != ']' || i == first) {
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                hit |= p[i] <= c && c <= p[i + 2];
                i += 3;
            } else {
                hit |= p[i] == c;
                i += 1;
            }
        }
        (i < p.len()).then_some((hit != neg, i + 1))
    }
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|k| go(&p[1..], &t[k..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some('[') => match (t.first(), set(p, t.first().copied().unwrap_or('\0'))) {
                (Some(_), Some((true, n))) => go(&p[n..], &t[1..]),
                (Some(c), None) => *c == '[' && go(&p[1..], &t[1..]),
                _ => false,
            },
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

/// The seats (in `main_watch.seat_paths` order) owning any of `paths`.
fn owners_of<'a>(paths: impl Iterator<Item = &'a String> + Clone, seat_paths: &[(String, String)]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for (seat, g) in seat_paths {
        if !out.contains(&seat.as_str()) && paths.clone().any(|p| glob_match(g, p)) {
            out.push(seat);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_land::log::{Entry, Event};
    use serde_json::json;
    use std::cell::RefCell;

    fn row(seq: u64, change: Option<&str>, undoes: Option<&str>) -> Entry {
        let commit = format!("{seq:040x}");
        let landed = json!({"landed": {"change": change.unwrap_or(&commit), "author": "ann@x", "place": {"commit": commit, "tree": commit, "parent": commit},
            "touched": {"paths": ["rust/crates/front/src/a.rs"], "parts": []}, "asked_at_ms": 0, "undoes": undoes}});
        Entry::new(seq, 10_000_000 + seq, serde_json::from_value(landed).unwrap())
    }

    fn pushes_from(rows: &[Entry]) -> Vec<PastPush> {
        let (mut begun, mut out) = (false, Vec::new());
        for row in rows {
            let Event::Landed(l) = &row.event else { continue };
            if std::mem::replace(&mut begun, true) && l.undoes.is_none() && l.change.0 == l.place.commit.as_str() {
                let paths = l.touched.paths.iter().map(ToString::to_string).collect();
                out.push(PastPush { at_ms: row.at_ms, commit: l.place.commit.to_string(), author: l.author.clone(), paths });
            }
        }
        out
    }

    /// danger
    #[test]
    fn a_push_past_the_engine_is_told_once_and_its_own_steps_never() {
        let dir = std::env::temp_dir().join(format!("g5-past-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = dir.join("land.past.json");
        let _ = std::fs::remove_file(&at);
        let said = RefCell::new(Vec::new());
        let up = std::cell::Cell::new(false);
        let post = |project: &str, text: &str, _: &str| {
            up.get().then(|| said.borrow_mut().push((project.to_owned(), text.to_owned()))).ok_or_else(|| "room down".to_owned())
        };
        let seats = [("front".to_owned(), "rust/crates/front/**".to_owned())];
        // The start, ten landings, an undo: silent. A process that starts again reads the log from its beginning.
        let mut rows = vec![row(1, None, None)];
        rows.extend((2..12).map(|n| row(n, Some("lane/x"), None)));
        rows.push(row(12, Some("lane/x~2"), Some("lane/x")));
        let look = |rows: &[Entry]| tell(&at, &[("other".to_owned(), pushes_from(rows))], &seats, 10_000_100, &post);
        look(&rows).unwrap();
        rows.push(row(13, None, None));
        assert!(look(&rows).unwrap_err().contains("room down"));
        up.set(true);
        look(&rows).unwrap();
        look(&rows).unwrap();
        let told = said.borrow().clone();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].0 == "other" && told[0].1.starts_with("@front UNKNOWN: 1 commit(s)") && !told[0].1.contains("ann@"), "{told:?}");
        std::fs::write(&at, "{").unwrap();
        assert!(look(&rows).unwrap_err().contains("UNKNOWN"));
        assert_eq!(said.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_seat_glob_takes_its_own_paths_only() {
        assert!(glob_match("rust/crates/fleetd-front/**", "rust/crates/fleetd-front/src/a/b.rs"));
        assert!(!glob_match("rust/crates/fleetd-front/**", "rust/crates/fleetd-fab/src/a.rs"));
    }
}
