//! `fleet land withdraw TIP --because TEXT [--json] [--repo DIR]`: a queued land taken out of its destination's line before its turn, so it never pushes.
//!
//! The line is the station's (lander.rs `Line`): every applied land of a destination waits there in order for the turn.
//! A waiting land named here is taken out, with a land-record row naming who and why, and ends unlanded when its turn
//! comes, saying so; one riding the turn now is refused, and `fleet land revert` is the cure if it lands. A tip no land
//! waits for is refused, saying whether the trunk already holds it. Exit 0 when every ticket of the tip was withdrawn,
//! 1 when none is queued, 2 for a usage error, an unread trunk or tip, an ambiguous prefix, or a riding ticket.

use super::{
    announce_exit, git, now, project_root, push_url, resolve_tip, station_key, trunk_of, Answer, Lander, GEN, RC_OK,
    RC_REFUSED, RC_USAGE, VERSION,
};
use git::short;
use serde_json::{json, Map, Value};
use std::path::Path;

const PREFIX_MIN: usize = 7;

/// One withdrawal asked of the service.
pub struct Withdraw<'a> {
    pub where_: &'a Path,
    /// The queued tip as the caller named it: a full or abbreviated sha, a branch, a lane.
    pub token: &'a str,
    pub because: Option<&'a str>,
    pub json: bool,
    pub seat: Option<&'a str>,
}

impl Lander {
    /// Only the kept client can run a checkout's door. Other callers get the exact ticket and command instead.
    pub(in crate::land) fn withdraw_with_door(&self, req: &Withdraw<'_>, exec: Option<&mut Value>) -> Answer {
        let mut out = Answer::default();
        let mut doc = Map::new();
        doc.insert("token".into(), json!(req.token));
        doc.insert("slots".into(), json!([]));
        let rc = self.withdraw_run(req, &mut doc, &mut out, exec);
        doc.insert("rc".into(), json!(rc));
        if req.json {
            out.lines.push(fleetd_infra::pyjson::dumps_value(&Value::Object(doc), None, true));
        }
        out.rc = rc;
        if rc != RC_OK {
            out.notes.push(announce_exit(rc, "fleet land"));
        }
        out
    }

    fn withdraw_run(&self, req: &Withdraw<'_>, doc: &mut Map<String, Value>, out: &mut Answer, exec: Option<&mut Value>) -> i32 {
        let spelling = "fleet land withdraw";
        let done = |doc: &mut Map<String, Value>, out: &mut Answer, rc: i32, line: String, fields: &[(&str, Value)]| {
            for (k, v) in fields {
                doc.insert((*k).into(), v.clone());
            }
            if rc == RC_OK { out.lines.push(line) } else { out.notes.push(line) }
            rc
        };
        let Some(because) = req.because.map(git::py_strip).filter(|b| !b.is_empty()) else {
            return done(doc, out, RC_USAGE, format!("{spelling}: say why (--because TEXT)"), &[("why", json!("no reason given"))]);
        };
        let where_ = super::normpath(req.where_);
        let s = self.settings();
        let destination = trunk_of(&where_).and_then(|(remote, branch)| {
            push_url(&where_, &remote, s.git_timeout)
                .map(|url| (remote.clone(), branch.clone(), url))
                .ok_or_else(|| format!("remote outcome UNKNOWN: {remote} has no single readable push destination"))
        });
        let (remote, branch, url) = match destination {
            Ok(d) => d,
            Err(why) => return done(doc, out, RC_USAGE, format!("{spelling}: UNKNOWN: {why}"), &[("why", json!(why))]),
        };
        let root = project_root(&where_);
        let token = git::py_strip(req.token).to_lowercase();
        let tip = match resolve_tip(&root, req.token, s.git_timeout) {
            Ok((tip, _)) => tip,
            // A sha this checkout does not hold is matched against the line as it was typed.
            Err(_) if token.len() >= PREFIX_MIN && token.len() <= 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) => token.clone(),
            Err(why) => return done(doc, out, RC_USAGE, format!("{spelling}: {why}"), &[("why", json!(why))]),
        };
        let said = format!("withdrawn by {}: {because}", req.seat.unwrap_or("an unnamed seat"));
        let station = self.station(&station_key(&where_, &url, &branch));
        // Every ticket of the tip, taken out under the station's one lock unless it rides the turn now.
        let pulled: Vec<(String, String, String, bool)> = {
            let mut line = station.line.lock().unwrap_or_else(|p| p.into_inner());
            let mut tips: Vec<&str> = Vec::new();
            for w in line.waiting.iter().filter(|w| w.tip.starts_with(&tip)) {
                if !tips.contains(&w.tip.as_str()) {
                    tips.push(&w.tip);
                }
            }
            if tips.len() > 1 {
                let named: Vec<String> = tips.iter().map(|t| short(t).to_owned()).collect();
                let all: Vec<Value> = tips.iter().map(|t| json!(t)).collect();
                drop(line);
                return done(
                    doc,
                    out,
                    RC_USAGE,
                    format!("{spelling}: {} names {} queued tips ({}); name one", req.token, named.len(), named.join(", ")),
                    &[("why", json!("ambiguous")), ("tips", Value::Array(all))],
                );
            }
            let riding = line.riding.clone();
            let mut got = Vec::new();
            let mut kept = Vec::new();
            for w in std::mem::take(&mut line.waiting) {
                if !w.tip.starts_with(&tip) {
                    kept.push(w);
                    continue;
                }
                let rides = riding.contains(&w.attempt);
                got.push((w.attempt.clone(), w.tip.clone(), w.lane.clone(), rides));
                if rides {
                    kept.push(w);
                } else {
                    line.pulled.insert(w.attempt, said.clone());
                }
            }
            line.waiting = kept;
            got
        };
        if pulled.is_empty() {
            // The checkout queue is separate from the station. Keep station priority, then ask the door's own
            // reader before reporting absence. A typed prefix must be unique even among tips not in this clone.
            if let Some((top, door)) = self.queue_door_of(&where_) {
                let queue = crate::watch::queue_metrics::resolve_queue_dir();
                let prefix = if token.len() >= PREFIX_MIN && token.bytes().all(|b| b.is_ascii_hexdigit()) { &token } else { &tip };
                let ids = match crate::land::door::shadow::withdrawal_matches(&queue, prefix) {
                    Ok(ids) => ids,
                    Err(why) => return done(doc, out, RC_USAGE, format!("{spelling}: queue UNKNOWN: {why}"), &[("why", json!(why))]),
                };
                match ids.as_slice() {
                    [] => {}
                    [name] => {
                        let id = name.strip_prefix('.').unwrap_or(name);
                        if id == name {
                            if let Some(spec) = exec {
                                // As with --queue, only the caller runs the checkout's door. It rechecks the
                                // destination, RESULT and active train under the withdrawal lock.
                                *spec = json!({"argv": [top.join(&door), "--withdraw", id, because],
                                    "cwd": top, "env": {}, "unset": []});
                                return RC_OK;
                            }
                        }
                        let when = if id == name { "queued" } else { "in preflight; after publication" };
                        return done(doc, out, RC_REFUSED, format!("{spelling}: ticket {id} {when}; run `{door} --withdraw {id}` from the checkout root"),
                            &[("ticket", json!(id)), ("why", json!(when))]);
                    }
                    _ => return done(doc, out, RC_USAGE, format!("{spelling}: {} matches multiple tickets ({}); nothing withdrawn", req.token, ids.join(", ")),
                        &[("why", json!("ambiguous")), ("tickets", json!(ids))]),
                }
            }
            let mut line = format!("{spelling}: no ticket for {} is queued at the land train on {remote}/{branch}", short(&tip));
            let mut on_main = Value::Null;
            if tip.len() >= 40 {
                match self.destination_head(&where_, &remote, &branch, &url, &mut Vec::new()) {
                    Ok(trunk) => {
                        let holds =
                            git::run(&root, &["merge-base", "--is-ancestor", &tip, &trunk], s.git_timeout, &[]).code == 0;
                        line.push_str(&format!(
                            "; {remote}/{branch} {} {} it",
                            short(&trunk),
                            if holds { "holds" } else { "does not hold" }
                        ));
                        on_main = json!(holds);
                    }
                    Err(stop) => line.push_str(&format!("; whether {remote}/{branch} holds it is UNKNOWN: {}", stop.why)),
                }
            }
            if on_main == json!(true) {
                line.push_str("; `fleet land revert SHA --because TEXT` undoes a landed commit");
            }
            return done(doc, out, RC_REFUSED, line, &[("why", json!("no ticket")), ("on_main", on_main)]);
        }
        let mut rc = RC_OK;
        let mut slots = Vec::new();
        for (attempt, slot_tip, lane, rides) in pulled {
            let name = format!("{lane} {} (ticket {attempt})", short(&slot_tip));
            let slot = json!({"id": attempt, "lane": lane, "tip": slot_tip, "state": if rides { "riding" } else { "withdrawn" }});
            if rides {
                rc = RC_USAGE;
                out.notes.push(format!(
                    "{spelling}: {name} is already in a land train a live driver is landing now; if it lands, `fleet land revert SHA --because TEXT` undoes it"
                ));
            } else {
                let mut record = Map::new();
                for (k, v) in [
                    ("v", json!(VERSION)),
                    ("gen", json!(GEN)),
                    ("kind", json!("withdrawn")),
                    ("ts", json!(now())),
                    ("repo", json!(root.to_string_lossy())),
                    ("lane", json!(lane)),
                    ("tip", json!(slot_tip)),
                    ("attempt", json!(attempt)),
                    ("by", json!(req.seat)),
                    ("why", json!(said)),
                ] {
                    record.insert(k.into(), v);
                }
                let wrote = self.record(&root, &record);
                out.lines.push(format!(
                    "{spelling}: {name} left the land train's queue on {remote}/{branch}; no train carries it ({said}){}",
                    wrote.as_ref().err().map(|e| format!("; its ledger record did not write: {e}")).unwrap_or_default()
                ));
            }
            slots.push(slot);
        }
        doc.insert("slots".into(), Value::Array(slots));
        rc
    }
}
