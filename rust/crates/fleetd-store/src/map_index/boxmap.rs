//! The physical box map: the producer's v1 `box-map.json` land layer, read for the map's `boxes` region (big ask 12).
//!
//! Ported from gen3 fleetd/boxmap.py (itself gen 1's `_box_map_*`, 6050dda764, task/10490), unchanged in what it
//! accepts: exactly one GET of `map.box_map.url` (no proxy, redirect, credentials or discovery), bounded by
//! `map.box_map.timeout_s` and `map.box_map.max_bytes`, every string laundered, duplicate keys refused, the whole
//! document validated before a box is shown, a negative age a named UNKNOWN on its box. Browse only: never part of the
//! map's text search. An unset URL, a failed, refused or late read is the region's UNKNOWN with its reason, never an
//! empty healthy fleet. The gen5 port of map_index (3c43ba611f) stubbed this region; this module is its reader.
//!
//! The client is std's `TcpStream` speaking HTTP/1.0, the shape the workspace's other HTTP reads already use
//! (fleetd-console `console_follow::http_get_local`); the workspace carries no HTTP or TLS crate, so an `https`
//! URL is refused by name rather than read in clear. Only literal IP addresses are accepted; the standard
//! resolver cannot honor the GET deadline.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use fleetd_infra::text::launder;
use fleetd_infra::time::UtcTimestamp;
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map as JsonMap, Value as JsonValue};

use super::{RegionEntry, SourceRecord};

/// The four `map.box_map.*` settings, read by the caller.
pub(super) struct Policy {
    pub url: String,
    pub timeout_s: f64,
    pub max_bytes: usize,
    pub stale_after_s: f64,
}

/// A read box map: each box's validated document, the region source's metadata and the envelope's `generated`.
pub(super) struct BoxMap {
    pub boxes: Vec<JsonValue>,
    pub meta: JsonMap<String, JsonValue>,
    pub as_of: f64,
}

/// Why a read failed, as gen3 `fault_text` words it: an OSError (connect, timeout) by its own sentence, any other
/// refusal named by its class.
enum Fault {
    Value(String),
    Os(String),
}

impl Fault {
    fn text(self) -> String {
        match self {
            Fault::Value(s) => format!("ValueError: {s}"),
            Fault::Os(s) => s,
        }
    }
}

const LATE: &str = "box map exceeded map.box_map.timeout_s";
const OVERSIZE: &str = "box map exceeds map.box_map.max_bytes";
const MAX_HEAD_BYTES: usize = 64 * 1024;

/// `boxmap.read`: the configured producer's boxes and metadata, or the reason its region shows.
pub(super) fn read(p: &Policy) -> Result<BoxMap, String> {
    read_inner(p).map_err(Fault::text)
}

fn read_inner(p: &Policy) -> Result<BoxMap, Fault> {
    if p.url.is_empty() {
        return Err(Fault::Value("map.box_map.url is not configured".into()));
    }
    if !(p.timeout_s.is_finite() && p.timeout_s > 0.0 && p.max_bytes > 0 && p.stale_after_s.is_finite() && p.stale_after_s > 0.0) {
        return Err(Fault::Value("invalid box map time or byte policy".into()));
    }
    let body = get(&p.url, p.timeout_s, p.max_bytes)?;
    let text = std::str::from_utf8(&body).map_err(|e| Fault::Value(format!("box map is not UTF-8: {e}")))?;
    let mut doc = parse(text)?;
    validate(&mut doc)?;
    let generated = stamp(&doc["generated"])?;
    let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(f64::NAN);
    let age = now - generated;
    let JsonValue::Object(mut doc) = doc else { unreachable!("validate checked the envelope is an object") };
    let upstream_ok = doc["sources"].as_object().is_some_and(|s| s.values().all(|v| v["ok"] == JsonValue::Bool(true)));
    let mut producer = JsonMap::new();
    for k in ["v", "generated", "sources"] {
        producer.insert(k.into(), doc[k].clone());
    }
    let mut meta = JsonMap::new();
    meta.insert("producer".into(), JsonValue::Object(producer));
    meta.insert("upstream_ok".into(), JsonValue::Bool(upstream_ok));
    meta.insert("degraded".into(), JsonValue::Bool(!upstream_ok || age.is_nan() || age < 0.0 || age > p.stale_after_s));
    meta.insert("envelope_age_s".into(), if age >= 0.0 { num(age) } else { JsonValue::Null });
    meta.insert("stale_after_s".into(), num(p.stale_after_s));
    let boxes = match doc.remove("boxes") {
        Some(JsonValue::Array(b)) => b,
        _ => unreachable!("validate checked the boxes array"),
    };
    Ok(BoxMap { boxes, meta, as_of: generated })
}

fn num(f: f64) -> JsonValue {
    serde_json::Number::from_f64(f).map_or(JsonValue::Null, JsonValue::Number)
}

impl BoxMap {
    /// One region row per box, gen3 `regions().boxes`: `box:<id>`, gist `<state> · physical box`, the box's document
    /// and the map's freshness carried on the row.
    pub(super) fn regions(&self, gist: impl Fn(&str) -> String) -> Vec<RegionEntry> {
        let mut fresh = JsonMap::new();
        for k in ["envelope_age_s", "stale_after_s"] {
            fresh.insert(k.into(), self.meta.get(k).cloned().unwrap_or(JsonValue::Null));
        }
        self.boxes
            .iter()
            .map(|b| {
                let id = b["id"].as_str().unwrap_or_default().to_string();
                let mut extra = JsonMap::new();
                extra.insert("box".into(), b.clone());
                extra.insert("freshness".into(), JsonValue::Object(fresh.clone()));
                RegionEntry {
                    kind: "box".into(),
                    name: id.clone(),
                    address: format!("box:{id}"),
                    drill: String::new(),
                    count: None,
                    gist: gist(&format!("{} · physical box", b["state"].as_str().unwrap_or("unknown"))),
                    project: None,
                    source: "boxes".into(),
                    extra,
                }
            })
            .collect()
    }
}

/// The text map's freshness note on the boxes header: the envelope's age, and STALE or DEGRADED when it is.
pub(super) fn header_note(r: &SourceRecord) -> Option<String> {
    if r.source != "boxes" || !r.readable {
        return None;
    }
    let stale = r.extra.get("stale_after_s")?.as_f64()?;
    let failed: Vec<&str> = r
        .extra
        .get("producer")
        .and_then(|p| p.get("sources"))
        .and_then(JsonValue::as_object)
        .map(|s| s.iter().filter(|(_, v)| v["ok"] != JsonValue::Bool(true)).map(|(k, _)| k.as_str()).collect())
        .unwrap_or_default();
    let mut note = match r.extra.get("envelope_age_s").and_then(JsonValue::as_f64) {
        Some(age) if age > stale => format!("STALE: map {age:.0}s old, stale after {}s", g(stale)),
        Some(age) => format!("map {age:.0}s old"),
        None => "DEGRADED: map stamped ahead of this host's clock, age UNKNOWN".to_string(),
    };
    if !failed.is_empty() {
        if !note.contains(':') {
            note = format!("DEGRADED: {note}");
        }
        note.push_str(&format!("; upstream failed: {}", failed.join(", ")));
    }
    Some(note)
}

/// The text map's note on one box row: how old its state is, or UNKNOWN.
pub(super) fn row_note(r: &RegionEntry) -> Option<String> {
    let b = r.extra.get("box").filter(|_| r.kind == "box")?;
    let skewed = b["unknown"].as_array().is_some_and(|u| u.iter().any(|v| v.as_str().is_some_and(|s| s.starts_with("state_age_s "))));
    Some(match b["state_age_s"].as_f64() {
        Some(a) if !skewed => format!("state {}s old", g(a)),
        _ => "state age UNKNOWN".to_string(),
    })
}

// ---------------------------------------------------------------- one GET

fn bad_url() -> Fault {
    Fault::Value("map.box_map.url must be an HTTP(S) URL without credentials or fragment".into())
}

/// Exactly one GET; no proxy, redirect, payload URL or discovery path. Every blocking connect, write and read uses
/// the remaining total deadline, so trickled bytes cannot extend this source's budget.
fn get(url: &str, timeout_s: f64, limit: usize) -> Result<Vec<u8>, Fault> {
    let end = Instant::now() + fleetd_infra::time::safe_duration_secs(timeout_s);
    let (scheme, rest) = url.split_once("://").ok_or_else(bad_url)?;
    let scheme = scheme.to_ascii_lowercase();
    if (scheme != "http" && scheme != "https") || rest.contains('#') {
        return Err(bad_url());
    }
    let (authority, target) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let target = if target.starts_with('?') { format!("/{target}") } else { target };
    if authority.is_empty() || authority.contains('@') {
        return Err(bad_url());
    }
    // A control, space or non-ASCII byte in the request line or Host header could smuggle a second request.
    if url.bytes().any(|b| b <= b' ' || b >= 0x7f) {
        return Err(bad_url());
    }
    if scheme == "https" {
        return Err(Fault::Value(
            "map.box_map.url is https, and the sole Rust front carries no TLS client: serve the box map over http".into(),
        ));
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, tail) = v6.split_once(']').ok_or_else(bad_url)?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| bad_url())?,
            None if tail.is_empty() => 80,
            None => return Err(bad_url()),
        };
        (h, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().map_err(|_| bad_url())?),
            None => (authority, 80),
        }
    };
    if host.is_empty() || (!authority.starts_with('[') && host.contains(':')) {
        return Err(bad_url());
    }
    let left = |end: Instant| -> Result<Duration, Fault> {
        let d = end.saturating_duration_since(Instant::now());
        if d.is_zero() { Err(Fault::Os(LATE.into())) } else { Ok(d) }
    };
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Fault::Os(LATE.into()),
        _ => Fault::Os(e.to_string()),
    };
    // std name resolution has no call deadline. A literal address keeps every network operation bounded.
    let ip: IpAddr = host.parse().map_err(|_| Fault::Value(
        "map.box_map.url must use a literal IPv4 or bracketed IPv6 address; DNS is not started".into(),
    ))?;
    let mut conn = TcpStream::connect_timeout(&SocketAddr::new(ip, port), left(end)?).map_err(io)?;
    conn.set_write_timeout(Some(left(end)?)).map_err(io)?;
    let request = format!("GET {target} HTTP/1.0\r\nHost: {authority}\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
    conn.write_all(request.as_bytes()).map_err(io)?;

    let mut data: Vec<u8> = Vec::new();
    let mut head: Option<(usize, Option<usize>)> = None; // (body start, Content-Length)
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if let Some((start, length)) = head {
            let have = data.len() - start;
            if have > limit {
                return Err(Fault::Value(OVERSIZE.into()));
            }
            if length == Some(have) {
                break;
            }
        }
        conn.set_read_timeout(Some(left(end)?)).map_err(io)?;
        let n = conn.read(&mut buf).map_err(io)?;
        if n == 0 {
            match head {
                Some((start, Some(length))) if data.len() - start < length => {
                    return Err(Fault::Value("box map body ended before its Content-Length".into()));
                }
                Some(_) => break,
                None => return Err(Fault::Value("box map answered no complete HTTP response head".into())),
            }
        }
        data.extend_from_slice(&buf[..n]);
        if head.is_none() {
            match data.windows(4).position(|w| w == b"\r\n\r\n") {
                Some(i) => head = Some((i + 4, response_head(&data[..i], limit)?)),
                None if data.len() >= MAX_HEAD_BYTES => {
                    return Err(Fault::Value(format!("box map response head exceeds {MAX_HEAD_BYTES} bytes")));
                }
                None => {}
            }
        }
    }
    let (start, _) = head.expect("the loop leaves only with a head");
    data.drain(..start);
    Ok(data)
}

/// The status (anything but 200 refused, redirects never followed) and the Content-Length, refused past the limit
/// before a body byte is read.
fn response_head(head: &[u8], limit: usize) -> Result<Option<usize>, Fault> {
    // The parser receives the head without the four-byte delimiter; the wire limit includes it.
    if head.len() > MAX_HEAD_BYTES - 4 {
        return Err(Fault::Value(format!("box map response head exceeds {MAX_HEAD_BYTES} bytes")));
    }
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.strip_prefix("HTTP/1."))
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| Fault::Value("box map answered no HTTP status line".into()))?;
    if status != 200 {
        return Err(Fault::Value(format!("box map HTTP {status} (redirects are not followed)")));
    }
    let mut length = None;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        if k == "transfer-encoding" && !v.eq_ignore_ascii_case("identity") {
            return Err(Fault::Value(format!("box map answered Transfer-Encoding {v}, which an HTTP/1.0 read does not decode")));
        }
        if k == "content-length" {
            let n = v.parse::<usize>().map_err(|_| Fault::Value("box map answered a malformed Content-Length".into()))?;
            if n > limit {
                return Err(Fault::Value(OVERSIZE.into()));
            }
            length = Some(n);
        }
    }
    Ok(length)
}

// ---------------------------------------------------------------- parse: launder every string, refuse duplicate keys

const DUPLICATE: &str = "duplicate box map key";

/// `pk.launder(s, keep="")`: the display launder with tab dropped too.
fn clean(s: &str) -> String {
    launder(s).replace('\t', "")
}

/// A JSON value read with gen3's `object_pairs_hook=_box_map_pairs` and `_box_map_clean`: keys and strings laundered,
/// a key that collides with another (after laundering) refused.
struct Clean(JsonValue);

impl<'de> Deserialize<'de> for Clean {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(CleanVisitor).map(Clean)
    }
}

struct CleanVisitor;

impl<'de> Visitor<'de> for CleanVisitor {
    type Value = JsonValue;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<JsonValue, E> {
        Ok(JsonValue::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<JsonValue, E> {
        Ok(JsonValue::from(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<JsonValue, E> {
        Ok(JsonValue::from(v))
    }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<JsonValue, E> {
        serde_json::Number::from_f64(v).map(JsonValue::Number).ok_or_else(|| E::custom("non-finite box map number"))
    }
    fn visit_str<E>(self, v: &str) -> Result<JsonValue, E> {
        Ok(JsonValue::String(clean(v)))
    }
    fn visit_string<E>(self, v: String) -> Result<JsonValue, E> {
        Ok(JsonValue::String(clean(&v)))
    }
    fn visit_unit<E>(self) -> Result<JsonValue, E> {
        Ok(JsonValue::Null)
    }
    fn visit_none<E>(self) -> Result<JsonValue, E> {
        Ok(JsonValue::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<JsonValue, A::Error> {
        let mut out = Vec::new();
        while let Some(Clean(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(JsonValue::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<JsonValue, A::Error> {
        let mut out = JsonMap::new();
        while let Some(key) = map.next_key::<String>()? {
            let Clean(v) = map.next_value()?;
            if out.insert(clean(&key), v).is_some() {
                return Err(A::Error::custom(DUPLICATE));
            }
        }
        Ok(JsonValue::Object(out))
    }
}

fn parse(text: &str) -> Result<JsonValue, Fault> {
    let mut de = serde_json::Deserializer::from_str(text);
    let parsed = Clean::deserialize(&mut de).and_then(|Clean(v)| de.end().map(|()| v));
    parsed.map_err(|e| {
        let why = e.to_string();
        for named in [DUPLICATE, "non-finite box map number"] {
            if why.starts_with(named) {
                return Fault::Value(named.into());
            }
        }
        Fault::Value(format!("box map is not JSON: {why}"))
    })
}

// ---------------------------------------------------------------- validate: gen3 `_box_map_validate`

fn bad(what: impl Into<String>) -> Fault {
    Fault::Value(what.into())
}

/// `_box_map_time`: v1 timestamps are timezone-bearing ISO-8601, not local clock guesses.
fn stamp(v: &JsonValue) -> Result<f64, Fault> {
    let s = v.as_str().ok_or_else(|| bad("box map timestamp is not ISO-8601"))?;
    if let Some(t) = UtcTimestamp::parse_rfc3339(s) {
        return Ok(t.as_unix_f64());
    }
    let t = UtcTimestamp::parse_iso_utc(s).ok_or_else(|| bad(format!("Invalid isoformat string: '{s}'")))?;
    let zoned = s.trim().get(10..).is_some_and(|clock| clock.contains(['Z', 'z', '+', '-']));
    if !zoned {
        return Err(bad("box map timestamp has no timezone"));
    }
    Ok(t.as_unix_f64())
}

/// The age fields a negative value is a CLOCK SKEW in, never a malformed type: an exact set, not a suffix rule
/// (`usage_s` ends in `age_s`; gen3 fleet/386 item 17).
const CLOCK_SKEWED_AGES: [&str; 3] = ["age_s", "cards_age_s", "state_age_s"];
/// Fields a negative number is a real value in.
const SIGNED: [&str; 4] = ["gap_tok_s", "kl", "top1", "kld"];

fn is_obj(v: Option<&JsonValue>) -> bool {
    matches!(v, Some(JsonValue::Object(_)))
}

fn validate(doc: &mut JsonValue) -> Result<(), Fault> {
    let v1 = doc.get("v").and_then(|v| v.as_i64().filter(|_| !v.is_f64())) == Some(1);
    if !doc.is_object() || !v1 {
        return Err(bad("unsupported or malformed box map version (expected v1)"));
    }
    stamp(&doc["generated"])?;
    let (Some(JsonValue::Object(sources)), Some(JsonValue::Array(_))) = (doc.get("sources"), doc.get("boxes")) else {
        return Err(bad("box map requires a nonempty sources object and boxes array"));
    };
    if sources.is_empty() {
        return Err(bad("box map requires a nonempty sources object and boxes array"));
    }
    for source in sources.values() {
        let ok = source.get("ok").and_then(JsonValue::as_bool);
        let healthy = source.is_object()
            && ok.is_some()
            && source.get("error").is_some()
            && match ok {
                Some(true) => source["error"].is_null(),
                _ => source["error"].is_string(),
            };
        if !healthy {
            return Err(bad("malformed box map source health"));
        }
        stamp(&source["read_at"])?;
    }
    let JsonValue::Array(boxes) = &mut doc["boxes"] else { unreachable!() };
    let mut ids = std::collections::HashSet::new();
    for b in boxes.iter_mut() {
        let id = b.get("id").and_then(JsonValue::as_str).map(str::to_string);
        match id {
            Some(id) if !id.trim().is_empty() && b.is_object() && ids.insert(id.clone()) => {}
            _ => return Err(bad("missing or duplicate box map id")),
        }
        let skewed = validate_box(b)?;
        if let Some(JsonValue::Array(unknown)) = b.get_mut("unknown") {
            unknown.extend(skewed.into_iter().map(JsonValue::String));
        }
    }
    Ok(())
}

/// One box's blocks, rows and numbers; the clock-skewed ages it found, for its own `unknown` list.
fn validate_box(b: &JsonValue) -> Result<Vec<String>, Fault> {
    for (key, want_obj) in [("hardware", true), ("vitals", true), ("serving", false), ("booking", true), ("now", true), ("projected", true), ("unknown", false)] {
        let ok = if want_obj { is_obj(b.get(key)) } else { matches!(b.get(key), Some(JsonValue::Array(_))) };
        if !ok {
            return Err(bad(format!("malformed box map {key} block")));
        }
    }
    for (parent, key, outer_obj, row_obj) in [
        ("hardware", "cards", false, true),
        ("hardware", "storage", false, true),
        ("vitals", "cards", true, true),
        ("booking", "resources", true, false),
        ("now", "purposes", true, true),
        ("projected", "purposes", true, true),
    ] {
        let rows: Option<Vec<&JsonValue>> = match b[parent].get(key) {
            Some(JsonValue::Object(m)) if outer_obj => Some(m.values().collect()),
            Some(JsonValue::Array(a)) if !outer_obj => Some(a.iter().collect()),
            _ => None,
        };
        let fits = rows.is_some_and(|rows| rows.iter().all(|r| if row_obj { r.is_object() } else { r.is_array() }));
        if !fits {
            return Err(bad(format!("malformed box map {parent}.{key}")));
        }
    }
    let serving = b["serving"].as_array().expect("checked");
    let resources_ok = b["booking"]["resources"]
        .as_object()
        .expect("checked")
        .values()
        .all(|rows| rows.as_array().is_some_and(|r| r.iter().all(JsonValue::is_object)));
    let state_ok = matches!(b.get("state").and_then(JsonValue::as_str), Some("up" | "asleep" | "maint" | "down" | "unknown"));
    if !serving.iter().all(JsonValue::is_object)
        || !resources_ok
        || !b["unknown"].as_array().expect("checked").iter().all(JsonValue::is_string)
        || b["projected"].get("kind").and_then(JsonValue::as_str) != Some("prediction")
        || !state_ok
    {
        return Err(bad("malformed box map rows, state or prediction kind"));
    }
    // Each row carries the dotted path its own UNKNOWN disclosure would use.
    let mut rows: Vec<(&JsonValue, String, &[&str])> = vec![
        (b, String::new(), &["state_age_s"]),
        (&b["hardware"], "hardware".into(), &["cores", "threads", "ram_gib", "core_speed"]),
        (&b["vitals"], "vitals".into(), &["load", "mem_available_gib", "cards_age_s"]),
    ];
    for k in ["hardware", "vitals", "booking", "now", "projected"] {
        rows.push((&b[k], k.into(), &["age_s"]));
    }
    for row in b["hardware"]["cards"].as_array().expect("checked") {
        rows.push((row, format!("hardware.cards.{}", py_str(row.get("id"))), &["vram_gib"]));
    }
    for (name, row) in b["vitals"]["cards"].as_object().expect("checked") {
        rows.push((row, format!("vitals.cards.{name}"), &["vram_used_gib", "util_pct"]));
    }
    for (index, row) in serving.iter().enumerate() {
        let handle = ["port", "id", "model"]
            .iter()
            .filter_map(|k| row.get(*k).filter(|v| truthy(v)))
            .map(|v| py_str(Some(v)))
            .next()
            .unwrap_or_else(|| index.to_string());
        rows.push((row, format!("serving.{handle}"), &["port", "age_s"]));
    }
    for (name, row) in b["now"]["purposes"].as_object().expect("checked") {
        rows.push((row, format!("now.{name}"), &["tok_s"]));
    }
    for (name, row) in b["projected"]["purposes"].as_object().expect("checked") {
        rows.push((row, format!("projected.{name}"), &["predicted_tok_s", "bar_tok_s", "gap_tok_s"]));
    }
    for block in ["now", "projected"] {
        models(b[block]["purposes"].as_object().expect("checked"), &mut rows, block)?;
    }
    let mut skewed = Vec::new();
    for (row, path, keys) in rows {
        for &key in keys {
            let value = match row.get(key) {
                None | Some(JsonValue::Null) => continue,
                Some(JsonValue::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
                Some(_) => return Err(bad(format!("malformed box map numeric field {key}"))),
            };
            if value >= 0.0 || SIGNED.contains(&key) {
                continue;
            }
            if CLOCK_SKEWED_AGES.contains(&key) {
                // A negative age is a clock-skewed VALUE: UNKNOWN on THIS box, naming what was supplied; never a
                // clamp to 0, never the whole region lost.
                let at = if path.is_empty() { key.to_string() } else { format!("{path}.{key}") };
                skewed.push(format!("{at} ({}s supplied: producer clock ahead of this host; age UNKNOWN)", g(value)));
                continue;
            }
            return Err(bad(format!("malformed box map numeric field {key}")));
        }
    }
    Ok(skewed)
}

/// `_box_map_models`: optional additive v1 model rows; labels are evidence, not decisions.
fn models<'a>(purposes: &'a JsonMap<String, JsonValue>, rows: &mut Vec<(&'a JsonValue, String, &'static [&'static str])>, block: &str) -> Result<(), Fault> {
    const CONTAINERS: [(&str, &[&str]); 5] =
        [("quality", &["kl", "top1"]), ("at_bar", &["tok_s", "kld"]), ("latest_run", &["tok_s"]), ("last_lever", &[]), ("next_step", &[])];
    const TEXTS: [(&str, &[&str]); 5] = [
        ("quality", &["basis", "evidence"]),
        ("at_bar", &["quality_check"]),
        ("latest_run", &["id", "when", "recipe", "outcome"]),
        ("last_lever", &["lever", "result", "src"]),
        ("next_step", &["step", "ref"]),
    ];
    for (name, purpose) in purposes {
        let Some(list) = purpose.get("models") else { continue };
        let JsonValue::Array(list) = list else {
            return Err(bad("malformed box map models array"));
        };
        for row in list {
            let model = row.get("model").and_then(JsonValue::as_str).filter(|m| !m.trim().is_empty());
            let Some(model) = model.filter(|_| row.is_object()) else {
                return Err(bad("malformed box map model identity"));
            };
            let path = format!("{block}.{name}.models.{model}");
            rows.push((row, path.clone(), &["tok_s", "predicted_tok_s", "bar_tok_s", "gap_tok_s", "now_tok_s"]));
            for (key, numbers) in CONTAINERS {
                match row.get(key) {
                    None | Some(JsonValue::Null) => {}
                    Some(v @ JsonValue::Object(_)) => rows.push((v, format!("{path}.{key}"), numbers)),
                    Some(_) => return Err(bad(format!("malformed box map model {key} container"))),
                }
            }
            if let Some(q @ JsonValue::Object(_)) = row.get("quality") {
                if !matches!(q.get("status").and_then(JsonValue::as_str), Some("PASS" | "FAIL" | "UNKNOWN")) {
                    return Err(bad("malformed box map quality status"));
                }
            }
            if let Some(lever @ JsonValue::Object(_)) = row.get("last_lever") {
                if !lever.get("after_runs").and_then(JsonValue::as_array).is_some_and(|a| a.iter().all(JsonValue::is_string)) {
                    return Err(bad("malformed box map lever after_runs"));
                }
            }
            for key in ["model", "engine", "recipe", "basis", "evidence", "when", "now_engine", "blocker"] {
                if row.get(key).is_some_and(|v| !v.is_null() && !v.is_string()) {
                    return Err(bad(format!("malformed box map model text {key}")));
                }
            }
            for (key, fields) in TEXTS {
                let Some(JsonValue::Object(value)) = row.get(key) else { continue };
                if fields.iter().any(|k| value.get(*k).is_some_and(|v| !v.is_null() && !v.is_string())) {
                    return Err(bad(format!("malformed box map model {key} text")));
                }
            }
        }
    }
    Ok(())
}

/// Python truthiness for a JSON scalar (the serving row handle's `or` chain).
fn truthy(v: &JsonValue) -> bool {
    match v {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        JsonValue::String(s) => !s.is_empty(),
        JsonValue::Array(a) => !a.is_empty(),
        JsonValue::Object(o) => !o.is_empty(),
    }
}

/// `"%s" % value` for the path handles: a string bare, None as `None`, anything else its JSON text.
fn py_str(v: Option<&JsonValue>) -> String {
    match v {
        None | Some(JsonValue::Null) => "None".into(),
        Some(JsonValue::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Python `"%g" % value`: six significant digits, trailing zeros dropped, exponent form outside 1e-4..1e6.
fn g(v: f64) -> String {
    if v == 0.0 || !v.is_finite() {
        return format!("{v}");
    }
    let sci = format!("{v:.5e}");
    let (mantissa, exp) = sci.split_once('e').expect("e format");
    let exp: i32 = exp.parse().expect("e exponent");
    let trim = |s: &str| -> String {
        if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() }
    };
    if !(-4..6).contains(&exp) {
        return format!("{}e{}{:02}", trim(mantissa), if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    trim(&format!("{v:.*}", (5 - exp).max(0) as usize))
}

#[cfg(test)]
mod tests {
    //! The boxes region against a box map served on this host: one GET, a v1 document answered box by box, and every
    //! failed, late, refused or oversize read an UNKNOWN with its reason, never an empty land (gen3 fleetd/boxmap.py,
    //! tests/fleetd/test_agentmap.py `Boxes`).
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use fleetd_infra::time::UtcTimestamp;
    use serde_json::{json, Value};

    use crate::map_index::{MapIndex, RegionsResult};

    struct Home(PathBuf);

    impl Home {
        fn new(tag: &str, settings: Value) -> Self {
            let root = std::env::temp_dir().join(format!(
                "map-boxes-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            fs::create_dir_all(root.join("home/_global")).unwrap();
            fs::create_dir_all(root.join("state")).unwrap();
            fs::write(root.join("home/_global/settings.json"), settings.to_string()).unwrap();
            Self(root)
        }

        fn regions(&self) -> RegionsResult {
            let index = Arc::new(MapIndex::new(self.0.join("home/_global"), None, None, None, Some(self.0.join("state/map"))));
            index.regions(None)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// One connection on 127.0.0.1: the request line it read goes back on the channel, then `raw` after `delay`.
    fn serve(raw: Vec<u8>, delay: Duration) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut conn, _)) = listener.accept() else { return };
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&got).lines().next().unwrap_or("").to_string();
            let _ = tx.send(line);
            std::thread::sleep(delay);
            let _ = conn.write_all(&raw);
        });
        (format!("http://127.0.0.1:{port}/box-map.json"), rx)
    }

    fn http(status: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.0 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn box_doc(generated: &str, over: Value) -> Value {
        let mut b = json!({"id": "b1", "state": "up", "state_age_s": 7,
            "hardware": {"cards": [{"id": "g0", "vram_gib": 24}], "storage": []},
            "vitals": {"cards": {}, "age_s": 5}, "serving": [], "booking": {"resources": {}}, "now": {"purposes": {}},
            "projected": {"purposes": {}, "kind": "prediction"}, "unknown": []});
        if let (Some(m), Value::Object(o)) = (b.as_object_mut(), over) {
            m.extend(o);
        }
        json!({"v": 1, "generated": generated, "sources": {"probe": {"ok": true, "error": null, "read_at": generated}},
               "boxes": [b]})
    }

    fn now_stamp() -> String {
        UtcTimestamp::now().unwrap().format_utc_seconds()
    }

    fn settings(url: &str, extra: Value) -> Value {
        let mut s = json!({"map.box_map.url": url, "map.doc_roots": [], "map.commits_repos": []});
        if let (Some(m), Value::Object(o)) = (s.as_object_mut(), extra) {
            m.extend(o);
        }
        s
    }

    fn boxes_source(res: &RegionsResult) -> Value {
        res.to_json()["sources"].as_array().unwrap().iter().find(|s| s["source"] == "boxes").expect("a boxes record").clone()
    }

    fn box_rows(res: &RegionsResult) -> Vec<Value> {
        res.to_json()["regions"].as_array().unwrap().iter().filter(|r| r["source"] == "boxes").cloned().collect()
    }

    /// The reason a refused read shows, after asserting it is an UNKNOWN with no box rows (never an empty land).
    fn refused(tag: &str, raw: Vec<u8>, extra: Value) -> String {
        let (url, _rx) = serve(raw, Duration::ZERO);
        let home = Home::new(tag, settings(&url, extra));
        let res = home.regions();
        let rec = boxes_source(&res);
        assert_eq!(rec["readable"], false, "{tag}: {rec}");
        assert!(box_rows(&res).is_empty(), "{tag}: an unread box map showed boxes");
        assert!(res.render().iter().any(|l| l.starts_with("boxes UNKNOWN: ")), "{tag}: {:?}", res.render());
        rec["reason"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_served_v1_map_is_one_region_row_per_box_with_its_freshness() {
        let body = box_doc(&now_stamp(), json!({})).to_string();
        let (url, rx) = serve(http("200 OK", body.as_bytes()), Duration::ZERO);
        let home = Home::new("ok", settings(&url, json!({})));
        let res = home.regions();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "GET /box-map.json HTTP/1.0", "exactly one plain GET");
        let rec = boxes_source(&res);
        assert_eq!(rec["readable"], true, "{rec}");
        assert_eq!(rec["count"], 1);
        assert_eq!(rec["degraded"], false, "{rec}");
        assert_eq!(rec["upstream_ok"], true);
        assert_eq!(rec["stale_after_s"], 2100.0);
        assert!(rec["envelope_age_s"].as_f64().is_some_and(|a| (0.0..60.0).contains(&a)), "{rec}");
        assert_eq!(rec["producer"]["v"], 1);
        let rows = box_rows(&res);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!((row["kind"].as_str(), row["name"].as_str(), row["address"].as_str(), row["gist"].as_str()),
                   (Some("box"), Some("b1"), Some("box:b1"), Some("up · physical box")));
        assert_eq!(row["box"]["state_age_s"], 7);
        assert_eq!(row["freshness"]["stale_after_s"], 2100.0);
        let text = res.render();
        assert!(text.iter().any(|l| l.starts_with("boxes 1")), "{text:?}");
        assert!(text.iter().any(|l| l == "  box box:b1 up · physical box · state 7s old"), "{text:?}");
    }

    #[test]
    fn a_map_older_than_stale_after_is_shown_stale() {
        let old = UtcTimestamp::from_unix_parts(UtcTimestamp::now().unwrap().unix_parts().0 - 3600, 0).unwrap().format_utc_seconds();
        let body = box_doc(&old, json!({})).to_string();
        let (url, _rx) = serve(http("200 OK", body.as_bytes()), Duration::ZERO);
        let home = Home::new("stale", settings(&url, json!({"map.box_map.stale_after_s": 60.0})));
        let res = home.regions();
        let rec = boxes_source(&res);
        assert_eq!((rec["readable"].clone(), rec["degraded"].clone()), (json!(true), json!(true)), "{rec}");
        let text = res.render();
        assert!(text.iter().any(|l| l.starts_with("boxes 1 (STALE: map 36") && l.contains("stale after 60s")), "{text:?}");
    }

    #[test]
    fn a_503_is_unknown_with_its_reason() {
        let why = refused("503", http("503 Service Unavailable", b"down"), json!({}));
        assert_eq!(why, "ValueError: box map HTTP 503 (redirects are not followed)");
    }

    #[test]
    fn an_oversize_body_is_refused_never_truncated() {
        let body = box_doc(&now_stamp(), json!({})).to_string();
        let why = refused("big", http("200 OK", body.as_bytes()), json!({"map.box_map.max_bytes": 64}));
        assert_eq!(why, "ValueError: box map exceeds map.box_map.max_bytes");
        // Without a Content-Length the cap holds on the bytes themselves.
        let mut raw = b"HTTP/1.0 200 OK\r\n\r\n".to_vec();
        raw.extend_from_slice(body.as_bytes());
        let why = refused("big-nolen", raw, json!({"map.box_map.max_bytes": 64}));
        assert_eq!(why, "ValueError: box map exceeds map.box_map.max_bytes");
    }

    #[test]
    fn a_complete_header_obeys_the_wire_byte_limit() {
        let mut head = b"HTTP/1.0 200 OK\r\nX-Fill: ".to_vec();
        head.resize(super::MAX_HEAD_BYTES - 4, b'a');
        assert!(matches!(super::response_head(&head, 64), Ok(None)));
        head.push(b'a');
        assert!(matches!(super::response_head(&head, 64), Err(super::Fault::Value(why)) if why.contains("response head exceeds")));
    }

    #[test]
    fn a_late_answer_is_unknown_within_its_timeout() {
        let body = box_doc(&now_stamp(), json!({})).to_string();
        let (url, _rx) = serve(http("200 OK", body.as_bytes()), Duration::from_secs(3));
        let home = Home::new("late", settings(&url, json!({"map.box_map.timeout_s": 0.3})));
        let t0 = Instant::now();
        let res = home.regions();
        assert!(t0.elapsed() < Duration::from_secs(2), "the read outlived map.box_map.timeout_s: {:?}", t0.elapsed());
        let rec = boxes_source(&res);
        assert_eq!(rec["readable"], false);
        assert_eq!(rec["reason"], "box map exceeded map.box_map.timeout_s");
        assert!(box_rows(&res).is_empty());
    }

    #[test]
    fn what_else_it_refuses() {
        assert!(refused("302", b"HTTP/1.0 302 Found\r\nLocation: http://127.0.0.1:1/elsewhere\r\n\r\n".to_vec(), json!({}))
            .contains("redirects are not followed"));
        let v2 = { let mut d = box_doc(&now_stamp(), json!({})); d["v"] = json!(2); d.to_string() };
        assert_eq!(refused("v2", http("200 OK", v2.as_bytes()), json!({})),
                   "ValueError: unsupported or malformed box map version (expected v1)");
        let dup = [r#"{"v": 1, "v": 1, "generated": ""#, &now_stamp(), r#""}"#].concat();
        assert_eq!(refused("dup", http("200 OK", dup.as_bytes()), json!({})), "ValueError: duplicate box map key");
        let naive = box_doc("2026-12-11T04:08:58", json!({})).to_string();
        assert_eq!(refused("naive", http("200 OK", naive.as_bytes()), json!({})), "ValueError: box map timestamp has no timezone");
        let bad_state = box_doc(&now_stamp(), json!({"state": "melting"})).to_string();
        assert_eq!(refused("state", http("200 OK", bad_state.as_bytes()), json!({})),
                   "ValueError: malformed box map rows, state or prediction kind");
        assert_eq!(refused("json", http("200 OK", b"not json"), json!({})).split(':').next(), Some("ValueError"));
        let home = Home::new("creds", settings("http://u:p@127.0.0.1:1/x", json!({})));
        assert_eq!(boxes_source(&home.regions())["reason"],
                   "ValueError: map.box_map.url must be an HTTP(S) URL without credentials or fragment");
        let home = Home::new("hostname", settings("http://localhost:1/box-map.json", json!({"map.box_map.timeout_s": 0.1})));
        let res = home.regions();
        let source = boxes_source(&res);
        assert_eq!(source["readable"], false);
        assert_eq!(source["reason"], "ValueError: map.box_map.url must use a literal IPv4 or bracketed IPv6 address; DNS is not started");
        assert!(box_rows(&res).is_empty());
        let home = Home::new("unset", settings("", json!({})));
        assert_eq!(boxes_source(&home.regions())["reason"], "ValueError: map.box_map.url is not configured");
    }

    #[test]
    fn a_negative_age_is_unknown_on_its_box_never_a_refusal() {
        let body = box_doc(&now_stamp(), json!({"state_age_s": -4})).to_string();
        let (url, _rx) = serve(http("200 OK", body.as_bytes()), Duration::ZERO);
        let home = Home::new("skew", settings(&url, json!({})));
        let res = home.regions();
        assert_eq!(boxes_source(&res)["readable"], true);
        let rows = box_rows(&res);
        let unknown = rows[0]["box"]["unknown"][0].as_str().unwrap();
        assert_eq!(unknown, "state_age_s (-4s supplied: producer clock ahead of this host; age UNKNOWN)");
        assert!(res.render().iter().any(|l| l == "  box box:b1 up · physical box · state age UNKNOWN"), "{:?}", res.render());
    }
}

#[cfg(test)]
mod g_tests {
    #[test]
    fn g_matches_python_percent_g() {
        for (v, want) in [(-4.0, "-4"), (-4.5, "-4.5"), (7.0, "7"), (2100.0, "2100"), (1234567.0, "1.23457e+06"), (-0.00001, "-1e-05"), (0.5, "0.5"), (-123.456789, "-123.457")] {
            assert_eq!(super::g(v), want, "{v}");
        }
    }
}
