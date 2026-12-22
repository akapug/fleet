//! A land refused by a merge conflict reaches the lane's author, once a tip.
//!
//! WHO IS TOLD: the lane's own author — its lane record's lease holder (`branch.lane/<lane>.fabLeaseHolder`, the record
//! `fab work claim` writes), else its tip's `Fleet-Seat:` trailer. The seat running the land is never a fallback: it
//! already saw the refusal. An author nothing names goes to the project's routing seat
//! (`tasks.trunk_keeper.escalation_seat`), naming the lane and the seat that ran the land; with none set the row says
//! UNRESOLVED, aloud, and nothing is latched, so a later land of the lane can still deliver it.
//!
//! A NOTICE IS NOT AN OBLIGATION. When the author is the seat running the land, the obligation stays on the author as a
//! latch delivery row (the row duty 5's conflict source opens it from, fleetd-bones work_passes::checks). Once that row
//! stands, an optional keyed [FYI] only tells the routing seat. Its receipt updates the same obligation. A cross-author
//! conflict is one [ACT] DM to the author.

use super::{checkout_root, common_gitdir, config_values, git, now, over, shell_quote, Lander};
use crate::keeper::escalation::{seat_ok, KEY as ESCALATE_KEY};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use fleetd_infra::json::truthy_opt as truthy;

pub const MODE_KEY: &str = "land.fast.conflict_delivery";
const ACTUATORS_KEY: &str = "actuators.enabled";
pub const LATCH: &str = "conflict-delivery";
const SEAT_TRAILER: &str = "Fleet-Seat";
const CONFLICT_CODE: &str = "merge_conflict";

/// The door a conflict is told through: one DM to `to`, written once for `key` (a retry of the key writes nothing new).
/// Ok when the row stands in the recipient's DM lane.
pub trait Tell: Send + Sync {
    fn tell(&self, to: &str, text: &str, key: &str) -> Result<(), String>;
}

struct DeliveryAttempt {
    to: String,
    from_claim: bool,
    // An unconfirmed send is an error; a confirmed send can still have a latch warning.
    result: Result<Option<String>, String>,
}


fn same_seat(left: Option<&str>, right: Option<&str>) -> bool {
    let norm = |s: &str| s.trim().trim_start_matches('@').to_lowercase();
    match (left, right) {
        (Some(l), Some(r)) if !l.is_empty() && !r.is_empty() => norm(l) == norm(r),
        _ => false,
    }
}

/// The conflict a compose refusal names.
pub(super) struct Conflict {
    files: Vec<String>,
    trunk: Option<String>,
    tip: Option<String>,
}

pub(super) fn refusal_of(row: &Map<String, Value>, stage: &str, witness: &Value) -> Option<Conflict> {
    if stage != "compose" || witness.get("code").and_then(Value::as_str) != Some(CONFLICT_CODE) {
        return None;
    }
    let files: Vec<String> = witness
        .pointer("/minimal_witness/conflict_hunks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|h| h.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned))
        .collect();
    if files.is_empty() {
        return None;
    }
    let text = |k: &str| row.get(k).and_then(Value::as_str).map(str::to_owned);
    Some(Conflict { files, trunk: text("base"), tip: text("tip") })
}

pub(super) fn short12(s: Option<&str>) -> String {
    s.unwrap_or("?").chars().take(12).collect()
}

fn py(s: Option<&str>) -> &str {
    s.unwrap_or("None")
}

fn lane_name(lane: &str) -> &str {
    let name = lane.strip_prefix("refs/heads/").unwrap_or(lane);
    name.strip_prefix("lane/").unwrap_or(name)
}

/// The latch lock's poll interval: well under the shortest wait bound any caller passes (git timeouts and the
/// push.tests_reuse_lock_s wait), so a queued land notices release promptly without spinning.
const LATCH_POLL: std::time::Duration = std::time::Duration::from_millis(10);

pub(super) fn latch_lock(path: &Path, bound: std::time::Duration) -> Result<fleetd_infra::fs::LockGuard, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + bound, LATCH_POLL)
        .map_err(|e| format!("{}: {e}", lock.display()))
}

/// One complete JSON line onto the latch, its lock already held. A torn tail is not a row and must not consume
/// the next close or obligation when they append.
pub(super) fn append_locked(path: &Path, row: &Value) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::OpenOptionsExt;
    let line = fleetd_infra::pyjson::dumps_value(row, None, true);
    fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().create(true).read(true).append(true).mode(0o600), true)
        .and_then(|mut f| {
            let meta = f.metadata()?;
            if !meta.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
            }
            if meta.len() != 0 {
                let mut last = [0];
                f.seek(SeekFrom::End(-1))?;
                f.read_exact(&mut last)?;
                if last != *b"\n" {
                    let mut raw = Vec::new();
                    f.rewind()?;
                    f.read_to_end(&mut raw)?;
                    let complete = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                    f.set_len(complete as u64)?;
                }
            }
            f.write_all(format!("{line}\n").as_bytes())?;
            f.sync_data()
        })
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn confirm_notice(latch: &Path, row: &Map<String, Value>, to: &str) -> Result<(), String> {
    let raw = fleetd_infra::fs::read_regular(latch).map_err(|e| e.to_string())?;
    let mut start = 0;
    let mut target = None;
    for line in raw.split_inclusive(|b| *b == b'\n') {
        let end = start + line.len();
        if line.last() == Some(&b'\n') {
            if let Ok(Value::Object(found)) = serde_json::from_slice::<Value>(line) {
                if ["identity", "tip", "notice"].iter().all(|k| found.get(*k) == row.get(*k)) {
                    target = Some((start, end, found));
                }
            }
        }
        start = end;
    }
    let (start, end, mut confirmed) = target.ok_or("the obligation row no longer reads")?;
    confirmed.remove("notice");
    confirmed.insert("noticed".into(), json!(to));
    let line = fleetd_infra::pyjson::dumps_value(&Value::Object(confirmed), None, true);
    let bytes = [&raw[..start], line.as_bytes(), b"\n", &raw[end..]].concat();
    fleetd_infra::fs::replace_atomic(latch, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

fn pending_path(latch: &Path) -> PathBuf {
    PathBuf::from(format!("{}.pending", latch.display()))
}

/// An existing claim belongs to its row's full ref and the epoch named by its key (never its lane spelling).
fn claim_epoch(key: &str, claim: &Value, identity: &str) -> Option<usize> {
    if claim.pointer("/row/identity").and_then(Value::as_str) != Some(identity) {
        return None;
    }
    key.rsplit_once('/')?.1.parse().ok()
}

fn pending_read(latch: &Path) -> Result<Map<String, Value>, String> {
    match fleetd_infra::fs::read_regular(&pending_path(latch)) {
        Ok(raw) => fleetd_infra::json::decode::<Map<String, Value>>(&raw).map_err(|e| format!("{}: {e}", pending_path(latch).display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("{}: {e}", pending_path(latch).display())),
    }
}

fn pending_write(latch: &Path, map: &Map<String, Value>) -> Result<(), String> {
    let bytes = fleetd_infra::pyjson::dumps_value(&Value::Object(map.clone()), None, true);
    fleetd_infra::fs::replace_atomic(&pending_path(latch), bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", pending_path(latch).display()))
}

pub(super) fn rows_of(path: &Path) -> Result<Vec<Map<String, Value>>, String> {
    let raw = match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{} does not read: {e}", path.display())),
    };
    let mut lines: Vec<&[u8]> = raw.split(|b| *b == b'\n').collect();
    lines.pop();
    Ok(lines.into_iter().filter_map(|l| serde_json::from_slice::<Value>(l).ok()).filter_map(|v| v.as_object().cloned()).collect())
}

impl Lander {
    pub(super) fn latch(&self, root: &Path) -> PathBuf {
        self.state_dir(root).join(LATCH)
    }

    fn candidates(&self, root: &Path, token: &str) -> Vec<String> {
        let bound = self.settings().git_timeout;
        let clean = git::py_strip(token);
        if clean.is_empty() || clean.starts_with('-') || clean.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for name in [clean.to_owned(), format!("refs/heads/{clean}"), format!("refs/heads/lane/{clean}")] {
            let ran = git::run(root, &["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")], bound, &[]);
            let tip = git::py_strip(&ran.out);
            if ran.ok() && git::is_oid(tip) {
                let full = git::run(root, &["rev-parse", "--symbolic-full-name", "--verify", "-q", &name], bound, &[]);
                let r = git::py_strip(&full.out);
                let id = if full.ok() && r.starts_with("refs/") { r.to_owned() } else { format!("commit:{tip}") };
                if !out.contains(&id) {
                    out.push(id);
                }
            }
        }
        out
    }

    fn open_deliveries(&self, latch: &Path, root: &Path, identity: &str) -> Result<(Vec<Map<String, Value>>, usize), String> {
        let rows = rows_of(latch)?;
        let mut out: Vec<Map<String, Value>> = Vec::new();
        let mut closes = 0;
        let mut legacy: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        for row in rows {
            let key = match row.get("identity").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(k) => k.to_owned(),
                None => {
                    let Some(spelling) = row.get("spelled").or_else(|| row.get("lane")).and_then(Value::as_str) else {
                        return Err("legacy delivery has no lane spelling".into());
                    };
                    let found = legacy.entry(spelling.to_owned()).or_insert_with(|| self.candidates(root, spelling)).clone();
                    if !found.iter().any(|c| c == identity) {
                        continue;
                    }
                    if found.len() != 1 {
                        let mut names = found.clone();
                        names.sort();
                        return Err(format!("ambiguous legacy delivery '{spelling}' names {}", names.join(", ")));
                    }
                    identity.to_owned()
                }
            };
            if key != identity {
                continue;
            }
            if truthy(row.get("closed")) {
                out.clear();
                closes += 1;
            } else if truthy(row.get("tip")) {
                out.push(row);
            }
        }
        Ok((out, closes))
    }

    fn custody(&self, root: &Path, row: &Map<String, Value>, lane: &str) -> Result<String, String> {
        if let Some(id) = row.get("lane_identity").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Ok(id.to_owned());
        }
        self.candidates(root, lane)
            .into_iter()
            .next()
            .ok_or_else(|| format!("'{lane}' names no commit, branch or lane in {}", root.display()))
    }

    fn author_of(&self, where_: &Path, lane: &str, tip: Option<&str>) -> (Option<String>, String) {
        if let Some(common) = checkout_root(where_).and_then(|c| common_gitdir(&c)) {
            let key = format!("branch.lane/{}.fabLeaseHolder", lane_name(lane));
            if let Some(holder) = config_values(&common.join("config"), &key).pop().filter(|h| seat_ok(h)) {
                return (Some(holder), "the lane's lease holder".into());
            }
        }
        if let Some(tip) = tip {
            let format = format!("--format=%(trailers:key={SEAT_TRAILER},valueonly)");
            let ran = git::run(where_, &["log", "-1", &format, tip], self.settings().git_timeout, &[]);
            if ran.ok() {
                let out = git::py_strip(&ran.out);
                let last = out.lines().last().map(str::trim).unwrap_or("");
                if seat_ok(last) {
                    return (Some(last.to_owned()), format!("the {SEAT_TRAILER} trailer of the lane's tip"));
                }
            }
        }
        (None, format!("the lane's author is UNKNOWN: no lease holder and no {SEAT_TRAILER} trailer on its tip {}", short12(tip)))
    }

    /// The project's routing seat for the repository `where_` is in: the keeper's one lookup (keeper::escalation).
    fn escalation_seat(&self, where_: &Path) -> Option<String> {
        crate::keeper::escalation::escalation_seat(&self.fleet_home, &self.fab_home, where_)
    }

    fn actuators_enabled(&self) -> bool {
        let doc: Map<String, Value> = fleetd_infra::fs::read_regular(&self.fleet_home.join("_global").join("settings.json"))
            .ok()
            .and_then(|raw| fleetd_infra::json::decode(&raw).ok())
            .unwrap_or_default();
        over(&doc, ACTUATORS_KEY, now()).and_then(Value::as_bool).unwrap_or(true)
    }

    fn send(&self, to: &str, text: &str, key: &str) -> Result<(), String> {
        match &self.tell {
            Some(tell) => tell.tell(to, text, key),
            None => Err("no chat door is bound to the land service".into()),
        }
    }

    /// One DM under the latch's lock: the attempt (its key, recipient and words) is claimed in the pending file first,
    /// so a retry resends the same words under the same key; the delivery row is then recorded and the claim let go.
    /// Return the actual destination with the send result. An outer error means the claim could not be prepared.
    fn deliver(&self, latch: &Path, key: &str, to: &str, text: &str, row: Value) -> Result<DeliveryAttempt, String> {
        let mut pending = pending_read(latch)?;
        let (to, text, row, from_claim) = match pending.get(key) {
            Some(claim) => {
                let saved_to = claim.get("to").and_then(Value::as_str);
                (
                    saved_to.unwrap_or(to).to_owned(),
                    claim.get("text").and_then(Value::as_str).unwrap_or(text).to_owned(),
                    claim.get("row").cloned().unwrap_or(row),
                    saved_to.is_some(),
                )
            }
            None => {
                pending.insert(key.into(), json!({"to": to, "text": text, "row": row}));
                pending_write(latch, &pending)?;
                (to.to_owned(), text.to_owned(), row, false)
            }
        };
        let result = self.send(&to, &text, key).map(|()| {
            if let Err(e) = append_locked(latch, &row) {
                return Some(format!("the delivery row did not write ({e}); a later refusal of this tip records it, telling nobody twice"));
            }
            pending.remove(key);
            pending_write(latch, &pending).err().map(|e| format!("the delivery is recorded, but its pending claim did not prune ({e})"))
        });
        Ok(DeliveryAttempt { to, from_claim, result })
    }

    /// The obligation is already on disk. Retry an outstanding FYI with the same words and key until its receipt stands.
    fn tell_notice(&self, latch: &Path, key: &str, row: &Map<String, Value>, out: &mut Map<String, Value>) -> Option<String> {
        let plan = row.get("notice")?;
        let to = plan.get("to")?.as_str()?;
        let text = plan.get("text")?.as_str()?;
        if let Err(e) = self.send(to, text, key) {
            return Some(format!("the [FYI] notice to {to} was not confirmed: {e}"));
        }
        out.insert("noticed".into(), json!(to));
        let mut said = format!("the routing seat {to} is told as an [FYI] notice, never asked");
        if let Err(e) = confirm_notice(latch, row, to) {
            said += &format!("; its receipt did not write ({e}); a later refusal retries the same notice");
        }
        Some(said)
    }

    pub(super) fn conflict_refused(
        &self,
        root: &Path,
        where_: &Path,
        runner: Option<&str>,
        row: &Map<String, Value>,
        conflict: Conflict,
        say: &mut Vec<String>,
    ) -> Value {
        let mut out = Map::new();
        let files_json = json!(conflict.files);
        out.insert("files".into(), files_json.clone());
        out.insert("trunk".into(), json!(conflict.trunk));
        out.insert("tip".into(), json!(conflict.tip));
        out.insert("delivered".into(), json!(false));
        out.insert("recipient".into(), Value::Null);
        let mode = self.settings().conflict_delivery;
        out.insert("mode".into(), json!(mode));
        let mut stop = |out: &mut Map<String, Value>, why: String, said: String| {
            out.insert("why".into(), json!(why));
            say.push(said);
        };
        if !mode {
            let why = format!("{MODE_KEY} is off");
            stop(&mut out, why.clone(), format!("conflict: {why}; nobody is told"));
            return Value::Object(out);
        }
        if !self.actuators_enabled() {
            let why = format!("{ACTUATORS_KEY} is off");
            stop(&mut out, why.clone(), format!("conflict: {why}; nobody is told"));
            return Value::Object(out);
        }
        let tip = conflict.tip.as_deref();
        let lane = row.get("lane").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| short12(tip));
        let latch = self.latch(root);
        let guard = latch_lock(&latch, self.settings().git_timeout);
        let handed = guard
            .and_then(|g| self.custody(root, row, &lane).map(|id| (g, id)))
            .and_then(|(g, id)| self.open_deliveries(&latch, root, &id).map(|h| (g, id, h)));
        let (_guard, identity, (handed, epoch)) = match handed {
            Ok(got) => got,
            Err(why) => {
                let why = format!("the delivery latch does not read ({why}); UNKNOWN whether {lane} was told, so nothing is sent");
                stop(&mut out, why.clone(), format!("conflict: {why}"));
                return Value::Object(out);
            }
        };
        let apply = row.get("apply").and_then(Value::as_bool).unwrap_or(false);
        // The full ref, tip and close count bind both DM kinds to this epoch.
        let key = |what: &str| format!("conflict-{what}/{identity}/{}/{epoch}", py(tip));
        if let Some(same) = handed.iter().find(|h| h.get("tip").and_then(Value::as_str) == tip) {
            let recorded = truthy(same.get("recorded"));
            let recipient = same.get("recipient").cloned().unwrap_or(Value::Null);
            out.insert("recipient".into(), recipient.clone());
            let mut why = format!(
                "tip {} of {lane} was already {} to {}",
                short12(tip),
                if recorded { "recorded as an obligation on" } else { "delivered to" },
                py(recipient.as_str())
            );
            let mut notice_result = None;
            if recorded {
                out.insert("recorded".into(), json!(true));
                let noticed = same.get("noticed").cloned().unwrap_or(Value::Null);
                if apply && noticed.is_null() {
                    notice_result = self.tell_notice(&latch, &key("notice"), same, &mut out);
                }
                out.entry("noticed").or_insert(noticed);
            }
            let said = match notice_result {
                Some(result) => {
                    why += &format!("; {result}");
                    format!("conflict: {why}")
                }
                None => format!("conflict: {why}; nothing new is sent"),
            };
            stop(&mut out, why, said);
            return Value::Object(out);
        }
        let (seat, how) = self.author_of(where_, &lane, tip);
        out.insert("seat".into(), json!(seat));
        out.insert("seat_from".into(), json!(how));
        out.insert("author_unknown".into(), json!(seat.is_none()));
        out.insert("runner".into(), json!(runner));
        let file_list = conflict.files.join(", ");
        let delivery = |recipient: &str, extra: &[(&str, Value)]| {
            let mut d = json!({"identity": identity, "lane": lane, "spelled": lane, "tip": conflict.tip, "trunk": conflict.trunk,
                "recipient": recipient, "files": files_json, "ts": now()});
            for (k, v) in extra {
                d[*k] = v.clone();
            }
            d
        };
        if same_seat(seat.as_deref(), runner) {
            let seat = seat.unwrap_or_default();
            out.insert("self".into(), json!(true));
            out.insert("recipient".into(), json!(seat));
            out.insert("recorded".into(), json!(false));
            out.insert("noticed".into(), Value::Null);
            let notice_to = self.escalation_seat(where_).filter(|r| !same_seat(Some(r), runner));
            if !apply {
                let mut why = format!("dry run; would record the conflict as an obligation on {seat}");
                if let Some(to) = notice_to {
                    why += &format!(" and send an [FYI] to {to}");
                }
                stop(&mut out, why.clone(), format!("conflict: {why}"));
                return Value::Object(out);
            }
            let notice_key = key("notice");
            // An older sender may already have claimed (or sent) these words. Adopt its payload if it reads, but the
            // obligation never depends on the pending file or on the optional notice door.
            let plan = notice_to.map(|to| {
                let claim = pending_read(&latch).ok().and_then(|mut pending| pending.remove(&notice_key));
                let claimed = claim.as_ref().and_then(|c| Some((c.get("to")?.as_str()?, c.get("text")?.as_str()?)));
                match claimed {
                    Some((to, text)) => json!({"to": to, "text": text}),
                    None => json!({"to": to, "text": notice(&lane, &conflict, &seat)}),
                }
            });
            let mut obligation = delivery(&seat, &[("recorded", json!(true)), ("noticed", Value::Null)]);
            if let Some(plan) = plan {
                obligation["notice"] = plan;
            }
            let why = match append_locked(&latch, &obligation) {
                Ok(()) => {
                    out.insert("recorded".into(), json!(true));
                    let mut why = format!("the lane's author {seat} is the seat that ran the land, so the conflict is recorded as an obligation on {seat} (a latch delivery row a DM to yourself would never deliver anyway)");
                    if let Some(result) = obligation.as_object().and_then(|r| self.tell_notice(&latch, &notice_key, r, &mut out)) {
                        why += &format!("; {result}");
                    } else {
                        why += &format!(" and {ESCALATE_KEY} names no other seat, so no notice is sent");
                    }
                    why
                }
                Err(e) => format!("could not persist the obligation on {seat} ({e}); no [FYI] was sent"),
            };
            stop(&mut out, why.clone(), format!("conflict: {why}"));
            return Value::Object(out);
        }
        let (recipient, told) = match &seat {
            Some(s) => (Some(s.clone()), how.clone()),
            None => (self.escalation_seat(where_), ESCALATE_KEY.to_owned()),
        };
        let Some(recipient) = recipient else {
            out.insert("unresolved".into(), json!(true));
            let why = format!("no author to tell: {how}, and {ESCALATE_KEY} is empty, so no routing seat can be told");
            stop(&mut out, why.clone(), format!("conflict: {why}; no delivery created"));
            return Value::Object(out);
        };
        let named = if file_list.is_empty() { "no named file".to_owned() } else { file_list.clone() };
        if !apply {
            out.insert("recipient".into(), json!(recipient));
            stop(
                &mut out,
                "dry run".into(),
                format!("conflict: dry run; would deliver {lane}'s conflict in {named} to {recipient} ({told})"),
            );
            return Value::Object(out);
        }
        let mut text = message(&lane, &conflict, where_);
        if seat.is_none() {
            text += &format!(
                " The lane's author is UNKNOWN: it holds no lease and its tip carries no {SEAT_TRAILER} trailer, so this went to {recipient} ({ESCALATE_KEY}) instead of to {}, the seat that ran the land and already saw the refusal. Route it to the lane's own seat, or resolve it here.",
                runner.unwrap_or("the land's seat")
            );
        }
        let attempted = match self.deliver(&latch, &key("delivery"), &recipient, &text, delivery(&recipient, &[])) {
            Ok(attempted) => attempted,
            Err(e) => {
                stop(&mut out, e.clone(), format!("conflict: delivery was not attempted: {e}"));
                return Value::Object(out);
            }
        };
        let DeliveryAttempt { to, from_claim, result } = attempted;
        out.insert("recipient".into(), json!(to));
        let source = if from_claim { "saved pending delivery" } else { &told };
        match result {
            Err(e) => {
                stop(&mut out, e.clone(), format!("conflict: the delivery to {to} ({source}) was not confirmed: {e}"));
            }
            Ok(warning) => {
                out.insert("delivered".into(), json!(true));
                say.push(format!("conflict: delivered {lane}'s conflict in {named} to {to} ({source})"));
                if let Some(warning) = warning {
                    say.push(format!("conflict: {warning}"));
                }
            }
        }
        Value::Object(out)
    }

    pub(super) fn conflict_landed(&self, root: &Path, row: &Map<String, Value>, say: &mut Vec<String>) -> Option<Value> {
        let lane = row.get("lane").and_then(Value::as_str).unwrap_or("").to_owned();
        let head = row.get("head").and_then(Value::as_str).unwrap_or("").to_owned();
        let identity = self.custody(root, row, &lane);
        self.conflict_close(root, &lane, identity, &head, None, say)
    }

    pub(super) fn conflict_reconciled(&self, where_: &Path, root: &Path, row: &Map<String, Value>, say: &mut Vec<String>) -> Option<Value> {
        if !row.get("apply").and_then(Value::as_bool).unwrap_or(false) {
            return None;
        }
        let lane = row.get("lane").and_then(Value::as_str).unwrap_or("").to_owned();
        let tip = row.get("tip").and_then(Value::as_str).unwrap_or("").to_owned();
        let base = row.get("base").and_then(Value::as_str).unwrap_or("").to_owned();
        if tip.is_empty() || base.is_empty() {
            return None;
        }
        let s = self.settings();
        let repo = self.repo(&super::checkout_root(where_).unwrap_or_else(|| where_.to_owned()));
        // Only a tip the trunk holds is landed (a retry of it is refused as an empty lane, or answered already on main).
        if tip != base && !repo.is_ancestor(&tip, &base, s.walk_max, s.clock_skew).unwrap_or(false) {
            return None;
        }
        let landed = |t: &str| t == tip || repo.is_ancestor(t, &tip, s.walk_max, s.clock_skew).unwrap_or(false);
        let identity = self.custody(root, row, &lane);
        self.conflict_close(root, &lane, identity, &base, Some(&landed), say)
    }

    pub(super) fn conflict_members_landed(&self, root: &Path, row: &Map<String, Value>, say: &mut Vec<String>) -> Option<Value> {
        let head = row.get("head").and_then(Value::as_str).unwrap_or("").to_owned();
        let members = row.get("train").and_then(|t| t.get("members")).and_then(Value::as_array)?;
        let mut closed = Map::new();
        for m in members {
            let Some(lane) = m.get("lane").and_then(Value::as_str) else { continue };
            let identity = match m.get("identity").and_then(Value::as_str).filter(|i| !i.is_empty()) {
                Some(id) => Ok(id.to_owned()),
                None => Err(format!("{lane} carries no boarding identity")),
            };
            if let Some(c) = self.conflict_close(root, lane, identity, &head, None, say) {
                closed.insert(lane.to_owned(), c);
            }
        }
        (!closed.is_empty()).then(|| json!({"members": closed}))
    }

    fn conflict_close(
        &self,
        root: &Path,
        lane: &str,
        identity: Result<String, String>,
        head: &str,
        subsumed: Option<&dyn Fn(&str) -> bool>,
        say: &mut Vec<String>,
    ) -> Option<Value> {
        let latch = self.latch(root);
        let handed = latch_lock(&latch, self.settings().git_timeout)
            .and_then(|g| identity.map(|id| (g, id)))
            .and_then(|(g, id)| self.open_deliveries(&latch, root, &id).map(|h| (g, id, h)));
        let (_guard, identity, (handed, epoch)) = match handed {
            Ok(got) => got,
            Err(why) => {
                let reason = format!("delivery custody is UNKNOWN ({why}); nothing is closed for {lane}");
                say.push(format!("conflict: {reason}"));
                return Some(json!({"closed": null, "deliveries": null, "why": reason}));
            }
        };
        let mut pending = pending_read(&latch);
        let active = match &pending {
            Ok(claims) => claims.iter().any(|(key, claim)| claim_epoch(key, claim, &identity) == Some(epoch)),
            Err(e) if handed.is_empty() => {
                let reason = format!("pending delivery custody is UNKNOWN ({e}); nothing is closed for {lane}");
                say.push(format!("conflict: {reason}"));
                return Some(json!({"closed": null, "deliveries": null, "why": reason}));
            }
            Err(_) => false, // Known open rows still close; that also invalidates their epoch's unreadable claims.
        };
        if let Some(landed) = subsumed {
            // A reconciliation closes only obligations the landed tip discharges: every open delivery and claim of this
            // epoch names that tip or one of its ancestors. One newer obligation (a tip the landed one does not contain)
            // closes nothing, since a close ends every open delivery of the ref.
            let claimed: Vec<String> = match &pending {
                Ok(claims) => claims
                    .iter()
                    .filter(|(key, claim)| claim_epoch(key, claim, &identity) == Some(epoch))
                    .map(|(_, claim)| claim.pointer("/row/tip").and_then(Value::as_str).unwrap_or("").to_owned())
                    .collect(),
                Err(_) => vec![String::new()],
            };
            let tips = handed.iter().map(|h| h.get("tip").and_then(Value::as_str).unwrap_or("").to_owned()).chain(claimed);
            if let Some(newer) = tips.into_iter().find(|t| t.is_empty() || !landed(t)) {
                if handed.is_empty() && !active {
                    return None;
                }
                let reason = format!(
                    "{lane} is already on the trunk, but its open obligation for {} is not part of it; nothing is closed",
                    if newer.is_empty() { "an unreadable tip".to_owned() } else { short12(Some(&newer)) }
                );
                say.push(format!("conflict: {reason}"));
                return Some(json!({"closed": null, "deliveries": handed.len(), "why": reason}));
            }
        }
        let closed = !handed.is_empty() || active;
        if closed {
            // Publish the epoch boundary before removing any claims. A retry only uses its current epoch's key even
            // if pruning fails, and a later close of stale claims alone never adds another epoch.
            let close = json!({"identity": identity, "lane": lane, "spelled": lane, "closed": head, "ts": now()});
            if let Err(e) = append_locked(&latch, &close) {
                let reason = format!("could not persist the close of {lane}'s delivery ({e}); pending claims were left unchanged");
                say.push(format!("conflict: {reason}"));
                return Some(json!({"closed": null, "deliveries": handed.len(), "why": reason}));
            }
        }
        let cleanup = match &mut pending {
            Ok(claims) => {
                let before = claims.len();
                claims.retain(|key, claim| !claim_epoch(key, claim, &identity).is_some_and(|n| n < epoch || (n == epoch && closed)));
                if claims.len() == before { Ok(()) } else { pending_write(&latch, claims) }
            }
            Err(e) => Err(e.clone()),
        };
        if let Err(e) = cleanup {
            say.push(format!("conflict: could not prune {lane}'s pending claims ({e}); closed epochs cannot retry"));
        }
        if closed {
            let what = if handed.is_empty() { "a pending claim".to_owned() } else { format!("{} delivery(ies)", handed.len()) };
            say.push(format!("conflict: {lane} landed after {what}; the next conflict on it is told again"));
        }
        closed.then(|| json!({"closed": head, "deliveries": handed.len()}))
    }
}

fn message(lane: &str, conflict: &Conflict, where_: &Path) -> String {
    let files: Vec<String> = conflict.files.iter().map(|p| shell_quote(p)).collect();
    let trunk = conflict.trunk.as_deref().unwrap_or("?");
    let resolve = format!(
        "Resolve and re-land: `cd {} && git merge --no-edit {trunk}`, resolve {}, `git add` each, `git commit --no-edit`, then `fleet land --apply`.",
        shell_quote(&where_.to_string_lossy()),
        files.join(" ")
    );
    format!(
        "[ACT] resolve the merge conflict that refused the land of {lane}. Merging the trunk {trunk} into the lane's tip {} conflicts in: {}. {resolve} The re-land fetches the trunk again and pushes the resolved merge through the push-tests rung like any merge, so nothing lands untested.",
        conflict.tip.as_deref().unwrap_or("?"),
        files.join(", ")
    )
}

fn notice(lane: &str, conflict: &Conflict, author: &str) -> String {
    let files: Vec<String> = conflict.files.iter().map(|p| shell_quote(p)).collect();
    format!(
        "[FYI] no act for you: the land of {lane} was stopped by a merge conflict in {} (trunk {} into the lane's tip {}). Its author {author}, who also ran this land, holds the obligation to resolve it, so this is a notice to the routing seat and not a request. The re-land merges the trunk again and passes the push-tests rung, so nothing lands untested.",
        files.join(", "),
        conflict.trunk.as_deref().unwrap_or("?"),
        conflict.tip.as_deref().unwrap_or("?")
    )
}
