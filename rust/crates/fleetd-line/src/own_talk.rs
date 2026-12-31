//! Sits beside `look.rs`: never mixes the owner's talk into the `look` document. Ships empty (`[]`) so nothing is read or
//! sent until the owner presses Yes on the Guards page AND turns on their own switch on that home (`GET /v1/fleet/own-talk/setting`).
//! Only local DM talk between the owner and their agents written at or after `enabled_at` leaves; secret-bearing rows are
//! held back and the owner's words are never logged anywhere.
//!
//! Each home has a thread of its own, so a slow answer keeps no question waiting, and a Fleet without the word has none.

use crate::{opened, Curl, Ground, Join, SELF};
use fleetd_chat::deliverable::is_helper_dm;
use fleetd_chat::needs_act::{bears_owner_name, owner_names, sender_is_machine};
use fleetd_chat::outboundguard;
use fleetd_chat::read::{list_room_names, rows_since};
use fleetd_chat::render::{ack_ids, truthy, Row};
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_chat::store::{dm_room, ChatStore, DM_PREFIX};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::mask::{mask_prompt, mask_text};
use fleetd_infra::regex::{python, Regex};
use fleetd_infra::time::parse_ts_epoch;
use fleetd_seats::record::Register;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The setting: one word of [`Join::pair`] for each project whose home may keep a private copy of the owner's own talk with
/// their agents, for the owner alone. Only the owner's press on the Guards page writes it.
pub const OWN_TALK_KEY: &str = "chat.own_talk_copy";

const SETTING_DOOR: &str = "/v1/fleet/own-talk/setting";
const PUSH_DOOR: &str = "/v1/fleet/own-talk";
const VERSION: u32 = 1;
/// Maximum POST body size in UTF-8 bytes (`OWN_TALK_MAX_BYTES = 128 * 1024`).
const MOST_BYTES: usize = 128 << 10;
/// Maximum entries accepted in a single push batch (`OWN_TALK_MAX_BATCH = 100`).
const MAX_BATCH: usize = 100;
/// Maximum UTF-16 length of a single entry body (`OWN_TALK_MAX_BODY_CHARS = 8_000`).
const MAX_BODY_CHARS: usize = 8_000;
/// Maximum UTF-16 length of line metadata fields (`id`, `fleet`, `agent`, `project`).
const MAX_LINE_CHARS: usize = 120;
const CURSOR_MAX_BYTES: u64 = 64 << 10;

/// Pacing intervals in seconds: active push, idle/off poll, transient error backoff, and missing door (404).
const SOONEST: u64 = 15;
const IDLE: u64 = 30;
const LATEST: u64 = 60;
const NO_DOOR: u64 = 3600;
/// Leave rows younger than this (ms) for the next beat so a same-ms row in a lexicographically lower lane is not skipped.
const SETTLE_MS: i64 = 5_000;

/// Response from `GET /v1/fleet/own-talk/setting`.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct RemoteSetting {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) enabled_at: Option<i64>,
}

/// Wire entry matching `OwnTalkEntry` in `packages/shared-types/src/own-talk.ts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub(crate) id: String,
    pub(crate) at: i64,
    pub(crate) fleet: String,
    pub(crate) agent: String,
    pub(crate) project: String,
    pub(crate) speaker: String,
    pub(crate) body: String,
}

/// Response from `POST /v1/fleet/own-talk` (`OwnTalkPushResult`).
#[derive(Clone, Debug, Default, Deserialize)]
struct PushResult {
    #[serde(default)]
    accepted: usize,
    #[serde(default)]
    rejected_before_enabled: usize,
    #[serde(default)]
    rejected_secrets: usize,
    #[serde(default)]
    dropped_malformed: usize,
    #[serde(default)]
    dropped_overflow: usize,
    #[serde(default)]
    not_taken: usize,
    #[serde(default)]
    enabled_at: Option<i64>,
}

/// Per-home monotonic cursor watermark persisted on disk. Holds ONLY timestamps and opaque row ids — never any message text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Cursor {
    pub(crate) enabled_at: i64,
    pub(crate) sent_at: i64,
    pub(crate) sent_id: String,
}

/// When the next check/push is due, the current cursor watermark, and adaptive caps.
pub(crate) struct Pace {
    next: u64,
    pub(crate) cursor: Cursor,
    most_bytes: usize,
    max_batch: usize,
}

impl Default for Pace {
    fn default() -> Pace {
        Pace { next: 0, cursor: Cursor::default(), most_bytes: MOST_BYTES, max_batch: MAX_BATCH }
    }
}

impl Pace {
    pub(crate) fn with_cursor(cursor: Cursor) -> Pace {
        Pace { cursor, ..Pace::default() }
    }

    /// One tick of the sender clock (`now` in monotonic seconds):
    /// 1. Checks `may()` BEFORE polling the remote setting or reading any chat rows.
    /// 2. Polls `GET /v1/fleet/own-talk/setting`; if OFF / null `enabled_at` / error, reads NO chat rows and sends NOTHING.
    /// 3. Resets cursor whenever `enabled_at` changes (e.g. OFF -> ON with a newer `enabled_at`).
    /// 4. Collects only eligible owner DM rows at/after `enabled_at` and past cursor, bounded to 128 KiB & 100 entries.
    /// 5. Re-checks `may()` right BEFORE posting.
    /// 6. On `status == 200`, holds cursor ONLY on `dropped_overflow > 0` (shrinking batch); advances past permanent site
    ///    refusals (logging counts only) so the stream never wedges. Stops and resets on `403`.
    pub(crate) fn beat(
        &mut self,
        now: u64,
        fleet: &str,
        may: &dyn Fn() -> bool,
        get_setting: &dyn Fn() -> (u16, Option<RemoteSetting>),
        collect: &dyn Fn(i64, &Cursor) -> Vec<Entry>,
        post: &dyn Fn(&str) -> (u16, Option<Value>),
        save: &dyn Fn(&Cursor),
    ) {
        if now < self.next {
            return;
        }
        self.next = now + SOONEST;
        if !may() {
            return;
        }

        let enabled_at = match get_setting() {
            (404, _) => {
                self.next = now + NO_DOOR;
                return;
            }
            (200, Some(RemoteSetting { enabled: true, enabled_at: Some(at) })) if at > 0 => at,
            (200, Some(RemoteSetting { enabled: false, .. })) => {
                if self.cursor != Cursor::default() {
                    self.cursor = Cursor::default();
                    save(&self.cursor);
                }
                self.next = now + IDLE;
                return;
            }
            _ => {
                self.next = now + LATEST;
                return;
            }
        };

        if self.cursor.enabled_at != enabled_at {
            self.cursor = Cursor { enabled_at, sent_at: 0, sent_id: String::new() };
            save(&self.cursor);
        }

        let mut entries = collect(enabled_at, &self.cursor);
        entries.retain(|e| {
            e.at >= enabled_at
                && (e.at > self.cursor.sent_at
                    || (e.at == self.cursor.sent_at && e.id.as_str() > self.cursor.sent_id.as_str()))
        });
        if entries.is_empty() {
            self.next = now + IDLE;
            return;
        }

        let Some((body, packed)) = fit_batch(fleet, &entries, self.max_batch, self.most_bytes) else {
            self.next = now + LATEST;
            return;
        };

        // Re-check local owner allowlist right before any bytes leave this computer.
        if !may() {
            return;
        }

        let (status, said) = post(&body);
        match status {
            200 => match said.and_then(|v| serde_json::from_value::<PushResult>(v).ok()) {
                Some(res) => {
                    if let Some(remote_at) = res.enabled_at.filter(|&at| at > self.cursor.enabled_at) {
                        self.cursor = Cursor { enabled_at: remote_at, sent_at: 0, sent_id: String::new() };
                        save(&self.cursor);
                        self.next = now + SOONEST;
                        return;
                    }
                    if res.dropped_overflow > 0 {
                        // Never advance cursor past overflowed entries so nothing is silently lost.
                        if self.max_batch > 1 {
                            let taken = res.accepted.max(packed.saturating_sub(res.dropped_overflow));
                            self.max_batch = taken.max(1).min(self.max_batch / 2).max(1);
                        }
                        self.next = now + LATEST;
                    } else if packed > 0 {
                        // Permanent site refusals (secrets / before_enabled / malformed) are logged by count only
                        // (never any words) and must advance the cursor so they cannot wedge later talk forever.
                        if res.not_taken > 0 {
                            eprintln!(
                                "fleetd own talk: site did not take {} row(s) (before_enabled={}, secrets={}, malformed={}, accepted={})",
                                res.not_taken,
                                res.rejected_before_enabled,
                                res.rejected_secrets,
                                res.dropped_malformed,
                                res.accepted,
                            );
                        }
                        let last = &entries[packed - 1];
                        self.cursor.sent_at = last.at;
                        self.cursor.sent_id = last.id.clone();
                        save(&self.cursor);
                        self.next = now + SOONEST;
                    }
                }
                None => {
                    self.next = now + LATEST;
                }
            },
            403 => {
                // Remote switch turned off (`own_talk_off`) or forbidden: stop sending and clear cursor.
                if self.cursor != Cursor::default() {
                    self.cursor = Cursor::default();
                    save(&self.cursor);
                }
                self.next = now + IDLE;
            }
            404 => {
                self.next = now + NO_DOOR;
            }
            413 => {
                self.most_bytes = (body.len() / 2).max(4096);
                self.next = now + LATEST;
            }
            _ => {
                self.next = now + LATEST;
            }
        }
    }
}

/// Pack as many entries as fit in `max_batch` (<= 100) and `most_bytes` (<= 128 KiB), preserving ascending order.
pub(crate) fn fit_batch(fleet: &str, entries: &[Entry], max_batch: usize, most_bytes: usize) -> Option<(String, usize)> {
    let cap = max_batch.clamp(1, MAX_BATCH).min(entries.len());
    if cap == 0 {
        return None;
    }
    let fleet = clean_line(fleet, MAX_LINE_CHARS);
    if fleet.is_empty() {
        return None;
    }
    let mut batch: Vec<Entry> = Vec::with_capacity(cap);
    let mut last_body = None;
    for entry in &entries[..cap] {
        batch.push(entry.clone());
        let candidate = json!({ "v": VERSION, "fleet": fleet, "entries": &batch }).to_string();
        if candidate.len() <= most_bytes {
            last_body = Some((candidate, batch.len()));
        } else {
            batch.pop();
            // If even the first single entry exceeded most_bytes (e.g. after 413), trim its body to fit so one
            // oversized message cannot wedge the stream forever.
            if batch.is_empty() {
                let mut trimmed = entry.clone();
                let overhead = json!({ "v": VERSION, "fleet": fleet, "entries": [Entry { body: String::new(), ..trimmed.clone() }] })
                    .to_string()
                    .len();
                if overhead + 32 < most_bytes {
                    let budget = (most_bytes - overhead).saturating_sub(32) / 2;
                    trimmed.body = truncate_utf16(&trimmed.body, budget.min(MAX_BODY_CHARS));
                    if !trimmed.body.is_empty() {
                        let single = json!({ "v": VERSION, "fleet": fleet, "entries": [trimmed] }).to_string();
                        if single.len() <= most_bytes {
                            return Some((single, 1));
                        }
                    }
                }
            }
            break;
        }
    }
    last_body
}

/// Truncate `s` to at most `max_units` UTF-16 code units without splitting any character.
fn truncate_utf16(s: &str, max_units: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_units));
    let mut units = 0;
    for ch in s.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

fn clean_line(s: &str, max_units: usize) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if (c as u32) <= 0x1f || c == '\u{007f}' { ' ' } else { c })
        .collect();
    truncate_utf16(cleaned.trim(), max_units)
}

fn clean_body(s: &str, max_units: usize) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '\u{0000}'..='\u{0008}' | '\u{000b}' | '\u{000c}' | '\u{000e}'..='\u{001f}' | '\u{007f}' => ' ',
            _ => c,
        })
        .collect();
    truncate_utf16(cleaned.trim(), max_units)
}

/// Site-aligned secret patterns (in addition to `fleetd_infra::mask::mask_prompt` and `fleetd_chat::outboundguard`).
fn extra_secret_patterns() -> &'static [Regex] {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATS.get_or_init(|| {
        [
            r"\bsk-(?:ant-|proj-|or-v1-)?[A-Za-z0-9_-]{12,}",
            r"\bsk_(?:live|test)_[A-Za-z0-9]{12,}",
            r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{16,}",
            r"\bgithub_pat_[A-Za-z0-9_]{16,}",
            r"\bmcps_[A-Za-z0-9_-]{8,}",
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            r"BEGIN [A-Z0-9 ]*PRIVATE KEY",
            r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{10,}",
            r"\bxox[abps]-[A-Za-z0-9-]{10,}",
            r"\bAIza[0-9A-Za-z_-]{20,}",
            r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
            r#"\b(?:ANTHROPIC_API_KEY|OPENAI_API_KEY|GEMINI_API_KEY|AWS_SECRET_ACCESS_KEY|GITHUB_TOKEN|CF_API_TOKEN|CLOUDFLARE_API_TOKEN)\s*=\s*[^\s"']+"#,
        ]
        .into_iter()
        .map(|pat| python(pat).expect("own-talk secret pattern compiles"))
        .collect()
    })
}

/// True when `text` contains a key, token, secret, env dump, or the room-line's own bearer key.
/// When `prompt_code` is true (message body), also catches standalone pasted OTP / device / opaque codes via `mask_prompt`;
/// metadata identifiers (`id`, `fleet`, `agent`, `project`) use `mask_text` so long seat names with digits are not false-positived.
#[cfg(test)]
pub(crate) fn holds_secret(text: &str, line_key: &str, settings: Option<&ChatSettings>) -> bool {
    holds_secret_inner(text, line_key, settings, true)
}

fn holds_secret_inner(text: &str, line_key: &str, settings: Option<&ChatSettings>, prompt_code: bool) -> bool {
    if text.is_empty() {
        return false;
    }
    if !line_key.is_empty() && text.contains(line_key) {
        return true;
    }
    if if prompt_code { mask_prompt(text) != text } else { mask_text(text) != text } {
        return true;
    }
    if outboundguard::check(text, "own-talk", settings).is_some() {
        return true;
    }
    extra_secret_patterns().iter().any(|rx| rx.is_match(text))
}

fn entry_holds_secret(entry: &Entry, raw_body: &str, line_key: &str, settings: Option<&ChatSettings>) -> bool {
    holds_secret_inner(raw_body, line_key, settings, true)
        || holds_secret_inner(&entry.body, line_key, settings, true)
        || holds_secret_inner(&entry.id, line_key, settings, false)
        || holds_secret_inner(&entry.fleet, line_key, settings, false)
        || holds_secret_inner(&entry.agent, line_key, settings, false)
        || holds_secret_inner(&entry.project, line_key, settings, false)
}

/// Strip the trailing `-{8 hex}` blake2b suffix that `fleetd_chat::store::seat_key` appends to DM lane filenames.
fn strip_seat_key_hash(slug: &str) -> &str {
    match slug.rsplit_once('-') {
        Some((head, tail)) if !head.is_empty() && tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => slug,
    }
}

/// Short host label for the `fleet` field, matching `fleetd-console` `machine_short_hostname`.
fn fleet_label() -> String {
    let raw = {
        #[cfg(target_os = "linux")]
        {
            ["/proc/sys/kernel/hostname", "/etc/hostname"]
                .into_iter()
                .find_map(|p| String::from_utf8(read_regular(Path::new(p)).ok()?).ok())
                .or_else(|| std::env::var("HOSTNAME").ok())
        }
        #[cfg(not(target_os = "linux"))]
        {
            std::env::var("HOSTNAME").ok()
        }
    };
    let first = raw.as_deref().unwrap_or("").trim().split('.').next().unwrap_or("");
    let label: String = first
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    let trimmed = label.trim_matches('-');
    if trimmed.is_empty() { "fleet".to_owned() } else { clean_line(trimmed, MAX_LINE_CHARS) }
}

/// Map `dm-<seat>` (lowercase) -> `(canonical_seat_name, project_name)` from the local seat register.
fn seat_projects(state_root: &Path, global: &Path) -> BTreeMap<String, (String, String)> {
    let register = Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.to_path_buf());
    let Ok(members) = register.members_map() else {
        return BTreeMap::new();
    };
    members
        .into_iter()
        .map(|(seat, rec)| {
            let project = rec.get("project").and_then(Value::as_str).unwrap_or("").to_owned();
            (dm_room(&seat).to_lowercase(), (seat, project))
        })
        .collect()
}

fn is_owner_name(name: &str, owners: &[String]) -> bool {
    !name.is_empty() && owners.iter().any(|o| o.eq_ignore_ascii_case(name))
}

fn row_id(lane: &str, row: &Row, ts: &str, from: &str, raw_body: &str) -> String {
    if let Some(id) = row.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        clean_line(&format!("{lane}:{id}"), MAX_LINE_CHARS)
    } else {
        let digest = sha256_hex(format!("{lane}\n{ts}\n{from}\n{raw_body}").as_bytes());
        clean_line(&format!("{lane}:{}", &digest[..16]), MAX_LINE_CHARS)
    }
}

/// Convert one row from a DM lane into an `Entry` if and only if it is genuine owner <-> agent talk at/after `enabled_at`
/// and free of secrets. Shared/group/remote/foreign/machine/helper/redacted rows return `None`.
#[allow(clippy::too_many_arguments)]
fn row_to_entry(
    lane: &str,
    lane_slug: &str,
    is_owner_inbox: bool,
    row: &Row,
    owners: &[String],
    seats: &BTreeMap<String, (String, String)>,
    fleet: &str,
    line_key: &str,
    settings: &ChatSettings,
    enabled_at: i64,
    cursor: &Cursor,
    settle_before_ms: i64,
) -> Option<Entry> {
    // Never send foreign/remote rows, redacted tombstones, reactions, acks, ambient/machine notices, or helper DMs.
    if row.get("foreign").is_some_and(|v| !v.is_null())
        || row.get("redacted").is_some_and(|v| !v.is_null())
        || truthy(row.get("react"))
        || truthy(row.get("ambient"))
        || !ack_ids(row).is_empty()
        || sender_is_machine(row)
        || is_helper_dm(row)
        || row.contains_key("helper")
    {
        return None;
    }

    let ts = row.get("ts").and_then(Value::as_str)?;
    let epoch = parse_ts_epoch(ts)?;
    if !epoch.is_finite() || epoch <= 0.0 {
        return None;
    }
    let at = (epoch * 1000.0).floor() as i64;
    if at < enabled_at || at < cursor.sent_at || at > settle_before_ms {
        return None;
    }

    let raw_body = row.get("text").and_then(Value::as_str)?;
    let body = clean_body(raw_body, MAX_BODY_CHARS);
    if body.is_empty() {
        return None;
    }

    let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
    if from.is_empty() {
        return None;
    }
    let from_is_owner = bears_owner_name(row, owners);

    let (speaker, agent) = if is_owner_inbox {
        if from_is_owner {
            let target = row
                .get("rfrom")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_owner_name(s, owners))
                .or_else(|| {
                    row.get("to")
                        .and_then(Value::as_array)?
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .find(|s| !s.is_empty() && !is_owner_name(s, owners))
                })?;
            ("person", target.to_owned())
        } else if fleetd_chat::names::is_seat_token(from) {
            ("agent", from.to_owned())
        } else {
            return None;
        }
    } else {
        let canonical = seats
            .get(&lane.to_lowercase())
            .map(|(seat, _)| seat.clone())
            .or_else(|| row.get("dm").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
            .unwrap_or_else(|| strip_seat_key_hash(lane_slug).to_owned());
        if from_is_owner {
            ("person", canonical)
        } else if dm_room(from).eq_ignore_ascii_case(lane) {
            // Skip agent-to-agent replies inside the seat's DM lane.
            if let Some(rfrom) = row.get("rfrom").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                if !is_owner_name(rfrom, owners) && !rfrom.eq_ignore_ascii_case(from) {
                    return None;
                }
            }
            if let Some(to) = row.get("to").and_then(Value::as_array) {
                let recipients: Vec<&str> = to.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).collect();
                if !recipients.is_empty()
                    && !recipients.iter().any(|r| is_owner_name(r, owners))
                    && recipients.iter().any(|r| !r.eq_ignore_ascii_case(from) && !r.eq_ignore_ascii_case(lane_slug))
                {
                    return None;
                }
            }
            ("agent", canonical)
        } else {
            // Another seat or third party writing into this agent's DM lane is not the owner's talk.
            return None;
        }
    };

    let id = row_id(lane, row, ts, from, raw_body);
    if id.is_empty() || (at == cursor.sent_at && id.as_str() <= cursor.sent_id.as_str()) {
        return None;
    }

    let project = seats
        .get(&dm_room(&agent).to_lowercase())
        .map(|(_, proj)| clean_line(proj, MAX_LINE_CHARS))
        .unwrap_or_default();
    let agent = clean_line(&agent, MAX_LINE_CHARS);
    let fleet = clean_line(fleet, MAX_LINE_CHARS);
    if agent.is_empty() || fleet.is_empty() {
        return None;
    }

    let entry = Entry { id, at, fleet, agent, project, speaker: speaker.to_owned(), body };
    if entry_holds_secret(&entry, raw_body, line_key, Some(settings)) {
        return None;
    }
    Some(entry)
}

/// Read ONLY the owner's DM lanes for rows written at or after `enabled_at` and newer than `cursor`.
pub(crate) fn collect_entries(
    store: &ChatStore,
    state_root: &Path,
    global: &Path,
    fleet: &str,
    line_key: &str,
    enabled_at: i64,
    cursor: &Cursor,
    now_ms: i64,
) -> Vec<Entry> {
    let settings = store.settings();
    let owners = owner_names(&settings);
    if owners.is_empty() {
        return Vec::new();
    }
    let Ok(all_rooms) = list_room_names(store, true) else {
        return Vec::new();
    };
    let floor_ms = enabled_at.max(cursor.sent_at);
    let settle_before_ms = now_ms.saturating_sub(SETTLE_MS);
    let after_epoch_s = (floor_ms / 1000).saturating_sub(1);
    let seats = seat_projects(state_root, global);
    let mut entries = Vec::new();

    for lane in all_rooms.into_iter().filter(|r| r.starts_with(DM_PREFIX) && !fleetd_chat::store::is_person_lane(r)) {
        let Some(lane_slug) = lane.strip_prefix(DM_PREFIX).filter(|s| !s.is_empty()) else {
            continue;
        };
        let is_owner_inbox = owners.iter().any(|o| dm_room(o).eq_ignore_ascii_case(&lane));
        let Ok(rows) = rows_since(store, &lane, after_epoch_s) else {
            continue;
        };
        for row in rows {
            if let Some(entry) = row_to_entry(
                &lane,
                lane_slug,
                is_owner_inbox,
                &row,
                &owners,
                &seats,
                fleet,
                line_key,
                &settings,
                enabled_at,
                cursor,
                settle_before_ms,
            ) {
                entries.push(entry);
            }
        }
    }

    entries.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    entries.dedup_by(|a, b| a.id == b.id);
    entries
}

fn cursor_path(global: &Path, name: &str) -> PathBuf {
    global.join(".state").join("room-line").join(format!("{name}.own-talk.json"))
}

fn load_cursor(global: &Path, name: &str) -> Cursor {
    read_no_follow(&cursor_path(global, name), CURSOR_MAX_BYTES, false)
        .ok()
        .and_then(|(bytes, _)| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_cursor(global: &Path, name: &str, cursor: &Cursor) {
    let path = cursor_path(global, name);
    if *cursor == Cursor::default() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = create_private_dirs(dir);
    }
    if let Ok(bytes) = serde_json::to_vec(cursor) {
        let _ = replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 });
    }
}

/// Whether the owner allows copying own talk to this home now: as `chat.own_talk_copy` is written now, for the project the
/// line's key opens there now. A word for another project or unreachable line stands for nothing.
pub(crate) fn named_now(store: &ChatStore, global: &Path, join: &Join) -> bool {
    opened(global, join).is_some_and(|(id, _)| store.settings().words(OWN_TALK_KEY).contains(&join.pair(&id)))
}

/// The homes that may receive the owner's own talk now, by the words that asked for each.
pub struct OwnTalks {
    ground: Ground,
    running: BTreeMap<String, Arc<AtomicBool>>,
}

impl OwnTalks {
    pub fn new(ground: Ground) -> OwnTalks {
        OwnTalks { ground, running: BTreeMap::new() }
    }

    /// `lines` is `chat.join_rooms` and `homes` is [`OWN_TALK_KEY`]: a line that a word of the second names by project and
    /// address has a thread of its own. Whether its key opens that very project there is re-checked before each scan and post.
    pub fn set(&mut self, lines: &[String], homes: &[String]) -> bool {
        let named = |join: &Join| {
            join.url != SELF
                && homes
                    .iter()
                    .filter_map(|home| Join::apart(home))
                    .any(|(project, url, _)| (project, url) == (&*join.project, &*join.url))
        };
        let wanted: BTreeMap<&String, Join> = lines
            .iter()
            .filter_map(|line| Some((line, Join::read(line).ok().filter(named)?)))
            .collect();
        let before = self.running.len();
        self.running.retain(|line, stop| {
            let stays = wanted.contains_key(line);
            stop.store(!stays, Ordering::Relaxed);
            stays
        });
        let mut changed = self.running.len() != before;
        for (line, join) in wanted {
            if self.running.contains_key(line) {
                continue;
            }
            let (stop, ground) = (Arc::new(AtomicBool::new(false)), self.ground.clone());
            let seen = Arc::clone(&stop);
            let run = move || fleetd_infra::dutyio::fold("fleetd-own-talk", || stay(&join, &ground, &seen));
            match std::thread::Builder::new().name("fleetd-own-talk".into()).spawn(run) {
                Ok(_) => {
                    self.running.insert(line.clone(), stop);
                    changed = true;
                }
                Err(e) => eprintln!("fleetd own talk: no thread: {e}"),
            }
        }
        changed
    }
}

impl Drop for OwnTalks {
    fn drop(&mut self) {
        for stop in self.running.values() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// The thread of one home, until `stop`. Never logs any chat text or owner words.
fn stay(join: &Join, ground: &Ground, stop: &AtomicBool) {
    let store = ChatStore::new(&ground.chat_dir, &ground.state_root).with_settings_root(&ground.global);
    let fleet = fleet_label();
    let may = || !stop.load(Ordering::Relaxed) && named_now(&store, &ground.global, join);
    let line_key = || ground.permitted_key(join, &may);
    let get_setting = || match line_key() {
        Some(key) => Curl { url: join.url.clone(), key }.call_for::<RemoteSetting>(15, SETTING_DOOR, None),
        None => (0, None),
    };
    let collect = |enabled_at: i64, cursor: &Cursor| {
        let Some(key) = line_key() else { return Vec::new() };
        let now_ms = (fleetd_infra::time::now_epoch() * 1000.0).floor() as i64;
        collect_entries(&store, &ground.state_root, &ground.global, &fleet, &key, enabled_at, cursor, now_ms)
    };
    let post = |body: &str| match line_key() {
        Some(key) => Curl { url: join.url.clone(), key }.call_for::<Value>(30, PUSH_DOOR, Some(body)),
        None => (0, None),
    };
    let save = |cursor: &Cursor| save_cursor(&ground.global, &join.name, cursor);

    let (began, mut pace) = (Instant::now(), Pace::with_cursor(load_cursor(&ground.global, &join.name)));
    while !stop.load(Ordering::Relaxed) {
        let beat = std::panic::AssertUnwindSafe(|| {
            pace.beat(began.elapsed().as_secs(), &fleet, &may, &get_setting, &collect, &post, &save);
        });
        if std::panic::catch_unwind(beat).is_err() {
            eprintln!("fleetd own talk {}: a pass broke off; retrying on the next tick", join.name);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-own-talk-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join(".state/room-line")).unwrap();
        std::fs::create_dir_all(dir.join("chat/dm")).unwrap();
        dir
    }

    fn iso(ms: i64) -> String {
        let secs = ms / 1000;
        let rem_ms = (ms % 1000).max(0) as u32;
        let base = fleetd_infra::time::UtcTimestamp::from_unix_parts(secs, 0).unwrap().format_utc_seconds();
        if rem_ms == 0 {
            base
        } else {
            format!("{}.{:03}Z", base.trim_end_matches('Z'), rem_ms)
        }
    }

    fn write_room(chat_dir: &Path, room: &str, rows: &[Value]) {
        let path = if let Some(rest) = room.strip_prefix(DM_PREFIX) {
            chat_dir.join("dm").join(format!("{rest}.jsonl"))
        } else {
            chat_dir.join(format!("{room}.jsonl"))
        };
        let mut text = String::new();
        for r in rows {
            text.push_str(&r.to_string());
            text.push('\n');
        }
        std::fs::write(path, text).unwrap();
    }

    // danger: secret: owner talk must never leave when local allowlist is absent, unreadable, or names another project.
    #[test]
    fn off_locally_sends_nothing_and_rechecks_before_post() {
        let global = scratch("off-local");
        let join = Join::read("kite-club=https://rooms.example.org callers=everyone").unwrap();
        let store = ChatStore::new(global.join("chat"), &global).with_settings_root(&global);
        let opens = |home: &str, id: &str| {
            std::fs::write(global.join(".state/room-line/kite-club.json"), json!({"home": home, "opens": [id, "Kites"]}).to_string()).unwrap();
        };
        opens("https://rooms.example.org", "proj:kites/club");

        for (label, said) in [
            ("empty settings", json!({}).to_string()),
            ("only members_may_ask", json!({"chat.members_may_ask": [join.pair("proj:kites/club")]}).to_string()),
            ("different project id", json!({OWN_TALK_KEY: [join.pair("proj:kites/other")]}).to_string()),
            ("not a list", json!({OWN_TALK_KEY: join.pair("proj:kites/club")}).to_string()),
            ("unreadable json", "{".to_owned()),
        ] {
            std::fs::write(global.join("settings.json"), said).unwrap();
            let (polled, read, posted) = (RefCell::new(0), RefCell::new(0), RefCell::new(0));
            let mut pace = Pace::default();
            pace.beat(
                0,
                "hub",
                &|| named_now(&store, &global, &join),
                &|| { *polled.borrow_mut() += 1; (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })) },
                &|_, _| { *read.borrow_mut() += 1; vec![] },
                &|_| { *posted.borrow_mut() += 1; (200, Some(json!({"accepted": 0, "not_taken": 0}))) },
                &|_| {},
            );
            assert_eq!((*polled.borrow(), *read.borrow(), *posted.borrow()), (0, 0, 0), "{label}");
        }

        // Revoked locally AFTER setting poll and chat read, right before POST: nothing posted.
        let (asked, posted) = (RefCell::new(0), RefCell::new(0));
        let entry = Entry { id: "dm-a:1".into(), at: 2_000, fleet: "hub".into(), agent: "alpha".into(), project: "fleet".into(), speaker: "person".into(), body: "hello".into() };
        Pace::default().beat(
            0,
            "hub",
            &|| { *asked.borrow_mut() += 1; *asked.borrow() == 1 },
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })),
            &|_, _| vec![entry.clone()],
            &|_| { *posted.borrow_mut() += 1; (200, Some(json!({"accepted": 1, "not_taken": 0}))) },
            &|_| {},
        );
        assert_eq!((*asked.borrow(), *posted.borrow()), (2, 0));
        let _ = std::fs::remove_dir_all(&global);
    }

    // danger: secret: when remote switch is OFF or setting poll fails, no chat rows are read and nothing is posted.
    #[test]
    fn on_locally_but_remote_off_or_error_reads_and_sends_nothing() {
        for (label, resp) in [
            ("remote off", (200, Some(RemoteSetting { enabled: false, enabled_at: None }))),
            ("remote enabled without timestamp", (200, Some(RemoteSetting { enabled: true, enabled_at: None }))),
            ("remote 500", (500, None)),
            ("remote 404", (404, None)),
            ("network failure", (0, None)),
        ] {
            let (read, posted) = (RefCell::new(0), RefCell::new(0));
            let mut pace = Pace::default();
            pace.beat(
                0,
                "hub",
                &|| true,
                &|| resp.clone(),
                &|_, _| { *read.borrow_mut() += 1; vec![] },
                &|_| { *posted.borrow_mut() += 1; (200, Some(json!({"accepted": 0, "not_taken": 0}))) },
                &|_| {},
            );
            assert_eq!((*read.borrow(), *posted.borrow()), (0, 0), "{label}");
        }
    }

    // danger: secret: only owner DM rows at/after enabled_at leave; secrets, shared rooms, agent-to-agent DMs, foreign, machine, helper, and redacted rows are all held back.
    #[test]
    fn sends_only_post_enabled_at_owner_dm_rows_and_skips_secrets() {
        let global = scratch("filter");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::write(global.join("seats/alpha-claude.json"), json!({"seat": "alpha-claude", "project": "fleet"}).to_string()).unwrap();
        std::fs::write(global.join("settings.json"), json!({"chat.owner_names": ["sam"]}).to_string()).unwrap();
        let store = ChatStore::new(&chat_dir, &global).with_settings_root(&global);

        let t0: i64 = 1_735_600_000_000;
        let t_before = t0 - 5_000;
        let t_at = t0;
        let t_after1 = t0 + 1_000;
        let t_after2 = t0 + 2_000;
        let t_after3 = t0 + 3_000;
        let t_after4 = t0 + 4_000;
        let t_after5 = t0 + 5_000;
        let line_key = "room-line-synthetic-key-0123456789";

        let alpha_lane = dm_room("alpha-claude");
        let sam_lane = dm_room("sam");

        // Owner <-> alpha-claude DM lane (canonical `dm_room` hash-suffixed filename)
        write_room(&chat_dir, &alpha_lane, &[
            // Before enabled_at -> MUST be excluded
            json!({"id": "r-old", "ts": iso(t_before), "from": "sam", "origin": "web", "text": "before switch"}),
            // Exactly at enabled_at -> MUST be included (speaker = person)
            json!({"id": "r-at", "ts": iso(t_at), "from": "sam", "origin": "web", "text": "how is the build?"}),
            // Agent reply to owner -> MUST be included (speaker = agent)
            json!({"id": "r-reply", "ts": iso(t_after1), "from": "alpha-claude", "rfrom": "sam", "text": "all green on job 42"}),
            // Secret rows -> MUST be held back
            json!({"id": "r-ghp", "ts": iso(t_after2), "from": "sam", "text": format!("use {}_{}", "ghp", "a1B2c3D4e5F6g7H8i9J0")}),
            json!({"id": "r-sk", "ts": iso(t_after2), "from": "sam", "text": format!("key {}{}", "sk-ant-", "api03-1234567890abcdef")}),
            json!({"id": "r-mcps", "ts": iso(t_after2), "from": "sam", "text": format!("token {}{}", "mcps_", "1234567890ab")}),
            json!({"id": "r-linekey", "ts": iso(t_after2), "from": "alpha-claude", "text": format!("the line key is {line_key}")}),
            json!({"id": "r-stripe", "ts": iso(t_after2), "from": "sam", "text": format!("{}{}", "sk_live_", "1234567890abcdef")}),
            json!({"id": "r-env", "ts": iso(t_after2), "from": "alpha-claude", "text": "declare -x SECRET=1\nexport API=2"}),
            // Third-party agent DM into alpha-claude -> MUST be excluded
            json!({"id": "r-peer", "ts": iso(t_after3), "from": "beta-codex", "text": "hey alpha review my PR"}),
            // alpha-claude replying to beta-codex -> MUST be excluded
            json!({"id": "r-peer-reply", "ts": iso(t_after3), "from": "alpha-claude", "rfrom": "beta-codex", "to": ["beta-codex"], "text": "on it beta"}),
            // Machine / foreign / redacted / helper / react rows -> MUST be excluded
            json!({"id": "r-mach", "ts": iso(t_after4), "from": "fleetd", "text": "daemon restarted"}),
            json!({"id": "r-foreign", "ts": iso(t_after4), "from": "sam", "foreign": {"service": "ext"}, "text": "from outside"}),
            json!({"id": "r-redacted", "ts": iso(t_after4), "from": "sam", "redacted": {"by": "sam", "at": iso(t_after4), "because": "oops"}, "text": "[redacted]"}),
            json!({"id": "r-helper", "ts": iso(t_after4), "from": "alpha-claude", "helper": "h1", "text": "internal subagent note"}),
            json!({"id": "r-react", "ts": iso(t_after4), "from": "sam", "react": "thumbsup", "text": "+1"}),
        ]);

        // Owner's own inbox (`dm_room("sam")`): agent DM'ing owner directly -> included!
        write_room(&chat_dir, &sam_lane, &[
            json!({"id": "r-dm-owner", "ts": iso(t_after5), "from": "alpha-claude", "text": "ready for your review"}),
        ]);

        // Shared/group room -> MUST NEVER be sent even if owner spoke there!
        write_room(&chat_dir, "general", &[
            json!({"id": "r-gen", "ts": iso(t_after1), "from": "sam", "text": "hello shared room"}),
        ]);
        write_room(&chat_dir, "kite-questions", &[
            json!({"id": "r-q", "ts": iso(t_after1), "from": "sam", "text": "hello remote questions room"}),
        ]);

        let entries = collect_entries(&store, &global, &global, "hub", line_key, t0, &Cursor::default(), t_after5 + 10_000);
        let summary: Vec<(String, &str, &str, &str, &str)> = entries
            .iter()
            .map(|e| (e.id.clone(), e.speaker.as_str(), e.agent.as_str(), e.project.as_str(), e.body.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (format!("{alpha_lane}:r-at"), "person", "alpha-claude", "fleet", "how is the build?"),
                (format!("{alpha_lane}:r-reply"), "agent", "alpha-claude", "fleet", "all green on job 42"),
                (format!("{sam_lane}:r-dm-owner"), "agent", "alpha-claude", "fleet", "ready for your review"),
            ]
        );
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn remote_403_stops_sending_and_off_then_on_never_sends_pre_new_enabled_at() {
        let posted = RefCell::new(Vec::<Value>::new());
        let saved = RefCell::new(Vec::<Cursor>::new());
        let mut pace = Pace::default();
        let e1 = Entry { id: "dm-a:1".into(), at: 1_500, fleet: "hub".into(), agent: "alpha".into(), project: "fleet".into(), speaker: "person".into(), body: "first".into() };
        let e2 = Entry { id: "dm-a:2".into(), at: 2_500, fleet: "hub".into(), agent: "alpha".into(), project: "fleet".into(), speaker: "agent".into(), body: "second".into() };

        // Enabled at t=1000 -> sends e1, server responds 403 own_talk_off -> cursor cleared!
        pace.beat(
            0,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })),
            &|_, _| vec![e1.clone()],
            &|body| { posted.borrow_mut().push(serde_json::from_str(body).unwrap()); (403, Some(json!({"error": "own_talk_off"}))) },
            &|c| saved.borrow_mut().push(c.clone()),
        );
        assert_eq!(pace.cursor, Cursor::default());
        assert_eq!(posted.borrow().len(), 1);

        // Next tick while still backing off (< IDLE) does nothing.
        pace.beat(
            10,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(2_000) })),
            &|_, _| vec![e1.clone(), e2.clone()],
            &|body| { posted.borrow_mut().push(serde_json::from_str(body).unwrap()); (200, Some(json!({"accepted": 1, "not_taken": 0}))) },
            &|c| saved.borrow_mut().push(c.clone()),
        );
        assert_eq!(posted.borrow().len(), 1);

        // Re-enabled later with newer enabled_at = 2000: even if collect returned e1 (at=1500), Pace drops e1 and sends ONLY e2!
        pace.beat(
            40,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(2_000) })),
            &|_, _| vec![e1.clone(), e2.clone()],
            &|body| { posted.borrow_mut().push(serde_json::from_str(body).unwrap()); (200, Some(json!({"accepted": 1, "not_taken": 0}))) },
            &|c| saved.borrow_mut().push(c.clone()),
        );
        assert_eq!(posted.borrow().len(), 2);
        let second_batch = &posted.borrow()[1];
        assert_eq!(second_batch["v"], 1);
        assert_eq!(second_batch["fleet"], "hub");
        assert_eq!(second_batch["entries"].as_array().unwrap().len(), 1);
        assert_eq!(second_batch["entries"][0]["id"], "dm-a:2");
        assert_eq!(pace.cursor, Cursor { enabled_at: 2_000, sent_at: 2_500, sent_id: "dm-a:2".into() });
    }

    #[test]
    fn not_taken_does_not_advance_cursor_and_retries_without_losing_entries() {
        let mut pace = Pace::default();
        let e1 = Entry { id: "dm-a:1".into(), at: 2_000, fleet: "hub".into(), agent: "alpha".into(), project: "fleet".into(), speaker: "person".into(), body: "one".into() };
        let e2 = Entry { id: "dm-a:2".into(), at: 3_000, fleet: "hub".into(), agent: "alpha".into(), project: "fleet".into(), speaker: "agent".into(), body: "two".into() };

        // Server returns not_taken: 1 -> cursor MUST NOT advance past untaken entries!
        let sent_counts = RefCell::new(Vec::<usize>::new());
        pace.beat(
            0,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })),
            &|_, _| vec![e1.clone(), e2.clone()],
            &|body| {
                let v: Value = serde_json::from_str(body).unwrap();
                sent_counts.borrow_mut().push(v["entries"].as_array().unwrap().len());
                (200, Some(json!({"accepted": 1, "dropped_overflow": 1, "not_taken": 1, "enabled_at": 1_000})))
            },
            &|_| {},
        );
        assert_eq!(pace.cursor.sent_at, 0);
        assert_eq!(pace.cursor.sent_id, "");
        assert_eq!(*sent_counts.borrow(), vec![2]);

        // After backoff, retry sends cleanly (smaller batch due to overflow shrink) and advances cursor only when not_taken == 0!
        pace.beat(
            65,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })),
            &|_, _| vec![e1.clone(), e2.clone()],
            &|body| {
                let v: Value = serde_json::from_str(body).unwrap();
                let n = v["entries"].as_array().unwrap().len();
                sent_counts.borrow_mut().push(n);
                (200, Some(json!({"accepted": n, "not_taken": 0, "enabled_at": 1_000})))
            },
            &|_| {},
        );
        assert_eq!(pace.cursor.sent_id, "dm-a:1");
        pace.beat(
            85,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })),
            &|_, _| vec![e1.clone(), e2.clone()],
            &|body| {
                let v: Value = serde_json::from_str(body).unwrap();
                let n = v["entries"].as_array().unwrap().len();
                sent_counts.borrow_mut().push(n);
                (200, Some(json!({"accepted": n, "not_taken": 0, "enabled_at": 1_000})))
            },
            &|_| {},
        );
        assert_eq!(pace.cursor.sent_id, "dm-a:2");
        assert_eq!(*sent_counts.borrow(), vec![2, 1, 1]);
    }

    #[test]
    fn batch_respects_100_entry_and_128_kib_caps() {
        // 150 small entries -> capped at 100 per push.
        let many: Vec<Entry> = (0..150)
            .map(|i| Entry {
                id: format!("dm-a:{i:04}"),
                at: 10_000 + i,
                fleet: "hub".into(),
                agent: "alpha".into(),
                project: "fleet".into(),
                speaker: "person".into(),
                body: "short message".into(),
            })
            .collect();
        let (body, count) = fit_batch("hub", &many, MAX_BATCH, MOST_BYTES).unwrap();
        assert_eq!(count, 100);
        assert!(body.len() <= MOST_BYTES);

        // 40 large (~6 KiB) entries -> capped by 128 KiB byte limit well before 100.
        let big: Vec<Entry> = (0..40)
            .map(|i| Entry {
                id: format!("dm-a:big-{i:04}"),
                at: 20_000 + i,
                fleet: "hub".into(),
                agent: "alpha".into(),
                project: "fleet".into(),
                speaker: "agent".into(),
                body: "x".repeat(6_000),
            })
            .collect();
        let (body, count) = fit_batch("hub", &big, MAX_BATCH, MOST_BYTES).unwrap();
        assert!(count > 0 && count < 40, "expected partial batch under 128 KiB, got {count}");
        assert!(body.len() <= MOST_BYTES, "body {} exceeded {}", body.len(), MOST_BYTES);
    }

    // Permanent site refusals (rejected_secrets / rejected_before_enabled / dropped_malformed with dropped_overflow == 0)
    // must advance the cursor past the batch so a permanently refused row cannot wedge everything behind it.
    #[test]
    fn permanent_site_refusal_does_not_wedge_cursor() {
        let mut pace = Pace::default();
        // Exact shape where local word-boundary regex admits it while site lookahead rejects it.
        let refused_body = format!("note {}{}_x", "AKIA", "0123456789ABCDEF");
        assert!(!holds_secret(&refused_body, "", None), "test assumes local scanner lets this shape through to site");
        let e1 = Entry { id: "dm-a:1".into(), at: 2_000, fleet: "hub".into(), agent: "alpha".into(), project: "fleet".into(), speaker: "person".into(), body: refused_body };
        let e2 = Entry { id: "dm-a:2".into(), at: 3_000, fleet: "hub".into(), agent: "alpha".into(), project: "fleet".into(), speaker: "agent".into(), body: "follow-up after refused row".into() };

        let posted_ids = RefCell::new(Vec::<Vec<String>>::new());
        // Beat 1: e1 is refused by site as rejected_secrets=1, dropped_overflow=0, not_taken=1.
        pace.beat(
            0,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })),
            &|_, _| vec![e1.clone()],
            &|body| {
                let v: Value = serde_json::from_str(body).unwrap();
                let ids: Vec<String> = v["entries"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_owned()).collect();
                posted_ids.borrow_mut().push(ids);
                (200, Some(json!({"accepted": 0, "rejected_before_enabled": 0, "rejected_secrets": 1, "dropped_malformed": 0, "dropped_overflow": 0, "not_taken": 1, "enabled_at": 1_000})))
            },
            &|_| {},
        );
        assert_eq!(pace.cursor.sent_at, 2_000);
        assert_eq!(pace.cursor.sent_id, "dm-a:1");

        // Beat 2: e2 arrives behind e1 and is delivered cleanly without re-sending e1.
        pace.beat(
            20,
            "hub",
            &|| true,
            &|| (200, Some(RemoteSetting { enabled: true, enabled_at: Some(1_000) })),
            &|_, _| vec![e1.clone(), e2.clone()],
            &|body| {
                let v: Value = serde_json::from_str(body).unwrap();
                let ids: Vec<String> = v["entries"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_owned()).collect();
                posted_ids.borrow_mut().push(ids);
                (200, Some(json!({"accepted": 1, "rejected_before_enabled": 0, "rejected_secrets": 0, "dropped_malformed": 0, "dropped_overflow": 0, "not_taken": 0, "enabled_at": 1_000})))
            },
            &|_| {},
        );
        assert_eq!(pace.cursor.sent_at, 3_000);
        assert_eq!(pace.cursor.sent_id, "dm-a:2");
        assert_eq!(*posted_ids.borrow(), vec![vec!["dm-a:1".to_owned()], vec!["dm-a:2".to_owned()]]);
    }

    // A 5-second settle window holds brand-new rows for the next beat so a same-ms row in a lexicographically lower lane
    // written right after a send cannot be skipped by the (at, id) cursor.
    #[test]
    fn settle_window_holds_rows_younger_than_five_seconds_until_next_beat() {
        let global = scratch("settle");
        let chat_dir = global.join("chat");
        std::fs::write(global.join("settings.json"), json!({"chat.owner_names": ["sam"]}).to_string()).unwrap();
        let store = ChatStore::new(&chat_dir, &global).with_settings_root(&global);

        let now_ms: i64 = 1_735_600_100_000;
        let t_settled = now_ms - 6_000;
        let t_fresh = now_ms - 2_000;
        let alpha_lane = dm_room("alpha-claude");
        let zeta_lane = dm_room("zeta-codex");

        write_room(&chat_dir, &zeta_lane, &[
            json!({"id": "r-settled", "ts": iso(t_settled), "from": "sam", "text": "older than 5s"}),
            json!({"id": "r-fresh-z", "ts": iso(t_fresh), "from": "sam", "text": "younger than 5s"}),
        ]);

        // At now_ms: only the 6s-old row ships; the 2s-old row waits.
        let first = collect_entries(&store, &global, &global, "hub", "", now_ms - 20_000, &Cursor::default(), now_ms);
        assert_eq!(first.iter().map(|e| e.body.as_str()).collect::<Vec<_>>(), vec!["older than 5s"]);

        // Before the 5s window elapses, a lexicographically lower lane writes at the exact same timestamp t_fresh.
        write_room(&chat_dir, &alpha_lane, &[
            json!({"id": "r-fresh-a", "ts": iso(t_fresh), "from": "sam", "text": "same-ms lower lane"}),
        ]);
        let cursor = Cursor { enabled_at: now_ms - 20_000, sent_at: first[0].at, sent_id: first[0].id.clone() };

        // Still < 5s old at now_ms + 2_000 -> neither fresh row ships yet.
        let still_waiting = collect_entries(&store, &global, &global, "hub", "", now_ms - 20_000, &cursor, now_ms + 2_000);
        assert!(still_waiting.is_empty(), "rows < 5s old must wait: {still_waiting:?}");

        // Once now advances to t_fresh + 5_000 (now_ms + 3_000), BOTH same-ms rows ship together in order!
        let settled = collect_entries(&store, &global, &global, "hub", "", now_ms - 20_000, &cursor, now_ms + 3_000);
        assert_eq!(
            settled.iter().map(|e| e.body.as_str()).collect::<Vec<_>>(),
            vec!["same-ms lower lane", "younger than 5s"]
        );
        let _ = std::fs::remove_dir_all(&global);
    }
}
