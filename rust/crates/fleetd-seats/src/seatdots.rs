//! It is the harness pass's other half and runs in the same look (`bones.seat_harness.look_s`), off the clock. A look reads the
//! dots once, from the page's own evaluator (fleetd-console seat_card, bound by the front through [`SeatsDuty::with_dots`]):
//! one evaluator, so the pass and the page never answer differently. Each bad dot of a seat at work gets its remedy, what a
//! start of that seat would write there, and the dots are read again. A dot still bad after `bones.seat_harness.max_asks`
//! tries is paged ONCE; the page is not said again until the dot has been green at a look.
//!
//! Remedies: hooks and mcps, the start's own home writer ([`crate::seathooks::ensure_for_seat`], `ensure_opencode`); rules, the
//! start's guide render; skills, the skills link sync over that one home. The waiter is re-armed by the beacon keeper's own
//! pass (fleetd-chat beaconpass), so this one only looks again. A face is the seat's own to invent: the seat is asked for it
//! once, with the command. Every other dot is a person's (a login, a folder, a seat name no command takes): two looks, then
//! the page. The harness dot is the other half's, which asks and pages by itself.
//!
//! A RED dot is listed for every seat gate 10's culture reading counts ([`LIVE_SEAT_STATES`], which that reading uses too), so
//! the gate and this pass never go over two lists: a resting, frozen or cut off seat's files are written again like any
//! other's. A red harness dot is listed and left to the harness half to ask and page. A yellow dot is acted on only for a
//! seat at work ([`AT_WORK`]), and not when marked `standing`, a fact nobody is to act on (a name its owner has yet to
//! rename, a program with no hooks). A seat that does not run is left alone.
//! `seats.dot_remedies` off: nothing is written and nobody is paged; the page still shows every dot.

use crate::bodies::{keep_record, num, on, read_record, words, Emitted, Pass, Seams};
use crate::harnessver::{LOOK_KEY, MAX_ASKS_KEY};
use crate::SeatsDuty;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The record this pass keeps under `<fleet global>/.state/`: each bad dot's tries, its last remedy and its page.
pub const RECORD: &str = "seat-dots.json";
/// The event every remedy and page is filed as.
pub const EVENT: &str = "seat.dot";
/// The act's switch.
pub const ENABLED_KEY: &str = "seats.dot_remedies";
pub const UNREAD_TELL_KEY: &str = "seats.dot_unread_tell";
/// Who hears of a dot, or a stale binary, that its remedy did not move.
pub const PAGE_SEAT_KEY: &str = "bones.seat_harness.page_seat";
/// How a seat with no face gets one.
const FACE_COMMAND: &str = "`fleet seat face <glyph>`";
/// The states of a live seat: gate 10's culture reading fails on a red trait of any of these, so this pass lists each.
pub const LIVE_SEAT_STATES: [&str; 8] = ["Listening", "Working", "Paused", "Unattended", "Frozen", "Not listening", "Stuck", "Cut off"];
/// The states of a seat at work. Paused, Frozen and Cut off are a rest or a wall; every other state is a seat that does not run.
pub const AT_WORK: [&str; 5] = ["Listening", "Working", "Unattended", "Not listening", "Stuck"];

/// One seat as the Agents page draws it: its state, and each dot as `{"color", "detail"}`, with `"standing": true` on a yellow
/// one nobody is to act on.
#[derive(Clone, Debug)]
pub struct SeatDots {
    pub seat: String,
    pub state: String,
    pub dots: Map<String, Value>,
}

/// Every seat's dots, read now.
pub type DotsFn = Arc<dyn Fn() -> Result<Vec<SeatDots>, String> + Send + Sync>;

/// The seat a stuck dot or a stuck stale binary is paged to: its own setting, else the estate's lead, else the trunk keeper's
/// escalation seat.
fn page_seat(s: &crate::bodies::Setting) -> Option<String> {
    crate::relaunchwatch::escalation_seat(s, &[PAGE_SEAT_KEY])
}

/// One [ACT] row to that seat, under `key`, which says it once: who was paged, or why nobody was.
pub(crate) fn page(seams: &Seams, said: &str, key: &str) -> Result<String, String> {
    let (Some(tell), Some(to)) = (&seams.tell, page_seat(&seams.setting)) else {
        return Err(format!("no page target ({PAGE_SEAT_KEY}, seats.integrator_seat, tasks.trunk_keeper.escalation_seat) or no delivery is bound"));
    };
    tell(&to, &format!("[ACT] @{to} {said}"), key).map_err(|e| format!("page to {to} not delivered ({e})"))?;
    Ok(to)
}

/// One [FYI] row to that seat when a paged dot returns to green, under `key`.
pub(crate) fn tell_recovered(seams: &Seams, said: &str, key: &str) -> Result<String, String> {
    let (Some(tell), Some(to)) = (&seams.tell, page_seat(&seams.setting)) else {
        return Err(format!("no page target ({PAGE_SEAT_KEY}, seats.integrator_seat, tasks.trunk_keeper.escalation_seat) or no delivery is bound"));
    };
    tell(&to, &format!("[FYI] @{to} {said}"), key).map_err(|e| format!("recovery to {to} not delivered ({e})"))?;
    Ok(to)
}

pub struct Watch {
    duty: Arc<SeatsDuty>,
    seams: Seams,
    why: Option<String>,
}

/// What a look reads of one non-green dot. Under `UNREAD_TELL_KEY`, a cell whose reader could not read it (unknown, grey
/// or empty color, not marked standing) is also tracked as `unreadable: true` without running file-writing remedies.
struct Bad {
    seat: String,
    dot: String,
    color: String,
    detail: String,
    unreadable: bool,
}

/// A previously-paged dot that returned to green on a live seat.
struct Recovered {
    key: String,
    seat: String,
    dot: String,
    detail: String,
    paged: f64,
}

fn badge_color(badge: &Value) -> String {
    badge
        .get("color")
        .and_then(Value::as_str)
        .or_else(|| badge.get("dot").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn badge_detail(badge: &Value) -> String {
    badge
        .get("detail")
        .and_then(Value::as_str)
        .or_else(|| badge.get("reading").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("not read")
        .to_owned()
}

fn is_green_color(color: &str) -> bool {
    matches!(color, "green" | "ok")
}

fn is_unreadable_color(color: &str) -> bool {
    !matches!(color, "green" | "ok" | "red" | "bad" | "yellow" | "warn")
}

fn bad_dots(rows: &[SeatDots], unread_tell: bool) -> BTreeMap<String, Bad> {
    let mut out = BTreeMap::new();
    for row in rows.iter().filter(|r| LIVE_SEAT_STATES.contains(&r.state.as_str())) {
        let at_work = AT_WORK.contains(&row.state.as_str());
        for (dot, badge) in &row.dots {
            let color = badge_color(badge);
            let standing = badge.get("standing") == Some(&json!(true));
            let red = color == "red" || color == "bad";
            let asked = at_work && dot != "harness" && (color == "yellow" || color == "warn") && !standing;
            let unreadable = unread_tell && at_work && !standing && is_unreadable_color(&color);
            if !red && !asked && !unreadable {
                continue;
            }
            let shown_color = if color.is_empty() { "unknown".to_owned() } else { color };
            let detail = if unreadable {
                badge_detail(badge)
            } else {
                badge.get("detail").and_then(Value::as_str).unwrap_or("").to_owned()
            };
            out.insert(format!("{}/{dot}", row.seat), Bad { seat: row.seat.clone(), dot: dot.clone(), color: shown_color, detail, unreadable });
        }
    }
    out
}

impl Watch {
    pub fn new(duty: Arc<SeatsDuty>, seams: Seams) -> Self {
        Self { duty, seams, why: None }
    }

    fn look(&mut self, read: &DotsFn, now: f64) -> Result<Vec<Emitted>, String> {
        let s = self.seams.setting.clone();
        let (tries, look_s) = (num(&s, MAX_ASKS_KEY, 2.0).max(1.0) as u64, num(&s, LOOK_KEY, 900.0));
        let unread_tell = on(&s, UNREAD_TELL_KEY);
        let path = self.duty.fleet_global().join(".state").join(RECORD);
        let mut book: Map<String, Value> = match read_record(&path).map_err(|e| format!("{RECORD} {e}"))? {
            None => Map::new(),
            Some(doc) => doc.get("dots").and_then(Value::as_object).cloned().ok_or_else(|| format!("{RECORD} is not a seat-dots record"))?,
        };
        let mut out = Vec::new();
        match self.duty.keep_face_names() {
            Ok(moved) => out.extend(moved.into_iter().map(|(seat, said)| (EVENT.to_owned(), format!("{seat}/face"), json!({"seat": seat, "dot": "face", "action": "remedy", "said": said})))),
            Err(why) => self.why = Some(format!("the faces' names were not checked: {why}")),
        }
        let rows = read()?;
        let mut bad = bad_dots(&rows, unread_tell);
        // A dot that is good again ends its count. Under `UNREAD_TELL_KEY`, a previously-paged dot that returns to green
        // on a live seat is told once before leaving the book. A dot that was not looked at keeps its own: a seat that
        // does not run, and the yellow/unreadable dot of a seat at rest.
        let keep_entry = |key: &String, e: &Value| {
            bad.contains_key(key)
                || rows.iter().any(|r| {
                    e["seat"] == json!(r.seat)
                        && (!LIVE_SEAT_STATES.contains(&r.state.as_str())
                            || (e["color"] != json!("red") && e["color"] != json!("bad") && !AT_WORK.contains(&r.state.as_str())))
                })
        };
        let mut recovered: Vec<Recovered> = Vec::new();
        if unread_tell {
            for (key, e) in &book {
                if keep_entry(key, e) {
                    continue;
                }
                let Some(paged) = e["paged"].as_f64() else { continue };
                let (Some(seat), Some(dot)) = (e["seat"].as_str(), e["dot"].as_str()) else { continue };
                let Some(row) = rows.iter().find(|r| r.seat == seat) else { continue };
                if e["color"] != json!("red") && e["color"] != json!("bad") && self.at_rest(seat, now) {
                    continue;
                }
                let Some(badge) = row.dots.get(dot) else { continue };
                let color = badge_color(badge);
                if is_green_color(&color) || badge.get("standing") == Some(&json!(true)) {
                    recovered.push(Recovered {
                        key: key.clone(),
                        seat: seat.to_owned(),
                        dot: dot.to_owned(),
                        detail: badge_detail(badge),
                        paged,
                    });
                }
            }
        }
        let mut retry_recovery: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if !recovered.is_empty() {
            match self.page_recovered(&recovered) {
                Ok(to) => {
                    for dot in &recovered {
                        out.push((EVENT.to_owned(), dot.key.clone(), json!({"seat": dot.seat, "dot": dot.dot, "action": "recovered", "color": "green", "detail": dot.detail, "to": to})));
                    }
                }
                Err(why) => {
                    self.why = Some(why);
                    retry_recovery.extend(recovered.into_iter().map(|d| d.key));
                }
            }
        }
        book.retain(|key, e| keep_entry(key, e) || retry_recovery.contains(key));

        let mut acted = false;
        for (key, dot) in &bad {
            if dot.color != "red" && dot.color != "bad" && self.at_rest(&dot.seat, now) {
                continue;
            }
            let entry = book.entry(key.clone()).or_insert_with(|| json!({"seat": dot.seat, "dot": dot.dot, "since": now, "tries": 0}));
            entry["color"] = json!(dot.color);
            entry["detail"] = json!(dot.detail);
            let tried = entry["tries"].as_u64().unwrap_or(0);
            // A front that restarts looks at once: two looks close together are one try.
            let fresh = entry["at"].as_f64().is_some_and(|at| now - at < look_s / 2.0);
            if !entry["paged"].is_null() || tried >= tries || fresh {
                continue;
            }
            let (wrote, said) = if dot.unreadable {
                (false, "the cell could not be read; looked again without writing".into())
            } else {
                self.remedy(&dot.seat, &dot.dot, tried == 0)
            };
            acted |= wrote;
            entry["tries"] = json!(tried + 1);
            entry["at"] = json!(now);
            entry["said"] = json!(said);
            out.push((EVENT.to_owned(), key.clone(), json!({"seat": dot.seat, "dot": dot.dot, "action": if wrote { "remedy" } else { "look" },
                "color": dot.color, "detail": dot.detail, "try": tried + 1, "said": said})));
        }
        if acted {
            match read() {
                Ok(rows) => bad = bad_dots(&rows, unread_tell),
                Err(why) => self.why = Some(format!("the dots did not read after the remedies: {why}")),
            }
        }
        let stuck: Vec<&Bad> = bad.iter().filter(|(key, dot)| {
            (dot.dot != "harness" || dot.unreadable)
                && book.get(*key).is_some_and(|e| e["paged"].is_null() && e["tries"].as_u64().unwrap_or(0) >= tries)
        }).map(|(_, dot)| dot).collect();
        if !stuck.is_empty() {
            match self.page(&stuck, &book, tries) {
                Ok(to) => for dot in &stuck {
                    let key = format!("{}/{}", dot.seat, dot.dot);
                    book[&key]["paged"] = json!(now);
                    out.push((EVENT.to_owned(), key, json!({"seat": dot.seat, "dot": dot.dot, "action": "page", "color": dot.color, "detail": dot.detail, "to": to})));
                },
                Err(why) => self.why = Some(why),
            }
        }
        keep_record(&path, &json!({"v": 1, "dots": book})).map_err(|e| format!("{RECORD} not written ({e})"))?;
        Ok(out)
    }

    /// Whether a rest stands for this seat, or its rest record does not read: either way it is left alone.
    fn at_rest(&self, seat: &str, now: f64) -> bool {
        match crate::wake::read::rest_record(self.duty.fleet_global(), seat) {
            crate::wake::Reader::Absent => false,
            crate::wake::Reader::Read(rest) => !crate::wake::rest::over(&rest, now),
            crate::wake::Reader::Unknown(_) => true,
        }
    }

    /// One dot's remedy, and what it said. False: nothing here can write it, so the look only reads it again.
    /// `first`: this dot's first try.
    fn remedy(&self, seat: &str, dot: &str, first: bool) -> (bool, String) {
        match dot {
            "hooks" | "mcps" | "rules" | "skills" => {}
            "waiter" => return (false, "the beacon keeper re-arms a seat with no waiter at each of its passes".into()),
            "harness" => return (false, "the seat-harness half of this pass asks a seat to relaunch, and pages one it cannot move".into()),
            "face" => return (false, if first { self.ask_face(seat) } else { format!("the seat claims its own: {FACE_COMMAND}") }),
            _ => return (false, "no command of fleet's mends this dot".into()),
        }
        match self.duty.seat_register().get_map(seat) {
            Ok(Some(record)) => (true, self.mend(seat, dot, &record).unwrap_or_else(|why| format!("the remedy failed: {why}"))),
            Ok(None) => (false, "it has no record".into()),
            Err(e) => (false, format!("its record did not read: {e}")),
        }
    }

    /// Ask a seat with no face for one. Its start brief asks too, but a seat that passes over that line is asked
    /// nothing more until its next start. Fleet names no face: the seat invents it. A seat whose key wears one is not
    /// asked, whatever the dot says.
    fn ask_face(&self, seat: &str) -> String {
        match self.duty.face_worn(seat) {
            Ok(None) => {}
            Ok(Some(face)) => return format!("its key wears {face}, so it was asked nothing: the page does not show it"),
            Err(why) => return format!("whether it wears a face is not known, so it was asked nothing: {why}"),
        }
        let Some(tell) = &self.seams.tell else { return format!("no delivery is bound; the seat claims its own: {FACE_COMMAND}") };
        let body = format!("[ACT] @{seat} you wear no face yet. Invent one kaomoji of your own and claim it, once: {FACE_COMMAND}");
        match tell(seat, &body, &format!("bones/seat-dots/face/{seat}")) {
            Ok(()) => format!("the seat was asked to claim its own: {FACE_COMMAND}"),
            Err(e) => format!("the seat was not reached ({e}); it claims its own: {FACE_COMMAND}"),
        }
    }

    /// Write one dot's file again as a start of this seat writes it.
    fn mend(&self, seat: &str, dot: &str, record: &Map<String, Value>) -> Result<String, String> {
        let global = self.duty.fleet_global();
        match dot {
            "rules" => Ok(match crate::duty::render_guide(&self.duty, seat, record)? {
                Some(path) => format!("its guide was rendered again into {}", path.display()),
                None => "its program gets no guide from fleet".into(),
            }),
            "skills" => self.skills(global, seat, record),
            _ => {
                let settings = crate::duty::hook_settings(global);
                if crate::vendor_trust::vendor_cli(record).as_deref() == Some("opencode") {
                    crate::seathooks::ensure_opencode(record, &global.join("seats"), &settings)?;
                } else {
                    crate::seathooks::ensure_for_seat(seat, record, &settings)?;
                }
                Ok("its hook file was written again, as a start writes it".into())
            }
        }
    }

    /// The skills link of this seat's own home, as the release's flip puts every home's right: a missing link is made, one of
    /// fleet's own or a broken one is pointed at the hub, and one of the user's is left.
    fn skills(&self, global: &Path, seat: &str, record: &Map<String, Value>) -> Result<String, String> {
        let hub = crate::duty::skills_hub_dir(global).ok_or("this estate has no skills hub")?;
        let fleet_home = global.parent().unwrap_or(global);
        let field = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        let (mut homes, mut vendor) = (Vec::new(), Vec::new());
        if field("harness").as_deref() == Some(crate::recipe::VENDOR_CLI) {
            let cli = field("cli").or_else(|| crate::recipe::program_row(record).and_then(|f| f.cli).map(str::to_owned)).unwrap_or_default();
            vendor = words(&self.seams.setting, crate::home::VENDOR_SKILLS_KEY);
            vendor.retain(|w| w.split_once('=').is_some_and(|(name, _)| name.trim() == cli));
        } else {
            homes.push((seat.to_owned(), field("config_home").ok_or("its record names no config home")?.into()));
        }
        let lines = crate::home::sync_skills_homes(&homes, &BTreeMap::new(), &vendor, fleet_home.parent().unwrap_or(fleet_home), &hub, fleet_home, true)
            .map_err(|e| e.to_string())?;
        Ok(if lines.is_empty() { "its skills link is already fleet's".into() } else { lines.iter().map(|l| l.trim()).collect::<Vec<_>>().join("; ") })
    }

    /// ONE row for every dot this look gave up on, so a break that takes a dot off every seat is one page.
    fn page(&self, stuck: &[&Bad], book: &Map<String, Value>, tries: u64) -> Result<String, String> {
        let entry = |dot: &Bad| &book[&format!("{}/{}", dot.seat, dot.dot)];
        let lines: Vec<String> = stuck.iter().map(|dot| {
            format!("{} {} is {}: {} (tried: {})", dot.seat, dot.dot, dot.color, dot.detail, entry(dot)["said"].as_str().unwrap_or("nothing"))
        }).collect();
        let body = format!("{} seat dot(s) on the Agents page are not green after {tries} tries, and are not tried again until they have been: {}",
                           stuck.len(), lines.join(" | "));
        let first = stuck[0];
        let key = format!("bones/seat-dots/stuck/{}/{}/{}/{}", first.seat, first.dot, entry(first)["since"].as_f64().unwrap_or(0.0) as i64, stuck.len());
        page(&self.seams, &body, &key).map_err(|why| format!("{} seat dot(s) stay bad, and {why}", stuck.len()))
    }
    /// ONE row for every previously-paged dot that returned to green on this look.
    fn page_recovered(&self, recovered: &[Recovered]) -> Result<String, String> {
        let lines: Vec<String> = recovered.iter().map(|dot| {
            format!("{} {} is green again ({})", dot.seat, dot.dot, dot.detail)
        }).collect();
        let body = format!("{} seat dot(s) on the Agents page are back to green: {}", recovered.len(), lines.join(" | "));
        let first = &recovered[0];
        let key = format!("bones/seat-dots/green/{}/{}/{}/{}", first.seat, first.dot, first.paged as i64, recovered.len());
        tell_recovered(&self.seams, &body, &key).map_err(|why| format!("{} seat dot(s) returned to green, and {why}", recovered.len()))
    }
}

impl Pass for Watch {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        self.why = None;
        let Some(read) = self.duty.dots_reader().filter(|_| on(&self.seams.setting, ENABLED_KEY)) else { return Vec::new() };
        self.look(&read, now).unwrap_or_else(|why| {
            self.why = Some(why);
            Vec::new()
        })
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}
