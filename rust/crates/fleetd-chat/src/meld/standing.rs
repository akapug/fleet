//! The standing (pair) room's fold (gen3 fleetd/meldstanding.py): who is in a pair's one open room, read from its rows and
//! the rotation's carry checkpoints.
//!
//! Provenance: gen4's rust/crates/fleetd-chat/src/meldstanding.rs at gen3 dd698074 (ledger gen4_rs row: keep_whole), on
//! serde_json and fleetd-infra's blake2b.

use serde_json::Value;
use std::collections::BTreeMap;

pub const PREFIX: &str = "meld-0-standing-";
pub const CARRY_SUFFIX: &str = ".standing-carry.json";
/// `DISCIPLINE`: what the opening row says the room is.
pub const DISCIPLINE: &str = "a STANDING room for this pair: no exchange cap, never sealed, say never blocks (the others are woken by their beacons), recv returns at once.";
const KINDS: [&str; 6] = ["OPEN", "ADD", "GUEST", "LEFT", "JOINED", "ROUND"];

/// `_ROOM.fullmatch` — `meld-0-standing-[a-z0-9-]{1,44}\Z`.
pub fn is_standing_fold_room(room: &str) -> bool {
    let Some(rest) = room.strip_prefix(PREFIX) else { return false };
    !rest.is_empty()
        && rest.len() <= 44
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `meldstanding.is_standing_room` — the same `_ROOM.fullmatch`, named for
/// the delivery chain's caller (`deliverable.pair_row`).
pub fn is_standing_room(room: &str) -> bool {
    is_standing_fold_room(room)
}

const PART: usize = 14;

/// `meldstanding.room_for(a, b)`: the standing room of the pair {a, b}, in
/// either order.
pub fn room_for(a: &str, b: &str) -> String {
    // `sorted([str(a), str(b)], key=lambda s: (s.casefold(), s))` — a stable
    // sort on the (casefold, original) tuple.
    let mut raw = [a.to_string(), b.to_string()];
    raw.sort_by(|x, y| {
        let xc = x.to_lowercase();
        let yc = y.to_lowercase();
        xc.cmp(&yc).then_with(|| x.cmp(y))
    });
    // `re.sub(r"[^a-z0-9-]", "-", s.casefold()).strip("-") or "seat"`
    let parts: Vec<String> = raw
        .iter()
        .map(|s| {
            let folded = s.to_lowercase();
            let slugged: String = folded
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let trimmed = slugged.trim_matches('-');
            if trimmed.is_empty() {
                "seat".to_string()
            } else {
                trimmed.to_string()
            }
        })
        .collect();
    let name = format!("{}{}", PREFIX, parts.join("-"));
    // `any(p != s for p, s in zip(parts, raw)) or len(name) > 60`
    let changed = parts.iter().zip(raw.iter()).any(|(p, s)| p != s);
    if !changed && name.chars().count() <= 60 {
        return name;
    }
    let joined = format!("{}\n{}", raw[0], raw[1]);
    let digest = fleetd_infra::crypto::blake2b_hex(joined.as_bytes(), 4);
    let p0: String = parts[0].chars().take(PART).collect::<String>().trim_matches('-').to_string();
    let p1: String = parts[1].chars().take(PART).collect::<String>().trim_matches('-').to_string();
    format!("{}{}-{}-{}", PREFIX, p0, p1, digest)
}

/// `read._reply_field` — `\\` first, then `\x1e` -> `\\x1e`.
fn reply_field(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\u{1e}', "\\x1e")
}

/// `read.tkey` — `id` else `ts|from` + RS + escaped text.
pub fn tkey(id: Option<&str>, ts: Option<&str>, from: &str, text: &str) -> String {
    if let Some(id) = id {
        if !id.is_empty() {
            return id.to_string();
        }
    }
    format!("{}|{}\u{1e}{}", ts.unwrap_or(""), from, reply_field(text))
}

/// One row as `fold` reads it.
#[derive(Clone, Debug)]
pub struct StandingRow {
    pub id: Option<String>,
    pub ts: Option<String>,
    pub from: String,
    pub text: String,
    pub react: bool,
}

fn cf(name: &str) -> String {
    name.to_lowercase()
}

/// `_CONTROL.match` — `\A(?:@[\w.-]+\s+)*\[STANDING-(KIND)\] (.*)\Z` (re.S:
/// `.` crosses newlines). Returns (kind, body).
fn control(text: &str) -> Option<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    // (?:@[\w.-]+\s+)*
    while i < n && chars[i] == '@' {
        let mut j = i + 1;
        while j < n && (chars[j] == '_' || chars[j].is_alphanumeric() || chars[j] == '.' || chars[j] == '-') {
            j += 1;
        }
        if j == i + 1 || j >= n || !chars[j].is_whitespace() {
            break;
        }
        while j < n && chars[j].is_whitespace() {
            j += 1;
        }
        i = j;
    }
    let rest: String = chars[i..].iter().collect();
    let body = rest.strip_prefix("[STANDING-")?;
    // kind up to ']'
    let close = body.find(']')?;
    let kind = &body[..close];
    if !KINDS.contains(&kind) {
        return None;
    }
    let after = &body[close + 1..];
    // `\] (.*)\Z` — one literal space then the rest to end
    let tail = after.strip_prefix(' ')?;
    Some((kind.to_string(), tail.to_string()))
}

/// `_MESSAGE.match` — lead mentions then `[STANDING] `.
fn is_message(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n && chars[i] == '@' {
        let mut j = i + 1;
        while j < n && (chars[j] == '_' || chars[j].is_alphanumeric() || chars[j] == '.' || chars[j] == '-') {
            j += 1;
        }
        if j == i + 1 || j >= n || !chars[j].is_whitespace() {
            break;
        }
        while j < n && chars[j].is_whitespace() {
            j += 1;
        }
        i = j;
    }
    chars[i..].iter().collect::<String>().starts_with("[STANDING] ")
}

/// `_FIELD.findall(head)` -> dict: `\b(pair|seat|by|row|verb)=([\w.,-]+)`.
fn fields(head: &str) -> BTreeMap<String, String> {
    let b = head.as_bytes();
    let mut out = BTreeMap::new();
    let mut i = 0usize;
    while i < b.len() {
        // \b before the key: previous char non-word or start
        if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_') {
            i += 1;
            continue;
        }
        let rest = &head[i..];
        let mut matched = false;
        for key in ["pair", "seat", "by", "row", "verb"] {
            if rest.starts_with(key) {
                let after = i + key.len();
                if after < b.len() && b[after] == b'=' {
                    let vs = after + 1;
                    let mut ve = vs;
                    while ve < b.len()
                        && (b[ve].is_ascii_alphanumeric() || b[ve] == b'_' || b[ve] == b'.' || b[ve] == b',' || b[ve] == b'-')
                    {
                        ve += 1;
                    }
                    if ve > vs {
                        out.insert(key.to_string(), head[vs..ve].to_string());
                        i = ve;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            i += 1;
        }
    }
    out
}

/// `fold`'s answer.
#[derive(Clone, Debug, Default)]
pub struct Standing {
    pub pair: Vec<String>,
    pub members: Vec<String>,
    pub guests: Vec<String>,
    /// participant casefold -> admitting row index (absolute).
    pub admitted: BTreeMap<String, i64>,
    /// every accepted row index (absolute).
    pub accepted: Vec<i64>,
    /// rows rotated out before `rows[0]`.
    pub base: i64,
}

/// `_resume(rows, carries)` — the checkpoint keyed by the first row's tkey.
fn resume(rows: &[StandingRow], carries: Option<&[Value]>, head: &str) -> Option<Value> {
    if rows.is_empty() {
        return None;
    }
    let carries = carries?;
    for point in carries.iter().rev() {
        let Value::Object(map) = point else { continue };
        let is_int = |k: &str| map.get(k).is_some_and(|v| v.is_i64() || v.is_u64());
        let is_list = |k: &str| map.get(k).is_some_and(Value::is_array);
        let head_ok = map.get("head").and_then(jstr) == Some(head);
        if head_ok
            && is_int("base")
            && is_list("pair")
            && is_list("members")
            && is_list("guests")
            && map.get("admitted").is_some_and(Value::is_object)
        {
            return Some(point.clone());
        }
    }
    None
}

fn jstr(v: &Value) -> Option<&str> {
    v.as_str()
}

fn jint(v: &Value) -> Option<i64> {
    v.as_i64()
}

fn json_str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|items| items.iter().filter_map(jstr).map(str::to_string).collect()).unwrap_or_default()
}

/// `meldstanding.fold(rows, carries)` — `head` is `tkey(rows[0])`, passed in
/// because the caller already parsed the rows (kept explicit, not recomputed).
pub fn fold(rows: &[StandingRow], carries: Option<&[Value]>, head: Option<&str>) -> Standing {
    let mut out = Standing::default();
    if let (Some(point), Some(head)) = (resume(rows, carries, head.unwrap_or("")), head) {
        let _ = head;
        if let Value::Object(map) = &point {
            out.base = map.get("base").and_then(jint).unwrap_or(0);
            out.pair = json_str_list(map.get("pair"));
            out.members = json_str_list(map.get("members"));
            out.guests = json_str_list(map.get("guests"));
            if let Some(Value::Object(adm)) = map.get("admitted") {
                for (k, v) in adm {
                    if let Some(i) = jint(v) {
                        out.admitted.insert(k.clone(), i);
                    }
                }
            }
        }
    }
    let mut members = out.members.clone();
    let mut guests = out.guests.clone();

    let inside = |who: &str, members: &[String], guests: &[String]| -> bool {
        let w = cf(who);
        members.iter().chain(guests.iter()).any(|x| cf(x) == w)
    };
    // `drop(who)`: remove casefold-equal entries from both groups and the
    // admitted map (keyed by casefold).
    let drop = |who: &str,
                    members: &mut Vec<String>,
                    guests: &mut Vec<String>,
                    admitted: &mut BTreeMap<String, i64>| {
        let w = cf(who);
        members.retain(|x| cf(x) != w);
        guests.retain(|x| cf(x) != w);
        admitted.remove(&w);
    };
    let pair_in = |pair: &[String], members: &[String]| -> bool {
        let pm: std::collections::BTreeSet<String> = pair.iter().map(|p| cf(p)).collect();
        members.iter().any(|m| pm.contains(&cf(m)))
    };

    for (idx, m) in rows.iter().enumerate() {
        let i = out.base + idx as i64;
        if m.react || m.text.is_empty() || m.from.is_empty() {
            continue;
        }
        let Some((kind, body)) = control(&m.text) else {
            if is_message(&m.text) && inside(&m.from, &members, &guests) {
                out.accepted.push(i);
            }
            continue;
        };
        // THE HEAD ONLY: fields after the first " | " are prose.
        let head_text = body.split(" | ").next().unwrap_or("");
        let f = fields(head_text);
        let get = |k: &str| f.get(k).cloned().unwrap_or_default();
        match kind.as_str() {
            "OPEN" => {
                let pair: Vec<String> = get("pair").split(',').filter(|p| !p.is_empty()).map(|s| s.to_string()).collect();
                let pair_low: std::collections::BTreeSet<String> = pair.iter().map(|p| cf(p)).collect();
                if pair.len() != 2 || !pair_low.contains(&cf(&m.from)) {
                    continue;
                }
                // A LATER OPEN counts only for the same pair and only once
                // neither of the pair is a member.
                if !out.pair.is_empty()
                    && (pair_in(&out.pair, &members)
                        || {
                            let mut a: Vec<String> = pair.iter().map(|p| cf(p)).collect();
                            let mut b: Vec<String> = out.pair.iter().map(|p| cf(p)).collect();
                            a.sort();
                            b.sort();
                            a != b
                        })
                {
                    continue;
                }
                if out.pair.is_empty() {
                    out.pair = pair.clone();
                }
                for p in &pair {
                    drop(p, &mut members, &mut guests, &mut out.admitted);
                    members.push(p.clone());
                    out.admitted.insert(cf(p), i);
                }
                // Python's OPEN arm falls through to `accepted.append(i)` —
                // every `continue` above already skipped it, as there.
                out.accepted.push(i);
            }
            _ => {
                if !inside(&m.from, &members, &guests) {
                    continue;
                }
                match kind.as_str() {
                    "ADD" | "GUEST" => {
                        let seat = get("seat");
                        let member_low: std::collections::BTreeSet<String> =
                            members.iter().map(|x| cf(x)).collect();
                        if seat.is_empty()
                            || !member_low.contains(&cf(&m.from))
                            || inside(&seat, &members, &guests)
                        {
                            continue;
                        }
                        if kind == "ADD" {
                            members.push(seat.clone());
                        } else {
                            guests.push(seat.clone());
                        }
                        out.admitted.insert(cf(&seat), i);
                    }
                    "LEFT" => {
                        if cf(&get("seat")) != cf(&m.from) {
                            continue;
                        }
                        out.accepted.push(i);
                        drop(&m.from.clone(), &mut members, &mut guests, &mut out.admitted);
                        continue;
                    }
                    "ROUND" => {
                        let pair_low: std::collections::BTreeSet<String> =
                            out.pair.iter().map(|p| cf(p)).collect();
                        if !pair_low.contains(&cf(&m.from)) || cf(&get("by")) != cf(&m.from) {
                            continue;
                        }
                    }
                    _ => {}
                }
                out.accepted.push(i);
            }
        }
    }
    out.members = members;
    out.guests = guests;
    out
}

