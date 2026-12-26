//! THE ORCA SEAT ROLL: after an Orca upgrade, the seats still hosted by the old Orca daemon are moved onto the current
//! one, one draining relaunch at a time, lead last. It finishes Half B of the fleet-maintenance runbook's Upgrades
//! (contrib/cultures/arc/skills/fleet-maintenance/references/upgrades.md, "Half B — seats"), which until now only a
//! person or a model walked by hand.
//!
//! WHAT AN ORCA UPDATE LEAVES BEHIND (store prior:an-orca-update-waits-for-a-reboot). It restarts no pane, but an
//! agent's process stays on the old terminal side until the agent is restarted. The window is replaced. The daemon
//! hands its sessions to the new one while the protocol number stays; at a new number they stayed, and that is this
//! roll's work. The terminal host, the parent of every agent, is never handed over, and new panes go into the same
//! one while its number stays: a restart then does not renew it.
//!
//! WIRED, NOT BUILT. The sensor is the one /health shows (`data-sensor="old-orca-daemons"`):
//! [`crate::versionlag::old_daemon_report`], the same answer read the same way. The mover is `fleet seat relaunch <seat>`
//! with no `--now` and no `--no-drain` (`Seams::relaunch`, the kernel's door crate::harnessver asks through): a Claude
//! Code seat has its exit typed and held to its turn end, a vendor CLI seat is drained at its turn end, and the seat comes
//! back on the same conversation. This pass types nothing, stops nothing and signals no Orca process.
//!
//! THE ORDER, each look (`bones.orca_roll.look_s`), under `orca.roll_old_daemon_seats` (off by default):
//!
//! THE OLD DAEMON IS NEVER STOPPED HERE. Once the seats this pass moved are all off, the report reads 0 seats on an old
//! daemon, and EVERY seat the old daemon was seen hosting (`hosted`) is proven on a current one, it posts ONE row (to the lead, else the trunk keeper's escalation seat, keyed per old daemon) saying the old
//! daemon serves 0 seat panes and can retire at the next quiet moment. Stopping a daemon stays a person's act.
//!
//! The record `<fleet global>/.state/orca-roll.json` keeps the asks in flight and waiting on their drain, the seats moved, the stuck seats and the
//! retire rows already posted, so a restarted fleetd resumes the roll where it stood. Every ask, refusal, move, stuck
//! seat and retire row is a `seat.orca_roll` event.

use crate::bodies::{keep_record, num, on, read_record, text, Emitted, Pass, Seams, Setting, Worker};
use crate::SeatsDuty;
use fleetd_bones::clock::Mount;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The record this pass keeps under `<fleet global>/.state/`.
pub const RECORD: &str = "orca-roll.json";
/// The `fleet q` projection reading this pass's record.
pub const PROJECTION: &str = crate::relaunchwatch::ORCA_ROLL_PROJECTION;
/// The clock mount (ledger/duty5.jsonl).
pub const TICK: &str = "timer:kernel:tick:orca-roll";
/// The event every ask, refusal, move, stuck seat and retire row is filed as.
pub const EVENT: &str = "seat.orca_roll";
/// The act's switch: whether seats on an old Orca daemon are asked to relaunch, one at a time.
pub const ENABLED_KEY: &str = "orca.roll_old_daemon_seats";
/// How this rule's own ask begins its reason, by which its queued restart is known ([`asked`]).
const ASKS: &str = "orca roll: ";

/// Whether the words of a relaunch are this rule's ask: its reason, naming its switch.
pub(crate) fn asked(args: &[String]) -> bool {
    args.windows(2).any(|w| w[0] == "--why" && w[1].starts_with(ASKS) && w[1].contains(ENABLED_KEY))
}
/// How many of this pass's relaunches may be in flight at once.
pub const MAX_INFLIGHT_KEY: &str = "orca.roll_max_inflight";
/// How often the pass looks.
pub const LOOK_KEY: &str = "bones.orca_roll.look_s";
/// The lead, rolled last.
pub const LEAD_KEY: &str = "seats.integrator_seat";
/// How long an ask holds its slot while its turn has not ended: the queued relaunch's own drain bound.
pub const DRAIN_KEY: &str = "seats.relaunch_drain_s";

/// What a pass reads of the machine.
pub trait Readers: Send {
    /// The old-daemon report ([`crate::versionlag::old_daemon_report`]): `Ok(None)` on a pane host that is not Orca.
    fn report(&self, now: f64) -> Result<Option<Value>, String>;
    /// Why `seat` stands out of the roll now (it rests, is held or walled), or None.
    fn standing(&self, seat: &str, now: f64) -> Option<String>;
    /// When the queued restart of `seat` was asked, if one stands and this rule asked it ([`asked`]).
    fn queued(&self, seat: &str) -> Option<String>;
}

pub struct Watch<R: Readers> {
    /// The fleet global dir, where the record is kept.
    pub global: PathBuf,
    pub seams: Seams,
    pub readers: R,
    pub why: Option<String>,
}

/// The record's parts.
#[derive(Default)]
struct Roll {
    inflight: Map<String, Value>,
    /// Asks past [`DRAIN_KEY`] whose asked process still runs on the old daemon: settled like `inflight`, holding no slot.
    waiting: Map<String, Value>,
    rolled: Map<String, Value>,
    stuck: Map<String, Value>,
    retired: Map<String, Value>,
    /// Every seat seen on an old daemon since the last retire row, with that daemon: the coverage a retirement must prove.
    hosted: Map<String, Value>,
    /// The stall last said to the lead: its seats, since when, and whether its row was delivered.
    stalled: Map<String, Value>,
    /// Each daemon or host some note above calls old and the last look read as current, with when that was first read.
    read_current: Map<String, Value>,
}

impl Roll {
    fn from(doc: &Value) -> Self {
        let part = |k: &str| doc.get(k).and_then(Value::as_object).cloned().unwrap_or_default();
        Roll { inflight: part("inflight"), waiting: part("waiting"), rolled: part("rolled"), stuck: part("stuck"), retired: part("retired"),
               hosted: part("hosted"), stalled: part("stalled"), read_current: part("read_current") }
    }

    /// The daemons and hosts this record calls old.
    fn sources(&self) -> BTreeSet<u64> {
        self.hosted.values().chain(self.inflight.values()).chain(self.waiting.values()).chain(self.rolled.values())
            .filter_map(|row| row["daemon_pid"].as_u64()).collect()
    }

    /// Those of them that are not old: this look and the one before it read a seat on it as current, and no seat as old. One
    /// look is no proof: a newer daemon that is missing from one sample makes the old one read as current.
    fn not_old(&mut self, report: &Value, old: &BTreeMap<String, Value>, now: f64) -> BTreeSet<u64> {
        let named_old: BTreeSet<u64> = old.values().filter_map(|row| daemon_of(row)["daemon_pid"].as_u64()).collect();
        let sources = self.sources();
        let read: BTreeSet<u64> = report["current_seats"].as_array().into_iter().flatten()
            .flat_map(|row| [row["daemon_pid"].as_u64(), row["host_pid"].as_u64()]).flatten()
            .filter(|pid| sources.contains(pid) && !named_old.contains(pid)).collect();
        let before = std::mem::take(&mut self.read_current);
        self.read_current = read.iter().map(|pid| (pid.to_string(), before.get(&pid.to_string()).cloned().unwrap_or(json!(now)))).collect();
        read.into_iter().filter(|pid| before.contains_key(&pid.to_string())).collect()
    }

    fn doc(&self) -> Value {
        json!({"v": 1, "inflight": self.inflight, "waiting": self.waiting, "rolled": self.rolled, "stuck": self.stuck, "retired": self.retired,
               "hosted": self.hosted, "stalled": self.stalled, "read_current": self.read_current})
    }
}

/// What this look PROVES about where each seat's process is hosted: `current` (its cgroup or ancestry names a current
/// daemon or terminal host) and `unproven` (a live pid whose hosting does not read), each seat -> its pid.
struct Proof {
    current: BTreeMap<String, u64>,
    unproven: BTreeMap<String, (u64, String)>,
    /// The daemons and hosts called old that are not ([`Roll::not_old`]).
    not_old: BTreeSet<u64>,
}

impl Proof {
    /// Whether `note` names as old a daemon or host that is not.
    fn mistaken(&self, note: &Value) -> bool {
        note["daemon_pid"].as_u64().is_some_and(|pid| self.not_old.contains(&pid))
    }

    fn from(report: &Value, roll: &Roll, not_old: BTreeSet<u64>) -> Self {
        // "Current" is relative to the processes visible in THIS sample. If a newer daemon
        // disappears, the source can win that comparison without the seat ever leaving it.
        let sources: BTreeSet<_> = roll.sources().difference(&not_old).copied().collect();
        let rows = |k: &str| report.get(k).and_then(Value::as_array).into_iter().flatten();
        let mut unproven: BTreeMap<_, _> = rows("unproven")
            .filter_map(|r| Some((r.get("seat")?.as_str()?.to_owned(),
                                  (pid_of(r)?, r.get("why").and_then(Value::as_str).unwrap_or("its hosting does not read").to_owned()))))
            .collect();
        let mut current = BTreeMap::new();
        for row in rows("current_seats") {
            let (Some(seat), Some(pid)) = (row["seat"].as_str(), pid_of(row)) else { continue };
            let source = roll.inflight.get(seat).or_else(|| roll.waiting.get(seat)).or_else(|| roll.hosted.get(seat));
            let on_source = ["daemon_pid", "host_pid"].iter().any(|&k| row[k].as_u64().is_some_and(|p| sources.contains(&p)));
            let proven = match source {
                Some(r) => {
                    let key = if r["host_only"] == true { "host_pid" } else { "daemon_pid" };
                    row[key].as_u64().is_some_and(|p| p != 0)
                }
                None => ["daemon_pid", "host_pid"].iter().any(|&k| row[k].as_u64().is_some_and(|p| p != 0)),
            };
            if on_source || !proven {
                let key = if source.is_some_and(|r| r["host_only"] == true) { "host_pid" } else { "daemon_pid" };
                unproven.insert(seat.to_owned(), (pid, format!("no distinct {key} proven off the original host")));
            } else {
                current.insert(seat.to_owned(), pid);
            }
        }
        Proof { current, unproven, not_old }
    }
}

/// How much of each seat's reason a stall's `why` and row carry (the door's refusal text can run long).
const STALL_WHY_CHARS: usize = 320;

/// A WAITING seat's place in a stall's `why`.
const WAITING_WHY: &str = "waiting on its drain past `seats.relaunch_drain_s`: its queued relaunch stands, it holds no slot and was told once";

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &text[..at]),
        None => text.to_owned(),
    }
}

fn pid_of(row: &Value) -> Option<u64> {
    row.get("pid").and_then(Value::as_u64)
}

/// The old daemon a report row names: its version and pid, else the old terminal host's pid.
fn daemon_of(row: &Value) -> Value {
    let host_only = row["host_only"] == true || row["daemon_pid"].is_null();
    json!({
        "host_only": host_only,
        "daemon_pid": if host_only { row["host_pid"].as_u64().or_else(|| row["daemon_pid"].as_u64()) } else { row["daemon_pid"].as_u64() },
        "daemon_version": row.get("daemon_version").and_then(Value::as_str),
    })
}

impl<R: Readers> Watch<R> {
    fn path(&self) -> PathBuf {
        self.global.join(".state").join(RECORD)
    }

    /// Who a row of this pass is addressed to: the lead, else the trunk keeper's escalation seat.
    fn page_to(&self) -> Option<String> {
        crate::relaunchwatch::escalation_seat(&self.seams.setting, &[LEAD_KEY])
    }

    /// One keyed row; the answer is what happened to it.
    fn post(&self, body: &str, key: &str) -> Result<String, String> {
        let Some(to) = self.page_to() else {
            return Err(format!("no row target ({LEAD_KEY}, tasks.trunk_keeper.escalation_seat)"));
        };
        let Some(tell) = &self.seams.tell else { return Err("no delivery is bound here".into()) };
        match crate::relaunchwatch::deliver_once(tell, &to, &body.replace("@{to}", &format!("@{to}")), key) {
            Ok(false) => Ok(format!("posted to {to}")),
            Ok(true) => Ok(format!("already posted to {to} ({})", fleetd_bones::bnw::REUSED)),
            Err(e) => Err(format!("row to {to} not delivered ({e})")),
        }
    }

    /// Ask ONE draining relaunch of `seat`: the existing door, never `--now`, never `--no-drain`. Err is the door's refusal.
    fn ask(&self, seat: &str, row: &Value, now: f64, roll: &mut Roll, out: &mut Vec<Emitted>) -> Result<(), String> {
        let pid = pid_of(row).unwrap_or(0);
        let daemon = daemon_of(row);
        let ver = row.get("daemon_version").and_then(Value::as_str).unwrap_or("UNKNOWN");
        let current = row.get("current_version").and_then(Value::as_str).unwrap_or("UNKNOWN");
        let dpid = daemon["daemon_pid"].as_u64().map_or_else(|| "UNKNOWN".to_owned(), |p| p.to_string());
        let why = format!("{ASKS}{seat} runs on the old Orca daemon {ver} (pid {dpid}) while {current} is current; it is relaunched at its idle onto the current one ({ENABLED_KEY})");
        let (rc, line) = crate::relaunchwatch::ask_relaunch(&self.seams, seat, pid, false, &why);
        let accepted = rc == Some(0);
        out.push((EVENT.to_owned(), format!("{seat}@{pid}"),
                  json!({"seat": seat, "action": if accepted { "relaunch" } else { "refused" }, "pid": pid, "daemon_pid": daemon["daemon_pid"],
                         "daemon_version": daemon["daemon_version"], "rc": rc, "said": line})));
        if !accepted {
            let rc = rc.map_or_else(|| "none".to_owned(), |c| c.to_string());
            return Err(format!("refused (rc {rc}): {}", if line.is_empty() { "the door said nothing" } else { line.as_str() }));
        }
        roll.inflight.insert(seat.to_owned(), json!({"at": now, "pid": pid, "daemon_pid": daemon["daemon_pid"],
                                                     "host_only": daemon["host_only"], "daemon_version": daemon["daemon_version"], "said": line}));
        Ok(())
    }

    /// A look that left the roll stalled says so: `why` every such look, and ONE row to the lead per stall (its seats).
    /// `left` is every old-daemon seat this look neither asked with success nor holds in flight, with why and whether it
    /// holds the roll (false: WAITING on its drain, or the lead behind such seats only; named, but its own row was said).
    fn say_stalled(&mut self, old: &BTreeMap<String, Value>, left: &[(String, String, bool)], now: f64, roll: &mut Roll, out: &mut Vec<Emitted>) {
        let overdue = left.iter().filter(|(seat, _, holds)| *holds && old.get(seat).is_some_and(|r| r["overdue"] == true)).count();
        if !roll.inflight.is_empty() || overdue == 0 {
            roll.stalled.clear();
            return;
        }
        let first = old.values().next().map(daemon_of).unwrap_or(Value::Null);
        let daemon = format!("{} (pid {})", first["daemon_version"].as_str().unwrap_or("UNKNOWN"),
                             first["daemon_pid"].as_u64().map_or_else(|| "UNKNOWN".to_owned(), |p| p.to_string()));
        let each: Vec<String> = left.iter().map(|(seat, why, _)| format!("{seat}: {}", clip(why, STALL_WHY_CHARS))).collect();
        let why = format!("the orca roll asks nobody with success while {overdue} seat(s) are overdue on the old Orca daemon {daemon} \
                           and nothing is in flight: {}", each.join("; "));
        self.why = Some(why.clone());
        let seats: Vec<Value> = left.iter().filter(|(_, _, holds)| *holds).map(|(seat, _, _)| json!(seat)).collect();
        if roll.stalled.get("seats") != Some(&Value::Array(seats.clone())) {
            roll.stalled = Map::new();
            roll.stalled.insert("seats".into(), Value::Array(seats));
            roll.stalled.insert("at".into(), json!(now));
            roll.stalled.insert("delivered".into(), json!(false));
        }
        if roll.stalled.get("delivered") == Some(&Value::Bool(true)) {
            return;
        }
        let since = roll.stalled.get("at").and_then(Value::as_f64).unwrap_or(now);
        let body = format!("[ACT] @{{to}} {why}. It asks again every {LOOK_KEY} and says this once per stall; \
                            `fleet q events --type {EVENT}` and /health's Orca daemons block show it. Nothing was typed or stopped.");
        let result = self.post(&body, &format!("bones/orca-roll/stalled/{}", since as u64));
        roll.stalled.insert("delivered".into(), json!(result.is_ok()));
        roll.stalled.insert("page".into(), json!(result.clone().unwrap_or_else(|e| e)));
        out.push((EVENT.to_owned(), format!("stalled@{}", since as u64), json!({"action": "stalled", "seats": roll.stalled["seats"],
                  "why": why, "page": roll.stalled["page"], "delivered": result.is_ok()})));
    }

    /// Settle the asks in flight and waiting on their drain against this look's report.
    fn settle(&self, old: &BTreeMap<String, Value>, proof: &Proof, now: f64, roll: &mut Roll, out: &mut Vec<Emitted>) {
        let drain = num(&self.seams.setting, DRAIN_KEY, 600.0).max(0.0);
        let asks: Vec<(String, Value, bool)> = roll.inflight.iter().map(|(s, a)| (s.clone(), a.clone(), false))
            .chain(roll.waiting.iter().map(|(s, a)| (s.clone(), a.clone(), true))).collect();
        for (seat, ask, waiting) in asks {
            let held = if waiting { &mut roll.waiting } else { &mut roll.inflight };
            let asked_pid = ask.get("pid").and_then(Value::as_u64);
            let proven = proof.current.get(&seat).copied();
            match old.get(&seat) {
                // A NEW process of it is proven hosted by a current daemon or terminal host: done.
                None if proven.is_some() && proven != asked_pid && !proof.mistaken(&ask) => {
                    held.remove(&seat);
                    let mut done = ask.clone();
                    done["moved_at"] = json!(now);
                    roll.rolled.insert(seat.clone(), done);
                    out.push((EVENT.to_owned(), seat.clone(), json!({"seat": seat, "action": "moved", "from": daemon_of(&ask)})));
                }
                // The process that was asked is itself proven on a current daemon, or the daemon it was to leave is not old: it
                // never had to move, the ask was wrong. It would hold its slot for good, and its queued restart would end its
                // process for nothing. One the door does not take back (an exit is typed, or another hand is on it) keeps the slot
                // until it is gone.
                None if proven.is_some() => {
                    let called_off = self.readers.queued(&seat).map(|at| {
                        let why = format!("{seat} already runs on the current Orca ({ENABLED_KEY})");
                        self.seams.relaunch(&seat, &["--call-off".to_owned(), why, "--asked-at".to_owned(), at])
                    });
                    let gone = called_off.as_ref().is_none_or(|(rc, _)| *rc == Some(0));
                    if gone {
                        held.remove(&seat);
                    }
                    out.push((EVENT.to_owned(), seat.clone(), json!({"seat": seat, "action": if gone { "let go" } else { "call-off refused" },
                              "pid": proven, "from": daemon_of(&ask), "said": called_off.map(|(_, said)| said)})));
                }
                // Not proven on the current daemon (its hosting does not read): the slot stays held, and the first look that
                // reads it so says it once.
                None if proof.unproven.contains_key(&seat) => {
                    let pid = proof.unproven.get(&seat).map(|(p, _)| *p);
                    if ask.get("unproven_pid").and_then(Value::as_u64) != pid {
                        let why = proof.unproven.get(&seat).map_or("it is still the process asked to relaunch", |(_, w)| w.as_str());
                        let said = format!("{seat} pid {} is not on the old daemon's list but not proven on the current one ({why}); \
                                            the roll holds its slot", pid.map_or_else(|| "UNKNOWN".to_owned(), |p| p.to_string()));
                        out.push((EVENT.to_owned(), seat.clone(), json!({"seat": seat, "action": "unproven", "pid": pid, "said": said})));
                        let mut kept = ask.clone();
                        kept["unproven_pid"] = json!(pid);
                        held.insert(seat.clone(), kept);
                    }
                }
                // No live process reads yet: the relaunch is between its stop and its start.
                None => {}
                // A new process, still on an old daemon: the relaunch did not move it.
                Some(row) if pid_of(row).is_some_and(|pid| pid != 0 && Some(pid) != asked_pid) => {
                    held.remove(&seat);
                    roll.stuck.insert(seat, json!({"at": now, "pid": pid_of(row), "asked_pid": asked_pid, "delivered": false}));
                }
                // The asked process still runs on the old daemon past the drain bound: its queued relaunch stands, but it
                // waits without a slot so one seat that never drains does not hold the roll.
                Some(_) if !waiting && now - ask.get("at").and_then(Value::as_f64).unwrap_or(now) > drain => {
                    roll.inflight.remove(&seat);
                    let mut wait = ask.clone();
                    wait["waiting_at"] = json!(now);
                    wait["delivered"] = json!(false);
                    out.push((EVENT.to_owned(), seat.clone(), json!({"seat": seat, "action": "waiting", "pid": asked_pid, "drain_s": drain})));
                    roll.waiting.insert(seat, wait);
                }
                // The asked process still runs on the old daemon: its turn has not ended yet.
                Some(_) => {}
            }
        }

        // A seat waiting on its drain is told to the lead once (the keyed row; a failed post is retried, never the ask).
        for (seat, wait) in roll.waiting.iter_mut().filter(|(_, w)| w["delivered"] == false) {
            let pid = wait.get("pid").and_then(Value::as_u64).unwrap_or(0);
            let ver = wait.get("daemon_version").and_then(Value::as_str).unwrap_or("UNKNOWN");
            let dpid = wait.get("daemon_pid").and_then(Value::as_u64).map_or_else(|| "UNKNOWN".to_owned(), |p| p.to_string());
            let body = format!("[FYI] @{{to}} the Orca roll asked {seat} (pid {pid}) a draining relaunch and it had no moment without a \
                                turn, a helper or background work within {DRAIN_KEY} ({drain}s), so it still runs on the old Orca daemon {ver} (pid {dpid}). It now waits on its \
                                drain without holding the roll, which asks the next seat; its queued relaunch stands and it is not \
                                asked again. Nothing was interrupted: `fleet seat relaunch {seat} --now \"WHY\"` interrupts its turn.");
            let result = self.post(&body, &format!("bones/orca-roll/waiting/{seat}/{pid}"));
            wait["delivered"] = json!(result.is_ok());
            wait["page"] = json!(result.unwrap_or_else(|e| e));
            out.push((EVENT.to_owned(), format!("{seat}@{pid}"), json!({"seat": seat, "action": "waiting_page", "pid": pid,
                      "page": wait["page"], "delivered": wait["delivered"]})));
        }

        // An absent or unproven sample neither clears suppression nor confirms a page is still relevant.
        roll.stuck.retain(|seat, st| {
            let Some(row) = old.get(seat) else { return !proof.current.contains_key(seat) };
            let Some(pid) = pid_of(row).filter(|&p| p != 0) else { return true };
            if Some(pid) != pid_of(st) {
                return false; // A different old process is eligible for its own ask.
            }
            // Older records kept only the post result string, including failed attempts.
            let delivered = st["delivered"].as_bool().unwrap_or_else(|| {
                st["page"].as_str().is_some_and(|s| s.starts_with("posted to ") || s.contains(fleetd_bones::bnw::REUSED))
            });
            if !delivered {
                let body = format!("[ACT] @{{to}} the Orca roll relaunched {seat} and it came back as pid {pid} still on the old Orca daemon \
                                    ({}); it is not asked again while that process runs. `fleet seat relaunch {seat} --dry-run` names its start; \
                                    /health's Orca daemons block shows it.", row["daemon_version"].as_str().unwrap_or("UNKNOWN"));
                let result = self.post(&body, &format!("bones/orca-roll/stuck/{seat}/{pid}"));
                st["delivered"] = json!(result.is_ok());
                st["page"] = json!(result.unwrap_or_else(|e| e));
                out.push((EVENT.to_owned(), format!("{seat}@{pid}"), json!({"seat": seat, "action": "stuck", "pid": pid,
                          "page": st["page"], "delivered": st["delivered"]})));
            }
            true
        });
    }

    /// After the last seat this pass moved: ONE row that the old daemon serves 0 seat panes. Never a stop.
    fn retire(&self, now: f64, roll: &mut Roll, out: &mut Vec<Emitted>) -> Result<(), String> {
        let mut daemons: BTreeSet<String> = BTreeSet::new();
        let mut pids: BTreeSet<String> = BTreeSet::new();
        for done in roll.hosted.values() {
            let pid = done.get("daemon_pid").and_then(Value::as_u64).map_or_else(|| "UNKNOWN".to_owned(), |p| p.to_string());
            let ver = done.get("daemon_version").and_then(Value::as_str).unwrap_or("UNKNOWN");
            daemons.insert(format!("{ver} (pid {pid})"));
            pids.insert(pid);
        }
        let key = format!("bones/orca-roll/retire/{}", pids.into_iter().collect::<Vec<_>>().join("+"));
        if roll.retired.contains_key(&key) {
            roll.rolled.clear();
            roll.hosted.clear();
            return Ok(());
        }
        let seats: Vec<&str> = roll.rolled.keys().map(String::as_str).collect();
        let body = format!("[FYI] @{{to}} the Orca roll moved {} seat(s) ({}) off the old Orca daemon {}; /health reads 0 seats on an old \
                            Orca daemon, so it now serves 0 seat panes and can retire at the next quiet moment. Nothing was stopped: \
                            stopping a daemon stays a person's act (fleet-maintenance Upgrades, Half B).",
                           seats.len(), seats.join(", "), daemons.into_iter().collect::<Vec<_>>().join(", "));
        let said = self.post(&body, &key).map_err(|why| format!("the old daemon's retire row: {why}"))?;
        out.push((EVENT.to_owned(), key.clone(), json!({"action": "retire", "seats": seats, "said": said})));
        roll.retired.insert(key, json!(now));
        roll.rolled.clear();
        roll.hosted.clear();
        Ok(())
    }
}

impl<R: Readers> Pass for Watch<R> {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let s = self.seams.setting.clone();
        self.why = None;
        if !on(&s, ENABLED_KEY) {
            return Vec::new();
        }
        let report = match self.readers.report(now) {
            Ok(Some(r)) => r,
            Ok(None) => return Vec::new(),
            Err(why) => {
                self.why = Some(format!("the old-daemon report did not read: {why}"));
                return Vec::new();
            }
        };
        let mut roll = match read_record(&self.path()) {
            Ok(Some(doc)) => Roll::from(&doc),
            Ok(None) => Roll::default(),
            Err(why) => {
                self.why = Some(format!("{RECORD} {why}"));
                return Vec::new();
            }
        };
        let old: BTreeMap<String, Value> = report.get("seats").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|row| Some((row.get("seat")?.as_str()?.to_owned(), row.clone()))).collect();
        for (seat, row) in &old {
            roll.hosted.insert(seat.clone(), daemon_of(row));
        }
        let not_old = roll.not_old(&report, &old, now);
        let proof = Proof::from(&report, &roll, not_old);
        // Nothing is moved off a daemon that is not old, and it never retires.
        roll.hosted.retain(|_, row| !proof.mistaken(row));
        roll.rolled.retain(|_, row| !proof.mistaken(row));
        let lead = text(&s, LEAD_KEY);
        let max = num(&s, MAX_INFLIGHT_KEY, 1.0).max(0.0) as usize;
        let mut out = Vec::new();

        self.settle(&old, &proof, now, &mut roll, &mut out);

        // Every seat but the lead first, in name order. `left`: each seat this look did not move along, with why.
        let mut others_left = false;
        let mut left: Vec<(String, String, bool)> = Vec::new();
        for (seat, row) in &old {
            if *seat == lead || roll.inflight.contains_key(seat) {
                continue;
            }
            if roll.waiting.contains_key(seat) {
                left.push((seat.clone(), WAITING_WHY.into(), false));
                continue;
            }
            if roll.stuck.contains_key(seat) {
                left.push((seat.clone(), "stuck: it came back still on the old daemon, and is not asked again while that process runs".into(), true));
                continue;
            }
            if let Some(why) = self.readers.standing(seat, now) {
                left.push((seat.clone(), format!("not asked: {why}"), true));
                continue;
            }
            others_left = true;
            if roll.inflight.len() >= max {
                left.push((seat.clone(), format!("waits for a slot ({MAX_INFLIGHT_KEY} {max})"), true));
            } else if let Err(why) = self.ask(seat, row, now, &mut roll, &mut out) {
                left.push((seat.clone(), why, true));
            }
        }
        // The lead last: only once no other seat is left and nothing is in flight.
        if let Some(row) = old.get(&lead).filter(|_| !lead.is_empty() && !roll.inflight.contains_key(&lead)) {
            let wait = if roll.waiting.contains_key(&lead) {
                Some((WAITING_WHY.to_owned(), false))
            } else if roll.stuck.contains_key(&lead) {
                Some(("stuck: it came back still on the old daemon".to_owned(), true))
            } else if others_left || !roll.inflight.is_empty() || max == 0 {
                Some((format!("the lead ({LEAD_KEY}), asked only once no other seat is left and nothing is in flight"), true))
            } else if !roll.waiting.is_empty() {
                Some((format!("the lead ({LEAD_KEY}), asked only once no seat waits on its drain ({} wait, each told once)", roll.waiting.len()), false))
            } else if let Some(why) = self.readers.standing(&lead, now) {
                Some((format!("not asked: {why}"), true))
            } else {
                self.ask(&lead, row, now, &mut roll, &mut out).err().map(|why| (why, true))
            };
            if let Some((why, holds)) = wait {
                left.push((lead.clone(), why, holds));
            }
        }
        self.say_stalled(&old, &left, now, &mut roll, &mut out);
        // Retirement only on complete proof: every seat the old daemon was seen hosting reads on a current one.
        let covered = roll.hosted.keys().all(|seat| proof.current.contains_key(seat));
        if old.is_empty() && roll.inflight.is_empty() && roll.waiting.is_empty() && !roll.rolled.is_empty() && covered {
            if let Err(why) = self.retire(now, &mut roll, &mut out) {
                self.why = Some(why);
            }
        }
        if let Err(e) = keep_record(&self.path(), &roll.doc()) {
            self.why = Some(format!("{RECORD} not written ({e})"));
        }
        if self.why.is_none() && report.get("status").and_then(Value::as_str) == Some("unread") {
            self.why = report.get("line").and_then(Value::as_str).map(str::to_owned);
        }
        out
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

pub struct Live {
    pub duty: Arc<SeatsDuty>,
    pub setting: Setting,
}

impl Readers for Live {
    fn report(&self, now: f64) -> Result<Option<Value>, String> {
        let register = self.duty.seat_register();
        let names = register.names().map_err(|e| format!("the seat register did not read: {e}"))?;
        let records: Vec<(String, Map<String, Value>)> =
            names.into_iter().filter_map(|seat| register.get_map(&seat).ok().flatten().map(|rec| (seat, rec))).collect();
        let hs = self.duty.state_root().join("harness-sessions");
        let setting = Arc::clone(&self.setting);
        let get = move |key: &str| Some(setting(key)).filter(|v| !v.is_null());
        Ok(crate::versionlag::old_daemon_report(&get, self.duty.proc_dir(), &records, Some(&hs), now))
    }

    fn standing(&self, seat: &str, now: f64) -> Option<String> {
        let global: &Path = self.duty.fleet_global();
        let rest = crate::wake::read::rest_record(global, seat);
        if let Some(why) = crate::wake::policy::standing_rest(&rest, seat, now, false, &crate::wake::rest::owner_names(global)) {
            return Some(why);
        }
        match crate::walldoor::Door::new(global).walled_until(seat, now) {
            Ok(false) => None,
            Ok(true) => Some(format!("{seat} is walled (wall door)")),
            Err(why) => Some(why),
        }
    }

    fn queued(&self, seat: &str) -> Option<String> {
        let doc = crate::relaunchqueue::read(&self.duty.state_root().join("seats"), seat)?;
        let args: Vec<String> = doc.get("args")?.as_array()?.iter().filter_map(|a| a.as_str().map(str::to_owned)).collect();
        doc.get("at").and_then(Value::as_str).filter(|_| asked(&args)).map(str::to_owned)
    }
}

/// The clock mount of a watch: at start, then every `bones.orca_roll.look_s`, each pass on the roll's own worker.
pub fn mount_of<R: Readers + 'static>(watch: Watch<R>) -> Mount {
    let setting = watch.seams.setting.clone();
    Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "seats on an old Orca daemon are relaunched one at a time at their idle, lead last".into(),
        body: Box::new(Worker::new(watch, "orca-roll", setting, LOOK_KEY, 300.0, Box::new(|_, _, _| {}))),
    }
}

/// Mount the Orca seat roll and its `fleet q orca-roll` projection beside duty 2's other seat passes.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let global = duty.fleet_global().to_path_buf();
    let readers = Live { duty: Arc::clone(&duty), setting: seams.setting.clone() };
    bones.mount(TICK, mount_of(Watch { global: global.clone(), seams, readers, why: None }))?;
    crate::relaunchwatch::mount_orca_roll_projection(bones, global)
}
