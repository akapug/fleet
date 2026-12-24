
use crate::address;
use crate::names::{canonical, clip, recipient_matches, seat_label};
use crate::render::{ack_ids, launder, truthy, Row};
use crate::roster;
use crate::settings::Settings;
use crate::store::{seat_key, slug, ChatStore};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// The ask-close notice's sender (machine.py ASK_CLOSE).
pub const ASK_CLOSE: &str = "ask-close";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fault {
    pub kind: String,
    pub r#where: String,
    pub reason: String,
}

fn fault(kind: &str, w: &str, reason: &str) -> Fault {
    Fault { kind: kind.into(), r#where: w.into(), reason: reason.into() }
}

pub(crate) type Place = (String, u64, u64);

/// One row still owed an answer (owedindex.Owe).
pub struct Owe {
    pub room: String,
    pub dev: u64,
    pub ino: u64,
    pub end: u64,
    pub rid: String,
    pub frm: String,
    pub to: BTreeSet<String>,
    pub row: Row,
}

pub(crate) fn fold(name: &str) -> String {
    name.trim().trim_start_matches('@').to_lowercase()
}

fn text_of(row: &Row) -> &str {
    row.get("text").and_then(Value::as_str).unwrap_or("")
}

fn get<'a>(row: &'a Row, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn epoch(ts: Option<&Value>) -> Option<i64> {
    ts.and_then(Value::as_str).and_then(fleetd_infra::time::strict_ts_epoch).map(|e| e as i64)
}

/// classify.commit_key: the server's commit stamp, else the start of the ts second, in ns.
pub(crate) fn commit_key(row: &Row) -> Option<i128> {
    if let Some(at) = row.get("ksig").and_then(|k| k.get("at")).and_then(Value::as_i64).filter(|a| *a > 0) {
        return Some(at as i128);
    }
    epoch(row.get("ts")).map(|e| e as i128 * 1_000_000_000)
}

/// A missing stamp is legacy name-based settlement. An empty stamp is positive
/// evidence that this post answers no shown asks. Both replay paths use this rule.
pub(crate) fn exact_answers(ids: &mut BTreeSet<String>, shown: Option<&Value>) -> bool {
    let Some(shown) = shown else { return false };
    if !ids.is_empty() { return true; }
    if let Some(rows) = shown.as_array() {
        ids.extend(rows.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned));
    }
    true
}

/// classify.answer_of: (row ids it answers, folded names it answers).
pub(crate) fn answer_of(row: &Row) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut ids: BTreeSet<String> = ack_ids(row).into_iter().collect();
    ids.extend(crate::tags::answer_ids(row.get("tagged")));
    if let Some(reply) = row.get("reply_to").filter(|v| truthy(Some(v))) {
        ids.insert(crate::render::py_str(reply));
        return (ids, BTreeSet::new());
    }
    let shown = match row.get("ksig") {
        Some(sig) => sig.get("shown_answers"),
        None => row.get("shown_answers"),
    };
    if exact_answers(&mut ids, shown) { return (ids, BTreeSet::new()); }
    let text = text_of(row);
    let mut named = BTreeSet::new();
    if text.contains('@') {
        let clean: Vec<char> = address::strip_code_spans(text).chars().collect();
        let mut i = 0;
        while i < clean.len() {
            if clean[i] == '@' {
                let mut j = i + 1;
                while j < clean.len() && (clean[j].is_ascii_alphanumeric() || "._/-".contains(clean[j])) {
                    j += 1;
                }
                if j > i + 1 {
                    named.insert(fold(&clean[i + 1..j].iter().collect::<String>()));
                }
                i = j.max(i + 1);
            } else {
                i += 1;
            }
        }
    }
    for k in ["dm", "rfrom"] {
        if let Some(v) = row.get(k).filter(|v| truthy(Some(v))) {
            named.insert(fold(&crate::render::py_str(v)));
        }
    }
    named.remove("");
    (ids, named)
}

/// Where each seat last named each sender: (the end offset in that file, its commit key).
pub(crate) type Naming = BTreeMap<Place, (u64, Option<i128>)>;

/// `classify.Said`: who answered what (shared by `pending` and `owedasks`).
#[derive(Default)]
pub(crate) struct Said {
    pub(crate) ids: BTreeMap<(String, String), Option<i128>>,
    pub(crate) named: BTreeMap<(String, String), Naming>,
}

fn later(a: Option<i128>, b: Option<i128>) -> Option<i128> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(x), Some(y)) => Some(x.max(y)),
    }
}

impl Said {
    pub(crate) fn add_parts(
        &mut self,
        who: &str,
        ids: &BTreeSet<String>,
        named: &BTreeSet<String>,
        key: Option<i128>,
        place: &Place,
        end: u64,
    ) {
        if who.is_empty() || (ids.is_empty() && named.is_empty()) {
            return;
        }
        for i in ids {
            let k = (who.to_string(), i.clone());
            let prev = self.ids.get(&k).copied().flatten();
            self.ids.insert(k, later(key, prev));
        }
        for n in named {
            let said = self.named.entry((who.to_string(), n.clone())).or_default();
            let next = match said.get(place) {
                Some((e, k)) => (end.max(*e), later(key, *k)),
                None => (end, key),
            };
            said.insert(place.clone(), next);
        }
    }

    pub(crate) fn add(&mut self, row: &Row, place: &Place, end: u64) {
        let (ids, named) = answer_of(row);
        if ids.is_empty() && named.is_empty() {
            return;
        }
        let who = fold(get(row, "from"));
        self.add_parts(&who, &ids, &named, commit_key(row), place, end);
    }

    pub(crate) fn answered(&self, who: &str, rid: &str, sender: &str, place: &Place, end: u64, key: Option<i128>) -> bool {
        if self.ids.contains_key(&(who.to_string(), rid.to_string())) {
            return true;
        }
        self.named.get(&(who.to_string(), sender.to_string())).is_some_and(|said| {
            said.iter().any(|(w, (last_end, last_key))| {
                if w == place {
                    *last_end > end
                } else {
                    matches!((key, last_key), (Some(k), Some(l)) if l > &k)
                }
            })
        })
    }
}

/// ack.py `_foreign_addressees`: the row directly asks someone and none of them is one of `names`. ack refuses such a row as
/// another seat's, and the Stop guard (stopread `holds`) holds by this same test, so a row no ack could clear never holds.
pub fn foreign(recips: &[(String, String)], names: &[String]) -> bool {
    !recips.is_empty() && !recips.iter().any(|(c, _)| names.iter().any(|n| recipient_matches(c, n)))
}

/// pendingview._recipients: (canonical, shown) of each seat a row directly asks. `keys` maps a canonical name to its roster
/// key; `unresolved` keeps a mention no roster row answers (the sender's view only).
pub fn recipients(m: &Row, keys: &BTreeMap<String, String>, unresolved: bool) -> Vec<(String, String)> {
    if truthy(m.get("ack")) || truthy(m.get("react")) || truthy(m.get("ambient")) {
        return Vec::new();
    }
    if let Some(dm) = m.get("dm").filter(|v| truthy(Some(v))) {
        let dm = crate::render::py_str(dm);
        let shown = m.get("dm_display").filter(|v| truthy(Some(v))).map(crate::render::py_str).unwrap_or_else(|| dm.clone());
        return match canonical(&dm) {
            Some(c) => {
                let shown = if crate::names::is_seat_token(shown.trim().trim_start_matches('@')) { shown.trim().trim_start_matches('@').to_string() } else { dm.trim().trim_start_matches('@').to_string() };
                vec![(c, shown)]
            }
            None if unresolved => vec![(shown.clone(), shown)],
            None => Vec::new(),
        };
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let clean_str = address::strip_code_spans(text_of(m));
    let clean: Vec<char> = clean_str.chars().collect();
    let mut lead_unresolved: Option<BTreeSet<String>> = None;
    let edge = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let mut i = 0;
    while i < clean.len() {
        if clean[i] == '@'
            && (i == 0 || !edge(clean[i - 1]))
            && clean.get(i + 1).is_some_and(char::is_ascii_alphanumeric)
        {
            let mut j = i + 1;
            while j < clean.len() && j - i <= 64 && edge(clean[j]) {
                j += 1;
            }
            if j > i + 1 {
                let tok: String = clean[i + 1..j].iter().collect();
                let tok = tok.trim_end_matches('.').to_string();
                i = j;
                if tok.is_empty() || address::broadcast_token(&format!("@{tok}")) {
                    continue;
                }
                let cf = canonical(&tok);
                let k = cf.as_ref().and_then(|c| keys.get(c).cloned());
                let k = match (k, &cf) {
                    (Some(k), _) => Some(k),
                    (None, Some(c)) if unresolved && !c.is_empty() => {
                        // Only lead-addressed non-roster tokens count as UNRESOLVED addressees; mid-sentence
                        // prose tokens like "@you" or "@mentions" must not mint ghost pending recipients.
                        let leads = lead_unresolved.get_or_insert_with(|| {
                            address::addressed_tokens(&clean_str)
                                .into_iter()
                                .filter_map(|t| canonical(t.trim_end_matches('.')))
                                .collect()
                        });
                        leads.contains(c).then(|| tok.clone())
                    }
                    _ => None,
                };
                let cfs = cf.clone().unwrap_or_default();
                if let Some(k) = k {
                    if seen.insert(cfs.clone()) {
                        out.push((cfs, k));
                    }
                }
                continue;
            }
        }
        i += 1;
    }
    if let Some(rf) = m.get("rfrom").and_then(Value::as_str).and_then(canonical) {
        if !seen.contains(&rf) {
            let k = keys.get(&rf).cloned().or_else(|| unresolved.then(|| m.get("rfrom").map(crate::render::py_str).unwrap_or_default().trim().trim_start_matches('@').to_string()));
            if let Some(k) = k {
                out.push((rf, k));
            }
        }
    }
    out
}

/// pendingview._roster_keys.
pub(crate) fn roster_keys(rows: &Map<String, Value>) -> BTreeMap<String, String> {
    rows.keys().filter_map(|k| canonical(k).map(|c| (c, k.clone()))).collect()
}

/// One ack line as read.py ack_acts reads it: the act it records, a line it skips, or a torn line that hides them all.
enum AckLine {
    Act(Row),
    Skip,
    Torn,
}

fn ack_line(line: &[u8]) -> AckLine {
    let Ok(Value::Object(r)) = std::str::from_utf8(line).map_err(|_| ()).and_then(|s| serde_json::from_str::<Value>(s).map_err(|_| ())) else {
        if std::str::from_utf8(line).ok().and_then(|s| serde_json::from_str::<Value>(s).ok()).is_none() {
            return AckLine::Torn;
        }
        return AckLine::Skip;
    };
    let key = match r.get("row").and_then(Value::as_str) {
        Some(k) => k.to_string(),
        None => match (r.get("state").and_then(Value::as_str), r.get("id").and_then(Value::as_str), r.get("seat").and_then(Value::as_str)) {
            (Some("withdrawn"), Some(id), Some(seat)) if !id.is_empty() && !seat.is_empty() => id.to_string(),
            _ => return AckLine::Skip,
        },
    };
    let ids: Vec<Value> = match r.get("rows") {
        Some(v) if truthy(Some(v)) => match v.as_array() {
            Some(a) => a.clone(),
            None => return AckLine::Skip,
        },
        _ => vec![json!(key)],
    };
    let mut act = Map::new();
    act.insert("from".into(), r.get("seat").cloned().unwrap_or(Value::Null));
    act.insert("ack".into(), ids[0].clone());
    act.insert("ackstate".into(), r.get("state").cloned().unwrap_or(Value::Null));
    act.insert("ts".into(), r.get("ts").cloned().unwrap_or(Value::Null));
    if ids.len() > 1 {
        act.insert("acks".into(), Value::Array(ids));
    }
    if let Some(s) = r.get("session").filter(|v| truthy(Some(v))) {
        act.insert("session".into(), s.clone());
    }
    act.insert("text".into(), json!(r.get("note").and_then(Value::as_str).unwrap_or("")));
    if let Some(ev) = r.get("evidence").filter(|v| v.is_object()) {
        act.insert("evidence".into(), ev.clone());
    }
    AckLine::Act(act)
}

/// Compact parsed ack line for [`MAP_TAILS`]: extracts `(row_ids, seat/withdrawn token, canonical seat, state, session)`
/// directly from JSONL without materializing `serde_json::Map<String, Value>` or cloning `note`/`evidence`/`ts`.
struct AckLineCompact {
    ids: Vec<String>,
    token: Option<String>,
    who: Option<String>,
    state: Option<String>,
    session: Option<String>,
}

enum AckMapLine {
    Fold(AckLineCompact),
    Skip,
    Torn,
}

#[derive(Default)]
enum RawRows {
    #[default]
    Falsy,
    TruthyNonArray,
    Array(Vec<Option<String>>),
}

struct OptJsonStr(Option<String>);

impl<'de> serde::Deserialize<'de> for OptJsonStr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = OptJsonStr;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any json value")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptJsonStr(Some(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptJsonStr(Some(v)))
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptJsonStr(None))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptJsonStr(None))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptJsonStr(None))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptJsonStr(None))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptJsonStr(None))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptJsonStr(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(OptJsonStr(None))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
                Ok(OptJsonStr(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl<'de> serde::Deserialize<'de> for RawRows {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = RawRows;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any json value")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(if v { RawRows::TruthyNonArray } else { RawRows::Falsy })
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(if v == 0 { RawRows::Falsy } else { RawRows::TruthyNonArray })
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(if v == 0 { RawRows::Falsy } else { RawRows::TruthyNonArray })
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(if v == 0.0 { RawRows::Falsy } else { RawRows::TruthyNonArray })
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(if v.is_empty() { RawRows::Falsy } else { RawRows::TruthyNonArray })
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawRows::Falsy)
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawRows::Falsy)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(OptJsonStr(item)) = seq.next_element::<OptJsonStr>()? {
                    out.push(item);
                }
                Ok(if out.is_empty() { RawRows::Falsy } else { RawRows::Array(out) })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut non_empty = false;
                while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {
                    non_empty = true;
                }
                Ok(if non_empty { RawRows::TruthyNonArray } else { RawRows::Falsy })
            }
        }
        deserializer.deserialize_any(V)
    }
}

enum AckField {
    Row,
    Rows,
    Seat,
    State,
    Session,
    Id,
    Other,
}

impl<'de> serde::Deserialize<'de> for AckField {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = AckField;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("ack field name")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "row" => AckField::Row,
                    "rows" => AckField::Rows,
                    "seat" => AckField::Seat,
                    "state" => AckField::State,
                    "session" => AckField::Session,
                    "id" => AckField::Id,
                    _ => AckField::Other,
                })
            }
        }
        deserializer.deserialize_identifier(V)
    }
}

#[derive(Default)]
struct RawAckObj {
    row: Option<String>,
    rows: RawRows,
    seat: Option<String>,
    state: Option<String>,
    session: Option<String>,
    id: Option<String>,
}

enum RawAckJson {
    Obj(RawAckObj),
    NonObj,
}

impl<'de> serde::Deserialize<'de> for RawAckJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = RawAckJson;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("json ack record")
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawAckJson::NonObj)
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawAckJson::NonObj)
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawAckJson::NonObj)
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawAckJson::NonObj)
            }
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RawAckJson::NonObj)
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawAckJson::NonObj)
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawAckJson::NonObj)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(RawAckJson::NonObj)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut obj = RawAckObj::default();
                while let Some(field) = map.next_key::<AckField>()? {
                    match field {
                        AckField::Row => obj.row = map.next_value::<OptJsonStr>()?.0,
                        AckField::Rows => obj.rows = map.next_value::<RawRows>()?,
                        AckField::Seat => obj.seat = map.next_value::<OptJsonStr>()?.0,
                        AckField::State => obj.state = map.next_value::<OptJsonStr>()?.0,
                        AckField::Session => obj.session = map.next_value::<OptJsonStr>()?.0,
                        AckField::Id => obj.id = map.next_value::<OptJsonStr>()?.0,
                        AckField::Other => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(RawAckJson::Obj(obj))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Exact zero-Map equivalent of `ack_line` + `fold_ack_act` + `render::ack_ids`.
fn ack_map_line(line: &[u8]) -> AckMapLine {
    let Ok(s) = std::str::from_utf8(line) else {
        return AckMapLine::Torn;
    };
    let parsed = match serde_json::from_str::<RawAckJson>(s) {
        Ok(RawAckJson::Obj(obj)) => obj,
        Ok(RawAckJson::NonObj) => return AckMapLine::Skip,
        Err(_) => return AckMapLine::Torn,
    };
    let key = match parsed.row {
        Some(k) => k,
        None => match (parsed.state.as_deref(), parsed.id.as_deref(), parsed.seat.as_deref()) {
            (Some("withdrawn"), Some(id), Some(seat)) if !id.is_empty() && !seat.is_empty() => id.to_owned(),
            _ => return AckMapLine::Skip,
        },
    };
    let ids = match parsed.rows {
        RawRows::TruthyNonArray => return AckMapLine::Skip,
        RawRows::Falsy => {
            if key.is_empty() {
                return AckMapLine::Skip;
            }
            vec![key]
        }
        RawRows::Array(items) => {
            let Some(first) = items.first().and_then(Option::as_deref).filter(|id| !id.is_empty()) else {
                return AckMapLine::Skip;
            };
            if items.len() > 1 {
                let all_valid: Option<Vec<String>> = items
                    .iter()
                    .map(|item| item.as_deref().filter(|id| !id.is_empty()).map(str::to_owned))
                    .collect();
                all_valid.unwrap_or_else(|| vec![first.to_owned()])
            } else {
                vec![first.to_owned()]
            }
        }
    };
    let who = parsed.seat.as_deref().and_then(canonical);
    let token = if parsed.state.as_deref() == Some("withdrawn") {
        Some(format!("withdrawn:{}", who.as_deref().unwrap_or("None")))
    } else {
        who.clone()
    };
    let session = parsed.session.filter(|s| !s.is_empty());
    AckMapLine::Fold(AckLineCompact { ids, token, who, state: parsed.state, session })
}

/// Compact per-room interned token set for [`AckMap`]: avoids allocating a 376-byte `BTreeSet`
/// leaf node per row when nearly every row has 1-2 ackers.
/// Token ID `0` represents `None` (missing/unparseable seat); `id > 0` indexes `AckMap::tokens[id - 1]`.
#[derive(Clone, Debug)]
enum AckTokenSet {
    One(u32),
    Many(Box<[u32]>),
}

impl AckTokenSet {
    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(s) => s.len(),
        }
    }

    fn as_slice(&self) -> &[u32] {
        match self {
            Self::One(id) => std::slice::from_ref(id),
            Self::Many(s) => s,
        }
    }

    fn insert(&mut self, id: u32) {
        match self {
            Self::One(cur) if *cur == id => {}
            Self::One(cur) => {
                let pair = if *cur < id { [*cur, id] } else { [id, *cur] };
                *self = Self::Many(Box::new(pair));
            }
            Self::Many(slice) => {
                if let Err(pos) = slice.binary_search(&id) {
                    let mut next = Vec::with_capacity(slice.len() + 1);
                    next.extend_from_slice(&slice[..pos]);
                    next.push(id);
                    next.extend_from_slice(&slice[pos..]);
                    *self = Self::Many(next.into_boxed_slice());
                }
            }
        }
    }
}

/// Borrowed view of the seat / `withdrawn:<seat>` tokens recorded for one row in an [`AckMap`].
#[derive(Clone, Copy)]
pub struct AckTokens<'a> {
    tokens: &'a [Arc<str>],
    set: &'a AckTokenSet,
}

impl<'a> AckTokens<'a> {
    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.len() == 0
    }

    pub fn contains_none(&self) -> bool {
        self.set.as_slice().contains(&0)
    }

    pub fn contains_str(&self, s: &str) -> bool {
        self.set
            .as_slice()
            .iter()
            .any(|&id| id > 0 && self.tokens.get((id - 1) as usize).is_some_and(|t| t.as_ref() == s))
    }

    pub fn iter(&self) -> impl Iterator<Item = Option<&'a str>> + '_ {
        self.set
            .as_slice()
            .iter()
            .map(|&id| (id > 0).then(|| self.tokens.get((id - 1) as usize).map(Arc::as_ref)).flatten())
    }
}

/// Compact `{row id: {canonical seat or "withdrawn:<seat>"}}` derived incrementally from a room's ack records.
/// Interns seat tokens per room and stores single-acker rows inline (~5-10x smaller than
/// `BTreeMap<String, BTreeSet<Option<String>>>`) so multi-room steady-state passes stay well within
/// `chat.ack_tails_hold_bytes`.
#[derive(Clone, Debug, Default)]
pub struct AckMap {
    tokens: Vec<Arc<str>>,
    token_ids: HashMap<Arc<str>, u32>,
    rows: HashMap<Box<str>, AckTokenSet>,
}

impl AckMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn contains_key(&self, rid: &str) -> bool {
        self.rows.contains_key(rid)
    }

    pub fn get(&self, rid: &str) -> Option<AckTokens<'_>> {
        let set = self.rows.get(rid)?;
        Some(AckTokens { tokens: &self.tokens, set })
    }

    fn intern(&mut self, token: Option<&str>) -> u32 {
        let Some(s) = token else { return 0 };
        if let Some(&id) = self.token_ids.get(s) {
            return id;
        }
        let id = u32::try_from(self.tokens.len().saturating_add(1)).unwrap_or(u32::MAX);
        let shared: Arc<str> = Arc::from(s);
        self.tokens.push(Arc::clone(&shared));
        self.token_ids.insert(shared, id);
        id
    }

    pub fn insert(&mut self, rid: &str, token: Option<&str>) {
        let id = self.intern(token);
        if let Some(set) = self.rows.get_mut(rid) {
            set.insert(id);
        } else {
            self.rows.insert(Box::<str>::from(rid), AckTokenSet::One(id));
        }
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.tokens.shrink_to_fit();
        self.token_ids.shrink_to_fit();
        self.rows.shrink_to_fit();
    }

    pub(crate) fn heap_bytes(&self) -> u64 {
        let hash_table = |cap: usize, slot: usize| -> usize {
            if cap == 0 {
                return 0;
            }
            let scaled = usize::try_from((cap as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
            let buckets = scaled.checked_next_power_of_two().unwrap_or(usize::MAX);
            buckets.saturating_mul(slot.saturating_add(1))
        };
        let mut total = 2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckMap>();
        total = total.saturating_add(self.tokens.capacity().saturating_mul(std::mem::size_of::<Arc<str>>()));
        for t in &self.tokens {
            total = total.saturating_add(2 * std::mem::size_of::<usize>() + t.len());
        }
        total = total.saturating_add(hash_table(
            self.token_ids.capacity(),
            std::mem::size_of::<(Arc<str>, u32)>(),
        ));
        total = total.saturating_add(hash_table(
            self.rows.capacity(),
            std::mem::size_of::<(Box<str>, AckTokenSet)>(),
        ));
        for (k, set) in &self.rows {
            total = total.saturating_add(k.len());
            if let AckTokenSet::Many(many) = set {
                total = total.saturating_add(many.len().saturating_mul(std::mem::size_of::<u32>()));
            }
        }
        total as u64
    }
}

impl PartialEq for AckMap {
    fn eq(&self, other: &Self) -> bool {
        if self.rows.len() != other.rows.len() {
            return false;
        }
        self.rows.keys().all(|k| {
            let Some(a) = self.get(k) else { return false };
            let Some(b) = other.get(k) else { return false };
            a.len() == b.len()
                && a.iter().all(|tok| match tok {
                    None => b.contains_none(),
                    Some(s) => b.contains_str(s),
                })
        })
    }
}

impl Eq for AckMap {}

fn fold_ack_map_entry(map: &mut AckMap, ids: &[String], token: Option<&str>) {
    for id in ids {
        map.insert(id, token);
    }
}

/// 12-byte compact ack record (interned indices into [`AckMeta`]), avoiding `serde_json::Map` retention
/// for `backlog_rooms::recorded`, `delivery::ack_view`, `stopread`, `inbox`, and `withdraw_room`.
#[derive(Clone, Copy, Debug)]
struct CompactAckRec {
    row_idx: u32,
    /// `0` = missing/non-canonical seat; `id > 0` indexes `AckMeta::strings[id - 1]`.
    seat_id: u32,
    /// `0` = missing state (defaults to `"done"` in state views); `id > 0` indexes `AckMeta::strings[id - 1]`.
    state_id: u32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AckMeta {
    strings: Vec<Arc<str>>,
    string_ids: HashMap<Arc<str>, u32>,
    row_ids: Vec<Box<str>>,
    row_id_ids: HashMap<Box<str>, u32>,
    records: Vec<CompactAckRec>,
    by_session: HashMap<u32, Vec<u32>>,
    withdrawn: Vec<(u32, u32)>,
}

impl AckMeta {
    fn intern_str(&mut self, s: Option<&str>) -> u32 {
        let Some(s) = s else { return 0 };
        if let Some(&id) = self.string_ids.get(s) {
            return id;
        }
        let id = u32::try_from(self.strings.len().saturating_add(1)).unwrap_or(u32::MAX);
        let shared: Arc<str> = Arc::from(s);
        self.strings.push(Arc::clone(&shared));
        self.string_ids.insert(shared, id);
        id
    }

    fn intern_row(&mut self, rid: &str) -> u32 {
        if let Some(&idx) = self.row_id_ids.get(rid) {
            return idx;
        }
        let idx = u32::try_from(self.row_ids.len()).unwrap_or(u32::MAX);
        let owned = Box::<str>::from(rid);
        self.row_ids.push(owned.clone());
        self.row_id_ids.insert(owned, idx);
        idx
    }

    fn str_of(&self, id: u32) -> Option<&str> {
        (id > 0).then(|| self.strings.get((id - 1) as usize).map(Arc::as_ref)).flatten()
    }

    fn fold_entry(&mut self, entry: &AckLineCompact) {
        let is_withdrawn = entry.state.as_deref() == Some("withdrawn");
        let seat_id = self.intern_str(entry.who.as_deref());
        let session_id = self.intern_str(entry.session.as_deref());
        let state_id = self.intern_str(entry.state.as_deref());
        for rid in &entry.ids {
            let row_idx = self.intern_row(rid);
            let rec_idx = u32::try_from(self.records.len()).unwrap_or(u32::MAX);
            self.records.push(CompactAckRec { row_idx, seat_id, state_id });
            if is_withdrawn {
                self.withdrawn.push((row_idx, seat_id));
            } else if session_id > 0 {
                self.by_session.entry(session_id).or_default().push(rec_idx);
            }
        }
    }

    fn shrink_to_fit(&mut self) {
        self.strings.shrink_to_fit();
        self.string_ids.shrink_to_fit();
        self.row_ids.shrink_to_fit();
        self.row_id_ids.shrink_to_fit();
        self.records.shrink_to_fit();
        for v in self.by_session.values_mut() {
            v.shrink_to_fit();
        }
        self.by_session.shrink_to_fit();
        self.withdrawn.shrink_to_fit();
    }

    fn recorded_for_session(&self, seat: &str, session: &str) -> BTreeSet<String> {
        let (Some(want_seat), Some(sid8)) = (canonical(seat), crate::cursor::sid8(Some(session))) else {
            return BTreeSet::new();
        };
        let (Some(&seat_id), Some(&sid_id)) = (self.string_ids.get(want_seat.as_str()), self.string_ids.get(sid8.as_str())) else {
            return BTreeSet::new();
        };
        let Some(indices) = self.by_session.get(&sid_id) else {
            return BTreeSet::new();
        };
        indices
            .iter()
            .filter_map(|&idx| self.records.get(idx as usize))
            .filter(|rec| rec.seat_id == seat_id)
            .filter_map(|rec| self.row_ids.get(rec.row_idx as usize).map(|s| s.to_string()))
            .collect()
    }

    fn ack_view(
        &self,
        seat: Option<&str>,
        session: &crate::delivery::SessionKey,
    ) -> (BTreeSet<String>, HashMap<String, BTreeSet<String>>) {
        let mut withdrawn: HashMap<String, BTreeSet<String>> = HashMap::new();
        for &(row_idx, seat_id) in &self.withdrawn {
            if let Some(rid) = self.row_ids.get(row_idx as usize) {
                let who = self.str_of(seat_id).unwrap_or("").to_owned();
                withdrawn.entry(rid.to_string()).or_default().insert(who);
            }
        }
        let mine = match (seat.and_then(canonical), session) {
            (None, _) | (_, crate::delivery::SessionKey::Of(None)) => BTreeSet::new(),
            (Some(want_seat), crate::delivery::SessionKey::Of(Some(s))) => {
                match (
                    self.string_ids.get(want_seat.as_str()).copied(),
                    crate::cursor::sid8(Some(s)).and_then(|sid8| self.string_ids.get(sid8.as_str()).copied()),
                ) {
                    (Some(seat_id), Some(sid_id)) => self
                        .by_session
                        .get(&sid_id)
                        .into_iter()
                        .flatten()
                        .filter_map(|&idx| self.records.get(idx as usize))
                        .filter(|rec| rec.seat_id == seat_id)
                        .filter_map(|rec| self.row_ids.get(rec.row_idx as usize).map(|r| r.to_string()))
                        .collect(),
                    _ => BTreeSet::new(),
                }
            }
            (Some(want_seat), crate::delivery::SessionKey::Every) => {
                match self.string_ids.get(want_seat.as_str()).copied() {
                    Some(seat_id) => {
                        let withdrawn_id = self.string_ids.get("withdrawn").copied();
                        self.records
                            .iter()
                            .filter(|rec| rec.seat_id == seat_id && (withdrawn_id.is_none() || Some(rec.state_id) != withdrawn_id))
                            .filter_map(|rec| self.row_ids.get(rec.row_idx as usize).map(|r| r.to_string()))
                            .collect()
                    }
                    None => BTreeSet::new(),
                }
            }
        };
        (mine, withdrawn)
    }

    fn states_for_names(&self, canon_names: &BTreeSet<String>) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for rec in &self.records {
            if let Some(who) = self.str_of(rec.seat_id) {
                if canon_names.contains(who) {
                    if let Some(rid) = self.row_ids.get(rec.row_idx as usize) {
                        let state = self.str_of(rec.state_id).unwrap_or("done");
                        out.insert(rid.to_string(), state.to_owned());
                    }
                }
            }
        }
        out
    }

    fn states_by_sender(&self) -> BTreeMap<(String, String), String> {
        let mut out = BTreeMap::new();
        for rec in &self.records {
            if let Some(rid) = self.row_ids.get(rec.row_idx as usize) {
                let sender = self.str_of(rec.seat_id).unwrap_or("");
                let state = self.str_of(rec.state_id).unwrap_or("done");
                out.insert((rid.to_string(), sender.to_owned()), state.to_owned());
            }
        }
        out
    }

    fn withdrawn_by_aliases(&self, aliases: &BTreeSet<String>) -> BTreeSet<String> {
        let canon: BTreeSet<String> = aliases.iter().filter_map(|a| canonical(a)).collect();
        let mut out = BTreeSet::new();
        for &(row_idx, seat_id) in &self.withdrawn {
            if let Some(who) = self.str_of(seat_id) {
                if canon.contains(who) {
                    if let Some(rid) = self.row_ids.get(row_idx as usize) {
                        out.insert(rid.to_string());
                    }
                }
            }
        }
        out
    }

    fn heap_bytes(&self) -> u64 {
        let hash_table = |cap: usize, slot: usize| -> usize {
            if cap == 0 {
                return 0;
            }
            let scaled = usize::try_from((cap as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
            let buckets = scaled.checked_next_power_of_two().unwrap_or(usize::MAX);
            buckets.saturating_mul(slot.saturating_add(1))
        };
        let mut total = 2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckMeta>();
        total = total.saturating_add(self.strings.capacity().saturating_mul(std::mem::size_of::<Arc<str>>()));
        for s in &self.strings {
            total = total.saturating_add(2 * std::mem::size_of::<usize>() + s.len());
        }
        total = total.saturating_add(hash_table(self.string_ids.capacity(), std::mem::size_of::<(Arc<str>, u32)>()));
        total = total.saturating_add(self.row_ids.capacity().saturating_mul(std::mem::size_of::<Box<str>>()));
        for r in &self.row_ids {
            total = total.saturating_add(r.len());
        }
        total = total.saturating_add(hash_table(self.row_id_ids.capacity(), std::mem::size_of::<(Box<str>, u32)>()));
        for r in self.row_id_ids.keys() {
            total = total.saturating_add(r.len());
        }
        total = total.saturating_add(self.records.capacity().saturating_mul(std::mem::size_of::<CompactAckRec>()));
        total = total.saturating_add(hash_table(self.by_session.capacity(), std::mem::size_of::<(u32, Vec<u32>)>()));
        for v in self.by_session.values() {
            total = total.saturating_add(v.capacity().saturating_mul(std::mem::size_of::<u32>()));
        }
        total = total.saturating_add(self.withdrawn.capacity().saturating_mul(std::mem::size_of::<(u32, u32)>()));
        total as u64
    }
}

/// `{sid8: [indices into acts]}` of non-withdrawn session-bound ack records, so `ChatRooms::recorded` scans only
/// one session's acks instead of the room's whole ack history.
pub type AckSessionMap = HashMap<String, Vec<u32>>;

const ACK_RACY_NS: i64 = 2_000_000_000;

fn fold_ack_act(map: &mut AckMap, act: &Row) {
    let who = act.get("from").and_then(Value::as_str).and_then(canonical);
    let token = if act.get("ackstate").and_then(Value::as_str) == Some("withdrawn") {
        Some(format!("withdrawn:{}", who.as_deref().unwrap_or("None")))
    } else {
        who
    };
    for id in ack_ids(act) {
        map.insert(&id, token.as_deref());
    }
}

fn fold_ack_session(by_session: &mut AckSessionMap, act: &Row, idx: usize) {
    if act.get("ackstate").and_then(Value::as_str) == Some("withdrawn") {
        return;
    }
    if let Some(sid) = act.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if let Ok(i) = u32::try_from(idx) {
            by_session.entry(sid.to_owned()).or_default().push(i);
        }
    }
}

fn meta_times_ns(meta: &std::fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.mtime() * 1_000_000_000 + meta.mtime_nsec(), meta.ctime() * 1_000_000_000 + meta.ctime_nsec())
}

pub(crate) fn settled_regular_stamp(meta: &std::fs::Metadata) -> Option<crate::statkey::Stamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    use std::os::unix::fs::MetadataExt;
    let (mtime_ns, ctime_ns) = meta_times_ns(meta);
    let now = fleetd_infra::time::unix_now_ns()?;
    (now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(ACK_RACY_NS))
        .then_some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
}

const DEFAULT_ACK_TAILS_MAX: usize = 512;
const DEFAULT_ACK_TAILS_HOLD_BYTES: u64 = 33_554_432;
/// Idle TTL for cached room ack tails: cold/historical rooms untouched for 10 minutes are reaped
/// in O(expired) from the front of the LRU on cache touches/inserts and during non-blocking census.
const ACK_TAILS_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
/// Per-entry fixed overhead in `AckTailCache`'s `Lru` (`map` + `order` nodes) so `total_bytes`
/// faithfully reflects cache metadata and `census` bytes stay strictly `<= bound_bytes`.
const ACK_TAIL_SLOT_OVERHEAD_BYTES: u64 = 192;

static ACK_TAILS_MAX: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(DEFAULT_ACK_TAILS_MAX);
static ACK_TAILS_HOLD_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(DEFAULT_ACK_TAILS_HOLD_BYTES);

/// One room's ack records read so far: immutable `Arc`-shared snapshot so concurrent readers never evict each other
/// from `TAILS` and steady-state reads neither open the file nor clone thousands of rows or rebuild `AckMap`.
///
/// `by_row` is populated lazily on first `ack_map_shared` demand (and incrementally folded on subsequent appends once
/// present), saving ~37% heap on rooms only queried via `ack_acts_shared` / `ack_acts_by_session`.
struct AckSnap {
    dev: u64,
    ino: u64,
    off: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    settled: Option<crate::statkey::Stamp>,
    acts: Arc<Vec<Row>>,
    acts_heap: u64,
    by_row: Option<Arc<AckMap>>,
    by_row_heap: u64,
    by_session: Arc<AckSessionMap>,
    heap_bytes: u64,
    torn: bool,
}

struct AckTailEntry {
    snap: Arc<AckSnap>,
    accounted_bytes: u64,
    last_access: std::time::Instant,
}

#[derive(Default)]
struct AckTailCache {
    lru: crate::statkey::Lru<std::path::PathBuf, AckTailEntry>,
    total_bytes: u64,
}

impl AckTailCache {
    fn evict_expired(&mut self, now: std::time::Instant, ttl: std::time::Duration) {
        while let Some((_, entry)) = self.lru.peek_oldest() {
            if now.saturating_duration_since(entry.last_access) < ttl {
                break;
            }
            if let Some((_, gone)) = self.lru.pop_oldest() {
                self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
            }
        }
    }

    fn evict_to_limits(&mut self, max_files: usize, max_bytes: u64) {
        while self.lru.len() > max_files || self.total_bytes > max_bytes {
            let Some((_, gone)) = self.lru.pop_oldest() else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
    }

    fn remove(&mut self, path: &std::path::Path) {
        if let Some(gone) = self.lru.remove_val(path) {
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
    }

    fn get_fresh(
        &mut self,
        path: &std::path::Path,
        now: std::time::Instant,
        max_files: usize,
        max_bytes: u64,
        ttl: std::time::Duration,
    ) -> Option<Arc<AckSnap>> {
        self.evict_expired(now, ttl);
        self.evict_to_limits(max_files, max_bytes);
        let entry = self.lru.get_mut(path)?;
        entry.last_access = now;
        Some(Arc::clone(&entry.snap))
    }

    fn insert(
        &mut self,
        path: std::path::PathBuf,
        snap: Arc<AckSnap>,
        now: std::time::Instant,
        max_files: usize,
        max_bytes: u64,
        ttl: std::time::Duration,
    ) {
        self.evict_expired(now, ttl);
        let supersede = self.lru.peek(&path).is_some_and(|cur| {
            let c = &cur.snap;
            (c.dev, c.ino) == (snap.dev, snap.ino)
                && (c.mtime_ns, c.ctime_ns) >= (snap.mtime_ns, snap.ctime_ns)
                && (c.off > snap.off
                    || (c.off == snap.off && c.by_row.is_some() && snap.by_row.is_none()))
        });
        if supersede {
            self.evict_to_limits(max_files, max_bytes);
            return;
        }
        let accounted_bytes = snap
            .heap_bytes
            .saturating_add(path.capacity() as u64)
            .saturating_add(ACK_TAIL_SLOT_OVERHEAD_BYTES);
        // Oversized single room (or budget == 0): return full parse to caller without caching
        // and without evicting other hot rooms.
        if max_bytes == 0 || accounted_bytes > max_bytes {
            self.remove(&path);
            self.evict_to_limits(max_files, max_bytes);
            return;
        }
        self.remove(&path);
        let target_files = max_files.max(1);
        while self.lru.len() >= target_files
            || self.total_bytes.saturating_add(accounted_bytes) > max_bytes
        {
            let Some((_, gone)) = self.lru.pop_oldest() else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
        self.lru.insert(
            path,
            AckTailEntry { snap, accounted_bytes, last_access: now },
            target_files,
        );
        self.total_bytes = self.total_bytes.saturating_add(accounted_bytes);
    }
}

type AckTails = std::sync::Mutex<AckTailCache>;

/// Each room's ack records as read so far, by its ack file: bounded by both `chat.ack_tails_max` files
/// and `chat.ack_tails_hold_bytes` heap bytes (LRU eviction) plus a 10-minute idle TTL.
static TAILS: std::sync::OnceLock<AckTails> = std::sync::OnceLock::new();

/// Compact `{row id: {seat / withdrawn:<seat>}}` tail snapshot for [`ack_map_shared`], avoiding full
/// `Vec<Row>` retention (~10x smaller than [`AckSnap`]) so multi-room steady-state passes stay resident
/// within `chat.ack_tails_hold_bytes` without LRU thrashing.
struct AckMapSnap {
    dev: u64,
    ino: u64,
    off: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    settled: Option<crate::statkey::Stamp>,
    by_row: Arc<AckMap>,
    meta: Arc<AckMeta>,
    heap_bytes: u64,
    torn: bool,
}

struct AckMapTailEntry {
    snap: Arc<AckMapSnap>,
    accounted_bytes: u64,
    last_access: std::time::Instant,
}

#[derive(Default)]
struct AckMapTailCache {
    lru: crate::statkey::Lru<std::path::PathBuf, AckMapTailEntry>,
    total_bytes: u64,
}

impl AckMapTailCache {
    fn evict_expired(&mut self, now: std::time::Instant, ttl: std::time::Duration) {
        while let Some((_, entry)) = self.lru.peek_oldest() {
            if now.saturating_duration_since(entry.last_access) < ttl {
                break;
            }
            if let Some((_, gone)) = self.lru.pop_oldest() {
                self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
            }
        }
    }

    fn evict_to_limits(&mut self, max_files: usize, max_bytes: u64) {
        while self.lru.len() > max_files || self.total_bytes > max_bytes {
            let Some((_, gone)) = self.lru.pop_oldest() else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
    }

    fn remove(&mut self, path: &std::path::Path) {
        if let Some(gone) = self.lru.remove_val(path) {
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
    }

    fn get_fresh(
        &mut self,
        path: &std::path::Path,
        now: std::time::Instant,
        max_files: usize,
        max_bytes: u64,
        ttl: std::time::Duration,
    ) -> Option<Arc<AckMapSnap>> {
        self.evict_expired(now, ttl);
        self.evict_to_limits(max_files, max_bytes);
        let entry = self.lru.get_mut(path)?;
        entry.last_access = now;
        Some(Arc::clone(&entry.snap))
    }

    fn insert(
        &mut self,
        path: std::path::PathBuf,
        snap: Arc<AckMapSnap>,
        now: std::time::Instant,
        max_files: usize,
        max_bytes: u64,
        ttl: std::time::Duration,
    ) {
        self.evict_expired(now, ttl);
        let supersede = self.lru.peek(&path).is_some_and(|cur| {
            let c = &cur.snap;
            (c.dev, c.ino) == (snap.dev, snap.ino)
                && (c.mtime_ns, c.ctime_ns) >= (snap.mtime_ns, snap.ctime_ns)
                && c.off > snap.off
        });
        if supersede {
            self.evict_to_limits(max_files, max_bytes);
            return;
        }
        let accounted_bytes = snap
            .heap_bytes
            .saturating_add(path.capacity() as u64)
            .saturating_add(ACK_TAIL_SLOT_OVERHEAD_BYTES);
        if max_bytes == 0 || accounted_bytes > max_bytes {
            self.remove(&path);
            self.evict_to_limits(max_files, max_bytes);
            return;
        }
        self.remove(&path);
        let target_files = max_files.max(1);
        while self.lru.len() >= target_files
            || self.total_bytes.saturating_add(accounted_bytes) > max_bytes
        {
            let Some((_, gone)) = self.lru.pop_oldest() else {
                self.total_bytes = 0;
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(gone.accounted_bytes);
        }
        self.lru.insert(
            path,
            AckMapTailEntry { snap, accounted_bytes, last_access: now },
            target_files,
        );
        self.total_bytes = self.total_bytes.saturating_add(accounted_bytes);
    }
}

type AckMapTails = std::sync::Mutex<AckMapTailCache>;

/// Compact per-room `AckMap` tail cache backing [`ack_map_shared`]: bounded by `chat.ack_tails_max`
/// files, `chat.ack_tails_hold_bytes` heap bytes (LRU), and the 10-minute idle TTL.
static MAP_TAILS: std::sync::OnceLock<AckMapTails> = std::sync::OnceLock::new();

fn exact_row_heap(row: &Row) -> u64 {
    let bytes = fleetd_infra::heap::bytes_of(row);
    let _ = fleetd_infra::heap::take_sampled();
    bytes
}

fn exact_ack_map_bytes(map: &AckMap) -> u64 {
    map.heap_bytes()
}

fn exact_session_map_bytes(map: &AckSessionMap) -> u64 {
    let cap = map.capacity();
    let table = if cap == 0 {
        0
    } else {
        let scaled = usize::try_from((cap as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
        let buckets = scaled.checked_next_power_of_two().unwrap_or(usize::MAX);
        buckets.saturating_mul(std::mem::size_of::<(String, Vec<u32>)>().saturating_add(1))
    };
    let mut total = table;
    for (k, v) in map {
        total = total
            .saturating_add(k.capacity())
            .saturating_add(v.capacity().saturating_mul(std::mem::size_of::<u32>()));
    }
    total.saturating_add(2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckSessionMap>()) as u64
}

fn compute_snap_heap_bytes(
    acts: &Vec<Row>,
    acts_heap: u64,
    by_row_heap: u64,
    by_session: &AckSessionMap,
) -> u64 {
    let arc_snap = (2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckSnap>()) as u64;
    let acts_vec = (2 * std::mem::size_of::<usize>()
        + std::mem::size_of::<Vec<Row>>()
        + acts.capacity().saturating_mul(std::mem::size_of::<Row>())) as u64;
    arc_snap
        .saturating_add(acts_vec)
        .saturating_add(acts_heap)
        .saturating_add(by_row_heap)
        .saturating_add(exact_session_map_bytes(by_session))
}

fn build_ack_map(acts: &[Row]) -> AckMap {
    let mut map = AckMap::new();
    for act in acts {
        fold_ack_act(&mut map, act);
    }
    map.shrink_to_fit();
    map
}

fn ack_tail_limits(store: &ChatStore, publish_globals: bool) -> (usize, u64) {
    let settings = store.settings();
    let max_files = settings.usize("chat.ack_tails_max").max(1);
    let max_bytes = settings.usize("chat.ack_tails_hold_bytes") as u64;
    if publish_globals {
        ACK_TAILS_MAX.store(max_files, std::sync::atomic::Ordering::Relaxed);
        ACK_TAILS_HOLD_BYTES.store(max_bytes, std::sync::atomic::Ordering::Relaxed);
    }
    (max_files, max_bytes)
}

impl fleetd_infra::heap::HeapSize for Said {
    fn heap_bytes(&self) -> usize {
        let named: usize = self
            .named
            .iter()
            .map(|(k, v)| fleetd_infra::heap::HeapSize::heap_bytes(k) + v.len() * std::mem::size_of::<(Place, (u64, Option<i128>))>() * 3 / 2)
            .sum();
        fleetd_infra::heap::HeapSize::heap_bytes(&self.ids) + named
    }
}

fn census_in(tails: &AckTails, max_files: usize, max_bytes: u64) -> fleetd_infra::heap::Reading {
    let reading = fleetd_infra::heap::Reading::new(
        "chat.pending.ack_tails",
        "pending.rs:TAILS",
        "chat.ack_tails_max files / chat.ack_tails_hold_bytes LRU + 10m idle TTL",
    )
    .bound(max_files)
    .bound_bytes(max_bytes);
    match fleetd_infra::heap::peek(tails) {
        Ok(mut held) => {
            held.evict_expired(std::time::Instant::now(), ACK_TAILS_IDLE_TTL);
            held.evict_to_limits(max_files, max_bytes);
            reading.entries(held.lru.len()).bytes(held.total_bytes)
        }
        Err(why) => reading.skipped(why),
    }
}

fn compute_map_snap_heap_bytes(by_row: &AckMap, meta: &AckMeta) -> u64 {
    let arc_snap = (2 * std::mem::size_of::<usize>() + std::mem::size_of::<AckMapSnap>()) as u64;
    arc_snap
        .saturating_add(exact_ack_map_bytes(by_row))
        .saturating_add(meta.heap_bytes())
}

fn map_census_in(tails: &AckMapTails, max_files: usize, max_bytes: u64) -> fleetd_infra::heap::Reading {
    let reading = fleetd_infra::heap::Reading::new(
        "chat.pending.ack_maps",
        "pending.rs:MAP_TAILS",
        "chat.ack_tails_max files / chat.ack_tails_hold_bytes LRU + 10m idle TTL",
    )
    .bound(max_files)
    .bound_bytes(max_bytes);
    match fleetd_infra::heap::peek(tails) {
        Ok(mut held) => {
            held.evict_expired(std::time::Instant::now(), ACK_TAILS_IDLE_TTL);
            held.evict_to_limits(max_files, max_bytes);
            reading.entries(held.lru.len()).bytes(held.total_bytes)
        }
        Err(why) => reading.skipped(why),
    }
}

/// The ack tails: rooms whose ack records or compact ack maps are held parsed, bounded by
/// `chat.ack_tails_max` files, `chat.ack_tails_hold_bytes` heap bytes (LRU), and a 10-minute idle TTL.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let max_files = ACK_TAILS_MAX.load(std::sync::atomic::Ordering::Relaxed);
    let max_bytes = ACK_TAILS_HOLD_BYTES.load(std::sync::atomic::Ordering::Relaxed);
    let mut out = Vec::new();
    if let Some(tails) = TAILS.get() {
        out.push(census_in(tails, max_files, max_bytes));
    }
    if let Some(map_tails) = MAP_TAILS.get() {
        out.push(map_census_in(map_tails, max_files, max_bytes));
    }
    out
}

fn empty_acts() -> Arc<Vec<Row>> {
    static EMPTY: std::sync::OnceLock<Arc<Vec<Row>>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

fn empty_ack_map() -> Arc<AckMap> {
    static EMPTY: std::sync::OnceLock<Arc<AckMap>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(AckMap::new())))
}

fn empty_ack_meta() -> Arc<AckMeta> {
    static EMPTY: std::sync::OnceLock<Arc<AckMeta>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(AckMeta::default())))
}

fn empty_session_map() -> Arc<AckSessionMap> {
    static EMPTY: std::sync::OnceLock<Arc<AckSessionMap>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(AckSessionMap::new())))
}

fn evict_ack_snap(tails: &AckTails, path: &std::path::Path) {
    if let Ok(mut held) = tails.lock() {
        held.remove(path);
    }
}

fn store_ack_snap(
    tails: &AckTails,
    path: std::path::PathBuf,
    snap: Arc<AckSnap>,
    max_files: usize,
    max_bytes: u64,
) {
    if let Ok(mut held) = tails.lock() {
        held.insert(path, snap, std::time::Instant::now(), max_files, max_bytes, ACK_TAILS_IDLE_TTL);
    }
}

fn ensure_snap_map(
    tails: &AckTails,
    path: std::path::PathBuf,
    snap: &AckSnap,
    settled_override: Option<Option<crate::statkey::Stamp>>,
    times: (i64, i64),
    limits: (usize, u64),
) -> Arc<AckMap> {
    let (mtime_ns, ctime_ns) = times;
    let (max_files, max_bytes) = limits;
    if let Some(ref existing) = snap.by_row {
        if let Some(new_settled) = settled_override {
            let promoted = Arc::new(AckSnap {
                dev: snap.dev,
                ino: snap.ino,
                off: snap.off,
                mtime_ns,
                ctime_ns,
                settled: new_settled,
                acts: Arc::clone(&snap.acts),
                acts_heap: snap.acts_heap,
                by_row: Some(Arc::clone(existing)),
                by_row_heap: snap.by_row_heap,
                by_session: Arc::clone(&snap.by_session),
                heap_bytes: snap.heap_bytes,
                torn: snap.torn,
            });
            store_ack_snap(tails, path, promoted, max_files, max_bytes);
        }
        return Arc::clone(existing);
    }
    let map = build_ack_map(&snap.acts);
    let by_row_heap = exact_ack_map_bytes(&map);
    let map_arc = Arc::new(map);
    let heap_bytes = compute_snap_heap_bytes(&snap.acts, snap.acts_heap, by_row_heap, &snap.by_session);
    let upgraded = Arc::new(AckSnap {
        dev: snap.dev,
        ino: snap.ino,
        off: snap.off,
        mtime_ns,
        ctime_ns,
        settled: settled_override.unwrap_or(snap.settled),
        acts: Arc::clone(&snap.acts),
        acts_heap: snap.acts_heap,
        by_row: Some(Arc::clone(&map_arc)),
        by_row_heap,
        by_session: Arc::clone(&snap.by_session),
        heap_bytes,
        torn: snap.torn,
    });
    store_ack_snap(tails, path, upgraded, max_files, max_bytes);
    map_arc
}

fn ack_state(
    store: &ChatStore,
    room: &str,
    need_map: bool,
) -> (Arc<Vec<Row>>, Arc<AckMap>, Arc<AckSessionMap>, Option<String>) {
    let tails = TAILS.get_or_init(Default::default);
    ack_state_in(tails, store, room, need_map, true)
}

fn ack_state_in(
    tails: &AckTails,
    store: &ChatStore,
    room: &str,
    need_map: bool,
    publish_globals: bool,
) -> (Arc<Vec<Row>>, Arc<AckMap>, Arc<AckSessionMap>, Option<String>) {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let path = store.ack_path(room);
    let (max_files, max_bytes) = ack_tail_limits(store, publish_globals);
    let now = std::time::Instant::now();
    let unreadable = |e: std::io::Error| {
        (empty_acts(), empty_ack_map(), empty_session_map(), Some(format!("ack state unreadable ({})", crate::readop::py_exc_name(&e))))
    };
    let not_regular = || (empty_acts(), empty_ack_map(), empty_session_map(), Some("ack state unreadable (OSError)".into()));
    let torn_err = || (empty_acts(), empty_ack_map(), empty_session_map(), Some("torn ack state".into()));

    // Fast path: stat without removing from TAILS. Settled & unchanged files answer with zero open/read/clone.
    let pre_meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_ack_snap(tails, &path);
            return (empty_acts(), empty_ack_map(), empty_session_map(), None);
        }
        Err(e) => return unreadable(e),
    };
    let held = tails.lock().ok().and_then(|mut t| {
        t.get_fresh(&path, now, max_files, max_bytes, ACK_TAILS_IDLE_TTL)
    });
    if pre_meta.file_type().is_file() {
        if let Some(stamp) = settled_regular_stamp(&pre_meta) {
            if let Some(ref snap) = held {
                if snap.settled == Some(stamp) {
                    if snap.torn {
                        return torn_err();
                    }
                    let map_arc = if need_map {
                        ensure_snap_map(tails, path, snap, None, (snap.mtime_ns, snap.ctime_ns), (max_files, max_bytes))
                    } else {
                        snap.by_row.as_ref().map_or_else(empty_ack_map, Arc::clone)
                    };
                    return (Arc::clone(&snap.acts), map_arc, Arc::clone(&snap.by_session), None);
                }
            }
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut fh = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_ack_snap(tails, &path);
            return (empty_acts(), empty_ack_map(), empty_session_map(), None);
        }
        Err(e) => return unreadable(e),
    };
    let meta = match fh.metadata() {
        Ok(m) => m,
        Err(e) => return unreadable(e),
    };
    if !meta.file_type().is_file() && !meta.is_dir() {
        return not_regular();
    }
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.size());
    let (mtime_ns, ctime_ns) = meta_times_ns(&meta);
    let settled_now = settled_regular_stamp(&meta);

    let mut resumed = held.filter(|t| {
        (t.dev, t.ino) == (dev, ino)
            && t.off <= size
            && (t.off < size || (t.mtime_ns, t.ctime_ns) == (mtime_ns, ctime_ns))
    });
    let mut data = Vec::new();
    let mut read_from = |at: u64, buf: &mut Vec<u8>| {
        buf.clear();
        fh.seek(SeekFrom::Start(at)).and_then(|_| fh.read_to_end(buf))
    };
    let mut base_off = resumed.as_ref().map_or(0, |t| t.off);
    let mut read = read_from(base_off.saturating_sub(1), &mut data);
    let mut slice_start = 0usize;
    if base_off > 0 && read.is_ok() {
        if data.first() == Some(&b'\n') {
            slice_start = 1;
        } else {
            resumed = None;
            base_off = 0;
            slice_start = 0;
            read = read_from(0, &mut data);
        }
    }
    if let Err(e) = read {
        return unreadable(e);
    }
    let slice = &data[slice_start..];

    // Steady-state racy or first settled check with no new bytes: reuse Arcs without cloning rows or rebuilding map.
    if slice.is_empty() {
        if let Some(snap) = resumed {
            let promote = (settled_now.is_some() && snap.settled != settled_now && snap.off == size)
                .then_some(settled_now);
            if snap.torn {
                if let Some(new_settled) = promote {
                    let promoted = Arc::new(AckSnap {
                        dev,
                        ino,
                        off: snap.off,
                        mtime_ns,
                        ctime_ns,
                        settled: new_settled,
                        acts: Arc::clone(&snap.acts),
                        acts_heap: snap.acts_heap,
                        by_row: snap.by_row.as_ref().map(Arc::clone),
                        by_row_heap: snap.by_row_heap,
                        by_session: Arc::clone(&snap.by_session),
                        heap_bytes: snap.heap_bytes,
                        torn: snap.torn,
                    });
                    store_ack_snap(tails, path, promoted, max_files, max_bytes);
                }
                return torn_err();
            }
            if need_map {
                let map_arc = ensure_snap_map(tails, path, &snap, promote, (mtime_ns, ctime_ns), (max_files, max_bytes));
                return (Arc::clone(&snap.acts), map_arc, Arc::clone(&snap.by_session), None);
            }
            if let Some(new_settled) = promote {
                let promoted = Arc::new(AckSnap {
                    dev,
                    ino,
                    off: snap.off,
                    mtime_ns,
                    ctime_ns,
                    settled: new_settled,
                    acts: Arc::clone(&snap.acts),
                    acts_heap: snap.acts_heap,
                    by_row: snap.by_row.as_ref().map(Arc::clone),
                    by_row_heap: snap.by_row_heap,
                    by_session: Arc::clone(&snap.by_session),
                    heap_bytes: snap.heap_bytes,
                    torn: snap.torn,
                });
                store_ack_snap(tails, path, promoted, max_files, max_bytes);
            }
            let map_arc = snap.by_row.as_ref().map_or_else(empty_ack_map, Arc::clone);
            return (Arc::clone(&snap.acts), map_arc, Arc::clone(&snap.by_session), None);
        }
    }

    let whole = slice.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
    let want_map = need_map || resumed.as_ref().is_some_and(|s| s.by_row.is_some());
    let (acts_arc, acts_heap, map_opt, by_row_heap, sess_arc, torn) = if whole > 0 {
        let mut parsed_new: Vec<Row> = Vec::new();
        let mut torn = resumed.as_ref().is_some_and(|s| s.torn);
        for line in slice[..whole].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            match ack_line(line) {
                _ if torn => break,
                AckLine::Act(act) => parsed_new.push(act),
                AckLine::Skip => {}
                AckLine::Torn => torn = true,
            }
        }
        if parsed_new.is_empty() && !torn {
            if let Some(snap) = &resumed {
                let (map_opt, by_row_heap) = if want_map && snap.by_row.is_none() {
                    let m = build_ack_map(&snap.acts);
                    let b = exact_ack_map_bytes(&m);
                    (Some(Arc::new(m)), b)
                } else {
                    (snap.by_row.as_ref().map(Arc::clone), snap.by_row_heap)
                };
                (Arc::clone(&snap.acts), snap.acts_heap, map_opt, by_row_heap, Arc::clone(&snap.by_session), false)
            } else {
                let (map_opt, by_row_heap) = if want_map {
                    let m = empty_ack_map();
                    let b = exact_ack_map_bytes(&m);
                    (Some(m), b)
                } else {
                    (None, 0)
                };
                (empty_acts(), 0, map_opt, by_row_heap, empty_session_map(), false)
            }
        } else {
            let base_len = resumed.as_ref().map_or(0, |s| s.acts.len());
            let mut acts = Vec::with_capacity(base_len.saturating_add(parsed_new.len()));
            if let Some(snap) = &resumed {
                acts.extend(snap.acts.iter().cloned());
            }
            let mut acts_heap = resumed.as_ref().map_or(0, |s| s.acts_heap);
            let mut by_row = if want_map {
                Some(match resumed.as_ref().and_then(|s| s.by_row.as_ref()) {
                    Some(prev) => (**prev).clone(),
                    None => build_ack_map(&acts),
                })
            } else {
                None
            };
            let mut by_session = resumed.as_ref().map_or_else(AckSessionMap::new, |s| (*s.by_session).clone());
            for act in parsed_new {
                acts_heap = acts_heap.saturating_add(exact_row_heap(&act));
                if let Some(ref mut map) = by_row {
                    fold_ack_act(map, &act);
                }
                fold_ack_session(&mut by_session, &act, acts.len());
                acts.push(act);
            }
            acts.shrink_to_fit();
            for v in by_session.values_mut() {
                v.shrink_to_fit();
            }
            by_session.shrink_to_fit();
            let (map_opt, by_row_heap) = match by_row {
                Some(m) => {
                    let b = exact_ack_map_bytes(&m);
                    (Some(Arc::new(m)), b)
                }
                None => (None, 0),
            };
            (Arc::new(acts), acts_heap, map_opt, by_row_heap, Arc::new(by_session), torn)
        }
    } else if let Some(snap) = &resumed {
        let (map_opt, by_row_heap) = if want_map && snap.by_row.is_none() {
            let m = build_ack_map(&snap.acts);
            let b = exact_ack_map_bytes(&m);
            (Some(Arc::new(m)), b)
        } else {
            (snap.by_row.as_ref().map(Arc::clone), snap.by_row_heap)
        };
        (Arc::clone(&snap.acts), snap.acts_heap, map_opt, by_row_heap, Arc::clone(&snap.by_session), snap.torn)
    } else {
        let (map_opt, by_row_heap) = if want_map {
            let m = empty_ack_map();
            let b = exact_ack_map_bytes(&m);
            (Some(m), b)
        } else {
            (None, 0)
        };
        (empty_acts(), 0, map_opt, by_row_heap, empty_session_map(), false)
    };

    let next_off = base_off + whole as u64;
    let snap_settled = settled_now.filter(|_| whole == slice.len() && next_off == size);
    let heap_bytes = compute_snap_heap_bytes(&acts_arc, acts_heap, by_row_heap, &sess_arc);
    let next_snap = Arc::new(AckSnap {
        dev,
        ino,
        off: next_off,
        mtime_ns,
        ctime_ns,
        settled: snap_settled,
        acts: Arc::clone(&acts_arc),
        acts_heap,
        by_row: map_opt.as_ref().map(Arc::clone),
        by_row_heap,
        by_session: Arc::clone(&sess_arc),
        heap_bytes,
        torn,
    });
    store_ack_snap(tails, path, next_snap, max_files, max_bytes);

    if torn {
        return torn_err();
    }
    let map_arc = map_opt.unwrap_or_else(empty_ack_map);
    if whole < slice.len() {
        return match ack_line(&slice[whole..]) {
            AckLine::Act(act) => {
                let mut acts = (*acts_arc).clone();
                let mut by_row = if need_map { (*map_arc).clone() } else { AckMap::new() };
                let mut by_session = (*sess_arc).clone();
                if need_map {
                    fold_ack_act(&mut by_row, &act);
                }
                fold_ack_session(&mut by_session, &act, acts.len());
                acts.push(act);
                (Arc::new(acts), Arc::new(by_row), Arc::new(by_session), None)
            }
            AckLine::Skip => (acts_arc, map_arc, sess_arc, None),
            AckLine::Torn => torn_err(),
        };
    }
    (acts_arc, map_arc, sess_arc, None)
}

/// read.py ack_acts: a room's ack records in the shape of the ack rows they replace, or the fault that hid them. Shared, with
/// no clone.
pub fn ack_acts_shared(store: &ChatStore, room: &str) -> (Arc<Vec<Row>>, Option<String>) {
    let (acts, _, _, fault) = ack_state(store, room, false);
    (acts, fault)
}

fn evict_ack_map_snap(tails: &AckMapTails, path: &std::path::Path) {
    if let Ok(mut held) = tails.lock() {
        held.remove(path);
    }
}

fn store_ack_map_snap(
    tails: &AckMapTails,
    path: std::path::PathBuf,
    snap: Arc<AckMapSnap>,
    max_files: usize,
    max_bytes: u64,
) {
    if let Ok(mut held) = tails.lock() {
        held.insert(path, snap, std::time::Instant::now(), max_files, max_bytes, ACK_TAILS_IDLE_TTL);
    }
}

fn ack_map_state_in(
    tails: &AckMapTails,
    store: &ChatStore,
    room: &str,
    publish_globals: bool,
) -> (Arc<AckMap>, Arc<AckMeta>, Option<String>) {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let path = store.ack_path(room);
    let (max_files, max_bytes) = ack_tail_limits(store, publish_globals);
    let now = std::time::Instant::now();
    let unreadable = |e: std::io::Error| {
        (empty_ack_map(), empty_ack_meta(), Some(format!("ack state unreadable ({})", crate::readop::py_exc_name(&e))))
    };
    let not_regular = || (empty_ack_map(), empty_ack_meta(), Some("ack state unreadable (OSError)".into()));
    let torn_err = || (empty_ack_map(), empty_ack_meta(), Some("torn ack state".into()));

    let pre_meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_ack_map_snap(tails, &path);
            return (empty_ack_map(), empty_ack_meta(), None);
        }
        Err(e) => return unreadable(e),
    };
    let held = tails.lock().ok().and_then(|mut t| {
        t.get_fresh(&path, now, max_files, max_bytes, ACK_TAILS_IDLE_TTL)
    });
    if pre_meta.file_type().is_file() {
        if let Some(stamp) = settled_regular_stamp(&pre_meta) {
            if let Some(ref snap) = held {
                if snap.settled == Some(stamp) {
                    if snap.torn {
                        return torn_err();
                    }
                    return (Arc::clone(&snap.by_row), Arc::clone(&snap.meta), None);
                }
            }
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut fh = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_ack_map_snap(tails, &path);
            return (empty_ack_map(), empty_ack_meta(), None);
        }
        Err(e) => return unreadable(e),
    };
    let meta = match fh.metadata() {
        Ok(m) => m,
        Err(e) => return unreadable(e),
    };
    if !meta.file_type().is_file() && !meta.is_dir() {
        return not_regular();
    }
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.size());
    let (mtime_ns, ctime_ns) = meta_times_ns(&meta);
    let settled_now = settled_regular_stamp(&meta);

    let mut resumed = held.filter(|t| {
        (t.dev, t.ino) == (dev, ino)
            && t.off <= size
            && (t.off < size || (t.mtime_ns, t.ctime_ns) == (mtime_ns, ctime_ns))
    });
    let mut data = Vec::new();
    let mut read_from = |at: u64, buf: &mut Vec<u8>| {
        buf.clear();
        fh.seek(SeekFrom::Start(at)).and_then(|_| fh.read_to_end(buf))
    };
    let mut base_off = resumed.as_ref().map_or(0, |t| t.off);
    let mut read = read_from(base_off.saturating_sub(1), &mut data);
    let mut slice_start = 0usize;
    if base_off > 0 && read.is_ok() {
        if data.first() == Some(&b'\n') {
            slice_start = 1;
        } else {
            resumed = None;
            base_off = 0;
            slice_start = 0;
            read = read_from(0, &mut data);
        }
    }
    if let Err(e) = read {
        return unreadable(e);
    }
    let slice = &data[slice_start..];

    if slice.is_empty() {
        if let Some(snap) = resumed {
            if settled_now.is_some() && snap.settled != settled_now && snap.off == size {
                let promoted = Arc::new(AckMapSnap {
                    dev,
                    ino,
                    off: snap.off,
                    mtime_ns,
                    ctime_ns,
                    settled: settled_now,
                    by_row: Arc::clone(&snap.by_row),
                    meta: Arc::clone(&snap.meta),
                    heap_bytes: snap.heap_bytes,
                    torn: snap.torn,
                });
                store_ack_map_snap(tails, path, promoted, max_files, max_bytes);
            }
            if snap.torn {
                return torn_err();
            }
            return (Arc::clone(&snap.by_row), Arc::clone(&snap.meta), None);
        }
    }

    let whole = slice.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
    let (map_arc, meta_arc, torn) = if whole > 0 {
        let mut parsed_new: Vec<AckLineCompact> = Vec::new();
        let mut torn = resumed.as_ref().is_some_and(|s| s.torn);
        for line in slice[..whole].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            match ack_map_line(line) {
                _ if torn => break,
                AckMapLine::Fold(entry) => parsed_new.push(entry),
                AckMapLine::Skip => {}
                AckMapLine::Torn => torn = true,
            }
        }
        if parsed_new.is_empty() && !torn {
            (
                resumed.as_ref().map_or_else(empty_ack_map, |s| Arc::clone(&s.by_row)),
                resumed.as_ref().map_or_else(empty_ack_meta, |s| Arc::clone(&s.meta)),
                false,
            )
        } else {
            let mut by_row = resumed.as_ref().map_or_else(AckMap::new, |s| (*s.by_row).clone());
            let mut ack_meta = resumed.as_ref().map_or_else(AckMeta::default, |s| (*s.meta).clone());
            for entry in &parsed_new {
                fold_ack_map_entry(&mut by_row, &entry.ids, entry.token.as_deref());
                ack_meta.fold_entry(entry);
            }
            by_row.shrink_to_fit();
            ack_meta.shrink_to_fit();
            (Arc::new(by_row), Arc::new(ack_meta), torn)
        }
    } else if let Some(snap) = &resumed {
        (Arc::clone(&snap.by_row), Arc::clone(&snap.meta), snap.torn)
    } else {
        (empty_ack_map(), empty_ack_meta(), false)
    };

    let next_off = base_off + whole as u64;
    let snap_settled = settled_now.filter(|_| whole == slice.len() && next_off == size);
    let heap_bytes = compute_map_snap_heap_bytes(&map_arc, &meta_arc);
    let next_snap = Arc::new(AckMapSnap {
        dev,
        ino,
        off: next_off,
        mtime_ns,
        ctime_ns,
        settled: snap_settled,
        by_row: Arc::clone(&map_arc),
        meta: Arc::clone(&meta_arc),
        heap_bytes,
        torn,
    });
    store_ack_map_snap(tails, path, next_snap, max_files, max_bytes);

    if torn {
        return torn_err();
    }
    if whole < slice.len() {
        return match ack_map_line(&slice[whole..]) {
            AckMapLine::Fold(entry) => {
                let mut by_row = (*map_arc).clone();
                let mut ack_meta = (*meta_arc).clone();
                fold_ack_map_entry(&mut by_row, &entry.ids, entry.token.as_deref());
                ack_meta.fold_entry(&entry);
                (Arc::new(by_row), Arc::new(ack_meta), None)
            }
            AckMapLine::Skip => (map_arc, meta_arc, None),
            AckMapLine::Torn => torn_err(),
        };
    }
    (map_arc, meta_arc, None)
}

fn ack_map_and_meta_shared(store: &ChatStore, room: &str) -> (Arc<AckMap>, Arc<AckMeta>, Option<String>) {
    let map_tails = MAP_TAILS.get_or_init(Default::default);
    ack_map_state_in(map_tails, store, room, true)
}

/// Shared zero-clone `{row id: {canonical seat / withdrawn:<seat>}}` ack index, backed by the compact
/// [`MAP_TAILS`] cache so multi-room steady-state passes avoid `Vec<Row>` LRU thrashing.
pub fn ack_map_shared(store: &ChatStore, room: &str) -> (Arc<AckMap>, Option<String>) {
    let (map, _, fault) = ack_map_and_meta_shared(store, room);
    (map, fault)
}

/// Session-scoped acked row ids for `(seat, session)` backed by compact [`MAP_TAILS`] (`backlog_rooms::recorded`).
pub(crate) fn ack_recorded_for_session(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: &str,
) -> (BTreeSet<String>, Option<String>) {
    let (_, meta, fault) = ack_map_and_meta_shared(store, room);
    if fault.is_some() {
        return (BTreeSet::new(), fault);
    }
    (meta.recorded_for_session(seat, session), None)
}

/// Compact `(mine, withdrawn, fault)` view backed by [`MAP_TAILS`] (`delivery::ack_view_in`).
pub(crate) fn ack_view_compact(
    store: &ChatStore,
    room: &str,
    seat: Option<&str>,
    session: &crate::delivery::SessionKey,
) -> (BTreeSet<String>, HashMap<String, BTreeSet<String>>, Option<String>) {
    let (_, meta, fault) = ack_map_and_meta_shared(store, room);
    if fault.is_some() {
        return (BTreeSet::new(), HashMap::new(), fault);
    }
    let (mine, withdrawn) = meta.ack_view(seat, session);
    (mine, withdrawn, None)
}

/// Latest ack state per row id for any sender in `canon_names`, backed by compact [`MAP_TAILS`] (`stopread`).
pub(crate) fn ack_states_for_names(
    store: &ChatStore,
    room: &str,
    canon_names: &BTreeSet<String>,
) -> (BTreeMap<String, String>, Option<String>) {
    let (_, meta, fault) = ack_map_and_meta_shared(store, room);
    if fault.is_some() {
        return (BTreeMap::new(), fault);
    }
    (meta.states_for_names(canon_names), None)
}

/// Latest ack state per `(row_id, canonical_sender)` backed by compact [`MAP_TAILS`] (`inbox`).
pub(crate) fn ack_states_by_sender(
    store: &ChatStore,
    room: &str,
) -> (BTreeMap<(String, String), String>, Option<String>) {
    let (_, meta, fault) = ack_map_and_meta_shared(store, room);
    if fault.is_some() {
        return (BTreeMap::new(), fault);
    }
    (meta.states_by_sender(), None)
}

fn seat_shaped(name: &str) -> bool {
    let n = name.to_lowercase();
    let mut parts_ok = !n.is_empty() && n.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    let mut prev_sep = false;
    for c in n.chars() {
        if c == '-' || c == '.' {
            if prev_sep {
                parts_ok = false;
            }
            prev_sep = true;
        } else if c.is_ascii_lowercase() || c.is_ascii_digit() {
            prev_sep = false;
        } else {
            parts_ok = false;
        }
    }
    parts_ok && !prev_sep && (n.contains('-') || n.chars().any(|c| c.is_ascii_digit()))
}

/// The sender's own view: one item per (recipient, row).
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub room: String,
    pub to: String,
    pub state: String,
    pub ts: Option<Value>,
    pub why: Option<String>,
    pub dm: bool,
    pub text: String,
    pub owed: bool,
    pub close: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub items: Vec<Item>,
    pub total: usize,
    pub counts: BTreeMap<String, usize>,
    pub owed: usize,
    pub prose: usize,
    pub done_hidden: usize,
    pub overflow_unresolved: Vec<usize>,
    pub faults: Vec<Fault>,
    /// Earliest epoch second at which a non-owed ask becomes owed or a `done-unchecked` row hides.
    pub refresh_at: f64,
}

/// Outbound watchdog send-state reader (`pendingview.py _SEND_STATE` / `bind_send_state`).
pub type SendStateFn = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

fn send_state_slot() -> &'static std::sync::Mutex<Option<SendStateFn>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<SendStateFn>>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// Bind (or unbind with `None`) the outbound watchdog's send-state reader (`pendingview.bind_send_state`).
pub fn bind_send_state(read: Option<SendStateFn>) {
    if let Ok(mut g) = send_state_slot().lock() {
        *g = read;
    }
}

fn send_note(seat: &str) -> Option<String> {
    let reader = send_state_slot().lock().ok()?.clone()?;
    let key = canonical(seat).unwrap_or_else(|| seat.to_string());
    reader(&key).filter(|s| !s.is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirSig {
    entries: Vec<(String, u64, u64, i64, u64)>,
    dir_meta: Option<(u64, u64, i64)>,
}

fn dir_signature(path: &std::path::Path) -> DirSig {
    use std::os::unix::fs::MetadataExt;
    let dir_meta = std::fs::metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino(), m.mtime() * 1_000_000_000 + m.mtime_nsec()));
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if let Ok(m) = item.metadata() {
                entries.push((
                    name,
                    m.dev(),
                    m.ino(),
                    m.mtime() * 1_000_000_000 + m.mtime_nsec(),
                    m.size(),
                ));
            }
        }
        entries.sort();
    }
    DirSig { entries, dir_meta }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectionStamp {
    chat_dir: std::path::PathBuf,
    after: i64,
    seen_after: i64,
    hide: i64,
    zone: String,
    dirs: Vec<DirSig>,
}

fn projection_stamp(store: &ChatStore, settings: &Settings) -> ProjectionStamp {
    let inputs = [
        store.chat_dir.clone(),
        store.chat_dir.join("dm"),
        store.chat_dir.join(crate::store::STATE_SUBDIR),
        store.state_family_dir(crate::store::ACK_FAMILY),
        store.state_family_dir(crate::store::CURSOR_FAMILY),
        store.state_family_dir(crate::store::ROSTER_FAMILY),
        store.state_family_dir("seen"),
    ];
    ProjectionStamp {
        chat_dir: store.chat_dir.clone(),
        after: settings.int("chat.owed_ask_after_s"),
        seen_after: settings.int("chat.owed_ask_seen_after_s"),
        hide: settings.int("chat.pending_done_hide_after_s"),
        zone: crate::askdue::zone_name(settings),
        dirs: inputs.iter().map(|p| dir_signature(p)).collect(),
    }
}

pub(crate) struct CachedProjection {
    stamp: ProjectionStamp,
    cached_at: f64,
    pub(crate) bytes: usize,
    shown: Shown,
}

fleetd_infra::heap_size!(Item; id, room, to, state, ts, why, text, close);

impl CachedProjection {
    // Count every item and watched directory entry, not a sample: a single long row can fill the budget.
    fn cost(stamp: &ProjectionStamp, shown: &Shown) -> usize {
        use fleetd_infra::heap::HeapSize;
        use std::mem::size_of;
        let dirs = stamp.dirs.iter().map(|d| {
            size_of::<DirSig>() + d.entries.iter().map(|e| std::mem::size_of_val(e) + e.0.capacity()).sum::<usize>()
        }).sum::<usize>();
        size_of::<Self>() + stamp.chat_dir.heap_bytes() + dirs
            + shown.items.iter().map(|i| size_of::<Item>() + i.heap_bytes()).sum::<usize>()
            + shown.overflow_unresolved.heap_bytes() + shown.counts.heap_bytes()
    }
}

/// A caller's projection namespace and hit counts. The store's owed index owns the payloads
/// together with queried lines so the two cannot each spend chat.owed_row_cache_bytes.
pub struct ProjectionCache {
    id: u64,
    stats: std::sync::Mutex<(u64, u64)>,
}

impl Default for ProjectionCache {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self { id: NEXT.fetch_add(1, Ordering::Relaxed), stats: Default::default() }
    }
}

impl ProjectionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> (u64, u64) {
        self.stats.lock().map(|s| *s).unwrap_or_default()
    }
}

type CursorEntry = Result<Option<crate::cursor::CursorOffsets>, Fault>;

/// Per-call memoization of roster lookups, cursor reads, and `.seen` stats (`pendingview.py memo`).
pub(crate) struct ConsumeMemo<'a> {
    found: BTreeSet<String>,
    roster_rows: HashMap<String, &'a Map<String, Value>>,
    cursors: HashMap<(String, String), CursorEntry>,
    last_seen: HashMap<String, Option<f64>>,
}

impl<'a> ConsumeMemo<'a> {
    pub(crate) fn new(rows: &'a Map<String, Value>) -> Self {
        let mut found = BTreeSet::new();
        let mut roster_rows = HashMap::new();
        for (k, v) in rows {
            if let Some(c) = canonical(k) {
                found.insert(c.clone());
                if let Some(obj) = v.as_object() {
                    roster_rows.entry(c).or_insert(obj);
                }
            }
        }
        Self { found, roster_rows, cursors: HashMap::new(), last_seen: HashMap::new() }
    }
}

pub struct Pending<'a> {
    pub store: &'a ChatStore,
    pub settings: &'a Settings,
}

/// Catch up the process-wide owed index for `store` once (for off-clock startup warm-up so the
/// first outbound obligation check does not pay cold multi-room scanning on the bones clock thread).
pub fn warm_owed_index(store: &ChatStore) {
    crate::owedindex::warm_index(store);
}

impl Pending<'_> {
    fn cursor(&self, room: &str, seat: &str, session: Option<&str>) -> Result<Option<crate::cursor::CursorOffsets>, Fault> {
        let mut name = format!("{}.cursor.{}", slug(room), seat_key(seat));
        if let Some(s) = session.filter(|s| !s.is_empty()) {
            name.push('.');
            name.extend(slug(s).chars().take(8));
        }
        let path = self.store.state_path("cursor", &name);
        let shown = path.to_string_lossy().to_string();
        match crate::cursor::read_pending_offsets(&path) {
            crate::cursor::PendingCursorRead::Missing => Ok(None),
            crate::cursor::PendingCursorRead::Valid(c) => Ok(Some(c)),
            crate::cursor::PendingCursorRead::Malformed => Err(fault("cursor", &shown, "malformed")),
            crate::cursor::PendingCursorRead::Undecodable => Err(fault("cursor", &shown, "undecodable")),
            crate::cursor::PendingCursorRead::Io(e) => Err(fault("cursor", &shown, crate::readop::py_exc_name(&e))),
        }
    }

    /// roster.py last_seen: the newest presence beat, else the roster row's own stamp.
    fn last_seen(&self, seat: &str, row: Option<&Map<String, Value>>) -> Option<f64> {
        let key = seat_key(seat);
        let stamps: Vec<f64> = [self.store.state_path("seen", &format!(".seen.{key}")), self.store.chat_dir.join(format!(".seen.{key}"))]
            .iter()
            .filter_map(|p| {
                std::fs::symlink_metadata(p)
                    .ok()
                    .filter(|m| m.file_type().is_file())?
                    .modified()
                    .ok()
            })
            .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64()))
            .collect();
        if let Some(max) = stamps.into_iter().reduce(f64::max) {
            return Some(max);
        }
        row.and_then(|r| r.get("last_seen")).and_then(Value::as_f64)
    }

    /// Zero-row-decode variant of [`Self::consume_state`] using [`AckMap`] directly for `owed_batch`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn consume_state_meta(
        &self,
        room: &str,
        dev: u64,
        ino: u64,
        end: u64,
        tid: &str,
        scf: &str,
        ts_epoch: Option<i64>,
        recipient: &str,
        acks: &AckMap,
        memo: &mut ConsumeMemo<'_>,
        failed: bool,
        faults: &mut Vec<Fault>,
    ) -> &'static str {
        let rcf = canonical(recipient).unwrap_or_default();
        if !tid.is_empty() {
            if let Some(toks) = acks.get(tid) {
                let withdrawn_key = if scf.is_empty() {
                    "withdrawn:None".to_string()
                } else {
                    format!("withdrawn:{scf}")
                };
                if toks.contains_str(&withdrawn_key) {
                    return "acted";
                }
                let recip_acked = if rcf.is_empty() {
                    toks.contains_none() || toks.contains_str("withdrawn:None")
                } else {
                    toks.contains_str(&rcf) || toks.contains_str(&format!("withdrawn:{rcf}"))
                };
                if recip_acked {
                    return "acted";
                }
            }
        }
        if failed {
            faults.push(fault("roster", "the seat roster", "unreadable"));
            return "unknown";
        }
        let found = !rcf.is_empty() && memo.found.contains(&rcf);
        let row = (!rcf.is_empty()).then(|| memo.roster_rows.get(&rcf).copied()).flatten();
        let session = row.and_then(|r| r.get("session")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let cur_key = (room.to_string(), if rcf.is_empty() { recipient.to_string() } else { rcf.clone() });
        let cur = memo
            .cursors
            .entry(cur_key)
            .or_insert_with(|| match session.map(|s| self.cursor(room, recipient, Some(s))) {
                Some(Err(f)) => Err(f),
                Some(Ok(Some(c))) => Ok(Some(c)),
                _ => self.cursor(room, recipient, None),
            })
            .clone();
        let cur = match cur {
            Err(f) => {
                faults.push(f);
                return "unknown";
            }
            Ok(c) => c,
        };
        if !found {
            return "unresolved";
        }
        let same = cur.as_ref().is_some_and(|c| c.dev == Some(dev) && c.ino == Some(ino));
        let base = if same { cur.as_ref().map_or(0, |c| c.base) } else { 0 };
        if end <= base {
            return "baselined";
        }
        if same && end <= cur.as_ref().and_then(|c| u64::try_from(c.off).ok()).unwrap_or(0) {
            return "seen";
        }
        let seen_key = if rcf.is_empty() { recipient.to_string() } else { rcf };
        let ls = *memo.last_seen.entry(seen_key).or_insert_with(|| self.last_seen(recipient, row));
        if let (Some(ls), Some(mts)) = (ls, ts_epoch) {
            if ls as i64 > mts {
                return "seen";
            }
        }
        "sent"
    }

    /// pendingview.consume_state.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn consume_state(
        &self,
        m: &Row,
        owe: &Owe,
        recipient: &str,
        acks: &BTreeMap<(String, String), String>,
        memo: &mut ConsumeMemo<'_>,
        failed: bool,
        faults: &mut Vec<Fault>,
    ) -> String {
        let tid = get(m, "id");
        let rcf = canonical(recipient).unwrap_or_default();
        let scf = canonical(get(m, "from")).unwrap_or_default();
        if !tid.is_empty() && acks.get(&(tid.to_string(), scf)).map(String::as_str) == Some("withdrawn") {
            return "acted".into();
        }
        if !tid.is_empty() && acks.contains_key(&(tid.to_string(), rcf.clone())) {
            return "acted".into();
        }
        if failed {
            faults.push(fault("roster", "the seat roster", "unreadable"));
            return "unknown".into();
        }
        let found = !rcf.is_empty() && memo.found.contains(&rcf);
        let row = (!rcf.is_empty()).then(|| memo.roster_rows.get(&rcf).copied()).flatten();
        let session = row.and_then(|r| r.get("session")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let cur_key = (owe.room.clone(), if rcf.is_empty() { recipient.to_string() } else { rcf.clone() });
        let cur = memo
            .cursors
            .entry(cur_key)
            .or_insert_with(|| match session.map(|s| self.cursor(&owe.room, recipient, Some(s))) {
                Some(Err(f)) => Err(f),
                Some(Ok(Some(c))) => Ok(Some(c)),
                _ => self.cursor(&owe.room, recipient, None),
            })
            .clone();
        let cur = match cur {
            Err(f) => {
                faults.push(f);
                return "unknown".into();
            }
            Ok(c) => c,
        };
        if !found {
            return "unresolved".into();
        }
        let same = cur.as_ref().is_some_and(|c| c.dev == Some(owe.dev) && c.ino == Some(owe.ino));
        let base = if same { cur.as_ref().map_or(0, |c| c.base) } else { 0 };
        if owe.end <= base {
            return "baselined".into();
        }
        if same && owe.end <= cur.as_ref().and_then(|c| u64::try_from(c.off).ok()).unwrap_or(0) {
            return "seen".into();
        }
        let seen_key = if rcf.is_empty() { recipient.to_string() } else { rcf };
        let ls = *memo.last_seen.entry(seen_key).or_insert_with(|| self.last_seen(recipient, row));
        if let (Some(ls), Some(mts)) = (ls, epoch(m.get("ts"))) {
            if ls as i64 > mts {
                return "seen".into();
            }
        }
        "sent".into()
    }

    /// Single-ask owed check for `obligation:outbound`: returns `(state, fault_why)` for
    /// `(aid, target)` sent by `seat`, resolving only the slot matching `aid` instead of every
    /// historical ask `seat` ever sent (preventing 400ms+ clock stalls on active senders).
    pub fn owed_pair(&self, seat: &str, aid: &str, target: &str) -> (Option<String>, Option<String>) {
        let auth = crate::readop::AuthorizedSeat::for_seat(self.store, seat, false);
        let mut sender_names: BTreeSet<String> = auth.aliases.iter().filter_map(|a| canonical(a)).collect();
        if let Some(scf) = canonical(&auth.seat) {
            sender_names.insert(scf);
        }
        let (rows, failed) = roster::roster_checked(self.store);
        let mut faults = Vec::new();
        if failed {
            faults.push(fault("roster", "the seat roster", "unreadable"));
        }
        let mut batch = crate::owedindex::query_batch(
            self.store,
            &[crate::owedindex::Query::FromRid { names: sender_names.clone(), rid: aid }],
            &mut faults,
        );
        let owes: Vec<_> = batch
            .pop()
            .unwrap_or_default()
            .into_iter()
            .filter(|o| {
                crate::readop::dm_row_party_allowed(
                    self.store,
                    &auth.dm_lanes,
                    Some(&auth.aliases),
                    &o.room,
                    &o.row,
                    auth.read_any_lane,
                )
            })
            .collect();
        let touched_rooms: BTreeSet<String> = owes.iter().map(|o| slug(&o.room)).collect();
        crate::readop::filter_dm_faults(self.store, &mut faults, &auth.dm_lanes, &touched_rooms, auth.read_any_lane);
        let keys = roster_keys(&rows);
        let mut memo = ConsumeMemo::new(&rows);
        let no_acks = BTreeMap::new();
        let want_target = canonical(target).unwrap_or_else(|| target.to_lowercase());
        let mut state: Option<String> = None;
        let mut seen_rows = BTreeSet::new();
        let closed_melds = crate::owedindex::closed_melds(self.store, owes.iter().map(|o| o.room.as_str()).collect());
        for owe in &owes {
            let m = &owe.row;
            let room = slug(&owe.room);
            if !owe.rid.is_empty() && !seen_rows.insert((room.clone(), owe.rid.clone())) {
                continue;
            }
            if room.starts_with(crate::store::DM_PREFIX) && !truthy(m.get("dm")) {
                continue;
            }
            for (cf, shown) in recipients(m, &keys, true) {
                if sender_names.iter().any(|a| recipient_matches(&cf, a)) || !owe.to.contains(&cf) {
                    continue;
                }
                if !failed && !truthy(m.get("dm")) && !keys.contains_key(&cf) && !seat_shaped(&cf) {
                    continue;
                }
                let target_key = canonical(&shown).unwrap_or_else(|| shown.to_lowercase());
                if target_key != want_target {
                    continue;
                }
                if closed_melds.contains(owe.room.as_str()) && !is_ask(m, std::slice::from_ref(&cf)) {
                    continue;
                }
                let mut row_faults = Vec::new();
                let st = self.consume_state(m, owe, &shown, &no_acks, &mut memo, failed, &mut row_faults);
                faults.extend(row_faults.iter().cloned());
                if st != "acted" {
                    state = Some(st);
                }
            }
        }
        let mut reasons: BTreeSet<String> = BTreeSet::new();
        for f in &faults {
            reasons.insert(format!("{} {} {}", f.kind, f.r#where, f.reason));
        }
        let why = (!reasons.is_empty()).then(|| reasons.into_iter().collect::<Vec<_>>().join("; "));
        (state, why)
    }

    /// Cached projection (`pendingview.pending` over `row_cache` / `refresh_at`). Reuses only
    /// while every authority directory & setting stands unchanged and `cached_at <= now < refresh_at`.
    pub fn pending_cached(&self, cache: &ProjectionCache, seat: &str, cap: Option<usize>, now: Option<f64>) -> Shown {
        use crate::owedindex::{with_row_cache, CacheKey, Cached};
        let limit = || self.settings.usize("chat.owed_row_cache_bytes");
        let now_s = now.unwrap_or_else(|| crate::readop::now_epoch() as f64);
        let key = CacheKey::Projection(cache.id, canonical(seat).unwrap_or_default(), cap);
        let cap_bytes = limit();
        let stamp = (cap_bytes > 0).then(|| projection_stamp(self.store, self.settings));
        let hit = with_row_cache(self.store, cap_bytes, |rows| {
            let Cached::Projection(p) = rows.get(&key)? else { return None };
            (Some(&p.stamp) == stamp.as_ref() && p.cached_at <= now_s && now_s < p.shown.refresh_at)
                .then(|| p.shown.clone())
        });
        if let Ok(mut stats) = cache.stats.lock() {
            if hit.is_some() { stats.0 += 1; } else { stats.1 += 1; }
        }
        if let Some(shown) = hit { return shown; }
        // pending_at queries this same index; hold no cache lock while computing the projection.
        let shown = self.pending_at(seat, cap, now_s);
        if let Some(stamp) = stamp.filter(|s| shown.faults.is_empty() && *s == projection_stamp(self.store, self.settings)) {
            let bytes = CachedProjection::cost(&stamp, &shown);
            let current = limit();
            with_row_cache(self.store, current, |rows| {
                if bytes <= current {
                    let entry = CachedProjection { stamp, cached_at: now_s, bytes, shown: shown.clone() };
                    rows.insert(key, Cached::Projection(Box::new(entry)));
                }
            });
        }
        shown
    }

    /// pendingview._pending.
    pub fn pending(&self, seat: &str, cap: Option<usize>) -> Shown {
        self.pending_at(seat, cap, crate::readop::now_epoch() as f64)
    }

    pub fn pending_at(&self, seat: &str, cap: Option<usize>, now_f: f64) -> Shown {
        let auth = crate::readop::AuthorizedSeat::for_seat(self.store, seat, false);
        self.pending_at_authorized(&auth, cap, now_f)
    }

    pub(crate) fn pending_at_authorized(
        &self,
        auth: &crate::readop::AuthorizedSeat,
        cap: Option<usize>,
        now_f: f64,
    ) -> Shown {
        let mut sender_names: BTreeSet<String> = auth.aliases.iter().filter_map(|a| canonical(a)).collect();
        if let Some(scf) = canonical(&auth.seat) {
            sender_names.insert(scf);
        }
        let (rows, failed) = roster::roster_checked(self.store);
        let mut faults = Vec::new();
        if failed {
            faults.push(fault("roster", "the seat roster", "unreadable"));
        }
        let mut batch = crate::owedindex::query_batch(
            self.store,
            &[
                crate::owedindex::Query::From(sender_names.clone()),
                crate::owedindex::Query::To { names: sender_names.clone(), only_from_fold: Some(ASK_CLOSE) },
            ],
            &mut faults,
        );
        let closed: Vec<_> = batch
            .pop()
            .unwrap_or_default()
            .into_iter()
            .filter(|o| {
                crate::readop::dm_row_party_allowed(
                    self.store,
                    &auth.dm_lanes,
                    None,
                    &o.room,
                    &o.row,
                    auth.read_any_lane,
                )
            })
            .collect();
        let owes: Vec<_> = batch
            .pop()
            .unwrap_or_default()
            .into_iter()
            .filter(|o| {
                crate::readop::dm_row_party_allowed(
                    self.store,
                    &auth.dm_lanes,
                    Some(&auth.aliases),
                    &o.room,
                    &o.row,
                    auth.read_any_lane,
                )
            })
            .collect();
        let touched_rooms: BTreeSet<String> = owes.iter().chain(closed.iter()).map(|o| slug(&o.room)).collect();
        crate::readop::filter_dm_faults(self.store, &mut faults, &auth.dm_lanes, &touched_rooms, auth.read_any_lane);
        let keys = roster_keys(&rows);
        let mut memo = ConsumeMemo::new(&rows);
        let no_acks = BTreeMap::new();
        let mut prose = 0;
        let mut items = Vec::new();
        let mut asked_of = Vec::new();
        let mut seen_rows = BTreeSet::new();
        // A closed meeting's turns and invites wait on nobody; an [ACT] put there is work, and still does.
        let closed_melds = crate::owedindex::closed_melds(self.store, owes.iter().map(|o| o.room.as_str()).collect());
        for owe in &owes {
            let m = &owe.row;
            let room = slug(&owe.room);
            if !owe.rid.is_empty() && !seen_rows.insert((room.clone(), owe.rid.clone())) {
                continue;
            }
            if room.starts_with(crate::store::DM_PREFIX) && !truthy(m.get("dm")) {
                continue;
            }
            for (cf, shown) in recipients(m, &keys, true) {
                if sender_names.iter().any(|a| recipient_matches(&cf, a)) || !owe.to.contains(&cf) {
                    continue;
                }
                if !failed && !truthy(m.get("dm")) && !keys.contains_key(&cf) && !seat_shaped(&cf) {
                    prose += 1;
                    continue;
                }
                let asks = is_ask(m, std::slice::from_ref(&cf));
                if !asks && closed_melds.contains(owe.room.as_str()) {
                    continue;
                }
                let mut row_faults = Vec::new();
                let st = self.consume_state(m, owe, &shown, &no_acks, &mut memo, failed, &mut row_faults);
                faults.extend(row_faults.iter().cloned());
                if st == "acted" {
                    continue;
                }
                let why = (st == "unknown").then(|| match row_faults.first() {
                    Some(f) => format!("{} unreadable", f.kind),
                    None => "an input was unreadable".into(),
                });
                let asked = (st == "sent" || st == "seen") && asks;
                asked_of.push(asked);
                items.push(Item {
                    id: get(m, "id").to_string(),
                    room: room.clone(),
                    to: shown,
                    state: st,
                    ts: m.get("ts").cloned(),
                    why,
                    dm: truthy(m.get("dm")),
                    text: text_of(m).to_string(),
                    owed: false,
                    close: None,
                });
            }
        }
        let mut done = Vec::new();
        for owe in &closed {
            let m = &owe.row;
            let Some(c) = m.get("closes").and_then(Value::as_object) else { continue };
            done.push(Item {
                id: c.get("ask").map(crate::render::py_str).unwrap_or_default(),
                room: slug(&owe.room),
                to: c.get("by").map(crate::render::py_str).unwrap_or_else(|| "?".into()),
                state: "done-unchecked".into(),
                ts: m.get("ts").cloned(),
                why: None,
                dm: truthy(m.get("dm")),
                text: c.get("evidence").map(crate::render::py_str).unwrap_or_default(),
                owed: false,
                close: m.get("id").and_then(Value::as_str).map(str::to_string),
            });
        }
        let now = now_f as i64;
        let after = self.settings.int("chat.owed_ask_after_s");
        let seen_after = self.settings.int("chat.owed_ask_seen_after_s");
        let zone = crate::askdue::zone(self.settings);
        // Each recipient's newest hook edge, read once per page: the seat-activity half of "engaged".
        let mut work_edges: HashMap<String, Option<f64>> = HashMap::new();
        let mut refresh_at = f64::INFINITY;
        for (it, asked) in items.iter_mut().zip(asked_of) {
            let at = epoch(it.ts.as_ref());
            let is_asked = asked && at.is_some();
            let engaged = it.state == "seen" && is_asked && at.is_some_and(|a| {
                let key = canonical(&it.to).unwrap_or_else(|| it.to.to_lowercase());
                work_edges
                    .entry(key)
                    .or_insert_with(|| roster::seat_work_edge(self.store, &it.to, now_f))
                    .is_some_and(|e| e > a as f64)
            });
            let from = at.filter(|_| is_asked).map(|a| {
                crate::askdue::owed_from_engaged(&it.text, a, after, seen_after, &zone, engaged) as f64
            });
            it.owed = from.is_some_and(|f| now_f >= f);
            if let Some(f) = from.filter(|f| now_f < *f) {
                refresh_at = refresh_at.min(f);
            }
        }
        items.sort_by(|a, b| {
            let ka = (a.ts.is_none() || a.ts.as_ref().is_some_and(Value::is_null), a.ts.as_ref().map(crate::render::py_str).unwrap_or_default());
            let kb = (b.ts.is_none() || b.ts.as_ref().is_some_and(Value::is_null), b.ts.as_ref().map(crate::render::py_str).unwrap_or_default());
            ka.cmp(&kb)
        });
        let hide = self.settings.int("chat.pending_done_hide_after_s");
        let total_done = done.len();
        let mut fresh_done: Vec<Item> = Vec::new();
        for it in done {
            let at = epoch(it.ts.as_ref());
            if hide > 0 && at.is_some_and(|a| now_f - (a as f64) >= hide as f64) {
                continue;
            }
            if hide > 0 {
                if let Some(a) = at {
                    refresh_at = refresh_at.min((a + hide) as f64);
                }
            }
            fresh_done.push(it);
        }
        let _ = now;
        let tier = |s: &str| match s {
            "sent" | "seen" => 0,
            "baselined" | "unresolved" => 3,
            _ => 1,
        };
        items.sort_by_key(|x| tier(&x.state));
        let (low, rest): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|x| tier(&x.state) < 2);
        let done_hidden = total_done - fresh_done.len();
        let mut all: Vec<Item> = low;
        all.extend(fresh_done);
        all.extend(rest.into_iter().filter(|x| tier(&x.state) > 2));
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for it in &all {
            *counts.entry(it.state.clone()).or_default() += 1;
        }
        if done_hidden > 0 {
            counts.insert("done-unchecked".into(), total_done);
        }
        let owed = all.iter().filter(|it| it.owed).count();
        let total = all.len();
        let overflow_unresolved = match cap {
            Some(c) => (c..total).filter(|&i| all[i].state == "unresolved").collect(),
            None => Vec::new(),
        };
        let mut dedup = Vec::new();
        for f in faults {
            if !dedup.contains(&f) {
                dedup.push(f);
            }
        }
        Shown { items: all, total, counts, owed, prose, done_hidden, overflow_unresolved, faults: dedup, refresh_at }
    }

    /// pendingview.render_pending.
    pub fn render(&self, seat: &str) -> Vec<String> {
        let auth = crate::readop::AuthorizedSeat::for_seat(self.store, seat, false);
        self.render_authorized(&auth)
    }

    pub(crate) fn render_authorized(&self, auth: &crate::readop::AuthorizedSeat) -> Vec<String> {
        let seat = auth.seat.as_str();
        let shown = self.pending_at_authorized(auth, Some(50), crate::readop::now_epoch() as f64);
        let Shown { items, total, counts, owed, prose, done_hidden, overflow_unresolved, faults, .. } = shown;
        if items.is_empty() && faults.is_empty() {
            return vec!["fleet chat: nothing outbound is waiting — every addressed message you sent was answered or acked ✓".into()];
        }
        let now = crate::readop::now_epoch();
        let c = |k: &str| counts.get(k).copied().unwrap_or(0);
        let mut head = format!("{} SENT-not-SEEN, {} SEEN-not-ACTED", c("sent"), c("seen"));
        if owed > 0 {
            head += &format!(" ({owed} OWED: an [ACT] ask unanswered past its owed span, marked ●)");
        }
        if c("done-unchecked") > 0 {
            let hidden = if done_hidden > 0 { format!("; {done_hidden} older than {} not listed", fmt_age(self.settings.int("chat.pending_done_hide_after_s"))) } else { String::new() };
            head += &format!(", {} DONE-UNCHECKED (closed with evidence you have not checked{hidden})", c("done-unchecked"));
        }
        if c("unresolved") > 0 {
            head += &format!(", {} UNRESOLVED (no roster row)", c("unresolved"));
        }
        if prose > 0 {
            head += &format!(", {prose} @word(s) no seat could carry not listed");
        }
        if c("baselined") > 0 {
            head += &format!(", {} BASELINED (yours to repost)", c("baselined"));
        }
        if c("unknown") > 0 {
            head += &format!(", {} UNKNOWN (a read failed)", c("unknown"));
        }
        let listed: Vec<&Item> = items.iter().take(50).collect();
        let shown_note = if total > listed.len() {
            let dated = listed.iter().all(|it| it.ts.as_ref().is_some_and(|t| truthy(Some(t))));
            format!(" — showing {}{}; {} more not listed", listed.len(), if dated { " (unanswered first, oldest first)" } else { "" }, total - listed.len())
        } else {
            String::new()
        };
        let mut out = vec![format!(
            "fleet chat pending (as {}) — OUTBOUND: {total} addressed {} YOU SENT awaiting consume by the recipient ({head}){shown_note}. This is NOT your inbox: \u{60}fleet chat read --dm\u{60} is, your DM lane and every row addressed to you in a room. \u{60}fleet chat read --room ROOM\u{60} reads one room.",
            seat_label(seat),
            if total == 1 { "delivery" } else { "deliveries" }
        )];
        let where_of = |it: &Item| if it.dm { "dm".to_string() } else if it.room == "main" { "main".to_string() } else { format!("#{}", it.room) };
        let age_of = |it: &Item| epoch(it.ts.as_ref()).map(|s| fmt_age(now - s)).unwrap_or_else(|| "?".into());
        let short = |s: &str| s.chars().take(8).collect::<String>();
        let mut sending: BTreeMap<String, Option<String>> = BTreeMap::new();
        for it in &listed {
            let w = where_of(it);
            if it.state == "done-unchecked" {
                out.push(format!("  ✓ DONE-UNCHECKED {:<8} ← {:<14} {:<7} {:>4}  {} — check it, then \u{60}fleet chat ack {}\u{60}", short(&it.id), seat_label(&it.to), w, age_of(it), clip(&launder(&it.text), 80), it.close.clone().unwrap_or_default()));
                continue;
            }
            if it.state == "unknown" {
                let to = if it.to.is_empty() { "?".into() } else { seat_label(&it.to) };
                out.push(format!("  ⚠ UNKN  {:<8}   {:<14} {:<7}        {} — state UNKNOWN, NOT consumed", short(&it.id), to, w, it.why.clone().unwrap_or_else(|| "an input was unreadable".into())));
                continue;
            }
            let (glyph, st) = if it.owed {
                ("●", "OWED")
            } else {
                match it.state.as_str() {
                    "unresolved" => ("◌", "UNRES"),
                    "sent" => ("○", "SENT"),
                    "baselined" => ("▣", "BASED"),
                    _ => ("◐", "SEEN"),
                }
            };
            out.push(format!("  {glyph} {st:<5} {:<8} → {:<14} {:<7} {:>4}  {}", short(&it.id), seat_label(&it.to), w, age_of(it), clip(&launder(&it.text), 60)));
            if it.state == "sent" || it.state == "seen" {
                let note = sending.entry(it.to.clone()).or_insert_with(|| send_note(&it.to));
                if let Some(note) = note.as_deref() {
                    out.push(format!("      ⚠ @{} {note}", seat_label(&it.to)));
                }
            }
        }
        if !overflow_unresolved.is_empty() {
            out.push(format!("  no roster row ({} more past cap — clear with \u{60}fleet chat pending --withdraw <id>\u{60} or \u{60}--expire-older <dur>\u{60}):", overflow_unresolved.len()));
            for &i in overflow_unresolved.iter().take(50) {
                let it = &items[i];
                out.push(format!("  ◌ UNRES {:<8} → {:<14} {:<7} {:>4}  {}", short(&it.id), seat_label(&it.to), where_of(it), age_of(it), clip(&launder(&it.text), 60)));
            }
            if overflow_unresolved.len() > 50 {
                out.push(format!("    … and {} more rows to names with no roster row", overflow_unresolved.len() - 50));
            }
        }
        out.extend(fault_lines(&faults));
        let mut states: BTreeSet<&str> = BTreeSet::new();
        for it in &listed {
            states.insert(if it.owed {
                "OWED"
            } else {
                match it.state.as_str() {
                    "unknown" => "UNKN",
                    "unresolved" => "UNRES",
                    "sent" => "SENT",
                    "baselined" => "BASED",
                    "done-unchecked" => "DONE-UNCHECKED",
                    _ => "SEEN",
                }
            });
            if it.owed {
                states.insert(if it.state == "sent" { "SENT" } else { "SEEN" });
            }
        }
        if !overflow_unresolved.is_empty() {
            states.insert("UNRES");
        }
        let undated = listed.iter().copied().chain(overflow_unresolved.iter().map(|&i| &items[i])).any(|it| it.state != "unknown" && it.state != "done-unchecked" && epoch(it.ts.as_ref()).is_none());
        if undated {
            states.insert("UNDATED");
        }
        for (state, line) in LEGEND {
            if state.is_none_or(|s| states.contains(s)) {
                out.push(line.to_string());
            }
        }
        out.iter().flat_map(|l| l.split('\n').map(str::to_string).collect::<Vec<_>>()).collect()
    }
}

/// `pendingview.INVITE_TAG`.
pub const INVITE_TAG: &str = "[MELD-INVITE e:";

/// `pendingview.is_ask`: an `[ACT]` ask or obligation page (`tags::paged_ask`) of one of `names`.
pub fn is_ask(row: &Row, names: &[String]) -> bool {
    if truthy(row.get("react")) || truthy(row.get("ack")) {
        return false;
    }
    let Some(text) = row.get("text").and_then(Value::as_str) else { return false };
    let from = get(row, "from");
    if names.iter().any(|n| recipient_matches(from, n)) {
        return false;
    }
    if crate::tags::paged_ask(row) {
        if truthy(row.get("dm")) {
            let dm = crate::render::py_str(row.get("dm").unwrap_or(&Value::Null));
            if !names.iter().any(|n| recipient_matches(&dm, n)) {
                return false;
            }
        }
        return sealed_ask_of(row, names);
    }
    address::declared_act(text) && names_seat(row, text, names)
}

/// Whether the row carries a sealed `<ask of=... wants=...>` put to one of `names`.
fn sealed_ask_of(row: &Row, names: &[String]) -> bool {
    crate::tags::form(row).is_some_and(|items| {
        items.iter().any(|item| {
            item.get("tag").and_then(Value::as_str) == Some("ask")
                && item
                    .get("attrs")
                    .and_then(|a| a.get("of"))
                    .and_then(Value::as_str)
                    .is_some_and(|of| names.iter().any(|n| recipient_matches(crate::tags::bare(of), n)))
        })
    })
}

/// What follows READ FIRST where a row asks for the read. A row that gives one goes on with the tip or the verdict instead
/// ("READ FIRST AGREED ...", "READ FIRST <sha>: ...").
const READ_FIRST_ASKS: [&str; 9] = [",", "(", "please", "ask", "asked", "requested", "again", "ready", "on"];

/// The words of a read that is given, not asked for: a report, unless they name the reader's own ("your NOT AGREED").
const VERDICTS: [&str; 5] = ["agreed", "agree", "concur", "outcome", "finding"];
/// The words that say a row waits for nothing.
const NO_ANSWER: [&str; 4] = ["no reply needed", "no answer needed", "nothing needed", "no action needed"];

/// Whether the row asks for a read, a release or an answer in plain text: `[READ FIRST]` among its lead tags, a body that opens
/// with those words and goes on as an ask, a question, or a commit named in a [STANDING] row or one that `asks` (the one ask
/// heuristic). A row that opens with a verdict, or that says it needs nothing, is a report.
fn asks_for_read(text: &str, asks: &dyn Fn(&str) -> bool) -> bool {
    let lead = address::lead_tokens(text);
    if ["READ FIRST", "READ-FIRST"].iter().any(|t| address::has_tag(&lead, t)) {
        return true;
    }
    let body = text[lead.len()..].trim_start();
    if let Some(rest) = ["READ FIRST", "READ-FIRST"].iter().find_map(|t| body.strip_prefix(t)) {
        let rest = rest.trim_start();
        let word: String = rest.chars().take_while(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
        if READ_FIRST_ASKS.iter().any(|w| if word.is_empty() { rest.starts_with(w) } else { word == *w }) {
            return true;
        }
    }
    let low = body.to_lowercase();
    if address::declared_fyi(text) || low.starts_with("self-check") || NO_ANSWER.iter().any(|w| low.contains(w)) {
        return false;
    }
    let question = low.split_whitespace().any(|w| w.trim_end_matches(['"', '\'', ')', '`', '*']).strip_suffix('?').is_some_and(|w| w.ends_with(|c: char| c.is_alphanumeric() || "\"')`".contains(c))));
    question || (!gives_verdict(&low) && names_commit(&low) && (address::has_tag(&lead, "STANDING") || asks(text)))
}

/// Whether the row opens with a verdict of its writer's own, within its first words: one spoken of further on is part of an ask.
fn gives_verdict(low: &str) -> bool {
    const OPENING: usize = 8;
    let words: Vec<&str> = low.lines().next().unwrap_or("").split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).take(OPENING).collect();
    words.iter().enumerate().any(|(i, w)| VERDICTS.contains(w) && !words[i.saturating_sub(2)..i].contains(&"your"))
}

/// Whether the text names a commit: a word of 8 to 40 hex digits, letters and figures both, that is no chat row's id ("rows A
/// and B") and no part of a job's name.
fn names_commit(low: &str) -> bool {
    let mut row = false;
    low.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).any(|w| {
        let hex = (8..=40).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_hexdigit()) && w.bytes().any(|b| b.is_ascii_digit()) && w.bytes().any(|b| b.is_ascii_alphabetic());
        row = matches!(w, "row" | "rows") || (row && (hex || w == "and"));
        hex && !row
    })
}

/// Whether the row itself says it waits for an answer of one of `names`: [`is_named_ask`], a meld invite or a sealed ask.
/// By its form, never by its words: a finished report and a pointer to another room read like asks.
pub(crate) fn waits_for_answer(row: &Row, names: &[String]) -> bool {
    is_named_ask(row, names) || is_invite(row, names) || sealed_ask_of(row, names)
}

/// Whether the row is put to one of `names` and asks for a read, a release or an answer in plain text ([`asks_for_read`]).
pub(crate) fn waits_for_read(row: &Row, names: &[String], asks: &dyn Fn(&str) -> bool) -> bool {
    let text = text_of(row);
    names_seat(row, text, names) && asks_for_read(text, asks)
}

/// [`is_ask`], or an `[ASK]` that names one of `names` the same way: the asks the answer clock counts (reach.rs).
pub(crate) fn is_named_ask(row: &Row, names: &[String]) -> bool {
    let text = text_of(row);
    is_ask(row, names) || (address::has_tag(&address::lead_tokens(text), "ASK") && names_seat(row, text, names))
}

/// Whether the row is put to one of `names`: its DM, a reply to it, or a name in the row's lead. A name in its prose is not.
pub(crate) fn names_seat(row: &Row, text: &str, names: &[String]) -> bool {
    if truthy(row.get("dm")) {
        let dm = crate::render::py_str(row.get("dm").unwrap_or(&Value::Null));
        return names.iter().any(|n| recipient_matches(&dm, n));
    }
    if names.iter().any(|n| recipient_matches(get(row, "rfrom"), n)) {
        return true;
    }
    let lead = address::lead_tokens(text);
    address::addressed_tokens(&lead).iter().chain(lead_mentions(&lead).iter()).any(|t| names.iter().any(|n| recipient_matches(t.trim_end_matches('.'), n) || t.to_lowercase().starts_with(&format!("{}/", n.to_lowercase()))))
}

/// `pendingview.is_invite`: a `[MELD-INVITE e:N]` row that `@`-addresses one of `names` in its lead.
pub fn is_invite(row: &Row, names: &[String]) -> bool {
    if truthy(row.get("react")) || truthy(row.get("ack")) {
        return false;
    }
    let Some(text) = row.get("text").and_then(Value::as_str) else {
        return false;
    };
    if !text.contains(INVITE_TAG) || names.iter().any(|n| recipient_matches(get(row, "from"), n)) {
        return false;
    }
    if truthy(row.get("dm")) {
        let dm = crate::render::py_str(row.get("dm").unwrap_or(&Value::Null));
        if !names.iter().any(|n| recipient_matches(&dm, n)) {
            return false;
        }
    }
    let lead = address::lead_tokens(text);
    lead.contains(INVITE_TAG)
        && address::addressed_tokens(&lead)
            .iter()
            .chain(lead_mentions(&lead).iter())
            .any(|t| names.iter().any(|n| recipient_matches(t.trim_end_matches('.'), n)))
}

fn lead_mentions(lead: &str) -> Vec<String> {
    lead.split(|c: char| !(c.is_ascii_alphanumeric() || "@._-/".contains(c))).filter_map(|w| w.strip_prefix('@')).map(str::to_string).collect()
}

/// pendingview._fmt_age.
pub fn fmt_age(seconds: i64) -> String {
    let s = seconds.max(0);
    match s {
        0..=59 => "<1m".into(),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// pendingview.fault_lines.
pub fn fault_lines(faults: &[Fault]) -> Vec<String> {
    if faults.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!("  ⚠ THIS VIEW IS INCOMPLETE — {} input{} could not be read, so nothing below may be called absent:", faults.len(), if faults.len() != 1 { "s" } else { "" })];
    for f in faults.iter().take(5) {
        let w: String = f.r#where.chars().take(28).collect();
        out.push(format!("    {:<14} {:<28} {}", f.kind, w, f.reason));
    }
    if faults.len() > 5 {
        out.push(format!("    … and {} more unread input", faults.len() - 5));
    }
    out
}

const LEGEND: [(Option<&str>, &str); 9] = [
    (Some("DONE-UNCHECKED"), "  ✓ DONE-UNCHECKED = they acked your [ACT] ask done with the evidence shown (a row, a sha, a task); it stays here until you check that and ack the row that told you (\u{60}fleet chat ack <that id>\u{60})"),
    (Some("SENT"), "  ○ SENT = written, not past their cursor and not answered — they close it with \u{60}fleet chat ack <id> [<id> ...] done|blocked\u{60} (an [ACT] ask: one id, done with --reply ROWID, --sha SHA or --task ID)"),
    (Some("SEEN"), "  ◐ SEEN = surfaced, not answered and not acted — they close it the same way, \u{60}fleet chat ack <id> done|blocked\u{60}"),
    (None, "  an answered row leaves this list (a reply to it, or a later row of theirs naming you): your inbox (\u{60}fleet chat read --dm\u{60}) lists the answer; you can clear your own outbound rows with \u{60}fleet chat pending --withdraw <id>\u{60} or \u{60}--expire-older <dur>\u{60}"),
    (Some("OWED"), "  ● OWED = an [ACT] ask SEEN or SENT with no answer from them (no reply, no post naming you, no ack) past chat.owed_ask_after_s — or past chat.owed_ask_seen_after_s when they have seen it and worked since (a due or soft phrase the ask names still governs); counted in its state above and marked among them. An ask posted after their first owed-ask scan is also said to them again at their next tool boundary; an earlier one is listed here only"),
    (Some("UNRES"), "  ◌ UNRES = no roster row answers that @name — retired, a typo, or a live seat that has not joined; clear with \u{60}fleet chat pending --withdraw <id>\u{60} or \u{60}fleet chat pending --expire-older <dur>\u{60}"),
    (Some("BASED"), "  ▣ BASED = posted BEFORE they joined, so deliver skipped it and never reaches back; they cannot ack a row nobody showed them. THIS ONE IS YOURS — repost, re-address, or \u{60}fleet chat pending --withdraw <id>\u{60}"),
    (Some("UNKN"), "  ⚠ UNKN = a read failed, so this row's state was never measured; the line names which input"),
    (Some("UNDATED"), "  age ? = the row carries NO timestamp — undated, not new"),
];

/// ack.py parse_withdraw_duration: positive seconds for `30m`, `24h`, `4d`, `1w`.
pub fn parse_withdraw_duration(spec: &str) -> Option<f64> {
    let s = spec.trim().to_lowercase();
    let unit = match s.chars().last()? {
        's' => 1.0,
        'm' => 60.0,
        'h' => 3600.0,
        'd' => 86400.0,
        'w' => 604800.0,
        _ => return None,
    };
    let num = &s[..s.len() - 1];
    let (int, frac) = num.split_once('.').map_or((num, None), |(a, b)| (a, Some(b)));
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) || frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let secs = num.parse::<f64>().ok()? * unit;
    (secs > 0.0).then_some(secs)
}

/// One act on rows of one room, as ack.py _record writes it. `evidence` keeps the caller's CLI
/// flag order (Python's insertion-ordered dict), never sorted.
pub struct Act<'a> {
    pub seat: &'a str,
    pub keys: &'a [String],
    pub state: &'a str,
    pub session: Option<&'a str>,
    pub note: Option<&'a str>,
    pub evidence: Option<&'a [(String, String)]>,
}

pub fn encode(act: &Act<'_>) -> std::io::Result<Vec<u8>> {
    use fleetd_infra::pyjson::PyJson;
    let Act { seat, keys, state, session, note, evidence } = *act;
    let mut pairs: Vec<(String, PyJson)> = Vec::new();
    if let Some(ev) = evidence.filter(|e| !e.is_empty()) {
        pairs.push((
            "evidence".to_string(),
            PyJson::Object(ev.iter().map(|(k, v)| (k.clone(), PyJson::str(v))).collect()),
        ));
    }
    if let Some(n) = note.filter(|n| !n.is_empty()) {
        pairs.push(("note".to_string(), PyJson::str(n)));
    }
    pairs.push(("row".to_string(), PyJson::str(&keys[0])));
    if keys.len() > 1 {
        pairs.push((
            "rows".to_string(),
            PyJson::Array(keys.iter().map(|k| PyJson::str(k)).collect()),
        ));
    }
    pairs.push(("seat".to_string(), PyJson::str(seat)));
    if let Some(s) = session.filter(|s| !s.is_empty()) {
        pairs.push(("session".to_string(), PyJson::str(&slug(s).chars().take(8).collect::<String>())));
    }
    pairs.push(("state".to_string(), PyJson::str(state)));
    pairs.push(("ts".to_string(), PyJson::str(&crate::store::now_ts())));
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut line = fleetd_infra::pyjson::dumps_utf8(&PyJson::Object(pairs)).into_bytes();
    line.push(b'\n');
    Ok(line)
}

/// The one lock of a room's ack file: [`record`] appends under it and [`trim_acks`] rewrites under it, so neither loses
/// the other's write. The lock is on the file's own inode and is granted only while the path still names it.
fn ack_lock(store: &ChatStore, path: &std::path::Path) -> std::io::Result<fleetd_infra::fs::LockGuard> {
    let settings = store.settings();
    let wait = fleetd_infra::time::safe_duration_secs(settings.number("chat.shared_lock_wait_s").max(0.0));
    let poll = std::time::Duration::from_millis(settings.int("chat.lock_poll_ms").max(1) as u64);
    fleetd_infra::fs::LockGuard::exclusive_until(path, std::time::Instant::now() + wait, poll)
}

/// The one rewrite of a room's ack file: drop the records whose rows all left the room (`gone`) -> how many. Every other
/// line stays byte for byte, a kind this binary does not know and a line that does not parse included.
pub(crate) fn trim_acks(store: &ChatStore, room: &str, gone: &BTreeSet<String>) -> crate::error::Result<usize> {
    let path = store.ack_path(room);
    if gone.is_empty() || matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(0);
    }
    let _lock = ack_lock(store, &path)?;
    let bytes = fleetd_infra::fs::read_regular(&path)?;
    let left = |line: &&[u8]| {
        let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(line) else { return true };
        let rows = ack_rows(&rec);
        rows.is_empty() || !rows.iter().all(|r| gone.contains(*r))
    };
    let mut out = Vec::with_capacity(bytes.len());
    let mut dropped = 0usize;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if left(&line) {
            out.extend_from_slice(line);
        } else {
            dropped += 1;
        }
    }
    if dropped > 0 {
        crate::store::atomic_write(&path, &out)?;
    }
    Ok(dropped)
}

/// The rows one ack record answers: its `rows`, else its `row`.
fn ack_rows(rec: &Map<String, Value>) -> Vec<&str> {
    match rec.get("rows").and_then(Value::as_array) {
        Some(rows) if !rows.is_empty() => rows.iter().filter_map(Value::as_str).collect(),
        _ => rec.get("row").and_then(Value::as_str).into_iter().collect(),
    }
}

/// ack.py _record: one ack-state record per act.
pub fn record(store: &ChatStore, room: &str, act: &Act<'_>) -> std::io::Result<()> {
    use std::io::Write;
    let path = store.ack_path(room);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let line = encode(act)?;
    let _lock = ack_lock(store, &path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    let mut fh = fleetd_infra::fs::open_no_follow(&path, &mut opts, true)?;
    if !fh.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ack state is not a regular file",
        ));
    }
    fh.write_all(&line)
}

impl Pending<'_> {
    fn withdraw_room(&self, room: &str, targets: &[String], seat: &str, session: Option<&str>) -> Result<(Vec<String>, Vec<String>), String> {
        let (_, meta, f) = ack_map_and_meta_shared(self.store, room);
        if let Some(f) = f {
            return Err(format!("the withdraw in #{room} was not recorded ({f}); nothing in that room was withdrawn, retry"));
        }
        let aliases = roster::aliases_for(self.store, seat);
        let already_set = meta.withdrawn_by_aliases(&aliases);
        let (already, fresh): (Vec<String>, Vec<String>) = targets.iter().cloned().partition(|t| already_set.contains(t));
        if !fresh.is_empty() {
            record(self.store, room, &Act { seat, keys: &fresh, state: "withdrawn", session, note: None, evidence: None }).map_err(|e| {
                format!("the withdraw of {} in #{room} was not recorded (ack state unwritable ({})); nothing in that room was withdrawn, retry", fresh[0].chars().take(8).collect::<String>(), crate::readop::py_exc_name(&e))
            })?;
        }
        Ok((fresh, already))
    }

    /// ack.py render_withdraw.
    pub fn render_withdraw(&self, target: &str, seat: &str, session: Option<&str>) -> (Vec<String>, Vec<String>, i64) {
        let tid = target.trim();
        if tid.is_empty() {
            return (Vec::new(), vec!["fleet chat: --withdraw needs a message id (fleet chat pending shows ids)".into()], 2);
        }
        let fail = |e: String| (Vec::new(), vec![format!("fleet chat: {e} — nothing was withdrawn")], 1);
        let (rid, room) = match crate::locate::locate_rows(self.store, &[tid.to_string()], "withdraw").into_iter().next() {
            Some(Ok(found)) => found,
            Some(Err(e)) => return fail(e),
            None => return fail("--withdraw needs a message id (fleet chat pending shows ids)".into()),
        };
        let Some(m) = crate::span_index::find_first_obj_by_id_path(
            &self.store.room_key_path(&slug(&room)),
            &rid,
        )
        .ok()
        .flatten() else {
            return fail(format!("no message matches id {} (fleet chat read)", crate::render::py_repr(&json!(tid))));
        };
        let aliases = roster::aliases_for(self.store, seat);
        let is_sender = crate::readop::is_dm_sender(&aliases, &m);
        if slug(&room).starts_with(crate::store::DM_PREFIX) && !is_sender {
            let my_lanes = crate::readop::own_dm_lanes(self.store, seat);
            if !crate::readop::dm_lane_allowed_for(self.store, &my_lanes, &room) {
                return fail(format!(
                    "{} is in a private DM lane — only the sender can withdraw an outbound row",
                    rid.chars().take(8).collect::<String>()
                ));
            }
        }
        if truthy(m.get("ack")) || truthy(m.get("react")) || truthy(m.get("ambient")) {
            return fail(format!("{} is not an outbound addressed message — nothing to withdraw", rid.chars().take(8).collect::<String>()));
        }
        if !is_sender {
            return fail(format!("{} was sent by {}, not you ({}) — only the sender can withdraw an outbound row", rid.chars().take(8).collect::<String>(), seat_label(if get(&m, "from").is_empty() { "?" } else { get(&m, "from") }), seat_label(seat)));
        }
        let lock = match self.store.room_lock(&room) {
            Ok(l) => l,
            Err(e) => return fail(format!("the withdraw in #{room} was not recorded (the room stayed locked: {e}); retry")),
        };
        let eff_session = session.filter(|_| !crate::delivery::delegate_marked(self.settings, self.store, session));
        let res = self.withdraw_room(&room, std::slice::from_ref(&rid), seat, eff_session);
        drop(lock);
        let (written, _) = match res {
            Ok(r) => r,
            Err(e) => return fail(e),
        };
        let rid8: String = rid.chars().take(8).collect();
        let w = if truthy(m.get("dm")) { "dm".to_string() } else if room == "main" { "main".into() } else { format!("#{room}") };
        if written.is_empty() {
            return (vec![format!("fleet chat: {rid8} in {w} was already withdrawn")], Vec::new(), 0);
        }
        (vec![format!("fleet chat: withdrew {rid8} in {w} — original row preserved in ledger; leaves \u{60}fleet chat pending\u{60}")], Vec::new(), 0)
    }

    /// ack.py render_expire_older.
    pub fn render_expire_older(&self, spec: &str, seat: &str, session: Option<&str>) -> (Vec<String>, Vec<String>, i64) {
        let Some(secs) = parse_withdraw_duration(spec) else {
            return (Vec::new(), vec![format!("fleet chat: --expire-older needs a positive duration like 30m, 24h, or 4d (got {})", crate::render::py_repr(&json!(spec)))], 2);
        };
        let now = crate::readop::now_epoch() as f64;
        let shown = self.pending(seat, None);
        let mut by_room: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for it in &shown.items {
            if it.state == "done-unchecked" || it.id.is_empty() || it.room.is_empty() {
                continue;
            }
            let Some(stamp) = epoch(it.ts.as_ref()) else { continue };
            if now - (stamp as f64) < secs {
                continue;
            }
            let ids = by_room.entry(it.room.clone()).or_default();
            if !ids.contains(&it.id) {
                ids.push(it.id.clone());
            }
        }
        let eff_session = session.filter(|_| !crate::delivery::delegate_marked(self.settings, self.store, session));
        let mut written = Vec::new();
        for (room, ids) in &by_room {
            let lock = match self.store.room_lock(room) {
                Ok(l) => l,
                Err(e) => return (Vec::new(), vec![format!("fleet chat: the withdraw in #{room} was not recorded (the room stayed locked: {e}); retry")], 1),
            };
            let res = self.withdraw_room(room, ids, seat, eff_session);
            drop(lock);
            match res {
                Ok((w, _)) => written.extend(w),
                Err(e) => return (Vec::new(), vec![format!("fleet chat: {e}")], 1),
            }
        }
        let notes = fault_lines(&shown.faults);
        if written.is_empty() {
            return (vec![format!("fleet chat: no outbound pending rows older than {} to withdraw", spec.trim())], notes, 0);
        }
        let list = written.iter().take(20).map(|r| r.chars().take(8).collect::<String>()).collect::<Vec<_>>().join(", ");
        let more = if written.len() > 20 { format!(" (+{} more)", written.len() - 20) } else { String::new() };
        (vec![format!("fleet chat: withdrew {} outbound pending row{} older than {} ({list}{more}) — original rows preserved in ledger", written.len(), if written.len() == 1 { "" } else { "s" }, spec.trim())], notes, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owed_pairs_of(shown: &Shown) -> (BTreeMap<(String, String), String>, Option<String>) {
        let mut pairs = BTreeMap::new();
        for it in &shown.items {
            if it.state == "done-unchecked" {
                continue;
            }
            let target = canonical(&it.to).unwrap_or_else(|| it.to.to_lowercase());
            pairs.insert((it.id.clone(), target), it.state.clone());
        }
        let mut reasons: BTreeSet<String> = BTreeSet::new();
        for f in &shown.faults {
            reasons.insert(format!("{} {} {}", f.kind, f.r#where, f.reason));
        }
        let why = (!reasons.is_empty()).then(|| reasons.into_iter().collect::<Vec<_>>().join("; "));
        (pairs, why)
    }

    fn write_ack_rows(store: &ChatStore, room: &str, count: usize) -> std::path::PathBuf {
        let path = store.ack_path(room);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::with_capacity(count * 128);
        for i in 0..count {
            let line = json!({
                "row": format!("{room}-{i:08x}"),
                "seat": "seat-a",
                "state": "done",
                "ts": "2026-12-07T00:00:00Z",
                "note": format!("ack-note-{i:04}"),
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn a_trim_loses_no_record_written_before_or_during_it() {
        let rand = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap());
        let root = std::env::temp_dir().join(format!("pending-ack-trim-{rand}"));
        std::fs::create_dir_all(&root).unwrap();
        let store = ChatStore::new(&root, &root);
        let say = |row: String, state: &str| {
            record(&store, "room", &Act { seat: "a", keys: &[row], state, session: None, note: None, evidence: None }).unwrap();
        };
        say("before-done".into(), "done");
        say("before-withdrawn".into(), "withdrawn");
        let gone = BTreeSet::from(["gone".to_string()]);
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                for i in 0..300 {
                    say(format!("during-done-{i}"), "done");
                    say(format!("during-withdrawn-{i}"), "withdrawn");
                }
            });
            // Every round has a record to drop, so every round rewrites the file.
            let mut rounds = 0;
            while !writer.is_finished() || rounds < 50 {
                say("gone".into(), "done");
                assert!(trim_acks(&store, "room", &gone).unwrap() >= 1);
                rounds += 1;
            }
        });
        let body = std::fs::read_to_string(store.ack_path("room")).unwrap();
        let rows: BTreeSet<String> = body.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["row"].as_str().unwrap().to_string()).collect();
        assert_eq!(rows.len(), 602, "lost {} records", 602usize.saturating_sub(rows.len()));
        assert!(!rows.contains("gone"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn durations_and_ages_parse_and_format() {
        assert_eq!(parse_withdraw_duration("30m"), Some(1800.0));
        assert_eq!(parse_withdraw_duration("1.5h"), Some(5400.0));
        assert_eq!(parse_withdraw_duration("0d"), None);
        assert_eq!(parse_withdraw_duration("4x"), None);
        assert_eq!((fmt_age(5), fmt_age(120), fmt_age(7200), fmt_age(200000)), ("<1m".into(), "2m".into(), "2h".into(), "2d".into()));
        assert!(seat_shaped("seat-a") && seat_shaped("gpt5") && !seat_shaped("tokens") && !seat_shaped("gmail.com"));
    }

    #[test]
    fn a_reply_or_a_later_row_naming_the_sender_answers_an_ask() {
        let row = |v: Value| v.as_object().cloned().unwrap();
        let mut said = Said::default();
        let place = ("ops".to_string(), 1, 1);
        said.add(&row(json!({"from": "b", "reply_to": "aaaaaaaaaaaa", "text": "x"})), &place, 50);
        assert!(said.answered("b", "aaaaaaaaaaaa", "a", &place, 10, None));
        said.add(&row(json!({"from": "c", "text": "done @a"})), &place, 80);
        assert!(said.answered("c", "bbbbbbbbbbbb", "a", &place, 70, None));
        assert!(!said.answered("c", "bbbbbbbbbbbb", "a", &place, 90, None), "a naming row before the ask answers nothing");
    }

    #[test]
    fn a_sealed_verdict_tags_re_answers_the_row_it_names() {
        let row = |v: Value| v.as_object().cloned().unwrap();
        let verdict = row(json!({"from": "seat-a", "id": "verdict1", "text": "<verdict re=\"askrow00001\" is=\"answer\">done</verdict>",
            "tagged": [{"tag": "verdict", "attrs": {"re": "askrow00001", "is": "answer"}}]}));
        let (ids, named) = answer_of(&verdict);
        assert!(ids.contains("askrow00001"), "a verdict tag's re= answers that row: {ids:?}");
        assert!(named.is_empty());
        assert!(crate::tags::answer_ids(None).is_empty());
        assert!(crate::tags::answer_ids(Some(&json!([{"tag": "say", "attrs": {"re": "x"}}]))).is_empty());
        assert!(crate::tags::answer_ids(Some(&json!([{"tag": "verdict", "attrs": {}}]))).is_empty());
    }

    #[test]
    fn ack_acts_settled_and_concurrent_reads_do_not_reread_whole_file() {
        use std::sync::Barrier;
        use std::time::Duration;

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .and_then(|v| v.trim().parse().ok())
                .expect("rchar line")
        };

        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-speed-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/ack")).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);

        let ack_path = store.ack_path("room");
        let mut body = String::with_capacity(550_000);
        for i in 0..3_000u64 {
            let rid = format!("{:016x}", 0x1000_0000_0000_0000u64 + i);
            let line = json!({
                "note": format!("done-step-padding-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"),
                "row": rid,
                "seat": "seat-a",
                "state": "done",
                "ts": "2026-12-07T00:00:00Z",
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        assert!(body.len() > 450_000, "fixture ack file len={}", body.len());
        std::fs::write(&ack_path, &body).unwrap();

        // Shift thread-local clock past statkey's 2s racy window without sleeping.
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        // Warm the tail cache and prove zero-clone Arc sharing on settled steady state.
        let (warm, fault) = ack_acts_shared(&store, "room");
        assert!(fault.is_none());
        assert_eq!(warm.len(), 3_000);
        let (warm2, fault2) = ack_acts_shared(&store, "room");
        assert!(fault2.is_none());
        assert!(Arc::ptr_eq(&warm, &warm2), "settled ack_acts_shared must reuse the same Arc without cloning");
        let (map1, mf1) = ack_map_shared(&store, "room");
        let (map2, mf2) = ack_map_shared(&store, "room");
        assert!(mf1.is_none() && mf2.is_none());
        assert_eq!(map1.len(), 3_000);
        assert!(Arc::ptr_eq(&map1, &map2), "settled ack_map_shared must reuse the same Arc without recomputing");

        // Concurrent readers must NEVER evict the cached tail and trigger whole-file re-reads.
        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let b = Arc::clone(&barrier);
            let r = root.clone();
            handles.push(std::thread::spawn(move || {
                let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
                let s = ChatStore::new(&r, &r);
                b.wait();
                let before = rchar();
                for _ in 0..20 {
                    let (acts, err) = ack_acts_shared(&s, "room");
                    assert!(err.is_none());
                    assert_eq!(acts.len(), 3_000);
                }
                rchar().saturating_sub(before)
            }));
        }
        let total_rchar: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert!(
            total_rchar < 16_384,
            "8 concurrent threads x 20 ack_acts on settled 500 KB file read {total_rchar} bytes (expected < 16 KB; remove-on-read thrashing re-reads multi-MB)"
        );

        // Incremental append must read O(change) bytes and surface immediately.
        let b0 = rchar();
        record(
            &store,
            "room",
            &Act {
                seat: "seat-b",
                keys: &["ffffffff00000001".to_string()],
                state: "done",
                session: None,
                note: None,
                evidence: None,
            },
        )
        .unwrap();
        let (after_append, fault) = ack_acts_shared(&store, "room");
        let delta_append = rchar().saturating_sub(b0);
        assert!(fault.is_none());
        assert_eq!(after_append.len(), 3_001);
        assert!(
            delta_append < 32_768,
            "incremental ack append read {delta_append} bytes (expected < 32 KB)"
        );

        // Atomic replace (rotation) invalidates immediately.
        let tmp = ack_path.with_extension("jsonl.tmp");
        std::fs::write(
            &tmp,
            "{\"row\":\"aaaa000011112222\",\"seat\":\"seat-c\",\"state\":\"done\"}\n",
        )
        .unwrap();
        std::fs::rename(&tmp, &ack_path).unwrap();
        let (after_rot, fault) = ack_acts_shared(&store, "room");
        assert!(fault.is_none());
        assert_eq!(after_rot.len(), 1);
        assert_eq!(after_rot[0].get("from").and_then(Value::as_str), Some("seat-c"));

        // Deletion returns empty immediately (no stale cache).
        std::fs::remove_file(&ack_path).unwrap();
        let (after_del, fault) = ack_acts_shared(&store, "room");
        assert!(fault.is_none());
        assert!(after_del.is_empty());

        // Live global census must expose explicit file + byte bounds (never UNBOUNDED).
        let live = census().into_iter().next().expect("chat.pending.ack_tails reading");
        assert_eq!(live.owner, "chat.pending.ack_tails");
        assert_ne!(live.bound_kind, fleetd_infra::heap::UNBOUNDED);
        assert!(live.bound.is_some_and(|b| b > 0), "{live:?}");
        assert!(live.bound_bytes.is_some_and(|b| b > 0), "{live:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_tails_bounded_by_hold_bytes_evicts_lru_and_reports_explicit_census_bounds() {
        let tails = AckTails::default();
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-bytes-bound-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = ChatStore::new(&root, &root);

        // Measure one 200-row room's exact accounted heap size first, then set a tight 2.5-room byte budget.
        let p0 = write_ack_rows(&store, "r0", 200);
        let (acts0, _, _, f0) = ack_state_in(&tails, &store, "r0", false, false);
        assert!(f0.is_none() && acts0.len() == 200);
        let one_room_bytes = tails
            .lock()
            .unwrap()
            .lru
            .peek(&p0)
            .expect("r0 cached")
            .accounted_bytes;
        assert!(one_room_bytes > 50_000, "unexpectedly small accounted_bytes={one_room_bytes}");

        let budget = one_room_bytes * 2 + one_room_bytes / 2;
        std::fs::write(
            root.join("settings.json"),
            json!({"chat.ack_tails_max": 32, "chat.ack_tails_hold_bytes": budget}).to_string(),
        )
        .unwrap();

        // Populate 6 rooms under the 2.5-room byte budget: total must NEVER exceed budget.
        let mut paths = vec![p0];
        for i in 1..6 {
            let room = format!("r{i}");
            paths.push(write_ack_rows(&store, &room, 200));
            let (acts, _, _, fault) = ack_state_in(&tails, &store, &room, false, false);
            assert!(fault.is_none());
            assert_eq!(acts.len(), 200);
            let r = census_in(&tails, 32, budget);
            assert_eq!(r.owner, "chat.pending.ack_tails");
            assert_ne!(r.bound_kind, fleetd_infra::heap::UNBOUNDED);
            assert_eq!(r.bound, Some(32));
            assert_eq!(r.bound_bytes, Some(budget));
            assert!(
                r.bytes.unwrap_or(u64::MAX) <= budget,
                "ack_tails exceeded chat.ack_tails_hold_bytes: {:?} > {budget}",
                r.bytes
            );
            assert!(r.entries <= 2, "expected at most 2 rooms within 2.5x budget, got {}", r.entries);
        }
        // Only the two most recently read rooms (r4, r5) should remain cached; older r0..r3 evicted LRU.
        {
            let cache = tails.lock().unwrap();
            assert!(cache.lru.peek(&paths[4]).is_some() && cache.lru.peek(&paths[5]).is_some());
            assert!(cache.lru.peek(&paths[0]).is_none() && cache.lru.peek(&paths[1]).is_none());
        }

        // An oversized room (> budget) must return 100% of its rows without being cached or evicting hot r4/r5.
        let big_path = write_ack_rows(&store, "giant", 800);
        let (giant_acts, _, _, giant_fault) = ack_state_in(&tails, &store, "giant", false, false);
        assert!(giant_fault.is_none());
        assert_eq!(giant_acts.len(), 800);
        {
            let cache = tails.lock().unwrap();
            assert!(cache.lru.peek(&big_path).is_none(), "oversized room must not be cached");
            assert!(
                cache.lru.peek(&paths[4]).is_some() && cache.lru.peek(&paths[5]).is_some(),
                "oversized room must not evict hot rooms"
            );
            assert!(cache.total_bytes <= budget);
        }

        // Re-reading an evicted cold room (r0) returns 100% of its ack rows (no resurrected unacked rows).
        let (_, r0_map, _, r0_fault) = ack_state_in(&tails, &store, "r0", true, false);
        assert!(r0_fault.is_none());
        assert_eq!(r0_map.len(), 200);
        assert!(r0_map.contains_key("r0-00000000"));
        assert!(r0_map.contains_key("r0-000000c7"));

        // Dynamic rollback to chat.ack_tails_hold_bytes = 0 clears cache immediately while preserving correctness.
        std::fs::write(
            root.join("settings.json"),
            json!({"chat.ack_tails_max": 32, "chat.ack_tails_hold_bytes": 0}).to_string(),
        )
        .unwrap();
        let (r5_acts, _, _, r5_fault) = ack_state_in(&tails, &store, "r5", false, false);
        assert!(r5_fault.is_none());
        assert_eq!(r5_acts.len(), 200);
        let r = census_in(&tails, 32, 0);
        assert_eq!(r.entries, 0);
        assert_eq!(r.bytes, Some(0));
        assert_eq!(r.bound_bytes, Some(0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_tails_idle_ttl_reaps_cold_rooms_and_preserves_ack_correctness() {
        let tails = AckTails::default();
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-ttl-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);

        let cold_path = write_ack_rows(&store, "cold", 50);
        let hot_path = write_ack_rows(&store, "hot", 50);
        assert_eq!(ack_state_in(&tails, &store, "cold", false, false).0.len(), 50);
        assert_eq!(ack_state_in(&tails, &store, "hot", false, false).0.len(), 50);

        // Backdate `cold` past ACK_TAILS_IDLE_TTL (keeping LRU order: cold is oldest, hot is newest).
        {
            let mut cache = tails.lock().unwrap();
            let now = std::time::Instant::now();
            if let Some(old_ts) = now.checked_sub(ACK_TAILS_IDLE_TTL + std::time::Duration::from_secs(60)) {
                let cold_entry = cache
                    .lru
                    .peek(&cold_path)
                    .map(|e| (Arc::clone(&e.snap), e.accounted_bytes))
                    .expect("cold cached");
                let hot_entry = cache
                    .lru
                    .peek(&hot_path)
                    .map(|e| (Arc::clone(&e.snap), e.accounted_bytes))
                    .expect("hot cached");
                *cache = AckTailCache::default();
                cache.lru.insert(
                    cold_path.clone(),
                    AckTailEntry { snap: cold_entry.0, accounted_bytes: cold_entry.1, last_access: old_ts },
                    DEFAULT_ACK_TAILS_MAX,
                );
                cache.total_bytes += cold_entry.1;
                cache.lru.insert(
                    hot_path.clone(),
                    AckTailEntry { snap: hot_entry.0, accounted_bytes: hot_entry.1, last_access: now },
                    DEFAULT_ACK_TAILS_MAX,
                );
                cache.total_bytes += hot_entry.1;
            } else {
                // System uptime < 11 minutes: test evict_expired directly with synthetic future timestamp.
                cache.evict_expired(now + ACK_TAILS_IDLE_TTL + std::time::Duration::from_secs(1), ACK_TAILS_IDLE_TTL);
                assert_eq!(cache.lru.len(), 0);
                assert_eq!(cache.total_bytes, 0);
                let _ = std::fs::remove_dir_all(&root);
                return;
            }
        }

        // Census must reap `cold` non-blockingly while keeping `hot` resident.
        let r = census_in(&tails, DEFAULT_ACK_TAILS_MAX, DEFAULT_ACK_TAILS_HOLD_BYTES);
        assert_eq!(r.entries, 1, "census must reap idle cold room and retain hot room: {r:?}");
        {
            let cache = tails.lock().unwrap();
            assert!(cache.lru.peek(&cold_path).is_none());
            assert!(cache.lru.peek(&hot_path).is_some());
        }

        // Subsequent read on evicted `cold` seamlessly reloads 100% of acks from disk.
        let (_, reloaded_map, _, fault) = ack_state_in(&tails, &store, "cold", true, false);
        assert!(fault.is_none());
        assert_eq!(reloaded_map.len(), 50);
        assert!(reloaded_map.contains_key("cold-00000000"));
        assert!(reloaded_map.contains_key("cold-00000031"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ack_tails_lazy_by_row_upgrades_and_shrinks_capacity_on_append() {
        let tails = AckTails::default();
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-lazy-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);

        let path = write_ack_rows(&store, "lazy", 100);
        let (acts1, _, _, f1) = ack_state_in(&tails, &store, "lazy", false, false);
        assert!(f1.is_none() && acts1.len() == 100);
        let bytes_without_map = {
            let cache = tails.lock().unwrap();
            let entry = cache.lru.peek(&path).expect("lazy cached");
            assert!(entry.snap.by_row.is_none(), "ack_acts_shared must not eagerly allocate AckMap");
            entry.accounted_bytes
        };

        // First ack_map_shared upgrades cached snapshot in place without losing acts Arc sharing.
        let (_, map1, _, mf1) = ack_state_in(&tails, &store, "lazy", true, false);
        assert!(mf1.is_none() && map1.len() == 100);
        let (_, map2, _, mf2) = ack_state_in(&tails, &store, "lazy", true, false);
        assert!(mf2.is_none());
        assert!(Arc::ptr_eq(&map1, &map2), "subsequent ack_map_shared must reuse upgraded Arc");
        let bytes_with_map = {
            let cache = tails.lock().unwrap();
            let entry = cache.lru.peek(&path).expect("lazy cached");
            assert!(entry.snap.by_row.is_some());
            entry.accounted_bytes
        };
        assert!(bytes_with_map > bytes_without_map);

        // Appending 1 ack must update both acts and by_row without 2x Vec capacity bloat.
        record(
            &store,
            "lazy",
            &Act {
                seat: "seat-z",
                keys: &["deadbeef0001".to_string()],
                state: "done",
                session: None,
                note: None,
                evidence: None,
            },
        )
        .unwrap();
        let (acts_after, _, _, fa) = ack_state_in(&tails, &store, "lazy", false, false);
        assert!(fa.is_none() && acts_after.len() == 101);
        assert_eq!(acts_after.capacity(), acts_after.len(), "acts Vec must shrink_to_fit after append");
        let (_, map_after, _, fm) = ack_state_in(&tails, &store, "lazy", true, false);
        assert!(fm.is_none() && map_after.len() == 101);
        assert!(map_after.contains_key("deadbeef0001"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A bare chat dir with catalog-default settings for tests that only need rows + a roster; callers
    /// build `Pending { store: &store, settings: &settings }` over the pair.
    fn pending_fixture(tag: &str) -> (std::path::PathBuf, ChatStore, Settings) {
        let root = std::env::temp_dir().join(format!("pending-{tag}-{}", crate::cursor::now_ns()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&root);
        (root, store, settings)
    }

    /// The owed reader the outbound remedy binds (fleetd-front `outbound`) must not re-run the owed
    /// index's catch-up (room listing + per-room metadata + alias map + changed-room re-read) while
    /// the authority stands unchanged: N owed reads with one [`ProjectionCache`] catch up once, and
    /// the uncached reader catches up on every read.
    #[test]
    fn owed_pairs_cached_catches_up_the_owed_index_once_while_the_authority_stands_unchanged() {
        let (root, store, settings) = pending_fixture("owed-once");
        let view = Pending { store: &store, settings: &settings };

        // One room, one sender row: an `[ACT]` ask from `sender` to `recipient-seat`, stamped 2 h
        // ago, so it reads owed (`chat.owed_ask_after_s` default 1800) and never nears `refresh_at`.
        let ts = crate::store::format_unix_ts(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 7200,
        );
        let row = json!({"id": "123456abcdef", "from": "sender", "ts": ts, "text": "@recipient-seat [ACT] answer me"});
        let path = store.room_path("room");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{row}\n")).unwrap();
        std::fs::write(
            store.chat_dir.join(".roster.json"),
            r#"{"sender": {}, "recipient-seat": {}}"#,
        )
        .unwrap();

        // Settle the room file's mtime/ctime past the 2 s racy window (settled stamps gate the
        // cached projection) by shifting the test clock forward.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let catch_ups = || crate::owedindex::CATCH_UP_CALLS.with(std::cell::Cell::get);
        let n = 8usize;

        // (1) The cached reader: one cold call catches up once; every further read is a hit.
        let cache = ProjectionCache::new();
        let first = owed_pairs_of(&view.pending_cached(&cache, "sender", None, None));
        let after_first = catch_ups();
        let cached = (0..n).map(|_| owed_pairs_of(&view.pending_cached(&cache, "sender", None, None))).collect::<Vec<_>>();
        assert_eq!(catch_ups(), after_first, "cached owed reads re-ran catch_up while the authority stood unchanged");
        assert_eq!(after_first, 1, "the first cached owed read must catch up the owed index once");
        assert!(cached.iter().all(|p| *p == first), "cached owed reads must return the same pairs");
        assert_eq!(first.1, None, "the fixture must read without faults");
        assert_eq!(first.0.len(), 1, "one owed pair expected, got {:?}", first.0);
        assert_eq!(first.0.keys().next().map(|k| k.0.clone()), Some("123456abcdef".to_string()));

        // (2) A write past the authority changes the stamp: the next read recomputes (catches up).
        let row2 = json!({"id": "abcdef123456", "from": "sender", "ts": ts, "text": "@recipient-seat [ACT] second"});
        std::fs::write(&path, format!("{row}\n{row2}\n")).unwrap();
        let after_append = catch_ups();
        let grown = owed_pairs_of(&view.pending_cached(&cache, "sender", None, None));
        assert!(catch_ups() > after_append, "an authority change must recompute the cached projection");
        assert_eq!(grown.0.len(), 2, "the appended row must show, got {:?}", grown.0);
        assert_eq!(grown.1, None);

        // (3) The uncached reader catches up on every read: it is the cost the cache exists to
        // remove (the outbound remedy's `owed` reader used it per clock tick).
        let before = catch_ups();
        let fresh = owed_pairs_of(&view.pending("sender", None));
        assert!(catch_ups() > before, "the uncached owed reader must re-run catch_up per read");
        assert_eq!(fresh, grown, "both readers must agree on the same pairs");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_ask_naming_its_due_is_owed_from_the_due_not_30_minutes_after_send() {
        let (root, store, settings) = pending_fixture("askdue");
        let view = Pending { store: &store, settings: &settings };

        let rows = [
            json!({"id": "e6eecb563e20", "from": "sender", "ts": "2026-12-24T08:33:27Z",
                   "text": "@recipient-seat [ACT] by 12-24 6 PM PT, small: ship it"}),
            json!({"id": "bbbbbbbbbbbb", "from": "sender", "ts": "2026-12-24T08:38:27Z",
                   "text": "@recipient-seat [ACT] answer me"}),
        ];
        crate::testkit::write_room_rows(&store, "room", &rows);
        crate::testkit::write_roster(&store, json!({"sender": {}, "recipient-seat": {}}));

        let owed_of = |shown: &Shown, id: &str| {
            shown.items.iter().find(|i| i.id == id).map(|i| (i.owed, i.state.clone()))
        };
        let page = fleetd_infra::time::strict_ts_epoch("2026-12-24T09:13:27Z").unwrap();
        let shown = view.pending_at("sender", None, page);
        assert_eq!(owed_of(&shown, "e6eecb563e20"), Some((false, "sent".into())),
            "a due-named ask read owed 40 minutes after send: {:?}",
            shown.items.iter().map(|i| (i.id.clone(), i.owed)).collect::<Vec<_>>());
        assert_eq!(owed_of(&shown, "bbbbbbbbbbbb"), Some((true, "sent".into())),
            "a due-less ask must still owe past 1800 s");
        assert_eq!(shown.owed, 1, "only the due-less ask counts owed at the page instant");
        let due_at = fleetd_infra::time::strict_ts_epoch("2026-12-25T02:00:00Z").unwrap();
        assert_eq!(shown.refresh_at, due_at, "the view must wake at the due instant, got {}", shown.refresh_at);

        let past = fleetd_infra::time::strict_ts_epoch("2026-12-25T02:30:00Z").unwrap();
        let shown = view.pending_at("sender", None, past);
        assert_eq!(owed_of(&shown, "e6eecb563e20"), Some((true, "sent".into())),
            "the ask must read owed once its due passes");
        assert_eq!(shown.owed, 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_seen_ask_a_working_seat_engaged_waits_the_seen_span() {
        let (root, store, settings) = pending_fixture("askseen");
        let view = Pending { store: &store, settings: &settings };

        let ts_s = "2026-12-24T08:33:27Z";
        let ts = fleetd_infra::time::strict_ts_epoch(ts_s).unwrap() as i64;
        let rows = [
            json!({"id": "eeeeeeeeeeee", "from": "sender", "ts": ts_s,
                   "text": "@seat-engaged [ACT] answer me"}),
            json!({"id": "ffffffffffff", "from": "sender", "ts": ts_s,
                   "text": "@seat-idle [ACT] answer me"}),
            json!({"id": "111111111111", "from": "sender", "ts": ts_s,
                   "text": "@seat-unseen [ACT] answer me"}),
        ];
        crate::testkit::write_room_rows(&store, "room", &rows);
        // seat-engaged and seat-idle both read the row (last_seen past its ts); only seat-engaged's
        // hook record dates work after it. seat-unseen never read it.
        crate::testkit::write_seen_world(&store, "sender", ts);

        let owed_of = |shown: &Shown, id: &str| shown.items.iter().find(|i| i.id == id).map(|i| i.owed);
        // +40 min: the unseen and the stands-still asks owe (30 min passed); the engaged one does not.
        let page = fleetd_infra::time::strict_ts_epoch("2026-12-24T09:13:27Z").unwrap();
        let shown = view.pending_at("sender", None, page);
        assert_eq!(owed_of(&shown, "eeeeeeeeeeee"), Some(false),
            "a seen ask its seat worked past must wait chat.owed_ask_seen_after_s, not 30 min");
        assert_eq!(owed_of(&shown, "ffffffffffff"), Some(true),
            "a seen ask whose seat stands still stays owed after 30 min");
        assert_eq!(owed_of(&shown, "111111111111"), Some(true),
            "an unseen ask stays owed after 30 min");
        assert_eq!(shown.owed, 2);
        // The engaged ask's instant is ts + 2 h; the view wakes there.
        assert_eq!(shown.refresh_at, fleetd_infra::time::strict_ts_epoch("2026-12-24T10:33:27Z").unwrap() as f64,
            "refresh_at must name the seen span's instant, got {}", shown.refresh_at);
        // +2 h 10 m: even the engaged ask owes now.
        let later = fleetd_infra::time::strict_ts_epoch("2026-12-24T10:43:27Z").unwrap();
        let shown = view.pending_at("sender", None, later);
        assert_eq!(owed_of(&shown, "eeeeeeeeeeee"), Some(true),
            "the engaged ask must read owed once chat.owed_ask_seen_after_s passes");
        assert_eq!(shown.owed, 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn owed_pair_matches_owed_pairs_and_resolves_only_the_named_ask() {
        let root = std::env::temp_dir().join(format!(
            "chat-owed-pair-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&root);
        let view = Pending { store: &store, settings: &settings };
        let ts = "2026-12-20T12:00:00Z";
        let roster_path = store.chat_dir.join(".roster.json");
        std::fs::write(
            &roster_path,
            json!({
                "sender": {"joined": ts},
                "worker-a": {"joined": ts},
                "worker-b": {"joined": ts},
            })
            .to_string(),
        )
        .unwrap();

        // Populate 200 unrelated asks across a sibling room and 1 target ask in the target room.
        let mut sibling_lines = String::new();
        for i in 0..200u32 {
            let row = json!({
                "id": format!("hist{:08x}", i),
                "from": "sender",
                "ts": ts,
                "text": format!("@worker-b [ACT] unrelated historical ask {i}"),
            });
            sibling_lines.push_str(&row.to_string());
            sibling_lines.push('\n');
        }
        std::fs::write(store.room_path("history"), sibling_lines).unwrap();
        let target_id = "target000001";
        let target_row = json!({
            "id": target_id,
            "from": "sender",
            "ts": ts,
            "text": "@worker-a @worker-b [ACT] active ask",
        });
        std::fs::write(store.room_path("main"), format!("{target_row}\n")).unwrap();

        // Warm index off the timed path via warm_owed_index.
        warm_owed_index(&store);

        // 1. Parity across sent, unknown ask, and second target.
        let (all_pairs, all_why) = owed_pairs_of(&view.pending("sender", None));
        assert_eq!(all_why, None);
        assert_eq!(
            view.owed_pair("sender", target_id, "worker-a"),
            (all_pairs.get(&(target_id.into(), "worker-a".into())).cloned(), None)
        );
        assert_eq!(view.owed_pair("sender", target_id, "worker-a").0.as_deref(), Some("sent"));
        assert_eq!(view.owed_pair("sender", "missing00001", "worker-a"), (None, None));

        // 2. Acking worker-a discharges only worker-a while worker-b stays owed.
        record(
            &store,
            "main",
            &Act {
                seat: "worker-a",
                keys: &[target_id.to_string()],
                state: "done",
                session: None,
                note: Some("done"),
                evidence: None,
            },
        )
        .unwrap();
        let (after_ack, after_why) = owed_pairs_of(&view.pending("sender", None));
        assert_eq!(after_why, None);
        assert_eq!(
            view.owed_pair("sender", target_id, "worker-a"),
            (after_ack.get(&(target_id.into(), "worker-a".into())).cloned(), None)
        );
        assert_eq!(view.owed_pair("sender", target_id, "worker-a"), (None, None));
        assert_eq!(view.owed_pair("sender", target_id, "worker-b").0.as_deref(), Some("sent"));

        // 3. Fail closed when the roster cannot be read.
        std::fs::write(&roster_path, b"{bad json").unwrap();
        let (st_bad, why_bad) = view.owed_pair("sender", target_id, "worker-a");
        assert!(st_bad.is_none() && why_bad.as_deref().is_some_and(|w| w.contains("roster")), "must fail closed: {st_bad:?} {why_bad:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recipients_ignores_prose_at_tokens_and_hyphen_fragments_while_keeping_lead_unresolved() {
        let mut keys = BTreeMap::new();
        keys.insert("worker-a".into(), "worker-a".into());
        let row = |text: &str| -> Row {
            serde_json::json!({"id": "r00000000001", "from": "sender", "text": text})
                .as_object()
                .unwrap()
                .clone()
        };

        // Prose `@-notification`, `@-address`, `@you`, `@mentions` must never mint UNRESOLVED recipients.
        let prose = row("owner @-notification LIVE on main; check @-address and @mentions for @you and @worker-a");
        assert_eq!(recipients(&prose, &keys, true), vec![("worker-a".into(), "worker-a".into())]);
        assert_eq!(recipients(&prose, &keys, false), vec![("worker-a".into(), "worker-a".into())]);

        // Lead-addressed retired/unknown seat still surfaces as UNRESOLVED for the sender view (`unresolved=true`),
        // while a hyphen-leading lead token like `@-notification` is never a seat.
        let lead = row("@retired-seat please review; ignore @you and @-notification in prose");
        assert_eq!(recipients(&lead, &keys, true), vec![("retired-seat".into(), "retired-seat".into())]);
        assert!(recipients(&lead, &keys, false).is_empty());

        let bad_lead = row("@-notification status update");
        assert!(recipients(&bad_lead, &keys, true).is_empty());
    }

    #[test]
    fn ack_map_shared_avoids_vec_row_thrashing_across_many_rooms_under_hold_budget() {
        use std::time::Duration;

        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-map-budget-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/ack")).unwrap();
        // Budget fits all 48 compact AckMaps (~1 MiB) with headroom, but cannot hold 48 full Vec<Row>
        // snapshots (~12 MiB) when ack_map_shared routes through TAILS.
        std::fs::write(
            root.join("settings.json"),
            json!({"chat.ack_tails_max": 512, "chat.ack_tails_hold_bytes": 2_500_000}).to_string(),
        )
        .unwrap();
        let store = ChatStore::new(&root, &root);

        let rooms: Vec<String> = (0..48).map(|i| format!("room-{i:02}")).collect();
        for (ri, room) in rooms.iter().enumerate() {
            let mut body = String::with_capacity(40_000);
            for j in 0..120u64 {
                let rid = format!("r{ri:02}{j:09x}");
                let line = json!({
                    "ts": "2026-12-21T12:00:00Z",
                    "seat": "seat-alpha",
                    "row": rid,
                    "state": "done",
                    "session": "sess1234",
                    "note": format!("evidence: reply {j:012x} padding-to-match-live-ack-row-payload-size-xxxxxxxxxxxxxxxxxxxx"),
                    "evidence": {"reply": format!("{j:012x}"), "sha": format!("{j:040x}")},
                });
                body.push_str(&line.to_string());
                body.push('\n');
            }
            std::fs::write(store.ack_path(room), &body).unwrap();
        }

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        // Warm pass across all 48 rooms.
        for room in &rooms {
            let (map, fault) = ack_map_shared(&store, room);
            assert!(fault.is_none(), "warm fault on {room}: {fault:?}");
            assert_eq!(map.len(), 120);
        }

        // Steady-state second pass across all 48 rooms must not thrash or re-read disk.
        let mark = fleetd_infra::proc::thread_read_mark();
        for room in &rooms {
            let (map, fault) = ack_map_shared(&store, room);
            assert!(fault.is_none(), "steady fault on {room}: {fault:?}");
            assert_eq!(map.len(), 120);
        }
        let read_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            read_bytes < 8_192,
            "48 steady-state ack_map_shared calls under 2.5 MiB budget read {read_bytes} B (expected < 8 KiB without Vec<Row> LRU thrashing)"
        );
    }

    #[test]
    fn consume_state_meta_reads_settled_cursors_through_cursor_memo() {
        use std::time::Duration;

        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-cursor-memo-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        let store = ChatStore::new(&root, &root);
        store.ensure_dirs().unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        crate::roster::join(&store, "worker-a", "room-0").unwrap();
        crate::roster::join(&store, "sender", "room-0").unwrap();

        let cursor_dir = store.state_family_dir("cursor");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        let mut rooms = Vec::new();
        for i in 0..10usize {
            let room = format!("room-{i}");
            let rpath = store.room_path(&room);
            let row = json!({
                "id": format!("ask{i:09}"),
                "from": "sender",
                "ts": "2026-12-21T12:00:00Z",
                "text": "@worker-a please check this",
            });
            std::fs::write(&rpath, format!("{row}\n")).unwrap();
            let meta = std::fs::metadata(&rpath).unwrap();
            use std::os::unix::fs::MetadataExt as _;
            let cpath = crate::cursor::cursor_path(&store, &room, "worker-a", None, false);
            let cur = json!({
                "v": 2,
                "dev": meta.dev(),
                "ino": meta.ino(),
                "off": 0,
                "base": 0,
                "active": true,
                "rid": null,
                "row": null,
                "at": [meta.dev(), meta.ino(), 0],
                "pad": "x".repeat(512),
            });
            std::fs::write(&cpath, cur.to_string()).unwrap();
            rooms.push((room, meta.dev(), meta.ino(), meta.len()));
        }

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        let settings = Settings::new(&root);
        let view = Pending { store: &store, settings: &settings };
        let (roster_rows, failed) = roster::roster_checked_shared(&store);
        assert!(!failed);
        let empty_acks = AckMap::new();

        let future_ts = crate::readop::now_epoch() + 3600;

        // Warm once so settled cursors populate chat.cursor.memo.
        {
            let mut memo = ConsumeMemo::new(&roster_rows);
            let mut faults = Vec::new();
            for (room, dev, ino, end) in &rooms {
                let st = view.consume_state_meta(
                    room, *dev, *ino, *end, "ask000000000", "sender", Some(future_ts),
                    "worker-a", &empty_acks, &mut memo, false, &mut faults,
                );
                assert_eq!(st, "sent");
            }
            assert!(faults.is_empty(), "{faults:?}");
        }

        // 20 fresh passes (new ConsumeMemo each pass, as stack-fab does each tick) must hit cursor memo with ~0 disk reads.
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..20 {
            let mut memo = ConsumeMemo::new(&roster_rows);
            let mut faults = Vec::new();
            for (room, dev, ino, end) in &rooms {
                let st = view.consume_state_meta(
                    room, *dev, *ino, *end, "ask000000000", "sender", Some(future_ts),
                    "worker-a", &empty_acks, &mut memo, false, &mut faults,
                );
                assert_eq!(st, "sent");
            }
            assert!(faults.is_empty(), "{faults:?}");
        }
        let read_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            read_bytes < 4_096,
            "20 steady-state consume_state_meta passes over 10 settled cursors read {read_bytes} B (expected < 4 KiB via chat.cursor.memo)"
        );
    }

    #[test]
    fn ack_map_shared_matches_ack_acts_across_variants_appends_truncation_torn_and_rollback() {
        let map_tails = AckMapTails::default();
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-ack-map-parity-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/ack")).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let store = ChatStore::new(&root, &root);

        let lines = [
            // Normal single-row ack with ignored extra fields
            r#"{"row":"r1","seat":"@Seat-One","state":"done","ts":"2026-12-21T00:00:00Z","note":"ignored","evidence":{"k":"v"}}"#,
            // Multi-row ack via `rows`
            r#"{"row":"r2","rows":["r2","r3"],"seat":"seat-two","state":"done"}"#,
            // Multi-row ack where one element is invalid -> falls back to first element only (render::ack_ids parity)
            r#"{"row":"r4","rows":["r4",123],"seat":"seat-two","state":"done"}"#,
            // Truthy non-array `rows` -> Skip
            r#"{"row":"r5","rows":true,"seat":"seat-two","state":"done"}"#,
            // Falsy `rows` (`[]`, `0`, `false`, `""`, `{}`) -> falls back to `row`
            r#"{"row":"r6","rows":[],"seat":"seat-two","state":"done"}"#,
            r#"{"row":"r7","rows":0,"seat":"seat-two","state":"done"}"#,
            // Withdrawn by `id` without `row`
            r#"{"id":"r8","seat":"Seat-Three","state":"withdrawn"}"#,
            // Withdrawn with `row` and missing seat -> withdrawn:None
            r#"{"row":"r9","state":"withdrawn"}"#,
            // Non-object JSON -> Skip
            r#"[1, 2, 3]"#,
            r#"42"#,
            // Missing row/id -> Skip
            r#"{"seat":"seat-x","state":"done"}"#,
        ];
        let ack_path = store.ack_path("parity");
        let mut content = lines.join("\n");
        content.push('\n');
        std::fs::write(&ack_path, &content).unwrap();

        let (acts, act_fault) = ack_acts_shared(&store, "parity");
        assert!(act_fault.is_none());
        let expected = build_ack_map(&acts);
        let (got, _, map_fault) = ack_map_state_in(&map_tails, &store, "parity", false);
        assert!(map_fault.is_none());
        assert_eq!(*got, expected, "compact ack_map_line must match ack_line+fold_ack_act exactly");

        // Trailing unterminated line surfaces without polluting cached offset.
        content.push_str(r#"{"row":"r10","seat":"seat-four","state":"done"}"#);
        std::fs::write(&ack_path, &content).unwrap();
        let (acts2, _) = ack_acts_shared(&store, "parity");
        let (got2, _, f2) = ack_map_state_in(&map_tails, &store, "parity", false);
        assert!(f2.is_none());
        assert_eq!(*got2, build_ack_map(&acts2));
        assert!(got2.contains_key("r10"));

        // Completing the line with newline + appending another row updates incrementally.
        content.push('\n');
        content.push_str("{\"row\":\"r11\",\"seat\":\"seat-five\",\"state\":\"done\"}\n");
        std::fs::write(&ack_path, &content).unwrap();
        let (acts3, _) = ack_acts_shared(&store, "parity");
        let (got3, _, f3) = ack_map_state_in(&map_tails, &store, "parity", false);
        assert!(f3.is_none());
        assert_eq!(*got3, build_ack_map(&acts3));
        assert!(got3.contains_key("r11"));

        // Truncation/replacement invalidates immediately.
        std::fs::write(&ack_path, "{\"row\":\"fresh1\",\"seat\":\"seat-six\",\"state\":\"done\"}\n").unwrap();
        let (got4, _, f4) = ack_map_state_in(&map_tails, &store, "parity", false);
        assert!(f4.is_none());
        assert_eq!(got4.len(), 1);
        assert!(got4.contains_key("fresh1"));

        // Torn JSON fails closed.
        std::fs::write(&ack_path, "{\"row\":\"fresh1\",\"seat\":\"seat-six\"}\n{broken\n").unwrap();
        let (got5, _, f5) = ack_map_state_in(&map_tails, &store, "parity", false);
        assert!(got5.is_empty());
        assert_eq!(f5.as_deref(), Some("torn ack state"));

        // Dynamic rollback chat.ack_tails_hold_bytes = 0 clears cache immediately while preserving output.
        std::fs::write(&ack_path, "{\"row\":\"rb1\",\"seat\":\"seat-rb\",\"state\":\"done\"}\n").unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({"chat.ack_tails_max": 32, "chat.ack_tails_hold_bytes": 0}).to_string(),
        )
        .unwrap();
        let (got6, _, f6) = ack_map_state_in(&map_tails, &store, "parity", false);
        assert!(f6.is_none());
        assert!(got6.contains_key("rb1"));
        let r = map_census_in(&map_tails, 32, 0);
        assert_eq!(r.owner, "chat.pending.ack_maps");
        assert_eq!(r.entries, 0);
        assert_eq!(r.bytes, Some(0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_cursor_memo_preserves_fault_classification_and_invalidates_on_change() {
        use std::os::unix::fs::MetadataExt as _;
        use std::time::Duration;

        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let root = std::env::temp_dir().join(format!("pending-cursor-faults-{rand}"));
        let _ = std::fs::remove_dir_all(&root);
        let store = ChatStore::new(&root, &root);
        store.ensure_dirs().unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        crate::roster::join(&store, "worker-a", "room-x").unwrap();
        let settings = Settings::new(&root);
        let view = Pending { store: &store, settings: &settings };
        let (roster_rows, failed) = roster::roster_checked_shared(&store);
        assert!(!failed);
        let empty_acks = AckMap::new();
        let rpath = store.room_path("room-x");
        std::fs::write(&rpath, "{\"id\":\"a1\",\"from\":\"sender\",\"text\":\"@worker-a hi\"}\n").unwrap();
        let rmeta = std::fs::metadata(&rpath).unwrap();
        let future_ts = crate::readop::now_epoch() + 3600;

        // 1. Missing cursor -> no fault, "sent".
        {
            let mut memo = ConsumeMemo::new(&roster_rows);
            let mut faults = Vec::new();
            let st = view.consume_state_meta(
                "room-x", rmeta.dev(), rmeta.ino(), rmeta.len(), "a1", "sender", Some(future_ts),
                "worker-a", &empty_acks, &mut memo, false, &mut faults,
            );
            assert_eq!(st, "sent");
            assert!(faults.is_empty(), "{faults:?}");
        }

        let cpath = crate::cursor::cursor_path(&store, "room-x", "worker-a", None, false);
        std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();

        // 2. Malformed cursor (missing integer `off`) -> fault "malformed" even after settling in memo.
        std::fs::write(&cpath, r#"{"v":2,"off":"not-int"}"#).unwrap();
        {
            let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
            for _ in 0..2 {
                let mut memo = ConsumeMemo::new(&roster_rows);
                let mut faults = Vec::new();
                let st = view.consume_state_meta(
                    "room-x", rmeta.dev(), rmeta.ino(), rmeta.len(), "a1", "sender", Some(future_ts),
                    "worker-a", &empty_acks, &mut memo, false, &mut faults,
                );
                assert_eq!(st, "unknown");
                assert_eq!(faults.len(), 1);
                assert_eq!(faults[0].reason, "malformed");
            }
        }

        // 3. Undecodable JSON -> fault "undecodable".
        std::fs::write(&cpath, b"{not valid json").unwrap();
        {
            let mut memo = ConsumeMemo::new(&roster_rows);
            let mut faults = Vec::new();
            let st = view.consume_state_meta(
                "room-x", rmeta.dev(), rmeta.ino(), rmeta.len(), "a1", "sender", Some(future_ts),
                "worker-a", &empty_acks, &mut memo, false, &mut faults,
            );
            assert_eq!(st, "unknown");
            assert_eq!(faults.len(), 1);
            assert_eq!(faults[0].reason, "undecodable");
        }

        // 4. Symlink cursor -> fail closed (IO fault, never followed).
        let target = root.join("symlink-target.json");
        std::fs::write(&target, json!({"dev": rmeta.dev(), "ino": rmeta.ino(), "off": rmeta.len(), "base": 0}).to_string()).unwrap();
        std::fs::remove_file(&cpath).unwrap();
        std::os::unix::fs::symlink(&target, &cpath).unwrap();
        {
            let mut memo = ConsumeMemo::new(&roster_rows);
            let mut faults = Vec::new();
            let st = view.consume_state_meta(
                "room-x", rmeta.dev(), rmeta.ino(), rmeta.len(), "a1", "sender", Some(future_ts),
                "worker-a", &empty_acks, &mut memo, false, &mut faults,
            );
            assert_eq!(st, "unknown");
            assert_eq!(faults.len(), 1);
            assert_ne!(faults[0].reason, "malformed");
            assert_ne!(faults[0].reason, "undecodable");
        }

        // 5. Replacing cursor with valid settled file at off=0 then advancing off>=len invalidates memo immediately.
        std::fs::remove_file(&cpath).unwrap();
        std::fs::write(&cpath, json!({"v": 2, "dev": rmeta.dev(), "ino": rmeta.ino(), "off": 0, "base": 0}).to_string()).unwrap();
        {
            let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
            let mut memo = ConsumeMemo::new(&roster_rows);
            let mut faults = Vec::new();
            let st = view.consume_state_meta(
                "room-x", rmeta.dev(), rmeta.ino(), rmeta.len(), "a1", "sender", Some(future_ts),
                "worker-a", &empty_acks, &mut memo, false, &mut faults,
            );
            assert_eq!(st, "sent");
            assert!(faults.is_empty());
        }
        let tmp = cpath.with_extension("tmp");
        std::fs::write(&tmp, json!({"v": 2, "dev": rmeta.dev(), "ino": rmeta.ino(), "off": rmeta.len(), "base": 0}).to_string()).unwrap();
        std::fs::rename(&tmp, &cpath).unwrap();
        {
            let mut memo = ConsumeMemo::new(&roster_rows);
            let mut faults = Vec::new();
            let st = view.consume_state_meta(
                "room-x", rmeta.dev(), rmeta.ino(), rmeta.len(), "a1", "sender", Some(future_ts),
                "worker-a", &empty_acks, &mut memo, false, &mut faults,
            );
            assert_eq!(st, "seen");
            assert!(faults.is_empty());
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
