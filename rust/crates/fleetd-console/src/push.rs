//! Owner-device Web Push: the console's `/api/owner/push` and the sender a landed card rides.
//!
//! The VAPID key pair is `run/owner-push-vapid.p8` (mode 0600), generated once and kept across
//! restarts: a browser that subscribed under the old key must keep getting pushes after a flip,
//! and `console_push.js` compares `applicationServerKey` on every page draw.
//!
//! Sends are RFC 8291 `aes128gcm` + RFC 8292 VAPID through `fleetd_infra::webpush`, POSTed by one
//! bounded curl child with the headers the contract fixes: `TTL: 2419200`, `Urgency: high`, plain
//! JSON, no Topic and no apns-* headers. A 404 or 410 deletes the row (lesson 6: reinstalled
//! apps leave rows that still answer 201). `console.push_enabled` (default off) gates card sends
//! only — an explicit `test` press is the owner's own diagnostic and answers regardless.

use crate::sessions::{self, write_private};
use fleetd_infra::curlcfg::curl_quote;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, LockGuard};
use fleetd_infra::json::{decode, encode};
use fleetd_infra::pushproof;
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::webpush::{self, Vapid};
use serde_json::{json, Map, Value};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The one write route push subscriptions use; it is in `console.write_routes`' shipped default,
/// so the owner-device write gate admits it exactly like every other page write.
pub use crate::registry::post::PUSH as PATH;
/// The worker's "I showed it" and "he tapped it": actions on [`PATH`] that leave no owner-write receipt or session renewal.
pub const SHOWN: &str = "shown";
pub const OPENED: &str = "opened";

const STORE_FILE: &str = "run/owner-push.json";
const VAPID_FILE: &str = "run/owner-push-vapid.p8";
/// One row per subscribed browser; the owner's devices number in the single digits, so 32 is
/// generous headroom and still bounds what one settings flip can fan out to.
const MAX_ROWS: usize = 32;
/// The push services the console will POST to. Exact hosts plus their subdomains: WNS hands out
/// `*.notify.windows.com` endpoints, and a subdomain of a listed push host is still that host's
/// service. Everything else — including `http:`, userinfo, and lookalike suffixes — is refused
/// before a row is written, so a stored endpoint can never aim the sender at an arbitrary URL.
const ALLOWED_HOSTS: &[&str] = &[
    "web.push.apple.com",
    "fcm.googleapis.com",
    "updates.push.services.mozilla.com",
    "notify.windows.com",
];
/// Whether the tailnet's word for a device's system names a phone or a tablet. No word, or any other, is not one.
pub fn phone_os(os: &str) -> bool {
    ["android", "ios", "ipados"].iter().any(|name| os.eq_ignore_ascii_case(name))
}

/// The card id charset `console_sw.js` accepts (`/^[A-Za-z0-9_.:-]{1,128}$/`); the same bound
/// here keeps a `?card=` echo and a push payload inside what the worker will open.
fn card_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// The push endpoint's `scheme://host[:port]` — the VAPID `aud` claim. `None` when the endpoint
/// is not an https URL on an allow-listed host.
fn endpoint_origin(endpoint: &str) -> Option<String> {
    let rest = endpoint.strip_prefix("https://")?;
    if rest.is_empty() || rest.len() > 2048 || rest.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('[') {
        return None;
    }
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    // A plain DNS name only: `%2f` or `\` before a listed suffix is a host two URL readers can disagree on.
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        || !ALLOWED_HOSTS
            .iter()
            .any(|ok| host == *ok || host.ends_with(&format!(".{ok}")))
    {
        return None;
    }
    // The port, when one is written, is 443 and nothing else: push services answer on the
    // default https port, and any other port would let a stored endpoint aim the sender at
    // a service's nonstandard listener.
    if let Some((_, port)) = authority.rsplit_once(':') {
        if port != "443" {
            return None;
        }
    }
    Some(format!("https://{authority}"))
}

/// One stored subscription. `p256dh`/`auth` stay base64url in the file — the wire form the
/// browser gave — and decode once per send.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Row {
    device: String,
    endpoint: String,
    p256dh: String,
    auth: String,
    installed: bool,
    /// Last subscribe/renew write, unix seconds — the eviction order at MAX_ROWS.
    seen: f64,
}

/// The console's push hub: the subscription file, the VAPID key, and the one curl transport.
/// Cheap to construct — the subscription file is read fresh under its lock on every operation,
/// so the console's instance and the notifier's instance can never hold divergent tables.
pub struct PushHub {
    state_root: PathBuf,
    global: PathBuf,
    vapid: Vapid,
    /// In-memory rows for an empty `state_root` (tests); the file is the store otherwise.
    memory: std::sync::Mutex<Vec<Row>>,
}

impl PushHub {
    /// Open (or create) the hub under `state_root`, with `global` for the live settings read.
    /// An empty `state_root` keeps rows and the VAPID key in memory only — a test's hub.
    pub fn open(state_root: &Path, global: &Path) -> io::Result<Arc<Self>> {
        let vapid = load_or_make_vapid(state_root)?;
        Ok(Arc::new(Self {
            state_root: state_root.to_path_buf(),
            global: global.to_path_buf(),
            vapid,
            memory: std::sync::Mutex::new(Vec::new()),
        }))
    }

    /// The VAPID public key, base64url — the page's `data-push-key` and the `applicationServerKey`
    /// every subscription is made under.
    pub fn public_key_b64(&self) -> &str {
        self.vapid.public_key_b64()
    }

    /// `<global>/settings.json`'s object with every lapsed `until` value put back, as the console's device lookup
    /// reads it: an enrollment that ended must end here too. No file is no setting; one that does not read is an error.
    fn live_settings(&self) -> Result<Map<String, Value>, String> {
        match crate::owner_reads::read_json_opt(&self.global.join("settings.json"), 1 << 20)? {
            None => Ok(Map::new()),
            Some((Value::Object(map), _)) => {
                let mut view = fleetd_infra::settings_until::until_view(&map, self.now_s());
                fleetd_infra::settings_keyed::merge_shipped(&mut view, fleetd_infra::settings_read::shipped_fleet_json());
                fleetd_infra::device_map::state_shipped(&mut view);
                Ok(view)
            }
            Some(_) => Err("settings.json is not a JSON object".to_owned()),
        }
    }

    /// The VAPID `sub` contact (the project's public page). Never the console's own address:
    /// the claim goes to Apple, Google and Mozilla in clear.
    fn subject(&self) -> String {
        const PUSH_SUBJECT: &str = "https://github.com/akapug/fleet";
        PUSH_SUBJECT.to_owned()
    }

    // -- the subscription table -------------------------------------------------------------

    fn store_path(&self) -> Option<PathBuf> {
        (!self.state_root.as_os_str().is_empty()).then(|| self.state_root.join(STORE_FILE))
    }

    fn lock_path(&self) -> Option<PathBuf> {
        self.store_path().map(|p| {
            let mut s = p.as_os_str().to_owned();
            s.push(".lock");
            PathBuf::from(s)
        })
    }

    /// The rows as stored, or empty when there is no file / it does not parse (same fail-closed
    /// read the sessions table takes: nothing is admitted the file did not prove).
    fn read_rows(&self) -> Vec<Row> {
        let Some(path) = self.store_path() else {
            return self.memory.lock().unwrap_or_else(|p| p.into_inner()).clone();
        };
        let limit = (MAX_ROWS * 1024 + 4096) as u64;
        let Ok((bytes, _)) = read_no_follow(&path, limit, false) else {
            return Vec::new();
        };
        decode::<Value>(&bytes).map(|doc| rows_from_doc(&doc)).unwrap_or_default()
    }

    /// The rows for a read-modify-write, stricter than [`Self::read_rows`]: a MISSING file is
    /// an empty table, but a file that exists and does not read or parse is an `Err` — the
    /// caller must not overwrite it with its own rows and silently wipe every other device's
    /// subscriptions on a transient fault.
    fn read_rows_strict(&self, path: &Path) -> io::Result<Vec<Row>> {
        let limit = (MAX_ROWS * 1024 + 4096) as u64;
        let (bytes, _) = match read_no_follow(path, limit, false) {
            Ok(got) => got,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let doc = decode::<Value>(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if !doc.get("rows").is_some_and(Value::is_array) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "owner-push.json has no rows array"));
        }
        Ok(rows_from_doc(&doc))
    }

    /// Read-modify-write the table under `owner-push.json.lock` (flock, the ledger's own
    /// mechanism), so the console's and the notifier's hubs — and a test's two handles — never
    /// interleave a lost update. `f` sees the freshest rows inside the lock.
    fn update_rows<R>(&self, f: impl FnOnce(&mut Vec<Row>) -> R) -> io::Result<R> {
        let Some(path) = self.store_path() else {
            let mut rows = self.memory.lock().unwrap_or_else(|p| p.into_inner());
            return Ok(f(&mut rows));
        };
        let lock = self.lock_path().expect("store path implies lock path");
        // `run/` may not exist yet on a fresh state root: the lock file's open does not mkdir.
        if let Some(dir) = lock.parent() {
            create_private_dirs(dir)?;
        }
        let _held = LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(2), Duration::from_millis(5))?;
        let mut rows = self.read_rows_strict(&path)?;
        let out = f(&mut rows);
        let body = encode(&json!({"v": 1, "rows": rows}))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_private(&path, &body)?;
        Ok(out)
    }

    fn now_s(&self) -> f64 {
        UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
    }

    // -- POST /api/owner/push ---------------------------------------------------------------

    /// One owner-device write, already through the page gate (same-page Origin, `X-Fleet-Page`,
    /// a live bound session — `device_write` ran before this). `device` is the verified
    /// `login/node` binding; rows are keyed to it.
    pub fn handle_post(&self, device: &str, phone: bool, fields: &Map<String, Value>) -> (u16, Value) {
        let action = fields.get("action").and_then(Value::as_str).unwrap_or("");
        let endpoint = fields.get("endpoint").and_then(Value::as_str).unwrap_or("");
        if action == SHOWN || action == OPENED {
            return self.receipt(device, phone, action == OPENED, fields.get("id").and_then(Value::as_str).unwrap_or(""), fields.get("at").and_then(Value::as_f64));
        }
        if !matches!(action, "subscribe" | "renew" | "test" | "remove") {
            return (400, json!({"error": "action is subscribe, renew, test or remove"}));
        }
        if endpoint_origin(endpoint).is_none() {
            return (400, json!({"error": "endpoint is not an https URL on a known push service"}));
        }
        match action {
            "subscribe" => self.subscribe(device, endpoint, fields),
            "renew" => self.renew(device, endpoint),
            "test" => self.test(device, endpoint),
            "remove" => self.remove(device, endpoint),
            _ => unreachable!(),
        }
    }

    fn subscribe(&self, device: &str, endpoint: &str, fields: &Map<String, Value>) -> (u16, Value) {
        let Some(keys) = fields.get("keys").and_then(Value::as_object) else {
            return (400, json!({"error": "keys {p256dh, auth} are required"}));
        };
        let (Some(p256dh), Some(auth)) = (
            keys.get("p256dh").and_then(Value::as_str).and_then(webpush::b64u_decode),
            keys.get("auth").and_then(Value::as_str).and_then(webpush::b64u_decode),
        ) else {
            return (400, json!({"error": "keys.p256dh and keys.auth are base64url"}));
        };
        if p256dh.len() != 65 || p256dh[0] != 0x04 || auth.is_empty() || auth.len() > 255 {
            return (400, json!({"error": "keys.p256dh is a 65-byte uncompressed point and keys.auth its secret"}));
        }
        let installed = fields.get("installed").and_then(Value::as_bool).unwrap_or(false);
        let row = Row {
            device: device.to_owned(),
            endpoint: endpoint.to_owned(),
            p256dh: keys["p256dh"].as_str().unwrap_or("").to_owned(),
            auth: keys["auth"].as_str().unwrap_or("").to_owned(),
            installed,
            seen: self.now_s(),
        };
        match self.update_rows(|rows| {
            rows.retain(|r| r.endpoint != endpoint);
            if rows.len() >= MAX_ROWS {
                if let Some(oldest) = rows.iter().enumerate().min_by(|a, b| a.1.seen.total_cmp(&b.1.seen)).map(|(i, _)| i) {
                    rows.remove(oldest);
                }
            }
            rows.push(row);
        }) {
            Ok(()) => (200, json!({"ok": true})),
            Err(e) => (503, json!({"error": format!("the subscription could not be saved: {e}")})),
        }
    }

    /// `{known:true}` for a live row of THIS device, else `{known:false}` — and never a write:
    /// the page asks on every draw, so this stays a read. "Live" is the row's existence; dead
    /// endpoints are already gone (404/410 prune, `remove`, device sign-out's send-time check).
    fn renew(&self, device: &str, endpoint: &str) -> (u16, Value) {
        let known = self.read_rows().iter().any(|r| r.device == device && r.endpoint == endpoint);
        (200, json!({"known": known}))
    }

    /// Delete the row; ok when it is already gone — the browser's `remove` must never fail on
    /// a row the console already pruned.
    fn remove(&self, device: &str, endpoint: &str) -> (u16, Value) {
        match self.update_rows(|rows| rows.retain(|r| !(r.device == device && r.endpoint == endpoint))) {
            Ok(()) => (200, json!({"ok": true})),
            Err(e) => (503, json!({"error": format!("the subscription could not be removed: {e}")})),
        }
    }

    /// `{"kind":"test"}` to THIS endpoint now — the device test's proof the whole path works.
    /// A send the push service refuses as gone (404/410) prunes the row like a card send does.
    fn test(&self, device: &str, endpoint: &str) -> (u16, Value) {
        let Some(row) = self
            .read_rows()
            .into_iter()
            .find(|r| r.device == device && r.endpoint == endpoint)
        else {
            return (404, json!({"error": "fleet can no longer reach this device. Turn messages off and on again."}));
        };
        // Its id is on record like any push's, so the device's "shown" of it counts.
        let id = fleetd_infra::crypto::random_bytes::<6>().map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap_or_default();
        let _ = pushproof::note_sent(&self.global, pushproof::Sent { id: id.clone(), kind: "test".to_owned(), at: self.now_s(), owed: None, devices: vec![device.to_owned()] });
        match self.deliver(&row, json!({"kind": "test", "id": id}).to_string().as_bytes()) {
            Ok(status) if (200..300).contains(&status) => (200, json!({"ok": true})),
            Ok(status) if status == 404 || status == 410 => {
                let _ = self.update_rows(|rows| rows.retain(|r| r.endpoint != endpoint));
                (502, json!({"error": "fleet can no longer reach this device. Turn messages off and on again."}))
            }
            Ok(_status) => (502, json!({"error": "the message service of this phone did not take it. Try again in a few minutes."})),
            Err(why) => (502, json!({"error": why})),
        }
    }

    /// The device's worker showed or opened the push `id`.
    fn receipt(&self, device: &str, phone: bool, opened: bool, id: &str, at_ms: Option<f64>) -> (u16, Value) {
        let now = self.now_s();
        let hour = if opened {
            now
        } else {
            let arrival = pushproof::read(&self.global).ok().and_then(|book| book.sent.iter().find(|r| r.id == id).map(|row| row.at));
            match at_ms.filter(|ms| ms.is_finite() && *ms > 0.0).map(|ms| ms / 1000.0) {
                // The phone's hour, while it is neither in the future nor older than two days.
                Some(shown) if shown <= now && shown >= now - 2.0 * 86_400.0 => shown,
                // In the future or older than two days: the hour of arrival.
                Some(_) => arrival.unwrap_or(now),
                // No hour said: the hour of the word.
                None => now,
            }
        };
        let res = if opened {
            pushproof::note_opened(&self.global, id, device, phone, hour)
        } else {
            pushproof::note_shown(&self.global, id, device, phone, hour)
        };
        match res {
            Ok(known) => (200, json!({"ok": true, "known": known})),
            Err(e) => (503, json!({"error": format!("the receipt could not be saved: {e}")})),
        }
    }

    /// The Settings page's table: each kind, when a phone and when another device last showed it, and which way it
    /// goes now.
    pub fn notice_table(&self) -> String {
        let (Ok(settings), Ok(book)) = (self.live_settings(), pushproof::read(&self.global)) else {
            return "<h2>Messages by kind</h2><p class=\"notice\">The record of shown messages did not read.</p>".to_owned();
        };
        let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc()
            .default_of("notify.phone_kinds")
            .map(fleetd_store::settings::val::to_serde);
        let reaching: std::collections::BTreeSet<&str> = settings.get("notify.phone_kinds").or(shipped.as_ref())
            .and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let mut kinds = reaching.clone();
        kinds.extend(book.phone.keys().chain(book.shown.keys()).map(String::as_str).filter(|k| *k != "test"));
        let chosen = settings.get(fleetd_infra::parts::PHONE).and_then(Value::as_str);
        let web = settings.get("console.push_enabled").and_then(Value::as_bool) == Some(true) && fleetd_infra::parts::phone_web(chosen);
        let days = pushproof::SHOWN_DAYS_DEFAULT;
        let now = self.now_s();
        let rows: String = kinds.iter().map(|kind| {
            let last = |answers: &std::collections::BTreeMap<String, pushproof::Shown>| answers.get(*kind).map_or_else(|| "never".to_owned(), |s| {
                let node = crate::render::esc(s.device.rsplit('/').next().unwrap_or(""));
                let ago = |t: f64| format!("{} ago", crate::render::ago_words((now - t).max(0.0) as u64));
                match (s.at > 0.0, s.tapped_at) {
                    (true, Some(tap)) => format!("shown {}, tapped {}, {node}", ago(s.at), ago(tap)),
                    (false, Some(tap)) => format!("tapped {}, {node}", ago(tap)),
                    _ => format!("{}, {node}", ago(s.at)),
                }
            });
            let (phone, other) = (last(&book.phone), last(&book.shown));
            let way = if !reaching.contains(kind) { "held for the digest" }
                else if chosen == Some("none") { "nowhere" }
                else if !fleetd_infra::parts::phone_ntfy(chosen) { "web" }
                else if !web { "ntfy" }
                else if chosen == Some(pushproof::PROVEN) && book.proven(kind, now, days) { "web, ntfy if not shown" }
                else { "web and ntfy" };
            format!("<tr><td><code>{}</code></td><td>{phone}</td><td>{other}</td><td>{way}</td></tr>", crate::render::esc(kind))
        }).collect();
        format!("<h2>Messages by kind</h2><div class=\"scroll\"><table class=\"cols\"><tr><th>Kind</th><th>A phone showed</th><th>Another device showed</th><th>Goes by</th></tr>{rows}</table></div>\
            <p class=\"notice\">Only a phone's answer counts as proof. A computer's proves nothing for the phone.</p>")
    }

    // -- sending --------------------------------------------------------------------------------

    /// The rows a card may go to now, from one settings read: none while `console.push_enabled` is off or `notify.phone` leaves web out.
    fn card_rows(&self) -> Result<Vec<Row>, String> {
        let settings = self.live_settings()?;
        if settings.get("console.push_enabled").and_then(Value::as_bool) != Some(true)
            || !fleetd_infra::parts::phone_web(settings.get(fleetd_infra::parts::PHONE).and_then(Value::as_str))
        {
            return Ok(Vec::new());
        }
        Ok(self.read_rows().into_iter().filter(|row| self.row_admitted(&settings, row)).collect())
    }

    /// Whether a push has a device to go to. A settings file that does not read answers true, so the send is tried
    /// and its reason is recorded rather than the leg going quietly missing.
    pub fn ready(&self) -> bool {
        self.card_rows().map_or(true, |rows| !rows.is_empty())
    }

    /// A card landed on On You: `{"card":"ID"}` is the whole payload; the worker shows only
    /// "A card is waiting on you." and builds the link itself, so a push can never send the owner
    /// anywhere but `/on-you?card=`.
    pub fn send_card(&self, card_id: &str, id: &str, kind: &str) -> Result<(), String> {
        if !card_id_ok(card_id) {
            return Err("the card id is not one the phone's worker opens".to_owned());
        }
        self.send(&json!({"card": card_id, "id": id, "kind": kind}))
    }

    /// What no card stands for: the worker shows `title` with `text` under it, and a press opens `page` of this console.
    pub fn send_alarm(&self, title: &str, text: &str, page: &str, id: &str, kind: &str) -> Result<(), String> {
        // A push service takes 4,096 bytes, sealed.
        let mut room = 3_000;
        let text: String = text.trim().chars().take_while(|c| {
            room -= if c.is_ascii_control() || matches!(c, '"' | '\\') { 6 } else { c.len_utf8() as i32 };
            room >= 0
        }).collect();
        self.send(&json!({"alarm": title.chars().take(200).collect::<String>(), "text": text, "page": page, "id": id, "kind": kind}))
    }

    /// Every device at once, each under its own curl bound. Ok when one push service took it; else why each refused,
    /// naming the node and never the endpoint (it is a capability).
    fn send(&self, message: &Value) -> Result<(), String> {
        let payload = encode(message).map_err(|e| e.to_string())?;
        let rows = self.card_rows()?;
        if rows.is_empty() {
            return Err("no signed-in owner device is subscribed".to_owned());
        }
        if let Some(id) = message.get("id").and_then(Value::as_str) {
            let targets: Vec<String> = rows.iter().map(|r| r.device.clone()).collect();
            let _ = pushproof::note_devices(&self.global, id, &targets);
        }
        let answers: Vec<Result<u16, String>> = std::thread::scope(|scope| {
            let sends: Vec<_> = rows.iter().map(|row| scope.spawn(|| fleetd_infra::dutyio::fold("console-push", || self.deliver(row, &payload)))).collect();
            sends.into_iter().map(|s| s.join().unwrap_or_else(|_| Err("the send panicked".to_owned()))).collect()
        });
        let (mut took, mut gone, mut refused) = (false, Vec::new(), Vec::new());
        for (row, answer) in rows.iter().zip(answers) {
            let why = match answer {
                Ok(200..=299) => { took = true; continue }
                Ok(status) => {
                    if matches!(status, 404 | 410) { gone.push(row.endpoint.as_str()); }
                    format!("the push service answered {status}")
                }
                Err(why) => why,
            };
            refused.push(format!("{}: {why}", row.device.rsplit('/').next().unwrap_or("")));
        }
        if !gone.is_empty() {
            if let Err(e) = self.update_rows(|rows| rows.retain(|r| !gone.contains(&r.endpoint.as_str()))) {
                refused.push(format!("the ended subscriptions could not be removed: {e}"));
            }
        }
        let why = refused.join("; ");
        if took {
            if !why.is_empty() { eprintln!("fleetd: owner push: {why}"); }
            return Ok(());
        }
        Err(why)
    }

    /// Both halves of "this row may receive right now", re-read live on every send and never
    /// cached: the device still holds a bound session (`run/owner-sessions.json` — sign-out and
    /// revoke purge it) AND is still enrolled in the settings file itself — removing a device
    /// from `console.owner_devices` must stop its pushes NOW, not when its session TTL ends.
    fn row_admitted(&self, settings: &Map<String, Value>, row: &Row) -> bool {
        sessions::device_signed_in(&self.state_root, &row.device) && device_enrolled(settings, &row.device)
    }

    /// Seal and POST one row's payload; the push service's status on success, or why not.
    /// A 404/410 is a status like any other — the caller decides to prune.
    fn deliver(&self, row: &Row, plaintext: &[u8]) -> Result<u16, String> {
        let Some(origin) = endpoint_origin(&row.endpoint) else {
            return Err("the stored endpoint is not an https push-service URL".to_owned());
        };
        let (Some(p256dh), Some(auth)) = (
            webpush::b64u_decode(&row.p256dh),
            webpush::b64u_decode(&row.auth),
        ) else {
            return Err("the stored subscription keys do not decode".to_owned());
        };
        let body = webpush::seal(&p256dh, &auth, plaintext).map_err(|e| format!("the payload would not seal: {e}"))?;
        let authorization = self
            .vapid
            .authorization(&origin, self.now_s() as i64, &self.subject())
            .map_err(|e| format!("the VAPID assertion would not sign: {e}"))?;
        #[cfg(any(test, feature = "test-support"))]
        if let Some(status) = try_test_deliver(&self.state_root, &row.device, &row.endpoint, &authorization, &body, plaintext) {
            return status;
        }
        post_push(&row.endpoint, &authorization, &body)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_transport {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};

    #[derive(Clone, Debug)]
    pub struct DeliveredPush {
        pub device: String,
        pub endpoint: String,
        pub authorization: String,
        pub sealed_len: usize,
        pub payload: Value,
    }

    type Sink = Arc<dyn Fn(DeliveredPush) -> Result<u16, String> + Send + Sync>;

    fn sinks() -> &'static Mutex<BTreeMap<PathBuf, Sink>> {
        static SINKS: OnceLock<Mutex<BTreeMap<PathBuf, Sink>>> = OnceLock::new();
        SINKS.get_or_init(|| Mutex::new(BTreeMap::new()))
    }

    fn key(state_root: &Path) -> PathBuf {
        std::fs::canonicalize(state_root).unwrap_or_else(|_| state_root.to_path_buf())
    }

    pub struct TestPushGuard {
        key: PathBuf,
    }

    impl Drop for TestPushGuard {
        fn drop(&mut self) {
            sinks().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        }
    }

    /// Intercept sealed Web Push deliveries for `state_root` AFTER full admission, allow-list,
    /// RFC 8291 encryption and VAPID signing, so a toy-fleet test never touches the network or a real phone.
    pub fn intercept(state_root: &Path, sink: Sink) -> TestPushGuard {
        let key = key(state_root);
        sinks().lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), sink);
        TestPushGuard { key }
    }

    pub(super) fn deliver(
        state_root: &Path,
        device: &str,
        endpoint: &str,
        authorization: &str,
        sealed: &[u8],
        plaintext: &[u8],
    ) -> Option<Result<u16, String>> {
        let sink = sinks().lock().unwrap_or_else(|e| e.into_inner()).get(&key(state_root)).cloned()?;
        let payload = serde_json::from_slice(plaintext).unwrap_or(Value::Null);
        Some(sink(DeliveredPush {
            device: device.to_owned(),
            endpoint: endpoint.to_owned(),
            authorization: authorization.to_owned(),
            sealed_len: sealed.len(),
            payload,
        }))
    }
}

#[cfg(any(test, feature = "test-support"))]
fn try_test_deliver(
    state_root: &Path,
    device: &str,
    endpoint: &str,
    authorization: &str,
    sealed: &[u8],
    plaintext: &[u8],
) -> Option<Result<u16, String>> {
    test_transport::deliver(state_root, device, endpoint, authorization, sealed, plaintext)
}

/// The `rows` array of a decoded store document as `Row`s: a row that does not decode is
/// skipped (a corrupt row can never send anyway), and a row whose endpoint no longer passes
/// the allow list is dropped here so the table stays self-cleaning across an allow-list
/// change.
fn rows_from_doc(doc: &Value) -> Vec<Row> {
    doc["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| serde_json::from_value::<Row>(v.clone()).ok())
        .filter(|r| endpoint_origin(&r.endpoint).is_some())
        .collect()
}

/// Whether `device` (a `login/node` binding) is still enrolled, by the console's own reading of the lists.
/// `enrolled` answers a tri-state — a list that does not read is "nobody knows", which a send takes as no.
fn device_enrolled(settings: &Map<String, Value>, device: &str) -> bool {
    let Some((login, id)) = device.split_once('/') else { return false };
    !login.is_empty() && !id.is_empty() && crate::http::enrolled(settings, device) == Some(true)
}

// -- the transport: one bounded curl child, the request on stdin --------------------------------

const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_ANSWER_CAP: usize = 4096;

/// POST the sealed body to the push endpoint. Only the status matters — the answer's bytes are
/// dropped (`output = /dev/null`), so a response body can never be mistaken for part of the
/// protocol. No `--fail` (404/410 must arrive as statuses to prune on) and no `--location` (a
/// push endpoint does not legitimately redirect; following one would re-aim the VAPID `aud`).
fn post_push(endpoint: &str, authorization: &str, body: &[u8]) -> Result<u16, String> {
    // The ciphertext is binary and a curl config string cannot carry arbitrary bytes, so the
    // body goes through a 0600 file, named by `data-binary = @path`.
    let file = std::env::temp_dir().join(format!(
        ".fleet-push-{}-{}.bin",
        std::process::id(),
        fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("no random name: {e}"))?)
    ));
    write_private(&file, body).map_err(|e| format!("the push body could not be staged: {e}"))?;
    let _cleanup = RemoveOnDrop(file.clone());

    let mut config = Vec::new();
    config.extend_from_slice(b"url = ");
    curl_quote(&mut config, endpoint.as_bytes());
    config.push(b'\n');
    for header in [
        format!("Authorization: {authorization}"),
        "Content-Encoding: aes128gcm".to_owned(),
        "Content-Type: application/octet-stream".to_owned(),
        "TTL: 2419200".to_owned(),
        "Urgency: high".to_owned(),
    ] {
        config.extend_from_slice(b"header = ");
        curl_quote(&mut config, header.as_bytes());
        config.push(b'\n');
    }
    config.extend_from_slice(b"data-binary = ");
    curl_quote(&mut config, format!("@{}", file.display()).as_bytes());
    config.push(b'\n');

    let mut cmd = Command::new("curl");
    cmd.args([
        "-q", "--silent", "--show-error", "--globoff",
        "--proto", "=https", "--proto-redir", "=https",
        "--max-time", "8",
        // The answer's bytes are dropped and only its status kept: `-o /dev/null` for the body,
        // `-w` for the code, so nothing a push service says can be mistaken for protocol.
        "-o", "/dev/null", "-w", "%{http_code}",
        "--config", "-",
    ])
    .env_clear()
    .env("PATH", "/usr/local/bin:/usr/bin:/bin");
    let got = fleetd_infra::child::capped(&mut cmd, Some(&config), SEND_TIMEOUT + Duration::from_secs(4), SEND_ANSWER_CAP)
        .map_err(|e| format!("curl did not start: {e}"))?;
    if !got.finished() {
        return Err("the push service did not answer in time".to_owned());
    }
    if !got.ok() {
        return Err(format!("curl failed: {}", got.err_text().trim()));
    }
    got.out
        .iter()
        .map(|b| (*b as char).to_string())
        .collect::<String>()
        .trim()
        .parse::<u16>()
        .map_err(|_| "the push service's status did not read".to_owned())
        .and_then(|status| {
            if status == 0 { Err("the push service gave no status".to_owned()) } else { Ok(status) }
        })
}

/// Remove the staged body file when `post_push` returns, however it returns.
struct RemoveOnDrop(PathBuf);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// -- the VAPID key file ----------------------------------------------------------------------------

/// The stored key pair, or a fresh one written mode 0600 under the same lock discipline as the
/// subscription table. Only a MISSING file makes a new key: every browser subscribed under the old one stays
/// silent until its owner presses again, so a file that does not read or parse is an error and is left as it is.
fn load_or_make_vapid(state_root: &Path) -> io::Result<Vapid> {
    if state_root.as_os_str().is_empty() {
        return Vapid::generate();
    }
    let path = state_root.join(VAPID_FILE);
    let lock = {
        let mut s = path.as_os_str().to_owned();
        s.push(".lock");
        PathBuf::from(s)
    };
    // `run/` may not exist yet on a fresh state root: the lock file's open does not mkdir.
    if let Some(dir) = lock.parent() {
        create_private_dirs(dir)?;
    }
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(2), Duration::from_millis(5))?;
    match read_no_follow(&path, 16 * 1024, false) {
        Ok((bytes, _)) => return Vapid::from_pkcs8(&bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let key = Vapid::generate()?;
    write_private(&path, key.pkcs8())?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!("fleetd-console-push-{tag}-{}-{nanos}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    fn hub() -> (TempDir, TempDir, Arc<PushHub>) {
        let state = TempDir::new("state");
        let global = TempDir::new("global");
        let hub = PushHub::open(&state.0, &global.0).unwrap();
        (state, global, hub)
    }

    fn fields(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn subscribe_body(endpoint: &str) -> Value {
        json!({"action":"subscribe","endpoint":endpoint,"keys":{"p256dh":webpush::b64u(&[4u8;65]),"auth":webpush::b64u(&[7u8;16])},"installed":true})
    }

    #[test]
    fn endpoint_allow_list() {
        for ok in [
            "https://web.push.apple.com/QlYDBk7VIMMVJ7XRkP4K",
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://updates.push.services.mozilla.com/wpush/v2/abc",
            "https://db5.notify.windows.com/?token=x",
            "https://notify.windows.com/w/?token=x",
        ] {
            assert!(endpoint_origin(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://fcm.googleapis.com/x",
            "https://evil.example.com/x",
            "https://fcm.googleapis.com.evil.com/x",
            "https://notfcm.googleapis.com/x",
            concat!("https://user", "@fcm.googleapis.com/x"),
            concat!("https://fcm.googleapis.com:443", "@evil.com/x"),
            "ftp://fcm.googleapis.com/x",
            "https://evil.com%2f.fcm.googleapis.com/x",
            "https://evil.com\\.fcm.googleapis.com/x",
            "https://fcm.googleapis.com/x y",
            "",
        ] {
            assert!(endpoint_origin(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn subscribe_renew_remove_round_trip() {
        let (_s, _g, hub) = hub();
        let ep = "https://fcm.googleapis.com/fcm/send/dev1";
        let (status, body) = hub.handle_post("owner/phone", false, &fields(subscribe_body(ep)));
        assert_eq!((status, body["ok"].as_bool()), (200, Some(true)));
        // renew knows THIS device's row, never another's, and adds nothing.
        assert_eq!(hub.handle_post("owner/phone", false, &fields(json!({"action":"renew","endpoint":ep})) ).1["known"], json!(true));
        assert_eq!(hub.handle_post("owner/laptop", false, &fields(json!({"action":"renew","endpoint":ep})) ).1["known"], json!(false));
        assert_eq!(hub.read_rows().len(), 1);
        // the same endpoint again updates the row, still one row.
        let mut again = subscribe_body(ep);
        again["installed"] = json!(false);
        assert_eq!(hub.handle_post("owner/phone", false, &fields(again)).0, 200);
        assert_eq!(hub.read_rows().len(), 1);
        assert_eq!(hub.read_rows()[0].device, "owner/phone");
        assert!(!hub.read_rows()[0].installed);
        // remove is ok when already gone too.
        assert_eq!(hub.handle_post("owner/phone", false, &fields(json!({"action":"remove","endpoint":ep}))).0, 200);
        assert_eq!(hub.handle_post("owner/phone", false, &fields(json!({"action":"remove","endpoint":ep}))).0, 200);
        assert!(hub.read_rows().is_empty());
        assert_eq!(hub.handle_post("owner/phone", false, &fields(json!({"action":"renew","endpoint":ep}))).1["known"], json!(false));
        assert!(hub.handle_post("owner/phone", false, &fields(json!({"action":"test","endpoint":ep}))).1["error"].as_str().unwrap().contains("off and on again"));
    }

    #[test]
    fn subscribe_validates_keys_and_action() {
        let (_s, _g, hub) = hub();
        let ep = "https://fcm.googleapis.com/x";
        for bad in [
            json!({"action":"subscribe","endpoint":ep}),
            json!({"action":"subscribe","endpoint":ep,"keys":{"p256dh":"!!!","auth":"eA"}}),
            json!({"action":"subscribe","endpoint":ep,"keys":{"p256dh":webpush::b64u(&[1u8;65]),"auth":webpush::b64u(&[7u8;16])}}),
            json!({"action":"explode","endpoint":ep}),
            json!({"action":"subscribe","endpoint":"https://evil.example.com/x","keys":{"p256dh":webpush::b64u(&[4u8;65]),"auth":"eA"}}),
        ] {
            assert_eq!(hub.handle_post("owner/phone", false, &fields(bad)).0, 400);
        }
        assert!(hub.read_rows().is_empty());
    }

    #[test]
    fn the_store_file_is_private_and_atomic() {
        let (state, _g, hub) = hub();
        hub.handle_post("owner/phone", false, &fields(subscribe_body("https://fcm.googleapis.com/x")));
        let path = state.0.join(STORE_FILE);
        let meta = fs::metadata(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
        let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["v"], json!(1));
        assert_eq!(doc["rows"].as_array().unwrap().len(), 1);
        // a second hub on the same root sees the same row — the file is the store.
        let again = PushHub::open(&state.0, &_g.0).unwrap();
        assert_eq!(again.read_rows().len(), 1);
        // the VAPID key file exists, is 0600, and a reopen keeps the same public key.
        let vapid_path = state.0.join(VAPID_FILE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&vapid_path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(again.public_key_b64(), hub.public_key_b64());
    }

    #[test]
    fn a_key_that_does_not_parse_is_an_error_and_is_kept() {
        let (state, global, _hub) = hub();
        let path = state.0.join(VAPID_FILE);
        fs::write(&path, b"torn").unwrap();
        assert!(PushHub::open(&state.0, &global.0).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"torn");
    }

    #[test]
    fn the_contact_is_the_setting_and_never_this_machines_address() {
        let (_s, global, hub) = hub();
        fs::write(global.0.join("settings.json"), json!({"console.tailnet_bind": "100.64.0.0", "console.tls_port": 7443}).to_string()).unwrap();
        // Always the shipped public page, never this machine's address and never the documentation placeholder.
        let sub = hub.subject();
        assert!(!sub.contains("example.invalid") && !sub.contains("100.64.0.0"));
        assert_eq!(sub, "https://github.com/akapug/fleet");
    }

    #[test]
    fn the_contact_is_the_shipped_public_page_not_the_placeholder() {
        let (_s, global, hub) = hub();
        fs::write(global.0.join("settings.json"), br#"{"console.push_enabled":true}"#).unwrap();
        assert_eq!(hub.subject(), "https://github.com/akapug/fleet");
    }

    #[test]
    fn send_card_is_off_until_enabled_and_says_why() {
        let (_s, global, hub) = hub();
        hub.handle_post("owner/phone", false, &fields(subscribe_body("https://fcm.googleapis.com/x")));
        // push_enabled absent/false: nothing is sent (and nothing can reach the network in a test).
        assert!(!hub.ready());
        assert!(hub.send_card("card-1", "i", "decision").is_err());
        // enabled but the device has no live session: skipped.
        fs::write(global.0.join("settings.json"), br#"{"console.push_enabled":true}"#).unwrap();
        assert!(!hub.ready());
        assert_eq!(hub.send_card("card-1", "i", "decision"), Err("no signed-in owner device is subscribed".to_owned()));
        // a settings file that does not read is said, not taken for off.
        fs::write(global.0.join("settings.json"), b"{").unwrap();
        assert!(hub.ready() && hub.send_card("card-1", "i", "decision").is_err());
        assert_eq!(hub.read_rows().len(), 1, "a skipped send deletes nothing");
    }

    fn settings_map(global: &TempDir) -> Map<String, Value> {
        let doc: Value = serde_json::from_slice(&fs::read(global.0.join("settings.json")).unwrap()).unwrap();
        doc.as_object().unwrap().clone()
    }

    #[test]
    fn a_device_removed_from_owner_devices_stops_receiving() {
        let (state, global, hub) = hub();
        let enrolled = br#"{"console.push_enabled":true,"console.owner_devices":["owner/phone"],"console.owner_logins":[],"console.worker_devices":["build/worker"]}"#;
        fs::write(global.0.join("settings.json"), enrolled).unwrap();
        hub.handle_post("owner/phone", false, &fields(subscribe_body("https://fcm.googleapis.com/x")));
        // The session half: a live bound session for the device, minted the way sign-in does.
        sessions::SessionStore::open(&state.0, 3600, 8)
            .mint_bound("cookie".into(), "owner/phone")
            .unwrap();
        let row = hub.read_rows()[0].clone();
        let settings = settings_map(&global);
        assert!(hub.row_admitted(&settings, &row), "enrolled + signed in admits");

        // The owner removes the device from the hand list: the session file still holds its
        // bound session (nothing purges it), but the live settings no longer enroll it.
        let revoked = br#"{"console.push_enabled":true,"console.owner_devices":[],"console.owner_logins":[],"console.worker_devices":["build/worker"]}"#;
        fs::write(global.0.join("settings.json"), revoked).unwrap();
        let settings = settings_map(&global);
        assert!(
            sessions::device_signed_in(&state.0, "owner/phone"),
            "the session outlives the enrollment — that is the gap this check closes"
        );
        assert!(!hub.row_admitted(&settings, &row), "a removed device is not admitted");
        // And the row itself is kept: re-adding the device resumes delivery, nothing was lost.
        assert_eq!(hub.read_rows().len(), 1);
    }

    #[test]
    fn enrollment_fails_closed_on_missing_or_malformed_settings() {
        let map = |v: Value| v.as_object().unwrap().clone();
        // No owner_devices key at all: only an owner_logins match can enroll.
        assert!(device_enrolled(
            &map(json!({"console.owner_logins":["owner"],"console.worker_devices":["build/worker"]})),
            "owner/phone"
        ));
        assert!(!device_enrolled(
            &map(json!({"console.owner_logins":["someone-else"],"console.worker_devices":["build/worker"]})),
            "owner/phone"
        ));
        // A present-but-malformed hand list refuses every device, as verified() does.
        assert!(!device_enrolled(
            &map(json!({"console.owner_devices":"owner/phone","console.worker_devices":["build/worker"]})),
            "owner/phone"
        ));
        // A malformed or absent worker list refuses every device too.
        assert!(!device_enrolled(
            &map(json!({"console.owner_devices":["owner/phone"],"console.worker_devices":"build/worker"})),
            "owner/phone"
        ));
        assert!(!device_enrolled(
            &map(json!({"console.owner_devices":["owner/phone"]})),
            "owner/phone"
        ));
        // A worker id colliding with the device id excludes it even when the hand list names it.
        assert!(!device_enrolled(
            &map(json!({"console.owner_devices":["owner/phone"],"console.worker_devices":["other/phone"]})),
            "owner/phone"
        ));
        // Malformed bindings never enroll.
        for bad in ["", "phone", "owner/", "/phone", "own er/phone", "owner/pho/ne", "owner/bad id"] {
            assert!(!device_enrolled(
                &map(json!({"console.owner_devices":["owner/phone"],"console.worker_devices":["build/worker"]})),
                bad
            ), "{bad}");
        }
    }

    /// danger: login: on a fresh install no list of worker devices is written, and the owner's phone is refused
    #[test]
    fn live_settings_of_a_fresh_install_enroll_the_owners_phone() {
        let (_state, global, hub) = hub();
        fs::write(global.0.join("settings.json"), r#"{"console.owner_logins":["owner"]}"#).unwrap();
        assert!(device_enrolled(&hub.live_settings().expect("live settings load"), "owner/phone"));
    }

    #[test]
    fn live_settings_resolves_delta_enrollment_lists() {
        let (_state, global, hub) = hub();
        let doc = json!({
            "console.push_enabled": true,
            "console.owner_devices": {"add": ["owner/phone"], "drop": []},
            "console.worker_devices": {"add": ["build/worker"], "drop": []},
        });
        fs::write(global.0.join("settings.json"), doc.to_string()).unwrap();
        let live = hub.live_settings().expect("live settings load");
        assert!(
            device_enrolled(&live, "owner/phone"),
            "delta-encoded owner_devices/worker_devices must enroll: {live:?}"
        );
    }
}
