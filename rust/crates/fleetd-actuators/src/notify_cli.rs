//! THE GRANT. `notify push` needs `events.append` (notifypush.py `GRANT`), checked after the grammar and before any
//! read or effect.
use crate::Duty14Context;
use fleetd_infra::curlcfg::curl_quote;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pushproof::{self, Owed, Sent};
use fleetd_infra::text::repr;
use fleetd_seats::identity::has_capability;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------------------------------------
// The host: the resident's environment
// ---------------------------------------------------------------------------------------------------------------------

pub struct Host {
    pub env: BTreeMap<String, String>,
}

impl Host {
    /// This process's environment.
    pub fn resident() -> Self {
        let env = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        Host { env }
    }
}

/// One `fleet notify ...` (`verb` "notify") call; `args` follow the verb.
pub fn cli(verb: &str, args: &[&str], ctx: &Duty14Context) -> CliAnswer {
    cli_with(verb, args, ctx, &Host::resident())
}

/// `cli` with the resident's side named: tests and the front pass their own [`Host`].
pub fn cli_with(verb: &str, args: &[&str], ctx: &Duty14Context, host: &Host) -> CliAnswer {
    match verb {
        "notify" => notify_verb(args, ctx, host),
        other => CliAnswer::refuse(2, format!("fleet {other}: not a notify verb")),
    }
}

pub(crate) use fleetd_infra::argv::asks_help;

/// Python's `str.strip()` and `str[:n]` over characters.
fn chars_prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}


const PHONE_KINDS_KEY: &str = "notify.phone_kinds";
const PHONE_KINDS_DEFAULT: [&str; 7] =
    ["decision", "release", "login", "storm", "milestone", "seat-stall", "unnamed"];
const VAULT_TIMEOUT_S: f64 = 2.0;
const NTFY_BODY_MAX_BYTES: usize = 4095;
const REVIEW_WINDOW_DEFAULT_H: f64 = 168.0;

struct Settings {
    values: BTreeMap<String, Value>,
}

impl Settings {
    fn read(global: &Path) -> Settings {
        let keys = [
            PHONE_KINDS_KEY,
            "alive.notifications",
            fleetd_infra::parts::PHONE,
        ];
        let duty = fleetd_store::SettingsDuty::new(global);
        let mut values = BTreeMap::new();
        if let Some(fleet) = duty.fold().get("fleet") {
            for key in keys {
                if let Some((v, _)) = fleet.lookup(key, None) {
                    values.insert(key.to_string(), fleetd_store::settings::val::to_serde(&v));
                }
            }
        }
        Settings { values }
    }

    /// ownernotify.py `phone_kinds`: an unreadable or malformed list reads as the shipped default.
    fn phone_kinds(&self) -> Vec<String> {
        match self.values.get(PHONE_KINDS_KEY).and_then(Value::as_array) {
            Some(items) if items.iter().all(Value::is_string) => {
                items.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).collect()
            }
            _ => PHONE_KINDS_DEFAULT.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Vault read timeout in seconds.
    fn vault_timeout(&self) -> f64 {
        VAULT_TIMEOUT_S
    }

    /// The hours `fleet q pushes` looks back over.
    fn review_window_h(&self) -> f64 {
        REVIEW_WINDOW_DEFAULT_H
    }

    /// alive_toggles `enabled(setting, "notifications")`: on only when the switch reads true (the catalog default).
    fn switched_on(&self) -> bool {
        self.values.get("alive.notifications").is_none_or(|v| v == &Value::Bool(true))
    }

    /// alive_toggles `on`: off only when the switch reads off.
    fn switched_off(&self) -> bool {
        !self.switched_on()
    }

    fn phone(&self) -> Option<&str> {
        self.values.get(fleetd_infra::parts::PHONE).and_then(Value::as_str)
    }

    /// Opt-out topic word ("off") in FLEET_NTFY_TOPIC.
    fn opt_out_word(&self) -> Option<&str> {
        Some("off")
    }
}

/// The caller's capabilities from its attested row; a missing or malformed list fails closed (seatauth `_capability_set`).
fn capabilities(ctx: &Duty14Context) -> Option<BTreeSet<String>> {
    let list = ctx.caller.as_ref()?.get("capabilities")?.as_array()?;
    let mut held = BTreeSet::new();
    for cap in list {
        held.insert(cap.as_str()?.to_string());
    }
    Some(held)
}

fn caller_name(ctx: &Duty14Context) -> Option<String> {
    ctx.caller.as_ref()?.get("name")?.as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------------------------------------------------
// The transport: one bounded curl child, its request on stdin
// ---------------------------------------------------------------------------------------------------------------------

/// ownernotify.py `TIMEOUT_S`.
const TIMEOUT_S: u64 = 6;
/// How long past curl's own `--max-time` the child may take to close before its group is killed.
const CHILD_GRACE: Duration = Duration::from_secs(4);
/// The most of an answer a request keeps.
const ANSWER_CAP: usize = 1 << 20;

struct PostError(String);

fn valid_http_url(url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && !url.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// POST `body` to `url` with `headers` (name, value bytes as they go on the wire) -> the answer's bytes.
fn post(host: &Host, url: &str, headers: &[(&str, Vec<u8>)], body: &[u8]) -> Result<Vec<u8>, PostError> {
    if !valid_http_url(url) {
        return Err(PostError("ValueError: invalid URL".to_string()));
    }
    let mut config = Vec::new();
    config.extend_from_slice(b"url = ");
    curl_quote(&mut config, url.as_bytes());
    config.push(b'\n');
    for (name, value) in headers {
        let mut line = format!("{name}: ").into_bytes();
        line.extend_from_slice(value);
        config.extend_from_slice(b"header = ");
        curl_quote(&mut config, &line);
        config.push(b'\n');
    }
    config.extend_from_slice(b"data-raw = ");
    curl_quote(&mut config, body);
    config.push(b'\n');
    let max_time = TIMEOUT_S.to_string();
    let mut cmd = Command::new("curl");
    cmd.args([
        "-q",
        "--silent",
        "--show-error",
        "--fail",
        "--globoff",
        "--proto",
        "=http,https",
        "--proto-redir",
        "=http,https",
        "--location",
        "--max-time",
        max_time.as_str(),
        "--config",
        "-",
    ])
        .env_clear()
        .envs(&host.env);
    let got = fleetd_infra::child::capped(&mut cmd, Some(&config), Duration::from_secs(TIMEOUT_S) + CHILD_GRACE, ANSWER_CAP)
        .map_err(|e| PostError(format!("OSError: curl did not start ({e})")))?;
    if !got.finished() {
        return Err(PostError("TimeoutError: timed out".to_string()));
    }
    if got.ok() {
        return Ok(got.out);
    }
    let said = got.err_text().trim().to_string();
    Err(PostError(match got.code() {
        // urllib's words for a refused status: `HTTP Error 500` (curl: "The requested URL returned error: 500").
        Some(22) => match said.rsplit_once("error: ") {
            Some((_, code)) => format!("HTTPError: HTTP Error {}", code.trim()),
            None => format!("HTTPError: {said}"),
        },
        Some(28) => "TimeoutError: timed out".to_string(),
        _ => format!("URLError: {said}"),
    }))
}

/// A header value as urllib sends it: latin-1 bytes; a character past U+00FF or a bare line break is refused before
/// anything opens (http.client's `putheader`), in Python's words.
fn header_value(value: &str) -> Result<Vec<u8>, String> {
    let chars: Vec<char> = value.chars().collect();
    if let Some(start) = chars.iter().position(|c| (*c as u32) > 0xff) {
        let end = chars[start..].iter().position(|c| (*c as u32) <= 0xff).map_or(chars.len(), |n| start + n);
        let escape = |c: char| {
            let n = c as u32;
            if n > 0xffff { format!("\\U{n:08x}") } else { format!("\\u{n:04x}") }
        };
        let what = if end - start == 1 {
            format!("character '{}' in position {start}", escape(chars[start]))
        } else {
            format!("characters in position {start}-{}", end - 1)
        };
        return Err(format!("UnicodeEncodeError: 'latin-1' codec can't encode {what}: ordinal not in range(256)"));
    }
    header_latin1(&chars)
}

/// The latin-1 tail of [`header_value`]: the chars' low bytes, a bare line break refused in Python's words.
fn header_latin1(chars: &[char]) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = chars.iter().map(|c| *c as u32 as u8).collect();
    if bytes.iter().any(|b| *b == b'\n' || *b == b'\r') {
        let shown: String = bytes
            .iter()
            .map(|b| match b {
                b'\n' => "\\n".to_string(),
                b'\r' => "\\r".to_string(),
                b'\'' => "\\'".to_string(),
                b'\\' => "\\\\".to_string(),
                0x20..=0x7e => (*b as char).to_string(),
                _ => format!("\\x{b:02x}"),
            })
            .collect();
        return Err(format!("ValueError: Invalid header value b'{shown}'"));
    }
    Ok(bytes)
}

/// RFC 2047 encoded-words for a title with characters past U+00FF: `=?UTF-8?B?<base64>?=` chunks of at most 45 payload bytes each (60 base64 chars keeps every word under the 75-char limit), cut on char boundaries so no word carries half a character (RFC 2047 §5 — each word decodes as UTF-8 on its own), joined by single spaces — the whitespace an RFC 2047 reader drops between adjacent encoded-words, so the receiver re-reads the whole UTF-8 title.
fn rfc2047_title(value: &str) -> Vec<u8> {
    let mut words = Vec::new();
    let mut rest = value;
    while !rest.is_empty() {
        let end = rest.floor_char_boundary(45.min(rest.len()));
        let (chunk, tail) = rest.split_at(end);
        words.push(format!("=?UTF-8?B?{}?=", fleetd_infra::crypto::base64_encode(chunk.as_bytes())));
        rest = tail;
    }
    words.join(" ").into_bytes()
}

/// The Title header's bytes: a line break is refused on the raw title before any encoding (an encoded-word must
/// never carry one onto the wire); a title that fits latin-1 goes as [`header_value`] sends it; anything wider
/// goes RFC 2047-encoded instead of dying on `header_value`'s U+00FF wall.
fn title_header(value: &str) -> Result<Vec<u8>, String> {
    let chars: Vec<char> = value.chars().collect();
    if chars.iter().any(|c| matches!(c, '\n' | '\r')) {
        return header_latin1(&chars);
    }
    if chars.iter().all(|c| (*c as u32) <= 0xff) {
        return header_value(value);
    }
    Ok(rfc2047_title(value))
}



const NTFY_BASE: &str = "https://ntfy.sh/";
pub const TOPIC_ENVS: [&str; 2] = ["FLEET_NTFY_TOPIC", "MELD_NTFY_TOPIC"];
const TRIMMED: &str = "… (trimmed)";
const LEDGER: &str = "owner-pushes.jsonl";
const UNNAMED: &str = "unnamed";
/// The source of a decision card's push: the one push whose web leg opens a card.
const CARD_SOURCE: &str = "decision-cards";
const NO_WAY_PHASE: &str = "no-way";
const NO_WAY: &str = "no way to reach a person is set up";
const DIGEST: &str = "digest";
/// ledgerfile.py `MAX_EVENT_BYTES` and `DEFAULT_LOCK_WAIT_S`.
const MAX_EVENT_BYTES: usize = 64 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(30);

#[derive(Serialize, Clone)]
struct PushRow {
    v: u8,
    id: String,
    at: f64,
    kind: String,
    source: String,
    #[serde(rename = "ref")]
    reference: Option<String>,
    title: String,
    why: Option<String>,
    rule: String,
    priority: Option<String>,
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    accepted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    legs: Option<Vec<(String, bool, String)>>,
}

/// The record's path: `<fleet global>/.state/owner-pushes.jsonl`.
pub fn ledger_path(global: &Path) -> PathBuf {
    global.join(".state").join(LEDGER)
}

/// ownernotify.py `record`: one locked O_APPEND row; a failure is one loud line on the resident's stderr, never a
/// stopped push.
fn record(global: &Path, row: &PushRow) -> bool {
    let said = |why: String| {
        eprintln!("owner-push: NOT RECORDED {} {} from {}{why}", row.phase, row.kind, row.source);
        false
    };
    if global.as_os_str().is_empty() {
        return said(": no fleet global is bound to this notifier".to_string());
    }
    let path = ledger_path(global);
    let at = |why: String| format!(" at {}: {why}", path.display());
    let line = match serde_json::to_string(row) {
        Ok(text) => text + "\n",
        Err(e) => return said(at(format!("ValueError: {e}"))),
    };
    if line.len() > MAX_EVENT_BYTES {
        return said(at("the ledger writer refused the row".to_string()));
    }
    let wrote = (|| -> std::io::Result<bool> {
        std::fs::create_dir_all(global.join(".state"))?;
        let lock = PathBuf::from(format!("{}.lock", path.display()));
        let _held = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + LOCK_WAIT, Duration::from_millis(20))?;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut options = std::fs::OpenOptions::new();
        options.append(true).create(true).mode(0o600);
        let mut file = fleetd_infra::fs::open_no_follow(&path, &mut options, false)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != fleetd_infra::peer::effective_uid() {
            return Ok(false);
        }
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        Ok(true)
    })();
    match wrote {
        Ok(true) => true,
        Ok(false) => said(at("the ledger writer refused the row".to_string())),
        Err(e) => said(at(format!("OSError: {e}"))),
    }
}

pub trait WebLeg: Send + Sync {
    /// Whether a device would be sent to now.
    fn ready(&self) -> bool;
    /// Ok when a push service took it.
    fn send(&self, message: &WebMessage) -> Result<(), String>;
}

/// One push by the web: the card(s) `card` names, or with no card the alarm `title` with its `body`, about `reference` as
/// `source` names it. The device's worker answers "shown" by `id` and `kind`.
pub struct WebMessage<'a> {
    pub card: Option<&'a str>,
    pub title: &'a str,
    pub body: &'a str,
    pub source: &'a str,
    pub reference: Option<&'a str>,
    pub id: &'a str,
    pub kind: &'a str,
}

/// The legs bound to each fleet global by their names in the record: one set for the resident's, so no caller of a push
/// carries them.
static LEGS: Mutex<BTreeMap<(PathBuf, &str), Arc<dyn WebLeg>>> = Mutex::new(BTreeMap::new());
const WEB: &str = "webpush";
const HOME: &str = "home";

/// Every later push over `global` takes `leg` beside ntfy.
pub fn bind_web_leg(global: &Path, leg: Arc<dyn WebLeg>) {
    LEGS.lock().unwrap_or_else(PoisonError::into_inner).insert((global.to_path_buf(), WEB), leg);
}

/// A card that no other leg took is rung by `leg`: the home of a room this Fleet joined, which has his devices too. It is
/// asked last and never beside them, so one card rings once.
pub fn bind_home_leg(global: &Path, leg: Arc<dyn WebLeg>) {
    LEGS.lock().unwrap_or_else(PoisonError::into_inner).insert((global.to_path_buf(), HOME), leg);
}

fn bound(global: &Path, name: &'static str) -> Option<Arc<dyn WebLeg>> {
    LEGS.lock().unwrap_or_else(PoisonError::into_inner).get(&(global.to_path_buf(), name)).cloned()
}

struct Notifier<'a> {
    settings: &'a Settings,
    env: BTreeMap<String, String>,
    host: &'a Host,
    global: &'a Path,
    now: Option<u64>,
    web: Option<&'a dyn WebLeg>,
    /// Only for a card's push.
    home: Option<&'a dyn WebLeg>,
    /// Whether the resident can pay the ntfy leg later: a proven kind goes by the web alone only then.
    later: bool,
}

impl Notifier<'_> {
    fn topic(&self) -> String {
        for name in TOPIC_ENVS {
            let value = self.env.get(name).map(|v| v.trim()).unwrap_or("");
            if !value.is_empty() {
                return value.to_string();
            }
        }
        String::new()
    }

    fn opted_out(&self) -> bool {
        self.settings.opt_out_word() == Some(self.topic().as_str())
    }

    fn endpoint(&self) -> Option<String> {
        let topic = self.topic();
        if topic.is_empty() || self.opted_out() || self.settings.switched_off() || !fleetd_infra::parts::phone_ntfy(self.settings.phone()) {
            return None;
        }
        Some(if topic.starts_with("http://") || topic.starts_with("https://") { topic } else { format!("{NTFY_BASE}{topic}") })
    }

    fn configured(&self) -> bool {
        self.settings.switched_on() && (self.endpoint().is_some() || self.web_leg().is_some() || self.home_leg().is_some())
    }

    /// The Web Push leg when it has a device to reach; his opt-out word quiets it like ntfy.
    fn web_leg(&self) -> Option<&dyn WebLeg> {
        self.web.filter(|web| fleetd_infra::parts::phone_web(self.settings.phone()) && !self.opted_out() && web.ready())
    }

    /// The home that may ring; a phone this Fleet does not have is no reason against it, his mute and his opt-out are.
    fn home_leg(&self) -> Option<&dyn WebLeg> {
        self.home.filter(|home| self.settings.switched_on() && !self.opted_out() && home.ready())
    }

    /// No leg to send by (`notify.phone`, no topic, no web device, no home): no phone is set up, which is off and not a fault.
    fn not_set_up(&self) -> bool {
        let no_topic = self.topic().is_empty() || !fleetd_infra::parts::phone_ntfy(self.settings.phone());
        self.settings.switched_on() && no_topic && self.web_leg().is_none() && self.home_leg().is_none()
    }

    fn unreachable_note(&self) -> Option<String> {
        if self.configured() {
            return None;
        }
        Some(if self.settings.phone() == Some("none") {
            "no phone is set (notify.phone is none), so no message was sent and this card waits in the web queue".to_string()
        } else if self.settings.switched_off() {
            "the owner's phone pushes are switched off (alive.notifications, `fleet seat toggle notifications on` turns \
             them back on) — this card waits in the web queue"
                .to_string()
        } else if self.opted_out() {
            "the owner has OPTED OUT of pages (FLEET_NTFY_TOPIC=off) — this card waits in the web \
             queue because he asked for the quiet"
                .to_string()
        } else if self.settings.phone() == Some("web") {
            "no phone is set up (notify.phone is web and no device takes the web console's notifications), so no message \
             was sent and this card waits in the web queue"
                .to_string()
        } else if self.settings.phone() == Some("ntfy") {
            "no phone is set up (notify.phone is ntfy and FLEET_NTFY_TOPIC is unset), so no message was sent and this \
             card waits in the web queue"
                .to_string()
        } else {
            "phone messages are not set up (FLEET_NTFY_TOPIC unset), so this card waits in the web queue. To get it on \
             your phone, set FLEET_NTFY_TOPIC to an ntfy topic where fleetd starts, or allow notifications from the web \
             console on the phone"
                .to_string()
        })
    }

    /// Capped at [`NTFY_BODY_MAX_BYTES`], cut on a character boundary with the trim mark.
    fn body(&self, body: &str) -> Vec<u8> {
        let cap = NTFY_BODY_MAX_BYTES;
        if body.len() <= cap {
            return body.as_bytes().to_vec();
        }
        let mut keep = cap.saturating_sub(TRIMMED.len());
        while keep > 0 && !body.is_char_boundary(keep) {
            keep -= 1;
        }
        let mut out = body.as_bytes()[..keep].to_vec();
        out.extend_from_slice(TRIMMED.as_bytes());
        out
    }

    fn phone_rule(&self, kind: &str) -> (bool, String) {
        if self.settings.phone_kinds().iter().any(|k| k == kind) {
            (true, format!("{PHONE_KINDS_KEY} names {kind}"))
        } else {
            (false, format!("{PHONE_KINDS_KEY} does not name {kind}: held for the digest (fleet q pushes)"))
        }
    }

    fn legs(&self) -> Vec<&'static str> {
        let mut legs = Vec::new();
        if self.endpoint().is_some() {
            legs.push("ntfy");
        }
        if self.settings.switched_on() && self.web_leg().is_some() {
            legs.push(WEB);
        }
        legs
    }

    fn clock(&self) -> f64 {
        match self.now {
            Some(ts) => ts as f64,
            None => std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()),
        }
    }

    /// ownernotify.py `deliver`: the record first, then each configured leg.
    fn deliver(&self, body: &str, title: &str, priority: Option<&str>, kind: &str, source: &str, reference: Option<&str>) -> Vec<(String, bool, String)> {
        let (allowed, rule) = self.phone_rule(kind);
        let id = fleetd_infra::crypto::random_bytes::<6>().map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap_or_default();
        let row = PushRow {
            v: 1,
            id,
            at: self.clock(),
            kind: kind.to_string(),
            source: source.to_string(),
            reference: reference.map(|r| chars_prefix(r, 200)),
            title: chars_prefix(title, 200),
            why: None,
            rule: rule.clone(),
            priority: priority.map(str::to_string),
            phase: "intent",
            accepted: None,
            legs: None,
        };
        if !allowed {
            let legs = vec![(DIGEST.to_string(), true, rule.clone())];
            record(self.global, &PushRow { phase: "suppressed", accepted: Some(true), legs: Some(legs.clone()), ..row });
            return legs;
        }
        // Nothing to send to and nothing failed: no page and no fault, but the alarm leaves its trace.
        if self.not_set_up() {
            self.record_no_way(row);
            return Vec::new();
        }
        record(self.global, &row);
        let out = self.send_legs(body, title, priority, &row);
        let accepted = out.iter().any(|(_, ok, _)| *ok);
        record(
            self.global,
            &PushRow { phase: "outcome", at: self.clock(), accepted: Some(accepted), legs: Some(out.clone()), ..row },
        );
        out
    }

    /// One row for one alarm, however often its sender tries: again only once the last has left `fleet q pushes`.
    fn record_no_way(&self, row: PushRow) {
        let since = row.at - self.settings.review_window_h() * 3600.0;
        let same = |line: &str| {
            serde_json::from_str::<Value>(line).is_ok_and(|old| {
                old["phase"] == NO_WAY_PHASE
                    && old["at"].as_f64().is_some_and(|at| at >= since)
                    && old["kind"] == row.kind.as_str()
                    && old["source"] == row.source.as_str()
                    && old["title"] == row.title.as_str()
                    && old["ref"].as_str() == row.reference.as_deref()
            })
        };
        let said = fleetd_infra::fs::read_regular(&ledger_path(self.global))
            .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).lines().any(same));
        if !said {
            let why = Some(if self.settings.phone() == Some("none") { "no phone is set: notify.phone is none" } else { NO_WAY }.to_string());
            record(self.global, &PushRow { why, phase: NO_WAY_PHASE, accepted: Some(false), legs: Some(Vec::new()), ..row });
        }
    }

    fn send_legs(&self, body: &str, title: &str, priority: Option<&str>, row: &PushRow) -> Vec<(String, bool, String)> {
        if !self.settings.switched_on() {
            return vec![("switch".to_string(), false, "alive.notifications is off".to_string())];
        }
        let url = self.endpoint();
        let web = self.web_leg();
        // The id is on record before the push leaves, with the message itself when it goes by the web alone: a
        // restart or an early "shown" finds it.
        let mut alone = false;
        if web.is_some() {
            let owed = (url.is_some() && self.web_alone(&row.kind)).then(|| Owed {
                due: self.clock() + self.wait_s(&row.kind),
                title: title.to_string(),
                body: String::from_utf8_lossy(&self.body(body)).into_owned(),
                priority: priority.map(str::to_string),
                source: row.source.clone(),
                reference: row.reference.clone(),
                rule: row.rule.clone(),
            });
            let held = owed.is_some();
            let noted = pushproof::note_sent(self.global, Sent { id: row.id.clone(), kind: row.kind.clone(), at: row.at, owed, devices: Vec::new() });
            alone = held && matches!(noted, Ok(true));
            if let Err(e) = noted {
                eprintln!("owner-push: {} was not put on record, so no \"shown\" will count for it: {e}", row.id);
            }
        }
        let message = WebMessage {
            card: (row.source == CARD_SOURCE).then(|| row.reference.as_deref().unwrap_or("")),
            title,
            body,
            source: &row.source,
            reference: row.reference.as_deref(),
            id: &row.id,
            kind: &row.kind,
        };
        let mut out = Vec::new();
        if let Some(url) = url.as_deref().filter(|_| !alone) {
            out.push(self.ntfy(url, body, title, priority));
        }
        if let Some(web) = web {
            out.push(said_by(WEB, web, &message));
            let failed = !out.iter().any(|leg| leg.1);
            // The web failed: the other rail now, not in a minute.
            if let Some(url) = url.as_deref().filter(|_| alone && failed) {
                let said = self.ntfy(url, body, title, priority);
                if said.1 {
                    let _ = pushproof::settle(self.global, &row.id, None);
                }
                out.push(said);
            }
        }
        if let Some(home) = self.home_leg().filter(|_| !out.iter().any(|leg| leg.1)) {
            out.push(said_by(HOME, home, &message));
        }
        out
    }

    fn ntfy(&self, url: &str, body: &str, title: &str, priority: Option<&str>) -> (String, bool, String) {
        let sent = (|| -> Result<(), String> {
            let mut headers = vec![("Title", title_header(title)?)];
            if let Some(p) = priority.filter(|p| !p.is_empty()) {
                headers.push(("Priority", header_value(p)?));
            }
            post(self.host, url, &headers, &self.body(body)).map(|_| ()).map_err(|PostError(e)| e)
        })();
        match sent {
            Ok(()) => ("ntfy".to_string(), true, String::new()),
            Err(e) => ("ntfy".to_string(), false, self.scrub(&e, url)),
        }
    }

    /// `notify.phone` is "proven", a device showed this kind lately, and ntfy can still be paid later.
    fn web_alone(&self, kind: &str) -> bool {
        self.later
            && self.settings.phone() == Some(pushproof::PROVEN)
            && pushproof::read(self.global).is_ok_and(|book| book.proven(kind, self.clock(), pushproof::SHOWN_DAYS_DEFAULT))
    }

    fn wait_s(&self, kind: &str) -> f64 {
        pushproof::wait_s(kind)
    }

    fn scrub(&self, text: &str, url: &str) -> String {
        let mut text = text.to_string();
        for secret in [url.to_string(), self.topic()] {
            if !secret.is_empty() {
                text = text.replace(&secret, "<topic>");
            }
        }
        chars_prefix(&text, 200)
    }
}

/// One bound leg's answer, as the record holds it.
fn said_by(name: &str, leg: &dyn WebLeg, message: &WebMessage) -> (String, bool, String) {
    let sent = leg.send(message);
    (name.to_string(), sent.is_ok(), sent.err().map(|e| chars_prefix(&e, 200)).unwrap_or_default())
}

fn resident_host_for(global: &Path) -> Host {
    let mut host = Host::resident();
    fleetd_infra::scoped_env::apply(global, &mut host.env);
    host
}

pub fn owner_push(global: &Path, body: &str, title: &str, kind: &str, source: &str, reference: Option<&str>) -> bool {
    push_through(global, &resident_host_for(global), bound(global, WEB).as_deref(), body, title, kind, source, reference)
}

/// [`owner_push`] of a decision card: its web leg opens the card.
pub fn owner_push_card(global: &Path, body: &str, title: &str, reference: &str) -> bool {
    owner_push(global, body, title, "decision", CARD_SOURCE, Some(reference))
}

#[allow(clippy::too_many_arguments)]
fn push_through(global: &Path, host: &Host, web: Option<&dyn WebLeg>, body: &str, title: &str, kind: &str, source: &str, reference: Option<&str>) -> bool {
    let settings = Settings::read(global);
    let home = bound(global, HOME).filter(|_| source == CARD_SOURCE);
    let notifier = Notifier { settings: &settings, env: host.env.clone(), host, global, now: None, web, home: home.as_deref(), later: true };
    notifier.deliver(body, title, None, kind, source, reference).iter().any(|(_, ok, _)| *ok)
}

/// An owed message is given up this long after it was sent, with its failures on record.
const OWED_FOR_S: f64 = 86_400.0;

/// The ntfy leg of every web-alone message no device said "shown" to in time, once each; the seconds until the next
/// is due. The front's clock calls this, at its start too, so a restart pays what is still owed.
pub fn send_unshown(global: &Path, state_root: &Path) -> Option<f64> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    unshown_at(global, state_root, &resident_host_for(global), now)
}

fn unshown_at(global: &Path, state_root: &Path, host: &Host, now: f64) -> Option<f64> {
    let book = match pushproof::read(global) {
        Ok(book) => book,
        Err(e) => {
            eprintln!("owner-push: what is owed a second rail did not read: {e}");
            return Some(pushproof::SHOWN_WAIT_DEFAULT);
        }
    };
    let owing: Vec<&Sent> = book.sent.iter().filter(|r| r.owed.is_some()).collect();
    if owing.is_empty() {
        return None;
    }
    let settings = Settings::read(global);
    let mut env = host.env.clone();
    let mut notifier = Notifier { settings: &settings, env: env.clone(), host, global, now: Some(now as u64), web: None, home: None, later: false };
    // The sender's topic may have been the vault's, which the environment does not hold.
    if notifier.topic().is_empty() {
        if let Ok(topic) = crate::secrets_cli::read_secret(global, state_root, REFERENCE) {
            env.insert("FLEET_NTFY_TOPIC".to_string(), topic);
            notifier.env = env;
        }
    }
    let mut next: Option<f64> = None;
    for row in owing {
        let Some(owed) = &row.owed else { continue };
        let mut due = owed.due;
        if due <= now {
            // Muted, or ntfy no longer chosen: his word, and nothing is owed. No topic to be had is tried again.
            let muted = !settings.switched_on() || notifier.opted_out() || !fleetd_infra::parts::phone_ntfy(settings.phone());
            let said = notifier.endpoint().map(|url| notifier.ntfy(&url, &owed.body, &owed.title, owed.priority.as_deref()));
            let paid = muted || said.as_ref().is_some_and(|s| s.1);
            let given_up = now - row.at > OWED_FOR_S;
            due = now + notifier.wait_s(&row.kind);
            if let Err(e) = pushproof::settle(global, &row.id, (!paid && !given_up).then_some(due)) {
                eprintln!("owner-push: {} stays owed, its record did not write: {e}", row.id);
            }
            if let Some(said) = said {
                let why = "no device said shown in time".to_string();
                record(global, &PushRow {
                    v: 1,
                    id: row.id.clone(),
                    at: now,
                    kind: row.kind.clone(),
                    source: owed.source.clone(),
                    reference: owed.reference.clone(),
                    title: chars_prefix(&owed.title, 200),
                    why: Some(why.clone()),
                    rule: owed.rule.clone(),
                    priority: owed.priority.clone(),
                    phase: "outcome",
                    accepted: Some(true),
                    legs: Some(vec![("webpush".to_string(), true, why), said]),
                });
            }
            if paid || given_up {
                continue;
            }
        }
        next = Some(next.map_or(due - now, |n: f64| n.min(due - now)));
    }
    next.map(|s| s.max(1.0))
}

/// `fleet notify push --each-kind`: one message naming them all, then each kind once, marked as a test.
fn each_kind(notifier: &Notifier, source: &str, dry_run: bool) -> CliAnswer {
    let mut kinds = notifier.settings.phone_kinds();
    kinds.sort();
    kinds.dedup();
    let named = kinds.join(", ");
    let mut messages = vec![(UNNAMED.to_string(), format!("test: {} messages follow", kinds.len()), format!("Test messages, one of each kind, follow: {named}."))];
    for kind in &kinds {
        messages.push((kind.clone(), format!("test: {kind}"), format!("This is a test of the {kind} kind. Nothing to do.")));
    }
    let mut lines = Vec::new();
    let mut lost = 0;
    for (kind, title, body) in &messages {
        if dry_run {
            let alone = notifier.web_leg().is_some() && notifier.web_alone(kind);
            let rails = if alone { "webpush, ntfy if not shown".to_string() } else { notifier.legs().join(", ") };
            lines.push(format!("would send [{kind}] {title} ({rails})"));
            continue;
        }
        let took = notifier.deliver(body, title, None, kind, source, None).iter().any(|(_, ok, _)| *ok);
        lost += usize::from(!took);
        lines.push(format!("{} [{kind}] {title}", if took { "sent" } else { "NOT SENT" }));
    }
    if dry_run {
        lines.push("DRY RUN: nothing sent".to_string());
    }
    CliAnswer { lines, notes: vec![], rc: i32::from(lost > 0) }
}

pub fn owner_unreachable_note(global: &Path) -> Option<String> {
    unreachable_through(global, &resident_host_for(global), bound(global, WEB).as_deref(), None)
}

/// [`owner_unreachable_note`] for a decision card, which a joined room's home may ring too.
pub fn card_unreachable_note(global: &Path) -> Option<String> {
    unreachable_through(global, &resident_host_for(global), bound(global, WEB).as_deref(), bound(global, HOME).as_deref())
}

/// [`owner_unreachable_note`] over an explicit host environment.
fn unreachable_through(global: &Path, host: &Host, web: Option<&dyn WebLeg>, home: Option<&dyn WebLeg>) -> Option<String> {
    let settings = Settings::read(global);
    let notifier = Notifier { settings: &settings, env: host.env.clone(), host, global, now: None, web, home, later: true };
    notifier.unreachable_note()
}


const GRANT: &str = "events.append";
const SECRETS_USE: &str = "tool_secrets.use";
/// The vault reference a stored ntfy topic is read from (`fleet secrets put ntfy-topic`), never printed.
pub const REFERENCE: &str = "ntfy-topic";
const PRIORITIES: [&str; 11] = ["1", "2", "3", "4", "5", "min", "low", "default", "high", "max", "urgent"];
const NOTIFY_USAGE: &str = "usage: fleet notify push --title T [--kind K] [--priority P] [--dry-run]    (the body on stdin)\n\
       fleet notify push --each-kind [--dry-run]    (one message naming the kinds, then each once, marked test)\n\
One push to the owner's phone through ntfy. K is what he is asked to see: decision, release, \
login, storm, milestone or notice (none: unnamed); notify.phone_kinds decides which kinds reach the phone, any other is \
held for the digest (fleet q pushes), and every push is recorded. Exit 0 only when a transport (or the digest) accepted \
it; 1 with the reason when none did; 2 on a usage error. --dry-run says whether a transport is configured and sends \
nothing. P is 1-5 or min, low, default, high, max, urgent (ntfy's Priority). Needs the events.append grant, which every \
seat and every unit enrolled by `fleet unit enrol` holds. A topic stored in the vault (fleet secrets put \
ntfy-topic) is read when this identity holds tool_secrets.use, else the environment's. Never prints the topic or a \
token. Help reads nothing.";

#[derive(Default)]
struct PushOpts {
    title: Option<String>,
    priority: Option<String>,
    kind: Option<String>,
    dry_run: bool,
    each_kind: bool,
}

/// The kind word: `\A[a-z][a-z0-9-]{0,31}\Z`.
fn kind_word(word: &str) -> bool {
    let mut chars = word.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && word.chars().count() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// notifypush.py `_parse`.
fn parse_push(args: &[&str]) -> Result<PushOpts, String> {
    if args.first() != Some(&"push") {
        return Err("fleet notify: the verb is push".to_string());
    }
    let args = &args[1..];
    let mut opts = PushOpts::default();
    let mut i = 0;
    while i < args.len() {
        let word = args[i];
        let (name, inline) = match word.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (word, None),
        };
        if matches!(name, "--title" | "--priority" | "--kind") {
            let value = match inline {
                Some(v) => {
                    i += 1;
                    v
                }
                None if i + 1 < args.len() => {
                    i += 2;
                    args[i - 1]
                }
                None => return Err(format!("{name} wants one value")),
            };
            let slot = match name {
                "--title" => &mut opts.title,
                "--priority" => &mut opts.priority,
                _ => &mut opts.kind,
            };
            if slot.is_some() {
                return Err(format!("{name} given twice"));
            }
            *slot = Some(value.to_string());
        } else if word == "--each-kind" {
            opts.each_kind = true;
            i += 1;
        } else if word == "--dry-run" {
            opts.dry_run = true;
            i += 1;
        } else {
            return Err(format!("{} is not a word fleet notify push takes", repr(word)));
        }
    }
    if let Some(p) = &opts.priority {
        if !PRIORITIES.contains(&p.trim().to_lowercase().as_str()) {
            return Err(format!("--priority {} is none of {}", repr(p), PRIORITIES.join(", ")));
        }
    }
    if let Some(k) = &opts.kind {
        if !kind_word(&k.trim().to_lowercase()) {
            return Err(format!("--kind {} is not a kind word (lowercase letters, digits and dashes)", repr(k)));
        }
    }
    if opts.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return Err("--title is empty".to_string());
    }
    if opts.each_kind && (opts.title.is_some() || opts.kind.is_some() || opts.priority.is_some()) {
        return Err("--each-kind takes --dry-run alone".to_string());
    }
    if !opts.dry_run && !opts.each_kind && opts.title.is_none() {
        return Err("--title is required".to_string());
    }
    Ok(opts)
}

type EstateKey = (PathBuf, PathBuf);

/// One single-flight vault-read slot per estate (`(global, state_root)`, notifypush.py `_VAULT_READ`): held until the
/// read actually ends, so a read past its bound keeps later pushes on the same estate from starting another
/// (`VAULT_READ_BUSY`) while independent estates (e.g. parallel tests) never block one another.
static VAULT_READS: OnceLock<Mutex<HashSet<EstateKey>>> = OnceLock::new();

fn vault_reads() -> &'static Mutex<HashSet<EstateKey>> {
    VAULT_READS.get_or_init(Mutex::default)
}

/// Releases this estate's vault-read slot when the worker finishes, even on unwind; never held by the waiting caller.
struct VaultSlot {
    key: EstateKey,
}

impl VaultSlot {
    fn acquire(key: EstateKey) -> Option<Self> {
        let mut active = vault_reads().lock().unwrap_or_else(PoisonError::into_inner);
        if active.insert(key.clone()) {
            Some(VaultSlot { key })
        } else {
            None
        }
    }
}

impl Drop for VaultSlot {
    fn drop(&mut self) {
        let mut active = vault_reads().lock().unwrap_or_else(PoisonError::into_inner);
        active.remove(&self.key);
    }
}

enum Read {
    Topic(String),
    Missing,
    Refused(&'static str),
}

/// notifypush.py `vault_topic` -> (topic, why). No vault, no `tool_secrets.use`, and nothing stored are silent.
fn vault_topic(settings: &Settings, caps: Option<&BTreeSet<String>>, ctx: &Duty14Context) -> (String, String) {
    if !has_capability(caps, SECRETS_USE) {
        return (String::new(), String::new());
    }
    let global = ctx.global.clone();
    let state_root = ctx.state_root.clone();
    let timeout = {
        let mut env = BTreeMap::new();
        fleetd_infra::scoped_env::apply(&global, &mut env);
        env.get("FLEETD_TEST_NOTIFY_VAULT_TIMEOUT_S")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| settings.vault_timeout())
    };
    let Some(slot) = VaultSlot::acquire((global.clone(), state_root.clone())) else {
        // VAULT_READ_BUSY: a read is already running for this estate; fall back to the environment without queueing.
        return (String::new(), "was not read (a topic read is already in progress)".to_string());
    };
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("notify-vault-read".into()).spawn(move || {
        let read = fleetd_infra::dutyio::fold("notify-vault-read", || match crate::secrets_cli::read_secret(&global, &state_root, REFERENCE) {
            Ok(topic) => Read::Topic(topic),
            Err("secret_missing") => Read::Missing,
            Err(why) => Read::Refused(why),
        });
        drop(slot);
        let _ = tx.send(read);
    });
    if let Err(e) = spawned {
        return (String::new(), format!("was not read (OSError: {e})"));
    }
    match rx.recv_timeout(fleetd_infra::time::safe_duration_secs(timeout)) {
        Ok(Read::Topic(t)) => (t, String::new()),
        Ok(Read::Missing) => (String::new(), String::new()),
        Ok(Read::Refused(why)) => (String::new(), format!("was not read ({why})")),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            (String::new(), format!("timed out after {timeout}s (the vault timeout bound)"))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => (String::new(), "was not read (vault worker ended)".to_string()),
    }
}

/// notifypush.py `transport_env`: ntfy's names from the caller when it sets any, else the resident's.
fn transport_env(
    caller: &BTreeMap<String, String>,
    resident: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, BTreeMap<&'static str, &'static str>) {
    let pick = |from: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        TOPIC_ENVS
            .iter()
            .filter_map(|n| from.get(*n).filter(|v| !v.trim().is_empty()).map(|v| (n.to_string(), v.clone())))
            .collect()
    };
    let (from_caller, from_resident) = (pick(caller), pick(resident));
    let (mut env, mut source) = (BTreeMap::new(), BTreeMap::new());
    if !from_caller.is_empty() {
        env.extend(from_caller);
        source.insert("ntfy", "caller");
    } else if !from_resident.is_empty() {
        env.extend(from_resident);
        source.insert("ntfy", "resident");
    }
    (env, source)
}

fn where_from<'a>(legs: &[&'a str], source: &BTreeMap<&'a str, &'a str>) -> String {
    legs.iter()
        .map(|leg| {
            if *leg == WEB {
                return leg.to_string();
            }
            let said = match source.get(leg).copied() {
                Some("caller") => "the caller's environment",
                Some("resident") => "the resident's environment",
                Some("vault") => "the vault",
                _ => "no source",
            };
            format!("{leg} ({said})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What happened at the phone transports, separately from the CLI's handled-or-held exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoneOutcome {
    Sent,
    Held,
    NotSent,
}

/// The resident's notify door with its machine outcome. The CLI uses the same implementation and keeps its text.
pub fn push_with_outcome(args: &[&str], ctx: &Duty14Context, host: &Host) -> (CliAnswer, PhoneOutcome) {
    let mut outcome = PhoneOutcome::NotSent;
    let answer = notify_verb_outcome(args, ctx, host, &mut outcome);
    (answer, outcome)
}

fn notify_verb(args: &[&str], ctx: &Duty14Context, host: &Host) -> CliAnswer {
    push_with_outcome(args, ctx, host).0
}

fn notify_verb_outcome(args: &[&str], ctx: &Duty14Context, host: &Host, outcome: &mut PhoneOutcome) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, NOTIFY_USAGE.split('\n').map(str::to_string).collect());
    }
    let usage_line = NOTIFY_USAGE.split('\n').next().unwrap_or("").to_string();
    let opts = match parse_push(args) {
        Ok(o) => o,
        Err(e) => return CliAnswer { lines: vec![], notes: vec![format!("fleet notify push: {e}"), usage_line], rc: 2 },
    };
    let caps = capabilities(ctx);
    if !has_capability(caps.as_ref(), GRANT) {
        return CliAnswer::refuse(
            1,
            format!(
                "fleet notify push: this identity lacks {GRANT}, the grant a seat or an enrolled unit pushes with \
                 (`fleet unit enrol UNIT --apply` enrols a unit with it). Nothing sent"
            ),
        );
    }
    let settings = Settings::read(&ctx.global);
    let (topic, vault_why) = vault_topic(&settings, caps.as_ref(), ctx);
    let (mut env, mut source) = transport_env(&ctx.env, &host.env);
    let mut notes = Vec::new();
    let mut vault_said = String::new();
    if !topic.is_empty() {
        env.insert("FLEET_NTFY_TOPIC".to_string(), topic);
        source.insert("ntfy", "vault");
    } else if !vault_why.is_empty() {
        vault_said = format!("the vault's {REFERENCE} {vault_why}");
    }
    let web = bound(&ctx.global, WEB);
    let mut notifier = Notifier { settings: &settings, env, host, global: &ctx.global, now: ctx.now_override, web: web.as_deref(), home: None, later: false };
    // A topic only the caller holds is one the resident cannot pay with a minute later.
    let mut resident = host.env.clone();
    fleetd_infra::scoped_env::apply(&ctx.global, &mut resident);
    let theirs = TOPIC_ENVS.iter().find_map(|n| resident.get(*n).map(|v| v.trim()).filter(|v| !v.is_empty()));
    notifier.later = source.get("ntfy") == Some(&"vault") || theirs == Some(notifier.topic().as_str());
    let kind = opts.kind.as_deref().map_or(UNNAMED.to_string(), |k| k.trim().to_lowercase());
    let (reaches, rule) = notifier.phone_rule(&kind);
    let legs = notifier.legs();
    let source_name = caller_name(ctx).unwrap_or_else(|| "fleet notify push".to_string());
    if legs.is_empty() {
        // An alarm nobody can be reached with still leaves its row.
        if let Some(title) = opts.title.as_deref().filter(|_| !opts.dry_run && reaches && notifier.not_set_up()) {
            notifier.deliver("", title.trim(), None, &kind, &source_name, None);
        }
        let why = notifier.unreachable_note().unwrap_or_else(|| "no transport configured".to_string());
        let mut line = format!("fleet notify push: NOT SENT: {why}");
        if !vault_said.is_empty() {
            line += &format!("; {vault_said}; nothing was sent");
        }
        return CliAnswer::refuse(1, line);
    }
    if !vault_said.is_empty() {
        notes.push(format!("fleet notify push: {vault_said}; using the environment"));
    }
    if opts.each_kind {
        return each_kind(&notifier, &source_name, opts.dry_run);
    }
    if opts.dry_run {
        let line = format!("transport configured: {}. kind {kind}: {rule}. DRY RUN: nothing sent", where_from(&legs, &source));
        return CliAnswer { lines: vec![line], notes, rc: 0 };
    }
    let body = ctx.stdin.strip_suffix('\n').unwrap_or(&ctx.stdin);
    if body.trim().is_empty() {
        return CliAnswer {
            lines: vec![],
            notes: vec!["fleet notify push: no body on stdin; nothing sent".to_string(), usage_line],
            rc: 2,
        };
    }
    let priority = opts.priority.as_deref().map(|p| p.trim().to_lowercase());
    let title = opts.title.as_deref().unwrap_or("").trim().to_string();
    let said = notifier.deliver(body, &title, priority.as_deref(), &kind, &source_name, None);
    if !reaches {
        *outcome = PhoneOutcome::Held;
        return CliAnswer { lines: vec![format!("held, not pushed: {rule}")], notes, rc: 0 };
    }
    let took: Vec<&str> = said.iter().filter(|(_, ok, _)| *ok).map(|(leg, _, _)| leg.as_str()).collect();
    let failed: Vec<String> = said.iter().filter(|(_, ok, _)| !*ok).map(|(leg, _, why)| format!("{leg}: {why}")).collect();
    if !failed.is_empty() {
        notes.push(format!("not taken by {}", failed.join("; ")));
    }
    if !took.is_empty() {
        *outcome = PhoneOutcome::Sent;
        return CliAnswer { lines: vec![format!("pushed: {}", where_from(&took, &source))], notes, rc: 0 };
    }
    CliAnswer::refuse(1, format!("fleet notify push: NOT SENT: no transport accepted it ({})", failed.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kinds an unreadable list falls back to are the shipped ones: a kind nothing sends any more leaves both.
    #[test]
    fn the_fallback_phone_kinds_are_the_shipped_default() {
        let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet();
        let default = fleetd_store::settings::val::to_serde(shipped.default_of(PHONE_KINDS_KEY).unwrap());
        assert_eq!(default, serde_json::json!(PHONE_KINDS_DEFAULT));
    }

    /// Web Push alone reaches the owner, its answer is the push's answer and is recorded, and his mute stops it.
    #[test]
    fn the_web_leg_answers_for_itself_and_obeys_the_switch() {
        struct Web(Result<(), String>, Mutex<Vec<(Option<String>, String)>>);
        impl WebLeg for Web {
            fn ready(&self) -> bool { true }
            fn send(&self, m: &WebMessage) -> Result<(), String> {
                self.1.lock().unwrap().push((m.card.map(str::to_string), m.title.to_string()));
                self.0.clone()
            }
        }
        let global = std::env::temp_dir().join(format!("web-leg-{}", std::process::id()));
        std::fs::create_dir_all(&global).unwrap();
        let mut host = Host::resident();
        host.env.clear();
        let push = |web: &Web| push_through(&global, &host, Some(web), "b", "t", "decision", "decision-cards", Some("card-1"));
        let (good, bad) = (Web(Ok(()), Default::default()), Web(Err("answered 403".into()), Default::default()));
        assert!(unreachable_through(&global, &host, None, None).is_some());
        assert_eq!(unreachable_through(&global, &host, Some(&good), None), None);
        assert!(push(&good) && !push(&bad));
        assert!(std::fs::read_to_string(ledger_path(&global)).unwrap().contains(r#"["webpush",false,"answered 403"]"#));
        std::fs::write(global.join("settings.json"), r#"{"alive.notifications": false}"#).unwrap();
        assert!(!push(&good) && unreachable_through(&global, &host, Some(&good), None).is_some());
        let card = (Some("card-1".to_string()), "t".to_string());
        assert_eq!((good.1.lock().unwrap().clone(), bad.1.lock().unwrap().len()), (vec![card], 1), "a muted push sends nothing");
        // A resident alarm takes the leg bound for its global, as an alarm and not as a card.
        std::fs::remove_file(global.join("settings.json")).unwrap();
        let bound = Arc::new(Web(Ok(()), Default::default()));
        bind_web_leg(&global, bound.clone());
        // Never a real push: a topic this process's environment names would be sent to.
        if TOPIC_ENVS.iter().all(|name| std::env::var_os(name).is_none()) {
            assert!(owner_push(&global, "b", "stalled", "storm", "land-still", None));
            assert_eq!(*bound.1.lock().unwrap(), [(None, "stalled".to_string())]);
        }
        let _ = std::fs::remove_dir_all(&global);
    }

    // danger: reached-people: a filer believes a message went out when `notify.phone` is none and a topic is still set
    #[test]
    fn with_no_phone_chosen_the_sender_is_told_and_nothing_is_sent() {
        let global = std::env::temp_dir().join(format!("phone-none-{}", std::process::id()));
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"notify.phone": "none"}"#).unwrap();
        let mut host = Host::resident();
        host.env.clear();
        host.env.insert("FLEET_NTFY_TOPIC".into(), "http://127.0.0.1:9/unused".into());
        assert!(!push_through(&global, &host, None, "b", "t", "decision", "decision-cards", None));
        let note = unreachable_through(&global, &host, None, None).unwrap_or_default();
        assert!(note.starts_with("no phone is set (notify.phone is none), so no message was sent"), "{note}");
        let rows = std::fs::read_to_string(ledger_path(&global)).unwrap_or_default();
        assert!(rows.contains(r#""why":"no phone is set: notify.phone is none""#) && !rows.contains("ntfy\","), "{rows}");
        let _ = std::fs::remove_dir_all(&global);
    }

    // danger: reached-people: a set topic that fails reads as not set up, and nobody learns the phone missed the page
    #[test]
    fn a_push_with_no_way_to_reach_a_person_leaves_one_row_saying_so() {
        let global = std::env::temp_dir().join(format!("phone-unset-{}", std::process::id()));
        std::fs::create_dir_all(&global).unwrap();
        let mut host = Host::resident();
        host.env.clear();
        let push = |host: &Host| push_through(&global, host, None, "b", "t", "decision", "decision-cards", None);
        assert!(!push(&host));
        assert!(!push(&host));
        let rows = std::fs::read_to_string(ledger_path(&global)).unwrap_or_default();
        assert_eq!(rows.lines().count(), 1, "one row for the alarm, not one a try: {rows}");
        assert!(rows.contains(r#""why":"no way to reach a person is set up""#), "{rows}");
        host.env.insert("FLEET_NTFY_TOPIC".into(), "http://127.0.0.1:9/dead".into());
        assert!(!push(&host));
        assert!(std::fs::read_to_string(ledger_path(&global)).unwrap().contains(r#"["ntfy",false,"#));
        let _ = std::fs::remove_dir_all(&global);
    }

    // danger: lost-data: a notice to the owner that no device showed is gone unless ntfy gets it, once
    #[test]
    fn a_kind_goes_by_the_web_alone_only_once_shown_and_unshown_pays_ntfy_once() {
        struct Web(Mutex<Vec<String>>, bool);
        impl WebLeg for Web {
            fn ready(&self) -> bool { true }
            fn send(&self, m: &WebMessage) -> Result<(), String> {
                self.0.lock().unwrap().push(m.id.to_string());
                if self.1 { Ok(()) } else { Err("answered 403".into()) }
            }
        }
        // A stand-in ntfy on this machine that counts what reaches it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/t", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut got = [0_u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut got);
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let count = || hits.load(std::sync::atomic::Ordering::SeqCst);
        let global = std::env::temp_dir().join(format!("phone-proven-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"notify.phone": "proven"}"#).unwrap();
        let mut host = Host::resident();
        host.env.retain(|name, _| name == "PATH");
        host.env.insert("FLEET_NTFY_TOPIC".into(), url);
        let (web, broken) = (Web(Default::default(), true), Web(Default::default(), false));
        let push = |web: &Web| push_through(&global, &host, Some(web), "b", "t", "storm", "land-still", None);
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();

        assert!(push(&web));
        assert_eq!(count(), 1, "a kind never shown goes both ways");
        let id = web.0.lock().unwrap()[0].clone();
        assert!(pushproof::note_shown(&global, &id, "o/phone", true, now()).unwrap());

        assert!(push(&web));
        assert_eq!(count(), 1, "a shown kind goes by the web alone");
        let early = unshown_at(&global, &global, &host, now());
        assert!(early.is_some_and(|s| s <= 60.0) && count() == 1, "{early:?}");
        assert_eq!(unshown_at(&global, &global, &host, now() + 61.0), None);
        assert_eq!(unshown_at(&global, &global, &host, now() + 122.0), None);
        assert_eq!(count(), 2, "no shown within the minute gives exactly one ntfy");

        assert!(push(&broken));
        assert_eq!(count(), 3, "a failed web push goes by ntfy at once");
        assert_eq!(unshown_at(&global, &global, &host, now() + 61.0), None);
        assert_eq!(count(), 3);

        // A computer showed it, the phone did not: no proof for the kind, and what the phone is owed stays owed.
        let computer = || pushproof::note_shown(&global, web.0.lock().unwrap().last().unwrap(), "o/computer", false, now()).unwrap();
        let login = || push_through(&global, &host, Some(&web), "b", "t", "login", "land-still", None);
        assert!(login() && computer() && login());
        assert_eq!(count(), 5, "a computer showed it: ntfy is sent");
        assert!(push(&web) && computer());
        assert_eq!(count(), 5);
        assert_eq!(unshown_at(&global, &global, &host, now() + 61.0), None);
        assert_eq!(count(), 6, "the computer's answer does not cancel the phone's ntfy");

        let before = std::fs::read(pushproof::path(&global)).unwrap();
        assert!(!pushproof::note_shown(&global, "000000000000", "o/phone", true, now()).unwrap());
        assert_eq!(std::fs::read(pushproof::path(&global)).unwrap(), before, "an unknown id writes nothing");
        let _ = std::fs::remove_dir_all(&global);
    }

    // danger: lost-data: a card whose every road failed is taken for told, or one that rang here rings from the home too
    #[test]
    fn a_card_no_road_of_ours_took_is_rung_by_the_home_once_and_one_nobody_took_stays_owed() {
        struct Leg(bool, Mutex<Vec<String>>);
        impl WebLeg for Leg {
            fn ready(&self) -> bool { true }
            fn send(&self, m: &WebMessage) -> Result<(), String> {
                self.1.lock().unwrap().push(m.card.unwrap_or("no card").to_string());
                if self.0 { Ok(()) } else { Err("it reached no device of his".into()) }
            }
        }
        let global = std::env::temp_dir().join(format!("home-leg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let mut host = Host::resident();
        host.env.clear();
        let push = |host: &Host, web: Option<&dyn WebLeg>, source: &str| push_through(&global, host, web, "b", "t", "decision", source, Some("c1,c2"));
        let bind = |rings: bool| {
            let home = Arc::new(Leg(rings, Default::default()));
            bind_home_leg(&global, home.clone());
            home
        };
        let asked = |home: &Leg| home.1.lock().unwrap().len();
        let last = || std::fs::read_to_string(ledger_path(&global)).unwrap().lines().last().unwrap_or_default().to_string();

        let (home, good, broken) = (bind(true), Leg(true, Default::default()), Leg(false, Default::default()));
        assert!(push(&host, Some(&good), CARD_SOURCE));
        assert_eq!(asked(&home), 0, "what rang here does not ring there");
        assert!(push(&host, Some(&broken), CARD_SOURCE) && push(&host, None, CARD_SOURCE));
        assert_eq!(*home.1.lock().unwrap(), ["c1,c2", "c1,c2"], "a failed road and no road at all, one ring each");
        assert!(last().contains(r#""accepted":true,"legs":[["home",true,""]]"#), "{}", last());
        assert_eq!(card_unreachable_note(&global), None);
        assert!(!push(&host, Some(&broken), "land-still") && asked(&home) == 2, "only a card goes to the home");

        let deaf = bind(false);
        assert!(!push(&host, Some(&broken), CARD_SOURCE) && asked(&deaf) == 1, "nobody took it: the card stays owed");
        assert!(last().contains(r#""accepted":false,"legs":[["webpush",false,"it reached no device of his"],["home",false,"it reached no device of his"]]"#), "{}", last());

        host.env.insert("FLEET_NTFY_TOPIC".into(), "off".into());
        assert!(!push(&host, None, CARD_SOURCE), "he asked for the quiet");
        host.env.clear();
        std::fs::write(global.join("settings.json"), r#"{"alive.notifications": false}"#).unwrap();
        assert!(!push(&host, None, CARD_SOURCE) && asked(&deaf) == 1, "a mute asks no home");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn vault_slot_is_single_flight_per_estate_and_isolated_across_estates() {
        let pid = std::process::id();
        let a = (PathBuf::from(format!("/tmp/vault-slot-a-{pid}/global")), PathBuf::from(format!("/tmp/vault-slot-a-{pid}/state")));
        let b = (PathBuf::from(format!("/tmp/vault-slot-b-{pid}/global")), PathBuf::from(format!("/tmp/vault-slot-b-{pid}/state")));
        let held_a = VaultSlot::acquire(a.clone()).expect("first acquire on estate A succeeds");
        assert!(VaultSlot::acquire(a.clone()).is_none(), "second concurrent acquire on estate A must report busy");
        let held_b = VaultSlot::acquire(b).expect("concurrent acquire on distinct estate B must succeed");
        drop(held_a);
        assert!(VaultSlot::acquire(a).is_some(), "estate A slot must release on drop");
        drop(held_b);
    }
}
