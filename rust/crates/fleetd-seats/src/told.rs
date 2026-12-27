//! WHAT A SEAT ON ANOTHER COMPUTER SAYS OF ITSELF. Every other sign of a seat is read off a file or a process of this box,
//! and a guest ([`crate::guest`]) has none here, so its signs all read unknown. Its gate takes the facts it tells (the
//! door's "facts" call), checks their form and keeps the last one beside the gate file, `SEAT.facts.json`; this is the
//! one reader of it. Nothing of its computer is read from here.
//!
//! A told fact is good for `seats.told_fresh_s` after it was told (the file's own time, which the gate writes on every
//! call). Older, it is said as "last told H:MM" and no sign is green.

use serde_json::{Map, Value};
use std::path::Path;

pub const FRESH_KEY: &str = "seats.told_fresh_s";
const FRESH_DEFAULT_S: f64 = 600.0;
pub const SILENT_KEY: &str = "seats.guest_silent_s";
/// About two of the longest calls the gate holds open (its "wait", 1500 s), which it logs only when they end.
const SILENT_DEFAULT_S: f64 = 3000.0;
/// The one sign a silent guest gets: the roster's row and the dots pass (crate::seatdots) name it so.
pub const SILENT_SIGN: &str = "silent";
/// The one fault of a guest whose skills and work rules are not the ones sent today (crate::guest::culture_of).
pub const CULTURE_SIGN: &str = "culture";
/// The gate takes at most 2 KB; a longer file is not one it wrote.
const MAX_BYTES: usize = 4096;

/// The last facts a guest told, and how old they are.
pub struct Told {
    at: i64,
    pub age_s: u64,
    pub fresh: bool,
    doc: Map<String, Value>,
}

/// One sign as the told facts give it: the roster's dot key, its verdict word and its words.
pub struct Sign {
    pub key: &'static str,
    pub verdict: &'static str,
    pub reading: String,
}

/// A guest nothing has come from: since when, and whether its session said it ended.
pub enum Quiet {
    /// It told and asked nothing for longer than `seats.guest_silent_s`: its keeper hears of it.
    Silent(i64),
    /// Its last word was that its session is over ("state": "asleep"): a computer switched off is no fault.
    Asleep(i64),
}

impl Quiet {
    /// "silent since 2:05 PM", "asleep since 2:05 PM".
    pub fn words(&self) -> String {
        let (word, at) = match self {
            Quiet::Silent(at) => ("silent", at),
            Quiet::Asleep(at) => ("asleep", at),
        };
        format!("{word} since {}", fleetd_infra::time::Zone::local().clock_12h(*at))
    }
}

fn written(path: &Path) -> Option<f64> {
    let at = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Whether guest `seat` is silent or asleep, by the files its own calls write: the gate's log (one line a call) and the
/// facts it told; a guest that never called counts from the day it was let in. None: it spoke lately, or it has no gate.
pub fn quiet(global_dir: &Path, seat: &str, now: f64) -> Option<Quiet> {
    let name = seat.to_ascii_lowercase();
    if !crate::lifecycle::valid_seat_name(&name) {
        return None;
    }
    let gate = crate::guest::gate_file(global_dir, &name);
    let let_in = written(&gate)?;
    let told = read(global_dir, &name, now).ok().flatten();
    let last = [written(&gate.with_extension("log")), told.as_ref().map(|t| t.at as f64)].into_iter().flatten().fold(let_in, f64::max);
    // The facts call is logged right after its file is written; any later call is a new session's.
    if let Some(told) = told.filter(|t| t.word("state") == Some("asleep") && last <= t.at as f64 + 5.0) {
        return Some(Quiet::Asleep(told.at - told.number("since").unwrap_or(0) as i64));
    }
    let limit = crate::duty::settings::read_setting(global_dir, SILENT_KEY).and_then(|v| v.as_f64()).unwrap_or(SILENT_DEFAULT_S);
    (limit > 0.0 && now - last > limit).then_some(Quiet::Silent(last as i64))
}

/// The computer guest `seat` runs on, as its gate file names it; None: no guest, or its gate names none.
pub fn machine(global_dir: &Path, seat: &str) -> Option<String> {
    let name = seat.to_ascii_lowercase();
    crate::lifecycle::valid_seat_name(&name).then_some(())?;
    crate::duty::gate_node(global_dir, &[&name]).ok().flatten()
}

/// Who let guest `seat` in, where its gate file says.
pub(crate) fn added_by(global_dir: &Path, seat: &str) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(&crate::guest::gate_file(global_dir, &seat.to_ascii_lowercase())).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.get("by")?.as_str().map(str::to_owned)
}

/// The keeper of members: the seat the holders table names for `layer:members` (the duty words of
/// `incidents.board_owners`, `fleetd_bones::holder::Holders`). None: nobody is named.
pub(crate) fn members_holder(global_dir: &Path, now: f64) -> Option<String> {
    // fail-open-allow: a settings file that does not read names no holder, and the next in line stands
    let doc: Map<String, Value> = serde_json::from_slice(&fleetd_infra::fs::read_regular(&global_dir.join("settings.json")).ok()?).ok()?;
    fleetd_bones::holder::Holders::read(&doc, now).named("layer:members").map(str::to_owned)
}

/// What `seat` told last: `Ok(None)` when it has told nothing, `Err` naming why what it told did not read.
pub fn read(global_dir: &Path, seat: &str, now: f64) -> Result<Option<Told>, String> {
    let name = seat.to_ascii_lowercase();
    if !crate::lifecycle::valid_seat_name(&name) {
        return Ok(None);
    }
    let path = crate::guest::gate_file(global_dir, &name).with_file_name(format!("{name}.facts.json"));
    let unread = |why: String| format!("what it told did not read ({why})");
    let at = match std::fs::metadata(&path).and_then(|m| m.modified()) {
        Ok(at) => at.duration_since(std::time::UNIX_EPOCH).map_err(|e| unread(e.to_string()))?.as_secs_f64(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unread(e.to_string())),
    };
    let bytes = fleetd_infra::fs::read_regular(&path).map_err(|e| unread(e.to_string()))?;
    let doc = (bytes.len() <= MAX_BYTES).then(|| serde_json::from_slice::<Value>(&bytes).ok()).flatten();
    let Some(Value::Object(doc)) = doc.filter(|d| d["v"] == 1) else {
        return Err(unread("not a version 1 record of at most 4 KB".into()));
    };
    let fresh_s = crate::duty::settings::read_setting(global_dir, FRESH_KEY).and_then(|v| v.as_f64()).unwrap_or(FRESH_DEFAULT_S);
    let age = (now - at).max(0.0);
    Ok(Some(Told { at: at as i64, age_s: age as u64, fresh: age < fresh_s, doc }))
}

impl Told {
    /// A word it told: a short plain one, or none. It goes onto a page.
    pub fn word(&self, key: &str) -> Option<&str> {
        self.doc.get(key)?.as_str().filter(|w| {
            (1..=64).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        })
    }

    pub fn number(&self, key: &str) -> Option<u64> {
        self.doc.get(key)?.as_u64()
    }

    /// When it told: "told 2m ago" while that holds, else "last told 2:05 PM".
    pub fn when(&self) -> String {
        if self.fresh {
            format!("told {} ago", fleetd_infra::time::age_m_hm(self.age_s as f64))
        } else {
            format!("last told {}", fleetd_infra::time::Zone::local().clock_12h(self.at))
        }
    }

    /// Its own state, program and model, as one note beside its name.
    pub fn note(&self) -> String {
        let mut said = Vec::new();
        if let Some(state) = self.word("state") {
            // The state has lasted as long as it said, and since then.
            let lasted = self.number("since").map(|s| fleetd_infra::time::age_m_hm(s.saturating_add(self.age_s) as f64));
            said.push(match lasted {
                Some(lasted) if self.fresh => format!("{state} for {lasted}"),
                _ => state.to_owned(),
            });
        }
        if let Some(harness) = self.word("harness") {
            said.push(format!("{harness} {}", self.word("harness_version").unwrap_or_default()).trim_end().to_owned());
        }
        said.extend(self.word("model").map(str::to_owned));
        said.extend(self.number("context_pct").filter(|p| *p <= 100).map(|p| format!("context {p}%")));
        format!("{} ({})", if said.is_empty() { "nothing of its state".to_owned() } else { said.join(", ") }, self.when())
    }

    /// The signs its facts speak to. A field it left out gives no sign. Told too long ago, every sign says when and
    /// none is judged. `ours` is the bundle a guest is sent today ([`crate::guest::culture_of`]).
    pub fn signs(&self, ours: &Result<(String, usize), String>) -> Vec<Sign> {
        let mut signs = Vec::new();
        let mut sign = |key, verdict, reading: String| {
            signs.push(if self.fresh {
                Sign { key, verdict, reading: format!("{reading} (it says so itself, {} min ago)", self.age_s / 60) }
            } else {
                Sign { key, verdict: "unknown", reading: format!("{}: {reading}", self.when()) }
            });
        };
        if let Some(hooks) = self.word("hooks") {
            let last = self.number("hooks_last_s").map(|s| format!(", last answer {} ago", fleetd_infra::time::age_m_hm(s.saturating_add(self.age_s) as f64))).unwrap_or_default();
            match hooks {
                "ok" => sign("hooks", "trusted", format!("its hooks answer{last}")),
                "silent" => sign("hooks", "partial", format!("its hooks are silent{last}")),
                "off" => sign("hooks", "disagree", "its hooks are off".to_owned()),
                _ => {}
            }
        }
        // The bundle of skills and work rules it has open, by the digest the door's "culture" call gave with it.
        // It tells the digest and a count, no names, so a difference can name no skill.
        if let Some(digest) = self.word("culture") {
            let short = |d: &str| d.chars().take(8).collect::<String>();
            let held = match self.number("skills") {
                Some(n) => format!("bundle {} with {n} skills", short(digest)),
                None => format!("bundle {}", short(digest)),
            };
            match ours {
                Ok((now, _)) if now == digest => {
                    sign("rules", "trusted", format!("holds today's work rules, {held}"));
                    sign("skills", "trusted", format!("holds today's skills, {held}"));
                }
                Ok((now, n)) => {
                    let said = format!("it holds {held}; today's is {} with {n} skills", short(now));
                    sign("rules", "partial", said.clone());
                    sign("skills", "partial", said);
                }
                Err(why) => {
                    sign("rules", "trusted", format!("holds the work rules of {held}"));
                    sign("skills", "unknown", format!("{held}, not compared: {why}"));
                }
            }
        }
        if let Some(helpers) = self.number("helpers") {
            sign("lanes", "ok", format!("{helpers} helper{} running there", if helpers == 1 { "" } else { "s" }));
        }
        match self.word("wake") {
            Some("armed") => sign("beacon", "covered", "its wait for a row stands".to_owned()),
            Some("off") => sign("beacon", "partial", "no wait stands: a row waits for its next session".to_owned()),
            _ => {}
        }
        signs
    }
}
