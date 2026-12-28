//! Tracks each room log by `(dev, ino, size, mtime_ns, ctime_ns)` and byte offset `off`, folding
//! only newly appended bytes on warm calls (`O(change)`) and reading only the surviving owed rows
//! from disk by exact byte span (`start..end`).

use crate::address;
use crate::names::{canonical, names_match, recipient_matches};
use crate::pending::{fold, get as row_get, AckMap, Fault, Owe};
use crate::render::{py_str, truthy, Row};
use crate::{meld, tags};
use crate::store::{dm_room, ChatStore, DM_PREFIX, slug};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const MAX_STORES: usize = 128;

#[derive(Default)]
struct Interner {
    by_str: HashMap<Arc<str>, u32>,
    strings: Vec<Arc<str>>,
}

impl Interner {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.by_str.get(s) { return id; }
        let id = self.strings.len() as u32;
        let arc: Arc<str> = Arc::from(s);
        self.by_str.insert(Arc::clone(&arc), id);
        self.strings.push(arc);
        id
    }
    fn get(&self, s: &str) -> Option<u32> { self.by_str.get(s).copied() }
    fn resolve(&self, id: u32) -> &str { &self.strings[id as usize] }
}

fn insert_sorted(v: &mut Vec<u32>, id: u32) -> bool {
    match v.binary_search(&id) { Ok(_) => false, Err(pos) => { v.insert(pos, id); true } }
}

fn remove_sorted(v: &mut Vec<u32>, id: u32) -> bool {
    match v.binary_search(&id) { Ok(pos) => { v.remove(pos); true } Err(_) => false }
}

enum SmallIds {
    One(u32),
    Many(Box<[u32]>),
}

/// Change the ids of a boxed list: the lists are short, and most are one id.
fn with_ids<T>(ids: &mut Box<[u32]>, change: impl FnOnce(&mut Vec<u32>) -> T) -> T {
    let mut list = std::mem::take(ids).into_vec();
    let out = change(&mut list);
    *ids = list.into_boxed_slice();
    out
}

impl SmallIds {
    fn from_sorted(v: Vec<u32>) -> Self {
        if v.len() == 1 { SmallIds::One(v[0]) } else { SmallIds::Many(v.into_boxed_slice()) }
    }
    fn insert_sorted(&mut self, id: u32) -> bool {
        match self {
            SmallIds::One(cur) if *cur == id => false,
            SmallIds::One(cur) => {
                let (a, b) = if *cur < id { (*cur, id) } else { (id, *cur) };
                *self = SmallIds::Many(Box::new([a, b]));
                true
            }
            SmallIds::Many(v) => with_ids(v, |v| insert_sorted(v, id)),
        }
    }
    fn push_raw(&mut self, id: u32) {
        match self {
            SmallIds::One(cur) => *self = SmallIds::Many(Box::new([*cur, id])),
            SmallIds::Many(v) => with_ids(v, |v| v.push(id)),
        }
    }
    fn remove_sorted(&mut self, id: u32) -> bool {
        match self {
            SmallIds::One(cur) if *cur == id => { *self = SmallIds::Many(Box::default()); true }
            SmallIds::One(_) => false,
            SmallIds::Many(v) => v.contains(&id) && with_ids(v, |v| remove_sorted(v, id)),
        }
    }
    fn contains_sorted(&self, id: u32) -> bool {
        match self {
            SmallIds::One(cur) => *cur == id,
            SmallIds::Many(v) => v.binary_search(&id).is_ok(),
        }
    }
    fn is_empty(&self) -> bool { matches!(self, SmallIds::Many(v) if v.is_empty()) }
    fn clear(&mut self) { *self = SmallIds::Many(Box::default()); }
    fn as_slice(&self) -> &[u32] {
        match self {
            SmallIds::One(cur) => std::slice::from_ref(cur),
            SmallIds::Many(v) => v,
        }
    }
}

/// A commit key (nanoseconds) as the index keeps it, `NO_KEY` for none: it is below every key.
const NO_KEY: i64 = i64::MIN;

fn held_key(key: Option<i128>) -> i64 {
    key.map_or(NO_KEY, |k| k.clamp(i128::from(NO_KEY) + 1, i128::from(i64::MAX)) as i64)
}

/// The newest row one seat wrote to another in one file of a room (`OwedIndex::places`): where it ends and its key.
struct NamedPlace {
    place: u32,
    end: u64,
    key: i64,
}

#[derive(Default)]
struct CompactSaid {
    ids: HashMap<Box<str>, SmallIds>,
    named: HashMap<(u32, u32), Vec<NamedPlace>>,
}

///  - an ack of `aid` always closes;
///  - a `reply_to` of `aid` (a sealed verdict tag's `re=` reads as one);
///  - a row naming `asker` at or after the ask (later in the room, or a later commit key when both carry one), when
///    that row answers no other row;
///  - its verdict (`AGREED`, `SPLIT` or `RESEARCH`) in the ask's own meld room, on a well-formed tip.
///
/// A row naming the asker before the ask, a row in another room, and a later row that answers no ask close nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn row_closes_ask(aid: &str, at: Option<i128>, asker_fold: &str, asker_c: &str, room_c: &str,
                          acks: &dyn Fn(&str) -> bool, who: &str, reply: Option<&str>, tagged: Option<&Value>,
                          text: &str, room: &str, key: Option<i128>) -> bool {
    if aid.is_empty() || who.is_empty() || who == asker_fold { return false; }
    if acks(aid) { return true; }
    if reply == Some(aid) || tags::answer_ids(tagged).iter().any(|id| id == aid) { return true; }
    let after = match (key, at) {
        (Some(k), Some(a)) => k > a,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if room != room_c || !after { return false; }
    let answers_other = reply.is_some() || !tags::answer_ids(tagged).is_empty();
    if !answers_other && scan_text_mentions(text).answer_named.iter().any(|n| n == asker_c) { return true; }
    let Some(out) = meld::block::reported_outcome(text) else { return false };
    // The meld room IS the meld the ask was asked in, so the room check above is the "same meld" of the rule; the
    // tip is kept only as evidence the block is well formed (`reported_outcome` rejects a malformed TIP outright).
    matches!(out.get("outcome").map(String::as_str), Some("AGREED" | "SPLIT" | "RESEARCH"))
}

fn ack_map_covers(acks: &AckMap, aid: &str, asker: &str, names: &[String]) -> bool {
    acks.get(aid).is_some_and(|by| {
        !by.is_empty() && (by.contains_str(&format!("withdrawn:{}", fold(asker))) || names.iter().any(|n| by.contains_str(&canonical(n).unwrap_or_else(|| fold(n)))))
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ask_answered(rows: &[Row], room: &str, seat: &str, names: &[String], asker: &str, aid: &str, at: Option<i128>,
                           acks: &AckMap) -> bool {
    if aid.is_empty() { return false; }
    let asker_fold = fold(asker);
    let asker_c = canonical(asker).unwrap_or_else(|| asker_fold.clone());
    let room_c = slug(room);
    if ack_map_covers(acks, aid, asker, names) { return true; }
    rows.iter().filter(|row| row_get(row, "id") != aid).any(|row| {
        let who = fold(row_get(row, "from"));
        (names_match(&who, names.iter()) || recipient_matches(&who, seat))
            && row_closes_ask(aid, at, &asker_fold, &asker_c, &room_c,
                              &|id| ack_map_covers(acks, id, asker, names),
                              &who, row.get("reply_to").and_then(Value::as_str).filter(|s| !s.is_empty()),
                              row.get(tags::FIELD), row_get(row, "text"), room, crate::pending::commit_key(row))
    })
}

/// The asked seat's newest row after the ask that names its asker: no answer by [`ask_answered`], so only a row to look at.
pub(crate) fn names_asker_after<'a>(rows: &'a [Row], seat: &str, names: &[String], asker: &str, at: Option<i128>) -> Option<&'a str> {
    let asker_c = canonical(asker).unwrap_or_else(|| fold(asker));
    let row = rows.iter().rev().take_while(|row| crate::pending::commit_key(row) > at).find(|row| {
        let who = fold(row_get(row, "from"));
        (names_match(&who, names.iter()) || recipient_matches(&who, seat))
            && scan_text_mentions(row_get(row, "text")).answer_named.contains(&asker_c)
    })?;
    Some(row_get(row, "id"))
}

impl CompactSaid {
    #[allow(clippy::too_many_arguments)]
    fn add_parts(
        &mut self,
        strings: &mut Interner,
        who_id: u32,
        ids: &BTreeSet<String>,
        named: &BTreeSet<String>,
        key: i64,
        place: u32,
        end: u64,
    ) {
        for i in ids {
            if let Some(whos) = self.ids.get_mut(i.as_str()) { whos.insert_sorted(who_id); }
            else { self.ids.insert(i.as_str().into(), SmallIds::One(who_id)); }
        }
        for n in named {
            let n_id = strings.intern(n);
            let list = self.named.entry((who_id, n_id)).or_insert_with(|| Vec::with_capacity(1));
            if let Some(slot) = list.iter_mut().find(|e| e.place == place) {
                (slot.end, slot.key) = (slot.end.max(end), slot.key.max(key));
            } else {
                list.push(NamedPlace { place, end, key });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn answered_id(
        &self,
        who_id: u32,
        rid: &str,
        sender_id: u32,
        place: u32,
        end: u64,
        key: i64,
    ) -> bool {
        if self.ids.get(rid).is_some_and(|w| w.contains_sorted(who_id)) { return true; }
        self.named.get(&(who_id, sender_id)).is_some_and(|places| {
            places.iter().any(|last| if last.place == place { last.end > end } else { key != NO_KEY && last.key > key })
        })
    }
}

impl CompactSaid {
    /// Whether a row from `who` (folded) anywhere answered `rid`: its answer ids hold `rid` (a `reply_to`, an ack, or a sealed verdict tag's `re=`; the fold reads them through [`FoldRow::answer_of`]).
    fn answered_by(&self, strings: &Interner, who: &str, rid: &str) -> bool {
        let Some(who_id) = strings.get(who) else { return false };
        self.ids.get(rid).is_some_and(|w| w.contains_sorted(who_id))
    }

    /// Whether anyone but `sender` (folded) answered `rid`.
    fn answered_by_any_but(&self, strings: &Interner, sender: &str, rid: &str) -> bool {
        let but = strings.get(sender);
        self.ids.get(rid).is_some_and(|whos| match whos {
            SmallIds::One(who) => Some(*who) != but,
            SmallIds::Many(many) => many.iter().any(|who| Some(*who) != but),
        })
    }
}

fn mk_fault(kind: &str, w: &str, reason: &str) -> Fault {
    Fault { kind: kind.into(), r#where: w.into(), reason: reason.into() }
}

macro_rules! ignore_other_json {
    ($ty:ty, $val:expr) => {
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("json") }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<$ty, E> { Ok($val) }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<$ty, E> { Ok($val) }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<$ty, E> { Ok($val) }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<$ty, E> { Ok($val) }
        fn visit_unit<E: de::Error>(self) -> Result<$ty, E> { Ok($val) }
        fn visit_none<E: de::Error>(self) -> Result<$ty, E> { Ok($val) }
        fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<$ty, A::Error> {
            while s.next_element::<IgnoredAny>()?.is_some() {}
            Ok($val)
        }
    };
}

#[derive(Default)]
struct KsigAt { at: Option<i64>, shown: Option<Value> }

impl<'de> serde::Deserialize<'de> for KsigAt {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = KsigAt;
            ignore_other_json!(KsigAt, KsigAt::default());
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok(KsigAt::default()) }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut sig = KsigAt::default();
                while let Some(k) = map.next_key::<String>()? {
                    match k.as_str() {
                        "at" => sig.at = map.next_value::<Value>()?.as_i64().filter(|a| *a > 0),
                        "shown_answers" => sig.shown = Some(map.next_value()?),
                        _ => { map.next_value::<IgnoredAny>()?; }
                    }
                }
                Ok(sig)
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Default)]
struct TextMentions {
    answer_named: Vec<String>,
    recip_canon: Vec<String>,
    runs: Vec<String>,
    broadcast: bool,
    /// Review-ask text predicates computed once during fold so `query_reach_for_sender` can skip non-review peer rows.
    review: crate::reach::ReviewAskText,
    /// `address::declared_fyi(text) && !address::declared_act(text)` computed once at fold time for zero-span `owed_batch`.
    declared_fyi_only: bool,
    mixed_act_fyi: bool,
    /// `address::declared_act(text) || text.contains(pending::INVITE_TAG)` computed once at fold time.
    explicit_ask: bool,
    /// `reach::closed_meld_outcome(text)` computed once at fold time.
    closed_meld_outcome: bool,
}

fn at_runs(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = BTreeSet::new();
    for (i, c) in chars.iter().enumerate() {
        if *c != '@' { continue; }
        let rest = &chars[i + 1..];
        let narrow: String = rest.iter().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-')).collect();
        let wide: String = rest.iter().take_while(|c| !(c.is_whitespace() || "@,;:!?()[]{}<>\"'".contains(**c))).collect();
        for run in [narrow, wide] {
            let head = run.split('/').next().unwrap_or("").to_string();
            for part in [run.as_str(), run.trim_end_matches('.'), head.as_str(), head.trim_end_matches('.')] {
                if !part.is_empty() { out.insert(part.to_lowercase()); }
            }
        }
    }
    out.into_iter().collect()
}

fn scan_text_mentions(text: &str) -> TextMentions {
    let review = crate::reach::scan_review_ask_text(text);
    let declared_act = address::declared_act(text);
    let declared_fyi = address::declared_fyi(text);
    let declared_fyi_only = declared_fyi && !declared_act;
    let mixed_act_fyi = declared_act && declared_fyi && !address::lead_act_fyi(text).1.is_empty();
    let explicit_ask = declared_act || text.contains(crate::pending::INVITE_TAG);
    let closed_meld_outcome = crate::reach::closed_meld_outcome(text);
    if !text.as_bytes().contains(&b'@') {
        return TextMentions {
            review,
            declared_fyi_only,
            mixed_act_fyi,
            explicit_ask,
            closed_meld_outcome,
            ..TextMentions::default()
        };
    }
    let (runs, broadcast) = (at_runs(text), address::broadcast_token(text));
    let clean = address::strip_code_spans(text);
    let b = clean.as_bytes();
    let (mut answer_named, mut recip_canon) = (Vec::new(), Vec::new());
    let edge = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-');
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'@' {
            let mut j = i + 1;
            while j < b.len() && (edge(b[j]) || b[j] == b'/') { j += 1; }
            if j > i + 1 {
                let f = fold(&clean[i + 1..j]);
                if !f.is_empty() { answer_named.push(f); }
            }
            i = j.max(i + 1);
        } else { i += 1; }
    }
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'@'
            && (i == 0 || !edge(b[i - 1]))
            && b.get(i + 1).is_some_and(u8::is_ascii_alphanumeric)
        {
            let mut j = i + 1;
            while j < b.len() && j - i <= 64 && edge(b[j]) { j += 1; }
            if j > i + 1 {
                let tok = clean[i + 1..j].trim_end_matches('.');
                i = j;
                if !tok.is_empty() && !address::broadcast_token(&format!("@{tok}")) {
                    if let Some(c) = canonical(tok).filter(|c| !c.is_empty()) {
                        recip_canon.push(c);
                    }
                }
                continue;
            }
        }
        i += 1;
    }
    TextMentions {
        answer_named,
        recip_canon,
        runs,
        broadcast,
        review,
        declared_fyi_only,
        mixed_act_fyi,
        explicit_ask,
        closed_meld_outcome,
    }
}

impl<'de> serde::Deserialize<'de> for TextMentions {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = TextMentions;
            ignore_other_json!(TextMentions, TextMentions::default());
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> { Ok(scan_text_mentions(v)) }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
                while m.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Default::default())
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Default)]
struct FoldRow {
    from: Option<String>,
    id: Option<String>,
    ts: Option<String>,
    ksig: Option<KsigAt>,
    shown: Option<Value>,
    ack: Option<Value>,
    acks: Option<Value>,
    ackstate: Option<String>,
    react: bool,
    ambient: bool,
    redacted: bool,
    kind: Option<String>,
    dm: Option<Value>,
    dm_display: Option<Value>,
    rfrom: Option<Value>,
    reply_to: Option<Value>,
    tfrom: Option<Value>,
    addressees: Option<Value>,
    origin: Option<String>,
    foreign: bool,
    helper: Option<String>,
    has_closes: bool,
    mentions: TextMentions,
    tagged: Option<Value>,
}

impl<'de> serde::Deserialize<'de> for FoldRow {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FoldRow;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("a JSON object") }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FoldRow, A::Error> {
                let mut r = FoldRow::default();
                let as_opt_str = |v: Value| match v { Value::String(s) => Some(s), _ => None };
                while let Some(k) = map.next_key::<String>()? {
                    match k.as_str() {
                        "from" => r.from = as_opt_str(map.next_value()?),
                        "id" => r.id = as_opt_str(map.next_value()?),
                        "ts" => r.ts = as_opt_str(map.next_value()?),
                        "ksig" => r.ksig = Some(map.next_value()?),
                        "shown_answers" => r.shown = Some(map.next_value()?),
                        "ack" => r.ack = Some(map.next_value()?),
                        "acks" => r.acks = Some(map.next_value()?),
                        "ackstate" => r.ackstate = as_opt_str(map.next_value()?),
                        "react" => r.react = truthy(Some(&map.next_value::<Value>()?)),
                        "ambient" => r.ambient = truthy(Some(&map.next_value::<Value>()?)),
                        "redacted" => r.redacted = truthy(Some(&map.next_value::<Value>()?)),
                        "kind" => r.kind = as_opt_str(map.next_value()?),
                        "dm" => r.dm = Some(map.next_value()?),
                        "dm_display" => r.dm_display = Some(map.next_value()?),
                        "rfrom" => r.rfrom = Some(map.next_value()?),
                        "reply_to" => r.reply_to = Some(map.next_value()?),
                        "tfrom" => r.tfrom = Some(map.next_value()?),
                        "addressees" => r.addressees = Some(map.next_value()?),
                        "origin" => r.origin = as_opt_str(map.next_value()?),
                        "foreign" => r.foreign = map.next_value::<Option<IgnoredAny>>()?.is_some(),
                        "helper" => r.helper = as_opt_str(map.next_value()?),
                        "closes" => r.has_closes = map.next_value::<Value>()?.is_object(),
                        "tagged" => r.tagged = Some(map.next_value()?),
                        "text" => r.mentions = map.next_value()?,
                        _ => { map.next_value::<IgnoredAny>()?; }
                    }
                }
                Ok(r)
            }
        }
        d.deserialize_map(V)
    }
}

/// One catch-up's pinned alias-policy snapshot (`roster::load_alias_map`, filtered to
/// multi-name equivalence classes since singleton seats never widen DM lane authorization
/// beyond `direct_same`), with precomputed DM lane sets so per-row admission stays off disk.
#[derive(Default)]
struct AliasPolicySnapshot {
    groups: BTreeMap<String, BTreeSet<String>>,
    lanes_by_name: HashMap<String, BTreeSet<String>>,
}

impl PartialEq for AliasPolicySnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.groups == other.groups
    }
}

impl Eq for AliasPolicySnapshot {}

impl AliasPolicySnapshot {
    fn from_map(alias_map: &BTreeMap<String, BTreeSet<String>>) -> Self {
        let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut lanes_by_name: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut group_lanes: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (name, group) in alias_map.iter() {
            if group.len() <= 1 {
                continue;
            }
            let Some(rep) = group.iter().next().cloned() else { continue };
            let lanes = group_lanes
                .entry(rep)
                .or_insert_with(|| group.iter().map(|n| dm_room(n)).collect());
            lanes_by_name.insert(name.clone(), lanes.clone());
            groups.insert(name.clone(), group.clone());
        }
        Self { groups, lanes_by_name }
    }

    fn dm_allowed(&self, dm: &str, dm_canon: Option<&str>, room: &str, target: &str) -> bool {
        let direct_same = target == room
            && (dm_room(dm) == room || dm_canon.is_some_and(|c| dm_room(c) == room));
        if direct_same {
            return true;
        }
        let norm = dm.trim().to_lowercase();
        let check = |k: &str| {
            self.lanes_by_name
                .get(k)
                .is_some_and(|lanes| lanes.contains(room) && lanes.contains(target))
        };
        check(&norm) || dm_canon.is_some_and(check)
    }

    fn links_lanes(&self, room: &str, target: &str) -> bool {
        self.lanes_by_name
            .values()
            .any(|lanes| lanes.contains(room) && lanes.contains(target))
    }
}

fn canon_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).and_then(canonical).filter(|c| !c.is_empty())
}

impl FoldRow {
    fn address_keys(&self, room: &str, owners: &[String]) -> Vec<String> {
        if truthy(self.ack.as_ref()) { return Vec::new(); }
        let mut keys = Vec::new();
        if room.starts_with(DM_PREFIX) { keys.push(format!("room:{room}")); }
        keys.extend([self.tfrom.as_ref(), self.dm.as_ref(), self.rfrom.as_ref()].into_iter().filter_map(canon_of));
        if let Some(Value::Array(items)) = self.addressees.as_ref() {
            for a in items {
                if !a.is_object() { keys.push("*".into()); continue; }
                keys.extend(["canonical", "raw"].iter().filter_map(|f| canon_of(a.get(*f))));
            }
        }
        if self.mentions.broadcast { keys.push("*".into()); }
        keys.extend(self.mentions.runs.iter().cloned());
        if crate::needs_act::owner_message_parts(
            self.origin.as_deref().unwrap_or_default(), self.foreign, self.from.as_deref().unwrap_or_default(), owners,
        ) {
            keys.push(format!("owner:{room}"));
        }
        keys
    }

    fn commit_key(&self) -> Option<i128> {
        if let Some(at) = self.ksig.as_ref().and_then(|s| s.at) { return Some(at as i128); }
        self.ts.as_deref().and_then(crate::readop::parse_ts_epoch).map(|e| e as i128 * 1_000_000_000)
    }

    fn ack_ids(&self) -> Vec<String> {
        let Some(Value::String(one)) = self.ack.as_ref() else { return Vec::new() };
        if one.is_empty() { return Vec::new(); }
        if let Some(Value::Array(many)) = self.acks.as_ref() {
            let ids: Option<Vec<String>> = many.iter().map(|a| a.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect();
            if let Some(ids) = ids.filter(|ids| ids.first() == Some(one)) { return ids; }
        }
        vec![one.clone()]
    }

    fn answer_of(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut ids: BTreeSet<String> = self.ack_ids().into_iter().collect();
        ids.extend(crate::tags::answer_ids(self.tagged.as_ref()));
        if let Some(reply) = self.reply_to.as_ref().filter(|v| truthy(Some(v))) {
            ids.insert(py_str(reply));
            return (ids, BTreeSet::new());
        }
        let shown = match &self.ksig {
            Some(sig) => sig.shown.as_ref(),
            None => self.shown.as_ref(),
        };
        if crate::pending::exact_answers(&mut ids, shown) { return (ids, BTreeSet::new()); }
        let mut named: BTreeSet<String> = self.mentions.answer_named.iter().cloned().collect();
        for v in [self.dm.as_ref(), self.rfrom.as_ref()].into_iter().flatten() {
            if truthy(Some(v)) { named.insert(fold(&py_str(v))); }
        }
        named.remove("");
        (ids, named)
    }

    /// `None` rejects the row before folding answers/acks; an empty set admits it without creating an obligation.
    fn admitted_recipients(&self, ctx: &FoldRoomCtx<'_>) -> Option<BTreeSet<String>> {
        let room = ctx.room;
        let is_dm = room.starts_with(DM_PREFIX);
        let declared = self.dm.as_ref().filter(|v| truthy(Some(v))).map(py_str);
        let declared_canon = declared.as_deref().and_then(canonical);
        if is_dm {
            let target = ctx.dm_target?;
            if target != room && !ctx.policy.links_lanes(room, target) {
                return None;
            }
            // Legacy and control rows may have no declared target.
            if let Some(dm) = declared.as_deref() {
                if !ctx.policy.dm_allowed(dm, declared_canon.as_deref(), room, target) {
                    return None;
                }
            }
        }

        let mut to = BTreeSet::new();
        if truthy(self.ack.as_ref()) || self.react || self.ambient { return Some(to); }
        let author = self.from.as_deref().and_then(canonical);
        if let Some(dm) = declared {
            let shown = self.dm_display.as_ref().filter(|v| truthy(Some(v))).map(py_str).unwrap_or(dm);
            to.insert(declared_canon.unwrap_or(shown));
        } else if is_dm {
            if room != dm_room(author.as_deref().unwrap_or("")) {
                to.insert(format!("room:{room}"));
            }
        } else {
            to.extend(self.mentions.recip_canon.iter().cloned());
            if let Some(rf) = self.rfrom.as_ref().and_then(Value::as_str).and_then(canonical) { to.insert(rf); }
        }
        if !self.is_helper_dm() {
            if let Some(a) = &author {
                to.remove(a);
                if let Some(group) = ctx.policy.groups.get(a) {
                    for alias in group { to.remove(alias); }
                }
            }
        }
        Some(to)
    }
    fn is_helper_dm(&self) -> bool {
        self.helper.as_deref().is_some_and(|s| !s.trim().is_empty()) && truthy(self.dm.as_ref())
    }
    fn is_review_ask(&self) -> bool {
        if truthy(self.ack.as_ref()) || self.react || self.ambient {
            return false;
        }
        let (tagged_review, paged_ask) = match (&self.tagged, self.redacted) {
            (Some(t), false) => {
                let mut tmp = Row::new();
                tmp.insert("tagged".into(), t.clone());
                let tr = crate::tags::form(&tmp).is_some_and(|items| {
                    items.iter().any(|it| {
                        it.get("tag").and_then(Value::as_str) == Some("ask")
                            && it.get("attrs").and_then(|a| a.get("kind")).and_then(Value::as_str) == Some("review")
                    })
                });
                let pa = self.mentions.review.has_needle
                    && !self.mentions.review.declared_fyi
                    && !self.mentions.review.ask_shaped
                    && crate::tags::paged_ask(&tmp);
                (tr, pa)
            }
            _ => (false, false),
        };
        crate::reach::is_review_ask_parts(
            self.from.as_deref(),
            self.kind.as_deref(),
            truthy(self.dm.as_ref()),
            tagged_review,
            paged_ask,
            &self.mentions.review,
        )
    }
    fn has_paged_ask(&self) -> bool {
        if truthy(self.ack.as_ref()) || self.react || self.ambient || self.redacted {
            return false;
        }
        let Some(t) = &self.tagged else { return false };
        let mut tmp = Row::new();
        tmp.insert("tagged".into(), t.clone());
        crate::tags::paged_ask(&tmp)
    }
}

const NO_TS_EPOCH: i64 = i64::MIN;
const SLOT_REVIEW_ASK: u16 = 1 << 0;
const SLOT_CUSTOM_DM_DISPLAY: u16 = 1 << 1;
const SLOT_HAS_DM: u16 = 1 << 2;
const SLOT_DECLARED_FYI_ONLY: u16 = 1 << 3;
const SLOT_NEEDS_ROW_RECIPIENT: u16 = 1 << 4;
const SLOT_EXPLICIT_ASK: u16 = 1 << 5;
const SLOT_CLOSED_MELD_OUTCOME: u16 = 1 << 6;
const SLOT_HELPER_DM: u16 = 1 << 7;
const SLOT_HAS_CLOSES: u16 = 1 << 8;

struct OweSlot {
    room: u32, start: u64, end: u64,
    rid: Arc<str>, frm: u32, frm_fold: u32, key: i64, to: SmallIds,
    ts_epoch: i64,
    flags: u16,
}

impl OweSlot {
    fn ts_epoch(&self) -> Option<i64> { (self.ts_epoch != NO_TS_EPOCH).then_some(self.ts_epoch) }
    fn is_review_ask(&self) -> bool { (self.flags & SLOT_REVIEW_ASK) != 0 }
    fn has_custom_dm_display(&self) -> bool { (self.flags & SLOT_CUSTOM_DM_DISPLAY) != 0 }
    fn has_dm(&self) -> bool { (self.flags & SLOT_HAS_DM) != 0 }
    fn declared_fyi_only(&self) -> bool { (self.flags & SLOT_DECLARED_FYI_ONLY) != 0 }
    fn needs_row_recipient(&self) -> bool { (self.flags & SLOT_NEEDS_ROW_RECIPIENT) != 0 }
    fn explicit_ask(&self) -> bool { (self.flags & SLOT_EXPLICIT_ASK) != 0 }
    fn closed_meld_outcome(&self) -> bool { (self.flags & SLOT_CLOSED_MELD_OUTCOME) != 0 }
    fn is_helper_dm(&self) -> bool { (self.flags & SLOT_HELPER_DM) != 0 }
    fn has_closes(&self) -> bool { (self.flags & SLOT_HAS_CLOSES) != 0 }
}

struct FoldRoomCtx<'a> {
    room: &'a str,
    dm_target: Option<&'a str>,
    policy: &'a AliasPolicySnapshot,
    dev: u64,
    ino: u64,
}

/// The first and last bytes of a room file kept to know it by.
const PROBE_BYTES: usize = 64;

#[derive(Default)]
struct RoomState {
    dev: u64, ino: u64, seen_size: u64, seen_mtime_ns: i64, seen_ctime_ns: i64,
    off: u64, unterminated: bool, fault: Option<&'static str>, had_answers: bool,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
    dm_target: Option<String>,
    inline_acks: HashMap<Box<str>, SmallIds>, slots: Vec<u32>,
    keys: Vec<u32>,
    /// Cached closed-meld verdict for minted `meld-*` rooms, invalidated whenever the room file changes.
    meld_closed: Option<bool>,
}

#[derive(Default)]
struct OwedIndex {
    strings: Interner,
    rooms: BTreeMap<String, RoomState>,
    /// Every room file a row was folded from, `(room, device, inode)` to a number.
    places: HashMap<(u32, u64, u64), u32>,
    said: CompactSaid,
    /// Reverse lookup from `"room:dm-<seat>-<hash>"` to interned `who_id`s that posted answers, so legacy DM rows
    /// without a `dm` JSON field settle on cross-room DM replies regardless of room fold order.
    dm_lane_senders: HashMap<String, SmallIds>,
    slots: Vec<OweSlot>,
    by_to: HashMap<u32, Vec<u32>>,
    by_from: HashMap<u32, Vec<u32>>,
    by_id: HashMap<Arc<str>, SmallIds>,
    by_pair: HashMap<(u32, u32), Vec<u32>>,
    live: usize,
    dead: usize,
    alias_policy: AliasPolicySnapshot,
    alias_policy_src: Option<Arc<BTreeMap<String, BTreeSet<String>>>>,
    has_alias_policy: bool,
    owners: Vec<String>,
}

fn merge_fault(a: Option<&'static str>, b: Option<&'static str>) -> Option<&'static str> {
    if a == Some("undecodable") || b == Some("undecodable") { Some("undecodable") } else { a.or(b) }
}

fn stat_ns(m: &std::fs::Metadata) -> (i64, i64) {
    (m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.ctime() * 1_000_000_000 + m.ctime_nsec())
}

fn update_tail_probe(probe: &mut Vec<u8>, data: &[u8]) {
    if data.len() >= PROBE_BYTES {
        probe.clear();
        probe.extend_from_slice(&data[data.len() - PROBE_BYTES..]);
    } else if !data.is_empty() {
        probe.extend_from_slice(data);
        if probe.len() > PROBE_BYTES {
            let drop = probe.len() - PROBE_BYTES;
            probe.drain(..drop);
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static CATCH_UP_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static ROW_SPAN_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl OwedIndex {
    fn clear_all(&mut self) {
        let owners = std::mem::take(&mut self.owners);
        *self = Self { owners, ..Self::default() };
    }

    fn place(&mut self, room: u32, dev: u64, ino: u64) -> u32 {
        let next = self.places.len() as u32;
        *self.places.entry((room, dev, ino)).or_insert(next)
    }

    fn room_dev_ino(&self, room_id: u32) -> (u64, u64) {
        self.rooms.get(self.strings.resolve(room_id)).map_or((0, 0), |st| (st.dev, st.ino))
    }

    fn drop_room_slots(&mut self, room: &str) {
        if let Some(st) = self.rooms.remove(room) {
            for s in st.slots {
                let sl = &mut self.slots[s as usize];
                if !sl.to.is_empty() {
                    sl.to.clear();
                    self.live = self.live.saturating_sub(1);
                    self.dead += 1;
                }
            }
        }
    }

    fn index_slot(&mut self, idx: u32) {
        let sl = &self.slots[idx as usize];
        let room_name = self.strings.resolve(sl.room);
        if let Some(st) = self.rooms.get_mut(room_name) { st.slots.push(idx); }
        if !self.strings.resolve(sl.frm).is_empty() { self.by_from.entry(sl.frm).or_default().push(idx); }
        if !sl.rid.is_empty() {
            if let Some(e) = self.by_id.get_mut(sl.rid.as_ref()) { e.push_raw(idx); }
            else { self.by_id.insert(Arc::clone(&sl.rid), SmallIds::One(idx)); }
        }
        for &t in sl.to.as_slice() {
            self.by_to.entry(t).or_default().push(idx);
            self.by_pair.entry((sl.frm_fold, t)).or_default().push(idx);
        }
    }

    /// Rebuild the columns once the cleared rows pass both `dead_min` (chat.owed_compact_dead_rows) and the rows still owed.
    fn compact_if_due(&mut self, dead_min: usize) {
        if self.dead < dead_min || self.dead <= self.live { return; }
        let mut kept: Vec<OweSlot> = self.slots.drain(..).filter(|s| !s.to.is_empty()).collect();
        kept.shrink_to_fit();
        self.by_to.clear(); self.by_from.clear(); self.by_id.clear(); self.by_pair.clear();
        for st in self.rooms.values_mut() { st.slots.clear(); }
        self.slots = kept;
        for idx in 0..self.slots.len() { self.index_slot(idx as u32); }
        self.by_to.shrink_to_fit(); self.by_from.shrink_to_fit();
        self.by_id.shrink_to_fit(); self.by_pair.shrink_to_fit();
        for st in self.rooms.values_mut() { st.slots.shrink_to_fit(); }
        self.live = self.slots.len();
        self.dead = 0;
    }

    fn fold_row(&mut self, ctx: &FoldRoomCtx<'_>, start: u64, end: u64, row: &FoldRow) {
        let filed: Vec<u32> = row.address_keys(ctx.room, &self.owners).iter().map(|k| self.strings.intern(k)).collect();
        if let Some(st) = self.rooms.get_mut(ctx.room) {
            for id in filed { insert_sorted(&mut st.keys, id); }
        }
        let Some(mut to) = row.admitted_recipients(ctx) else { return; };
        let (room, dev, ino) = (ctx.room, ctx.dev, ctx.ino);
        let room_id = self.strings.intern(room);
        let place = self.place(room_id, dev, ino);
        let who = fold(row.from.as_deref().unwrap_or(""));
        let key = held_key(row.commit_key());
        let (ids, named) = row.answer_of();
        let mut answered_any = false;
        if !row.is_helper_dm() && !who.is_empty() && (!ids.is_empty() || !named.is_empty()) {
            answered_any = true;
            let who_id = self.strings.intern(&who);
            self.said.add_parts(&mut self.strings, who_id, &ids, &named, key, place, end);
            let mut who_ids: Vec<u32> = vec![who_id];
            if let Some(group) = ctx.policy.groups.get(&who) {
                for alias in group {
                    if let Some(aid) = self.strings.get(alias) {
                        if !who_ids.contains(&aid) { who_ids.push(aid); }
                    }
                }
            }
            let mut lane_names = vec![dm_room(&who)];
            if let Some(group) = ctx.policy.groups.get(&who) {
                for alias in group {
                    let lane = dm_room(alias);
                    if !lane_names.contains(&lane) { lane_names.push(lane); }
                }
            }
            for lane in lane_names {
                let tag = format!("room:{lane}");
                if let Some(owners) = self.dm_lane_senders.get_mut(&tag) {
                    owners.insert_sorted(who_id);
                } else {
                    self.dm_lane_senders.insert(tag.clone(), SmallIds::One(who_id));
                }
                if let Some(tid) = self.strings.get(&tag) {
                    if !who_ids.contains(&tid) { who_ids.push(tid); }
                }
            }
            for id in &ids {
                if let Some(sids) = self.by_id.get(id.as_str()) {
                    let mut all_dead = true;
                    for &s in sids.as_slice() {
                        let sl = &mut self.slots[s as usize];
                        let mut removed = false;
                        for &wid in &who_ids {
                            if sl.to.remove_sorted(wid) { removed = true; }
                        }
                        if removed && sl.to.is_empty() {
                            self.live = self.live.saturating_sub(1); self.dead += 1;
                        }
                        if !sl.to.is_empty() { all_dead = false; }
                    }
                    if all_dead { self.by_id.remove(id.as_str()); }
                }
            }
            for n in &named {
                let mut n_ids: Vec<u32> = Vec::new();
                if let Some(nid) = self.strings.get(n) { n_ids.push(nid); }
                if let Some(group) = ctx.policy.groups.get(n) {
                    for alias in group {
                        if let Some(aid) = self.strings.get(alias) {
                            if !n_ids.contains(&aid) { n_ids.push(aid); }
                        }
                    }
                }
                for n_id in n_ids {
                    for &wid in &who_ids {
                        if let Some(sids) = self.by_pair.get(&(n_id, wid)) {
                            for &s in sids {
                                let sl_room = self.slots[s as usize].room;
                                let (sdev, sino) = if sl_room == room_id { (dev, ino) } else { self.room_dev_ino(sl_room) };
                                let sl = &mut self.slots[s as usize];
                                let after = sl.to.contains_sorted(wid) && if sl_room == room_id && sdev == dev && sino == ino {
                                    end > sl.end
                                } else {
                                    sl.key != NO_KEY && key > sl.key
                                };
                                if after && sl.to.remove_sorted(wid) && sl.to.is_empty() {
                                    self.live = self.live.saturating_sub(1); self.dead += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        if truthy(row.ack.as_ref()) {
            if let Some(cwho) = row.from.as_deref().and_then(canonical) {
                let token = if row.ackstate.as_deref() == Some("withdrawn") { format!("withdrawn:{cwho}") } else { cwho };
                let tok_id = self.strings.intern(&token);
                if let Some(st) = self.rooms.get_mut(room) {
                    for a in row.ack_ids() {
                        if let Some(v) = st.inline_acks.get_mut(a.as_str()) { v.insert_sorted(tok_id); }
                        else { st.inline_acks.insert(a.into_boxed_str(), SmallIds::One(tok_id)); }
                    }
                    st.had_answers = true;
                }
            }
            return;
        }
        if answered_any { if let Some(st) = self.rooms.get_mut(room) { st.had_answers = true; } }
        if to.is_empty() { return; }
        let rid = row.id.clone().unwrap_or_default();
        let who_id = self.strings.intern(&who);
        let sender_ids: Vec<u32> = match ctx.policy.groups.get(&who) {
            Some(group) => group.iter().filter_map(|a| self.strings.get(a)).collect(),
            None => vec![who_id],
        };
        to.retain(|name| {
            let answered_by_id = |cand_id: u32| {
                sender_ids.iter().any(|&sid| self.said.answered_id(cand_id, &rid, sid, place, end, key))
            };
            let answered_by = |cand: &str| self.strings.get(cand).is_some_and(answered_by_id);
            if let Some(dm_owners) = self.dm_lane_senders.get(name) {
                if dm_owners.as_slice().iter().any(|&oid| answered_by_id(oid)) {
                    return false;
                }
            }
            match ctx.policy.groups.get(name) {
                Some(group) => !group.iter().any(|a| answered_by(a)),
                None => !answered_by(name),
            }
        });
        if to.is_empty() { return; }
        let frm_str = row.from.as_deref().and_then(canonical).unwrap_or_default();
        let frm = self.strings.intern(&frm_str);
        let mut to_ids: Vec<u32> = to.iter().map(|n| self.strings.intern(n)).collect();
        to_ids.sort_unstable();
        to_ids.dedup();
        let ts_epoch = row.ts.as_deref().and_then(fleetd_infra::time::strict_ts_epoch).map_or(NO_TS_EPOCH, |e| e as i64);
        let custom_dm_display = row.dm.as_ref().filter(|v| truthy(Some(v))).is_some_and(|dm_val| {
            let dm = py_str(dm_val);
            let Some(dm_canon) = canonical(&dm) else { return true };
            let shown = row.dm_display.as_ref().filter(|v| truthy(Some(v))).map(py_str).unwrap_or_else(|| dm.clone());
            let trimmed = shown.trim().trim_start_matches('@');
            let picked = if crate::names::is_seat_token(trimmed) { trimmed } else { dm.trim().trim_start_matches('@') };
            let shown_fold = canonical(picked).unwrap_or_else(|| picked.to_ascii_lowercase());
            shown_fold != dm_canon
        });
        let has_dm = row.dm.as_ref().is_some_and(|v| truthy(Some(v)));
        let dm_unparseable = has_dm && row.dm.as_ref().and_then(|v| canonical(&py_str(v))).is_none();
        let needs_row_recipient = custom_dm_display
            || dm_unparseable
            || (has_dm && !room.starts_with(DM_PREFIX))
            || row.mentions.mixed_act_fyi;
        let mut flags = 0u16;
        if row.is_review_ask() { flags |= SLOT_REVIEW_ASK; }
        if custom_dm_display { flags |= SLOT_CUSTOM_DM_DISPLAY; }
        if has_dm { flags |= SLOT_HAS_DM; }
        if row.mentions.declared_fyi_only { flags |= SLOT_DECLARED_FYI_ONLY; }
        if needs_row_recipient { flags |= SLOT_NEEDS_ROW_RECIPIENT; }
        if row.mentions.explicit_ask || row.has_paged_ask() { flags |= SLOT_EXPLICIT_ASK; }
        if row.mentions.closed_meld_outcome { flags |= SLOT_CLOSED_MELD_OUTCOME; }
        if row.is_helper_dm() { flags |= SLOT_HELPER_DM; }
        if row.has_closes { flags |= SLOT_HAS_CLOSES; }
        let idx = self.slots.len() as u32;
        self.slots.push(OweSlot {
            room: room_id, start, end,
            rid: Arc::from(rid.as_str()), frm, frm_fold: who_id, key, to: SmallIds::from_sorted(to_ids),
            ts_epoch,
            flags,
        });
        self.index_slot(idx);
        self.live += 1;
    }

    fn fold_bytes(&mut self, ctx: &FoldRoomCtx<'_>, base: u64, data: &[u8]) -> (Option<&'static str>, bool) {
        let mut fault = std::str::from_utf8(data).is_err().then_some("undecodable");
        let (mut raw, mut ok, mut pos) = (0usize, 0usize, base);
        let pieces: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
        let last = pieces.len().saturating_sub(1);
        for (n, chunk) in pieces.iter().enumerate() {
            let end = pos + chunk.len() as u64 + u64::from(n < last);
            if !chunk.is_empty() {
                raw += 1;
                if let Ok(row) = serde_json::from_str::<FoldRow>(&String::from_utf8_lossy(chunk)) {
                    ok += 1;
                    self.fold_row(ctx, pos, end, &row);
                }
            }
            pos = end;
        }
        if fault.is_none() && ok != raw { fault = Some("torn-rows"); }
        (fault, !data.is_empty() && !data.ends_with(b"\n"))
    }

    #[allow(clippy::too_many_arguments)]
    fn rebase_room_reborn(
        &mut self,
        room: &str,
        old_dev: u64,
        old_ino: u64,
        new_dev: u64,
        new_ino: u64,
        total_cut: u64,
        new_off: u64,
        new_head_probe: Vec<u8>,
    ) {
        let old_slots = self
            .rooms
            .get_mut(room)
            .map(|st| std::mem::take(&mut st.slots))
            .unwrap_or_default();
        let mut kept_slots = Vec::with_capacity(old_slots.len());
        for s in old_slots {
            let sl = &mut self.slots[s as usize];
            if sl.start < total_cut {
                if !sl.to.is_empty() {
                    sl.to.clear();
                    self.live = self.live.saturating_sub(1);
                    self.dead += 1;
                }
            } else {
                sl.start -= total_cut;
                sl.end -= total_cut;
                kept_slots.push(s);
            }
        }
        if let Some(room_id) = self.strings.get(room) {
            let (old, new) = (self.place(room_id, old_dev, old_ino), self.place(room_id, new_dev, new_ino));
            for last in self.said.named.values_mut().flatten().filter(|last| last.place == old) {
                last.place = new;
                last.end = last.end.saturating_sub(total_cut);
            }
        }
        if let Some(st) = self.rooms.get_mut(room) {
            st.slots = kept_slots;
            st.dev = new_dev;
            st.ino = new_ino;
            st.off = new_off;
            st.head_probe = new_head_probe;
            st.meld_closed = None;
        }
    }

    fn fold_room(
        &mut self,
        store: &ChatStore,
        room: &str,
        meta: &std::fs::Metadata,
        dm_target: Option<&str>,
        policy: &AliasPolicySnapshot,
    ) -> Result<bool, &'static str> {
        let (dev, ino, size) = (meta.dev(), meta.ino(), meta.size());
        let (mtime_ns, ctime_ns) = stat_ns(meta);
        let can_append = self.rooms.get(room).is_some_and(|st| {
            st.dev == dev && st.ino == ino && !st.unterminated && size > st.off && st.dm_target.as_deref() == dm_target
        });
        // fail-open-allow: open errors map directly to Err("unreadable") and emit a closed index fault
        let (mut fh, fmeta) = open_log(store, room).map_err(|_| "unreadable")?;
        let (fdev, fino, fsize) = (fmeta.dev(), fmeta.ino(), fmeta.size());
        let (fmtime, fctime) = stat_ns(&fmeta);
        let (mut base, mut data, mut incremental) = (0u64, Vec::new(), false);
        if can_append && fdev == dev && fino == ino && fsize > self.rooms[room].off {
            let off = self.rooms[room].off;
            let head_ok = {
                let expected = &self.rooms[room].head_probe;
                if expected.is_empty() {
                    true
                } else {
                    use std::os::unix::fs::FileExt;
                    let mut got = vec![0u8; expected.len()];
                    fh.read_exact_at(&mut got, 0).is_ok() && got == *expected
                }
            };
            if head_ok {
                if off == 0 {
                    fh.read_to_end(&mut data).map_err(|_| "unreadable")?;
                    incremental = true;
                } else {
                    fh.seek(SeekFrom::Start(off - 1)).and_then(|_| fh.read_to_end(&mut data)).map_err(|_| "unreadable")?;
                    if data.first() == Some(&b'\n') { data.remove(0); base = off; incremental = true; }
                }
            }
        }
        if !incremental {
            if let Some((old_dev, old_ino, old_off, tail_probe)) = self.rooms.get(room).and_then(|st| {
                (st.fault.is_none()
                    && !st.unterminated
                    && st.dm_target.as_deref() == dm_target
                    && st.off > 0
                    && !st.tail_probe.is_empty()
                    && (st.dev, st.ino) != (fdev, fino))
                .then(|| (st.dev, st.ino, st.off, st.tail_probe.clone()))
            }) {
                if let Some(total_cut) = crate::rotate::carried_forward_cut(store, room, old_dev, old_ino, (fdev, fino)) {
                    let tail_len = tail_probe.len() as u64;
                    if total_cut > 0 && old_off > total_cut {
                        let new_off = old_off - total_cut;
                        if new_off >= tail_len && new_off <= fsize {
                            use std::os::unix::fs::FileExt;
                            let mut got_tail = vec![0u8; tail_probe.len()];
                            let mut head_probe = vec![0u8; fsize.min(PROBE_BYTES as u64) as usize];
                            let verified = fh.read_exact_at(&mut got_tail, new_off - tail_len).is_ok()
                                && got_tail == tail_probe
                                && got_tail.last() == Some(&b'\n')
                                && (head_probe.is_empty() || fh.read_exact_at(&mut head_probe, 0).is_ok());
                            if verified {
                                fh.seek(SeekFrom::Start(new_off)).and_then(|_| fh.read_to_end(&mut data)).map_err(|_| "unreadable")?;
                                self.rebase_room_reborn(room, old_dev, old_ino, fdev, fino, total_cut, new_off, head_probe);
                                base = new_off;
                                incremental = true;
                            }
                        }
                    }
                }
            }
        }
        if !incremental {
            if self.rooms.get(room).is_some_and(|st| st.had_answers) { return Ok(true); }
            self.drop_room_slots(room);
            data.clear();
            fh.seek(SeekFrom::Start(0)).and_then(|_| fh.read_to_end(&mut data)).map_err(|_| "unreadable")?;
            base = 0;
            let head_probe = data[..data.len().min(PROBE_BYTES)].to_vec();
            self.rooms.insert(
                room.to_string(),
                RoomState {
                    dev: fdev,
                    ino: fino,
                    head_probe,
                    dm_target: dm_target.map(str::to_string),
                    ..Default::default()
                },
            );
        }
        let end_off = base + data.len() as u64;
        let ctx = FoldRoomCtx { room, dm_target, policy, dev: fdev, ino: fino };
        let (chunk_fault, unterminated) = self.fold_bytes(&ctx, base, &data);
        if let Some(st) = self.rooms.get_mut(room) {
            if st.head_probe.len() < PROBE_BYTES && end_off > 0 {
                use std::os::unix::fs::FileExt;
                let take = end_off.min(PROBE_BYTES as u64) as usize;
                let mut probe = vec![0u8; take];
                if fh.read_exact_at(&mut probe, 0).is_ok() {
                    st.head_probe = probe;
                }
            }
            update_tail_probe(&mut st.tail_probe, &data);
            st.dev = fdev; st.ino = fino; st.seen_size = fsize.max(end_off);
            st.seen_mtime_ns = fmtime.max(mtime_ns); st.seen_ctime_ns = fctime.max(ctime_ns);
            st.off = end_off; st.unterminated = unterminated;
            st.dm_target = dm_target.map(str::to_string);
            st.fault = if incremental { merge_fault(st.fault, chunk_fault) } else { chunk_fault };
            st.meld_closed = None;
        }
        Ok(false)
    }

    fn unchanged_room(&self, room: &str, m: &std::fs::Metadata, dm_target: Option<&str>) -> bool {
        self.rooms.get(room).is_some_and(|st| {
            let (mt, ct) = stat_ns(m);
            st.dev == m.dev()
                && st.ino == m.ino()
                && st.seen_size == m.size()
                && st.seen_mtime_ns == mt
                && st.seen_ctime_ns == ct
                && st.dm_target.as_deref() == dm_target
        })
    }

    /// Return whether both namespaces were listed. Individual unreadable rooms are still named for a direct read.
    fn catch_up(&mut self, store: &ChatStore, faults: &mut Vec<Fault>) -> bool {
        #[cfg(test)]
        CATCH_UP_CALLS.with(|c| c.set(c.get() + 1));
        self.owners = crate::needs_act::owner_names(&store.settings());
        let alias_map = crate::roster::load_alias_map(store);
        let same_alias_arc = self.has_alias_policy
            && self.alias_policy_src.as_ref().is_some_and(|prev| Arc::ptr_eq(prev, &alias_map));
        let (policy, mut need_rescan) = if same_alias_arc {
            (std::mem::take(&mut self.alias_policy), false)
        } else {
            let next = AliasPolicySnapshot::from_map(&alias_map);
            let changed = self.has_alias_policy && self.alias_policy != next;
            (next, changed)
        };
        let mut listed = Vec::new();
        let mut complete = true;
        for (dm, kind, w) in [(false, "room-namespace", "rooms"), (true, "dm-namespace", "dm")] {
            if let Err(e) = crate::readop::list_rooms_into(store, dm, &mut listed) {
                complete = false;
                faults.push(mk_fault(kind, w, crate::readop::py_exc_name(&e)));
            }
        }
        let listed_set: BTreeSet<&str> = listed.iter().map(String::as_str).collect();
        let gone: Vec<String> = self.rooms.keys().filter(|r| !listed_set.contains(r.as_str())).cloned().collect();
        for r in gone {
            if self.rooms.get(&r).is_some_and(|st| st.had_answers) { need_rescan = true; }
            self.drop_room_slots(&r);
        }
        let mut metas = Vec::with_capacity(listed.len());
        for room in listed {
            let dm_target = room.starts_with(DM_PREFIX).then(|| store.resolve_dm_target(&room).ok()).flatten();
            match std::fs::symlink_metadata(store.room_path(&room)) {
                Ok(m) => {
                    if let Some(st) = self.rooms.get(&room) {
                        let append_only = st.dev == m.dev()
                            && st.ino == m.ino()
                            && !st.unterminated
                            && m.size() >= st.off
                            && st.dm_target.as_deref() == dm_target.as_deref();
                        let reborn_candidate = !append_only
                            && st.fault.is_none()
                            && !st.unterminated
                            && st.dm_target.as_deref() == dm_target.as_deref()
                            && st.off > 0
                            && !st.tail_probe.is_empty()
                            && (st.dev, st.ino) != (m.dev(), m.ino())
                            && crate::rotate::carried_forward_cut(store, &room, st.dev, st.ino, (m.dev(), m.ino()))
                                .is_some_and(|cut| {
                                    cut > 0
                                        && st.off > cut
                                        && st.off - cut >= st.tail_probe.len() as u64
                                        && st.off - cut <= m.size()
                                });
                        if !self.unchanged_room(&room, &m, dm_target.as_deref())
                            && !append_only
                            && !reborn_candidate
                            && st.had_answers
                        {
                            need_rescan = true;
                        }
                    }
                    metas.push((room, m, dm_target));
                }
                Err(e) => {
                    if self.rooms.get(&room).is_some_and(|st| st.had_answers) { need_rescan = true; }
                    self.drop_room_slots(&room);
                    faults.push(mk_fault("lane", &room, crate::readop::py_exc_name(&e)));
                }
            }
        }
        for pass in 0..2 {
            if need_rescan { self.clear_all(); need_rescan = false; }
            let mut restart = false;
            for (room, meta, dm_target) in &metas {
                if !self.unchanged_room(room, meta, dm_target.as_deref()) {
                    match self.fold_room(store, room, meta, dm_target.as_deref(), &policy) {
                        Ok(true) if pass == 0 => { need_rescan = true; restart = true; break; }
                        Ok(_) => {}
                        Err(why) => { faults.push(mk_fault("index", room, why)); continue; }
                    }
                }
                if let Some(f) = self.rooms.get(room).and_then(|st| st.fault) { faults.push(mk_fault("index", room, f)); }
            }
            if !restart { break; }
        }
        self.alias_policy = policy;
        self.alias_policy_src = Some(alias_map);
        self.has_alias_policy = true;
        /// Dead-slot floor before compacting the owed index.
        const OWED_COMPACT_DEAD_ROWS: usize = 4_096;
        self.compact_if_due(OWED_COMPACT_DEAD_ROWS);
        complete
    }

    fn sort_slots(&self, picked: BTreeSet<usize>) -> Vec<usize> {
        let mut out: Vec<usize> = picked.into_iter().collect();
        out.sort_by(|&a, &b| {
            let (sa, sb) = (&self.slots[a], &self.slots[b]);
            let (ra, rb) = (self.strings.resolve(sa.room), self.strings.resolve(sb.room));
            (ra.starts_with(DM_PREFIX), ra, sa.start).cmp(&(rb.starts_with(DM_PREFIX), rb, sb.start))
        });
        out
    }

    fn collect_slots(&self, query: &Query<'_>) -> Vec<usize> {
        let mut picked = BTreeSet::new();
        match query {
            Query::From(names) | Query::AsksFrom(names) => {
                let asks = matches!(query, Query::AsksFrom(_));
                for scf in names {
                    if let Some(fid) = self.strings.get(scf) {
                        if let Some(sids) = self.by_from.get(&fid) {
                            picked.extend(sids.iter().map(|&s| s as usize).filter(|&s| {
                                let sl = &self.slots[s];
                                !sl.to.is_empty() && (!asks || sl.explicit_ask())
                            }));
                        }
                    }
                }
            }
            Query::FromRid { names, rid } => {
                for scf in names {
                    if let Some(fid) = self.strings.get(scf) {
                        if let Some(sids) = self.by_from.get(&fid) {
                            picked.extend(sids.iter().map(|&s| s as usize).filter(|&s| {
                                let sl = &self.slots[s];
                                !sl.to.is_empty() && sl.rid.as_ref() == *rid
                            }));
                        }
                    }
                }
            }
            Query::To { names, only_from_fold } => {
                let only_id = match only_from_fold {
                    Some(f) => match self.strings.get(f) { Some(id) => Some(id), None => return Vec::new() },
                    None => None,
                };
                for n in names {
                    if let Some(nid) = self.strings.get(n) {
                        if let Some(sids) = self.by_to.get(&nid) {
                            picked.extend(sids.iter().map(|&s| s as usize).filter(|&s| {
                                let sl = &self.slots[s];
                                sl.to.contains_sorted(nid) && only_id.is_none_or(|f| sl.frm_fold == f)
                            }));
                        }
                    }
                }
            }
            Query::LaneAsks(names) => {
                let ids: Vec<u32> = names.iter().filter_map(|n| self.strings.get(n)).collect();
                for (_, st) in self.rooms.iter().filter(|(room, _)| room.starts_with(DM_PREFIX)) {
                    if ids.iter().any(|id| st.keys.binary_search(id).is_ok()) {
                        picked.extend(st.slots.iter().map(|&s| s as usize).filter(|&s| {
                            let sl = &self.slots[s];
                            sl.explicit_ask() && !names.iter().any(|n| self.said.answered_by(&self.strings, n, &sl.rid))
                        }));
                    }
                }
            }
        }
        self.sort_slots(picked)
    }
}

pub(crate) enum Query<'a> {
    From(BTreeSet<String>),
    /// [`Query::From`]'s rows that can be an ask: `pending::is_ask` is true of no other.
    AsksFrom(BTreeSet<String>),
    FromRid { names: BTreeSet<String>, rid: &'a str },
    To { names: BTreeSet<String>, only_from_fold: Option<&'a str> },
    /// Asks in any DM lane that names one of `names`, less those `names` answered; the lane owner's answer ends none here. A
    /// superset: the asker holds each row to its own recipient rule.
    LaneAsks(BTreeSet<String>),
}

#[derive(Default)]
struct StoreIndexes {
    tick: u64,
    by_dir: HashMap<PathBuf, (u64, Arc<Mutex<OwedIndex>>)>,
}

/// One owed index per chat store this process read, past MAX_STORES evicting the least-recently-used
/// idle store (never bulk-wiping warm sibling stores).
static INDEXES: OnceLock<Mutex<StoreIndexes>> = OnceLock::new();

impl fleetd_infra::heap::HeapSize for SmallIds {
    fn heap_bytes(&self) -> usize {
        match self {
            SmallIds::One(_) => 0,
            SmallIds::Many(ids) => size_of_val::<[u32]>(ids),
        }
    }
}

fleetd_infra::heap_size!(Interner; by_str, strings);
fleetd_infra::heap_opaque!(NamedPlace);
fleetd_infra::heap_size!(CompactSaid; ids, named);
fleetd_infra::heap_size!(RoomState; head_probe, tail_probe, inline_acks, slots, keys);
fleetd_infra::heap_size!(OweSlot; rid, to);
fleetd_infra::heap_size!(OwedIndex; strings, rooms, places, said, dm_lane_senders, slots, by_to, by_from, by_id, by_pair);

/// The owed index: every owed row of the store (its slot and four lookups), folded once and then by what was appended.
/// A slot that stops being owed is dead until a compaction drops it, so it is bounded by the rows owed now, not by
/// history; it is the store's whole owed set held at once.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, peek, take_sampled, HeapSize, Reading};
    let Some(all) = INDEXES.get() else { return Vec::new() };
    let reading = Reading::new("chat.owedindex", "owedindex.rs:INDEXES", "the store's owed rows (dead slots compacted), MAX_STORES stores");
    let stores: Vec<(PathBuf, Arc<Mutex<OwedIndex>>)> = match peek(all) {
        Ok(all) => all.by_dir.iter().map(|(p, (_, i))| (p.clone(), Arc::clone(i))).collect(),
        Err(why) => return vec![reading.skipped(why)],
    };
    let (mut slots, mut bytes, mut sampled) = (0usize, 0u64, false);
    for (path, idx) in &stores {
        // A store's index a call holds is not waited for: the reading says which were skipped.
        match peek(idx) {
            Ok(idx) => {
                slots += idx.slots.len();
                bytes += bytes_of(&*idx) + path.heap_bytes() as u64;
                sampled |= take_sampled();
            }
            Err(why) => return vec![reading.entries(slots).skipped(why)],
        }
    }
    let reading = reading.entries(slots).bytes(bytes);
    vec![if sampled { reading.estimate() } else { reading }]
}

fn store_index(chat_dir: &Path) -> Arc<Mutex<OwedIndex>> {
    let mut g = INDEXES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    g.tick = g.tick.wrapping_add(1);
    let tick = g.tick;
    if let Some((used, idx)) = g.by_dir.get_mut(chat_dir) {
        *used = tick;
        return Arc::clone(idx);
    }
    if g.by_dir.len() >= MAX_STORES {
        if let Some(victim) = g
            .by_dir
            .iter()
            .filter(|(_, (_, v))| Arc::strong_count(v) == 1)
            .min_by_key(|(_, (used, _))| *used)
            .map(|(k, _)| k.clone())
        {
            g.by_dir.remove(&victim);
        }
    }
    let idx = Arc::new(Mutex::new(OwedIndex::default()));
    g.by_dir.insert(chat_dir.to_path_buf(), (tick, Arc::clone(&idx)));
    idx
}

/// The listing is not a guarantee at open time. Match wake's regular, nonblocking, no-follow reads both when
/// folding a room and when reopening an indexed span.
fn open_log(store: &ChatStore, room: &str) -> std::io::Result<(File, std::fs::Metadata)> {
    let path = store.room_path(room);
    let fh = fleetd_infra::fs::open_no_follow(&path, File::options().read(true), true)?;
    let meta = fh.metadata()?;
    if !meta.is_file() { return Err(std::io::ErrorKind::InvalidData.into()); }
    Ok((fh, meta))
}

/// The room files one query has opened, with the `(device, inode, size)` each was opened at.
pub(crate) type OpenFiles = HashMap<String, Result<(u64, u64, u64, File), &'static str>>;

const ROTATED: &str = "rotated or unreadable since the ledger read it";

/// One room line by its span, read from the room file (it lies in tmpfs) while that is still the file the index folded.
fn read_row_span(store: &ChatStore, files: &mut OpenFiles, room: &str, (dev, ino): (u64, u64), start: u64, end: u64) -> Result<Row, &'static str> {
    use std::os::unix::fs::FileExt;
    #[cfg(test)]
    ROW_SPAN_READS.with(|c| c.set(c.get() + 1));
    if !files.contains_key(room) {
        // fail-open-allow: open errors return Err(ROTATED) and emit a closed row fault
        let opened = open_log(store, room).map(|(fh, m)| (m.dev(), m.ino(), m.size(), fh)).map_err(|_| ROTATED);
        files.insert(room.to_owned(), opened);
    }
    let (fdev, fino, fsize, fh) = files[room].as_ref().map_err(|e| *e)?;
    if (*fdev, *fino) != (dev, ino) || end < start || *fsize < end { return Err(ROTATED); }
    let mut buf = vec![0u8; (end - start) as usize];
    fh.read_exact_at(&mut buf, start).map_err(|_| ROTATED)?;
    serde_json::from_str(&String::from_utf8_lossy(&buf)).map_err(|_| "undecodable")
}

pub(crate) struct RoomsFor {
    pub complete: bool,
    pub named: BTreeSet<String>,
    pub plain: Vec<String>,
}

/// A pass-scoped view of the caught-up owed index's per-room key sets: caught up ONCE at the start of a multi-seat
/// beacon census pass so every seat in the loop answers [`RoomsSnapshot::rooms_for`] in pure memory without repeating
/// `OwedIndex::catch_up` (directory walks, `stat` on every room, and DM target resolves) per seat.
pub(crate) struct RoomsSnapshot {
    complete: bool,
    by_str: HashMap<Arc<str>, u32>,
    rooms: Vec<(String, bool, Vec<u32>)>,
    fault_rooms: Vec<String>,
    plain: Vec<String>,
}

/// A mention or broadcast inside another lane is not a reason to scan it. Keep faults as obligations, though:
/// if wake cannot admit one, the census cannot prove absence by omission.
fn census_room(room: &str, fault: bool, room_keys: &[u32], ids: &[u32], keys: &BTreeSet<String>) -> bool {
    fault || (ids.iter().any(|id| room_keys.binary_search(id).is_ok())
        && (!room.starts_with(DM_PREFIX) || keys.contains(&format!("room:{room}"))))
}

impl RoomsSnapshot {
    pub(crate) fn rooms_for(&self, keys: &BTreeSet<String>) -> RoomsFor {
        let ids: Vec<u32> = keys.iter().filter_map(|k| self.by_str.get(k.as_str()).copied()).collect();
        let mut named: BTreeSet<String> = self
            .rooms
            .iter()
            .filter(|(r, has_fault, room_keys)| census_room(r, *has_fault, room_keys, &ids, keys))
            .map(|(r, _, _)| r.clone())
            .collect();
        named.extend(self.fault_rooms.iter().cloned());
        RoomsFor { complete: self.complete, named, plain: self.plain.clone() }
    }
}

pub(crate) fn rooms_snapshot(store: &ChatStore) -> RoomsSnapshot {
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    let mut faults = Vec::new();
    let complete = idx.catch_up(store, &mut faults);
    let rooms = idx
        .rooms
        .iter()
        .map(|(r, st)| (r.clone(), st.fault.is_some(), st.keys.clone()))
        .collect();
    let fault_rooms = faults
        .into_iter()
        .filter(|f| matches!(f.kind.as_str(), "index" | "lane"))
        .map(|f| f.r#where)
        .collect();
    let plain = idx.rooms.keys().filter(|r| !r.starts_with(DM_PREFIX)).cloned().collect();
    let by_str = idx.strings.by_str.clone();
    RoomsSnapshot { complete, by_str, rooms, fault_rooms, plain }
}

pub(crate) fn rooms_for(store: &ChatStore, keys: &BTreeSet<String>) -> RoomsFor {
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    let mut faults = Vec::new();
    let complete = idx.catch_up(store, &mut faults);
    let ids: Vec<u32> = keys.iter().filter_map(|k| idx.strings.get(k)).collect();
    let mut named: BTreeSet<String> = idx.rooms.iter()
        .filter(|(r, st)| census_room(r, st.fault.is_some(), &st.keys, &ids, keys))
        .map(|(r, _)| r.clone()).collect();
    named.extend(faults.into_iter().filter(|f| matches!(f.kind.as_str(), "index" | "lane")).map(|f| f.r#where));
    let plain = idx.rooms.keys().filter(|r| !r.starts_with(DM_PREFIX)).cloned().collect();
    RoomsFor { complete, named, plain }
}

/// Whether `who` answered `rid` in any room: a row from `who` whose answer ids name `rid` (`reply_to`, an ack, or a sealed verdict tag's `re=`).
pub(crate) fn answered(store: &ChatStore, who: &str, rid: &str) -> bool {
    if who.is_empty() || rid.is_empty() { return false; }
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    let mut faults = Vec::new();
    idx.catch_up(store, &mut faults);
    let folded = fold(who);
    match idx.alias_policy.groups.get(&folded) {
        Some(group) => group.iter().any(|a| idx.said.answered_by(&idx.strings, a, rid)),
        None => idx.said.answered_by(&idx.strings, &folded, rid),
    }
}

/// Whether anyone but `sender` answered `rid`, as [`answered`] reads an answer, whoever it was from.
pub(crate) fn answered_by_another(store: &ChatStore, sender: &str, rid: &str) -> bool {
    if rid.is_empty() { return false; }
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    let mut faults = Vec::new();
    idx.catch_up(store, &mut faults);
    idx.said.answered_by_any_but(&idx.strings, &fold(sender), rid)
}

fn resolve_slot_to(
    store: &ChatStore,
    idx: &OwedIndex,
    s: usize,
    extra_from_names: Option<&BTreeSet<String>>,
    acks_by_room: &mut HashMap<u32, Arc<crate::pending::AckMap>>,
    faults: &mut Vec<Fault>,
) -> Option<BTreeSet<String>> {
    let sl_room = idx.slots[s].room;
    let sl_frm = idx.slots[s].frm;
    let room_name = idx.strings.resolve(sl_room);
    let frm_name = idx.strings.resolve(sl_frm);
    let by_room = acks_by_room.entry(sl_room).or_insert_with(|| {
        let (map, f) = crate::pending::ack_map_shared(store, room_name);
        if let Some(f) = f { faults.push(mk_fault("acks", room_name, &f)); }
        map
    });
    let sl = &idx.slots[s];
    let file_by = by_room.get(sl.rid.as_ref());
    let inline_by = idx.rooms.get(room_name).and_then(|st| st.inline_acks.get(sl.rid.as_ref()));
    let has_tok = |want: &str| {
        file_by.is_some_and(|b| b.contains_str(want))
            || inline_by.is_some_and(|toks| toks.as_slice().iter().any(|&tid| idx.strings.resolve(tid) == want))
    };
    let withdrawn = has_tok(&format!("withdrawn:{frm_name}"))
        || idx.alias_policy.groups.get(frm_name).is_some_and(|g| g.iter().any(|a| has_tok(&format!("withdrawn:{a}"))))
        || extra_from_names.is_some_and(|names| names.iter().any(|n| has_tok(&format!("withdrawn:{n}"))));
    if withdrawn { return None; }
    let mut to: BTreeSet<String> = sl.to.as_slice().iter().map(|&id| idx.strings.resolve(id).to_string()).collect();
    if file_by.is_some() || inline_by.is_some() {
        let dm_tag = format!("room:{room_name}");
        let dm_matches_room = |tok: &str| {
            let lane = dm_room(tok);
            lane == room_name || idx.alias_policy.links_lanes(&lane, room_name)
        };
        let dm_acked = file_by.is_some_and(|b| {
            b.iter().any(|opt| opt.is_some_and(|tok| tok != "withdrawn:None" && dm_matches_room(tok)))
        }) || inline_by.is_some_and(|toks| {
            toks.as_slice().iter().any(|&tid| dm_matches_room(idx.strings.resolve(tid)))
        });
        let acked_by_alias = |n: &str| {
            has_tok(n) || idx.alias_policy.groups.get(n).is_some_and(|g| g.iter().any(|a| has_tok(a)))
        };
        to.retain(|n| !(acked_by_alias(n) || (*n == dm_tag && dm_acked)));
    }
    (!to.is_empty()).then_some(to)
}

#[allow(clippy::too_many_arguments)]
fn resolve_slot(
    store: &ChatStore,
    idx: &OwedIndex,
    s: usize,
    extra_from_names: Option<&BTreeSet<String>>,
    acks_by_room: &mut HashMap<u32, Arc<crate::pending::AckMap>>,
    files: &mut OpenFiles,
    faults: &mut Vec<Fault>,
) -> Option<Owe> {
    let to = resolve_slot_to(store, idx, s, extra_from_names, acks_by_room, faults)?;
    let owe = idx.meta(s, to);
    match read_row_span(store, files, &owe.room, (owe.dev, owe.ino), owe.start, owe.end) {
        Ok(row) => Some(Owe { room: owe.room, dev: owe.dev, ino: owe.ino, end: owe.end, rid: owe.rid, frm: owe.frm, to: owe.to, row }),
        Err(why) => { faults.push(mk_fault("row", &owe.room, why)); None }
    }
}

/// Pre-filtered owed-index output for `reach::sweep`: `owed_keys`, `active` reviewer queue totals, and
/// exact 1-based `review_positions` are folded in-memory from `OweSlot` + `AckMap`, while candidate
/// non-ancient, unlatched, past-threshold slots are returned as metadata (`OweMeta`) so `reach.rs`
/// lazily loads room-log spans ONLY for rows that survive eligibility + reach/unanswered checks.
#[derive(Default)]
pub(crate) struct ReachSweepData {
    pub owes: Vec<OweMeta>,
    pub owed_keys: BTreeSet<String>,
    pub active: BTreeMap<String, usize>,
    pub review_positions: HashMap<(String, String), usize>,
}

/// Scoped metadata-first owed-index query for `reach::sweep`: computes `owed_keys`, `active` reviewer
/// queues, and exact review `queue_position`s without reading room-log spans from disk; returns
/// `OweMeta` for non-ancient, unlatched, past-threshold candidates so `reach.rs` skips disk span reads
/// for already-reached, FYI-only, `ASK_CLOSE`, and closed-meld rows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn query_reach_sweep(
    store: &ChatStore,
    keys: &BTreeMap<String, String>,
    latch: &serde_json::Map<String, Value>,
    now: f64,
    reach_s: i64,
    reroute_s: i64,
    max_age_s: i64,
    faults: &mut Vec<Fault>,
) -> ReachSweepData {
    if keys.is_empty() {
        return ReachSweepData::default();
    }
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    idx.catch_up(store, faults);
    let idx = &mut *idx;

    let names: BTreeSet<String> = keys.keys().cloned().collect();
    let slots = idx.collect_slots(&Query::To { names, only_from_fold: None });
    let mut acks_by_room: HashMap<u32, Arc<crate::pending::AckMap>> = HashMap::new();
    let mut surviving: Vec<(i64, Arc<str>, usize, BTreeSet<String>)> = Vec::with_capacity(slots.len());
    for s in slots {
        let Some(ts) = idx.slots[s].ts_epoch() else { continue };
        let Some(to) = resolve_slot_to(store, idx, s, None, &mut acks_by_room, faults) else { continue };
        surviving.push((ts, Arc::clone(&idx.slots[s].rid), s, to));
    }
    surviving.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let owners = crate::needs_act::owner_names(&store.settings());
    let mut out = ReachSweepData::default();
    for (ts, rid, s, to) in surviving {
        let age_s = (now - ts as f64).max(0.0);
        let ancient = max_age_s > 0 && age_s > max_age_s as f64;
        let sl = &idx.slots[s];
        let (is_review, custom_dm) = (sl.is_review_ask(), sl.has_custom_dm_display());
        let frm_name = idx.strings.resolve(sl.frm);
        let review_overdue = reroute_s > 0 && age_s >= reroute_s as f64;
        let reach_overdue = reach_s > 0 && age_s >= reach_s as f64;
        let mut need_candidate = false;
        for cf in &to {
            let Some(shown) = keys.get(cf) else { continue };
            if !frm_name.is_empty() && crate::names::recipient_matches(cf, frm_name) {
                continue;
            }
            out.owed_keys.insert(format!("{rid}:{cf}"));
            let shown_fold = canonical(shown).unwrap_or_else(|| shown.to_ascii_lowercase());
            if is_review {
                let place = {
                    let n = out.active.entry(cf.clone()).or_default();
                    *n += 1;
                    *n
                };
                if !ancient && review_overdue && (custom_dm || !latch.contains_key(&format!("review:{rid}:{shown_fold}"))) {
                    out.review_positions.insert((rid.to_string(), cf.clone()), place);
                    need_candidate = true;
                }
            }
            if !ancient && reach_overdue && (custom_dm || !latch.contains_key(&format!("{rid}:{shown_fold}"))) {
                need_candidate = true;
            }
        }
        if !need_candidate {
            continue;
        }
        let mut owe = idx.meta(s, to);
        // Still handed on: a review ask's own clock runs whatever its meld says.
        owe.room_meld_closed = over_with_its_meld(store, idx, &owe, &owners);
        out.owes.push(owe);
    }
    out
}

/// Metadata-first owed-index output for `reach::read(..., Some(sender), now)` (`chat.pending`):
/// computes `active` reviewer queues and exact 1-based `review_positions` across `sender` and peer
/// review asks in pure memory from `OweSlot` (zero disk span reads for peer review asks!) and returns
/// `OweMeta` for `sender`'s own rows so `reach.rs` lazily loads spans ONLY for active review asks and
/// unreached `reach_overdue` rows.
#[derive(Default)]
pub(crate) struct ReachSenderData {
    pub owes: Vec<OweMeta>,
    pub active: BTreeMap<String, usize>,
    pub review_positions: HashMap<(String, String), usize>,
}

/// Scoped metadata-first owed-index query for `reach::read(..., Some(sender), now)`.
pub(crate) fn query_reach_for_sender(
    store: &ChatStore,
    sender_canon: &str,
    roster_names: &BTreeSet<String>,
    faults: &mut Vec<Fault>,
) -> ReachSenderData {
    if sender_canon.is_empty() || roster_names.is_empty() {
        return ReachSenderData::default();
    }
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    idx.catch_up(store, faults);
    let idx = &mut *idx;
    let Some(sender_id) = idx.strings.get(sender_canon) else { return ReachSenderData::default() };
    let mut roster_ids: Vec<u32> = roster_names.iter().filter_map(|n| idx.strings.get(n)).collect();
    if roster_ids.is_empty() {
        return ReachSenderData::default();
    }
    roster_ids.sort_unstable();
    roster_ids.dedup();
    let mut mine_picked = BTreeSet::new();
    if let Some(sids) = idx.by_from.get(&sender_id) {
        for &s in sids {
            let sl = &idx.slots[s as usize];
            if sl.to.as_slice().iter().any(|tid| roster_ids.binary_search(tid).is_ok()) {
                mine_picked.insert(s as usize);
            }
        }
    }
    if mine_picked.is_empty() {
        return ReachSenderData::default();
    }
    let mine_slots = idx.sort_slots(mine_picked);
    let mut acks_by_room: HashMap<u32, Arc<crate::pending::AckMap>> = HashMap::new();
    let owners = crate::needs_act::owner_names(&store.settings());
    let mut out = ReachSenderData::default();
    let mut reviewers_needed: Vec<u32> = Vec::new();
    type ReviewRow = (i64, Arc<str>, bool, String, BTreeSet<String>);
    let mut review_rows: Vec<ReviewRow> = Vec::new();
    for s in mine_slots {
        let Some(to) = resolve_slot_to(store, idx, s, None, &mut acks_by_room, faults) else {
            continue;
        };
        let mut owe = idx.meta(s, to);
        owe.room_meld_closed = over_with_its_meld(store, idx, &owe, &owners);
        if let Some(ts) = owe.ts_epoch.filter(|_| owe.is_review_ask) {
            for cf in owe.to.iter().filter(|cf| cf.as_str() != sender_canon && roster_names.contains(cf.as_str())) {
                if let Some(rid_id) = idx.strings.get(cf) {
                    insert_sorted(&mut reviewers_needed, rid_id);
                }
            }
            review_rows.push((ts, Arc::clone(&idx.slots[s].rid), true, owe.frm.clone(), owe.to.clone()));
        }
        out.owes.push(owe);
    }
    if !reviewers_needed.is_empty() {
        let mut peer_picked = BTreeSet::new();
        for &rid in &reviewers_needed {
            if let Some(sids) = idx.by_to.get(&rid) {
                for &s in sids {
                    let sl = &idx.slots[s as usize];
                    if sl.is_review_ask() && sl.frm != sender_id && sl.to.contains_sorted(rid) {
                        peer_picked.insert(s as usize);
                    }
                }
            }
        }
        for s in peer_picked {
            let Some(ts) = idx.slots[s].ts_epoch() else { continue };
            let Some(to) = resolve_slot_to(store, idx, s, None, &mut acks_by_room, faults) else {
                continue;
            };
            let sl = &idx.slots[s];
            let frm_owned = idx.strings.resolve(sl.frm).to_string();
            review_rows.push((ts, Arc::clone(&sl.rid), false, frm_owned, to));
        }
    }
    review_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, rid, is_mine, frm, to) in review_rows {
        for cf in &to {
            if !roster_names.contains(cf.as_str()) || crate::names::recipient_matches(cf, &frm) {
                continue;
            }
            let place = {
                let n = out.active.entry(cf.clone()).or_default();
                *n += 1;
                *n
            };
            if is_mine {
                out.review_positions.insert((rid.to_string(), cf.clone()), place);
            }
        }
    }
    out
}

/// Catch up the process-wide owed index for `store` once (for off-clock startup warm-up so the
/// first outbound obligation check does not pay a cold multi-room scan on the bones clock thread).
pub(crate) fn warm_index(store: &ChatStore) {
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    let mut faults = Vec::new();
    idx.catch_up(store, &mut faults);
}

/// Lightweight in-memory owed slot metadata for batch count/age queries (`owed_counts`, `oldest_owed_at`,
/// `comms_owed`, `open_asks`, `owed_items`, `pending_from`, `reach::read`). Populates `row` from disk
/// ONLY for rare edge-case slots that need full JSON inspection.
pub(crate) struct OweMeta {
    pub room: String,
    pub dev: u64,
    pub ino: u64,
    pub start: u64,
    pub end: u64,
    pub rid: String,
    pub frm: String,
    pub to: BTreeSet<String>,
    pub ts_epoch: Option<i64>,
    pub is_review_ask: bool,
    pub has_dm: bool,
    pub has_custom_dm_display: bool,
    pub declared_fyi_only: bool,
    pub explicit_ask: bool,
    pub closed_meld_outcome: bool,
    pub room_meld_closed: bool,
    pub helper_dm: bool,
    pub has_closes: bool,
    pub row: Option<Row>,
}

impl OwedIndex {
    /// What the index holds of slot `s`, owed to `to`, without its row.
    fn meta(&self, s: usize, to: BTreeSet<String>) -> OweMeta {
        let sl = &self.slots[s];
        let (dev, ino) = self.room_dev_ino(sl.room);
        OweMeta {
            room: self.strings.resolve(sl.room).to_string(),
            dev,
            ino,
            start: sl.start,
            end: sl.end,
            rid: sl.rid.to_string(),
            frm: self.strings.resolve(sl.frm).to_string(),
            to,
            ts_epoch: sl.ts_epoch(),
            is_review_ask: sl.is_review_ask(),
            has_dm: sl.has_dm(),
            has_custom_dm_display: sl.has_custom_dm_display(),
            declared_fyi_only: sl.declared_fyi_only(),
            explicit_ask: sl.explicit_ask(),
            closed_meld_outcome: sl.closed_meld_outcome(),
            room_meld_closed: false,
            helper_dm: sl.is_helper_dm(),
            has_closes: sl.has_closes(),
            row: None,
        }
    }
}

/// Whether `owe` went quiet with its meld: a row of a closed meld that is neither an order nor the owner's. No reach
/// clock runs on it.
fn over_with_its_meld(store: &ChatStore, idx: &mut OwedIndex, owe: &OweMeta, owners: &[String]) -> bool {
    !owe.explicit_ask
        && !owners.iter().any(|o| o.eq_ignore_ascii_case(&owe.frm))
        && room_meld_closed(store, idx, &owe.room)
}

fn room_meld_closed(store: &ChatStore, idx: &mut OwedIndex, room: &str) -> bool {
    if !room.starts_with("meld-") || room.starts_with(crate::meld::standing::PREFIX) {
        return false;
    }
    if let Some(cached) = idx.rooms.get(room).and_then(|st| st.meld_closed) {
        return cached;
    }
    let got = crate::rows::read_checked_unheld(store, room);
    if got.fault.as_deref() == Some("unreadable") {
        return false;
    }
    let closed = crate::meld::is_closed_room(store, got.rows.clone());
    if let Some(st) = idx.rooms.get_mut(room) {
        st.meld_closed = Some(closed);
    }
    closed
}

/// Execute one or more queries against one caught-up snapshot of the incremental owed index, returning
/// in-memory [`OweMeta`] without disk span reads or JSON decoding for standard rows. With `comms_mode`,
/// also resolves closed minted meld rooms (cached per room generation on [`RoomState`]) and loads full
/// row JSON for open explicit asks (`[ACT]`/`[MELD-INVITE]`); `need_row_text` loads it for every owed row,
/// which is the one caller that shows the rows and not only counts them.
pub(crate) fn query_batch_meta_with(
    store: &ChatStore,
    queries: &[Query<'_>],
    comms_mode: bool,
    // Load each owed row's JSON so its text can be shown, not only counted: `fleet chat pending`'s INBOUND half.
    need_row_text: bool,
    faults: &mut Vec<Fault>,
) -> Vec<Vec<OweMeta>> {
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    idx.catch_up(store, faults);
    let idx = &mut *idx;
    let mut acks_by_room: HashMap<u32, Arc<crate::pending::AckMap>> = HashMap::new();
    let mut files: OpenFiles = HashMap::new();
    let mut results = Vec::with_capacity(queries.len());
    for q in queries {
        let extra_from = match q {
            Query::From(names) | Query::AsksFrom(names) | Query::FromRid { names, .. } => Some(names),
            Query::To { .. } | Query::LaneAsks(_) => None,
        };
        let to_filter = match q {
            Query::To { names, .. } => Some(names),
            _ => None,
        };
        let mut out = Vec::new();
        for s in idx.collect_slots(q) {
            let to = match q {
                Query::LaneAsks(_) => Some(BTreeSet::new()),
                _ => resolve_slot_to(store, idx, s, extra_from, &mut acks_by_room, faults),
            };
            let Some(to) = to else { continue };
            let mut owe = idx.meta(s, to);
            owe.room_meld_closed = comms_mode && !owe.closed_meld_outcome && room_meld_closed(store, idx, &owe.room);
            let multi_alias = !owe.room.starts_with(DM_PREFIX)
                && !owe.has_dm
                && to_filter.is_some_and(|names| owe.to.iter().filter(|t| names.contains(*t)).count() > 1);
            if idx.slots[s].needs_row_recipient() || multi_alias || need_row_text {
                match read_row_span(store, &mut files, &owe.room, (owe.dev, owe.ino), owe.start, owe.end) {
                    Ok(row) => owe.row = Some(row),
                    Err(why) => {
                        faults.push(mk_fault("row", &owe.room, why));
                        continue;
                    }
                }
            }
            out.push(owe);
        }
        results.push(out);
    }
    results
}

/// Lazily load full JSON row text for one surviving [`OweMeta`] slot (used by `inbox::owed_batch` so
/// Layer-7 `comms_owed` never opens or decodes room files for historical `acted`, `baselined`,
/// self-sent, service-sender, or closed-meld `[ACT]` slots).
pub(crate) fn load_meta_row(
    store: &ChatStore,
    files: &mut OpenFiles,
    owe: &OweMeta,
) -> Result<Row, &'static str> {
    let idx_arc = store_index(&store.chat_dir);
    let idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    if idx.rooms.get(&owe.room).is_none_or(|st| (st.dev, st.ino) != (owe.dev, owe.ino)) { return Err(ROTATED); }
    read_row_span(store, files, &owe.room, (owe.dev, owe.ino), owe.start, owe.end)
}

/// Which of `rooms` are minted melds that are closed, by the verdict the comms counts cache per room.
pub(crate) fn closed_melds<'a>(store: &ChatStore, rooms: BTreeSet<&'a str>) -> BTreeSet<&'a str> {
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    rooms.into_iter().filter(|room| room_meld_closed(store, &mut idx, room)).collect()
}

/// Execute one or more queries against one caught-up snapshot of the incremental owed index.
pub(crate) fn query_batch(store: &ChatStore, queries: &[Query<'_>], faults: &mut Vec<Fault>) -> Vec<Vec<Owe>> {
    let idx_arc = store_index(&store.chat_dir);
    let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
    idx.catch_up(store, faults);
    let idx = &mut *idx;
    let mut acks_by_room: HashMap<u32, Arc<crate::pending::AckMap>> = HashMap::new();
    let mut files: OpenFiles = HashMap::new();
    let mut results = Vec::with_capacity(queries.len());
    for q in queries {
        let extra_from = match q {
            Query::From(names) | Query::AsksFrom(names) | Query::FromRid { names, .. } => Some(names),
            Query::To { .. } | Query::LaneAsks(_) => None,
        };
        let mut out = Vec::new();
        for s in idx.collect_slots(q) {
            if let Some(owe) = resolve_slot(store, idx, s, extra_from, &mut acks_by_room, &mut files, faults) {
                out.push(owe);
            }
        }
        results.push(out);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_judge_answers_the_same_rows_for_the_hook_and_pending() {
        use serde_json::json;
        let now = crate::look::epoch_now();
        let at = (now - 3600.0) as u64;
        let ts = crate::store::format_unix_ts(at);
        let late = crate::store::format_unix_ts(at + 600);
        let ask = |id: &str, room: &str| json!({"id": id, "from": "alice", "room": room, "ts": &ts,
                                               "to": ["bob"], "text": format!("[ACT] @bob {id} in {room}")});
        let asks = [ask("aaaaaaaaaaaa", "main"), ask("bbbbbbbbbbbb", "main"),
                    ask("cccccccccccc", "meld-178-one-judge"), ask("eeeeeeeeeeee", "elsewhere"),
                    ask("gggggggggggg", "main"), ask("hhhhhhhhhhhh", "main")];
        let row = |id: &str, from: &str, ts: &str, text: Value, room: &str, reply: Option<&str>| {
            let mut row = json!({"id": id, "from": from, "ts": ts, "room": room});
            match text { Value::String(t) => row["text"] = json!(t), other => { row["MELD OUTCOME"] = other; } }
            if let Some(reply) = reply { row["reply_to"] = json!(reply); }
            row
        };
        let agreed = || json!("MELD OUTCOME: AGREED|SPLIT|RESEARCH | BAR: the door | FALSIFIERS: a stale index | FINDINGS: none | TIP: 0dfe853d11db4c2a4a0e0f3a9e2d1c6b5a493827 | NEXT: land");
        let early = row("000000000001", "bob", &crate::store::format_unix_ts(at - 600), json!("@alice earlier"), "main", None);
        let reply = row("100000000001", "bob", &late, json!("done"), "main", Some("aaaaaaaaaaaa"));
        let named = row("100000000002", "bob", &late, json!("@alice noted, thanks"), "main", None);
        let verdict = row("100000000003", "bob", &late, agreed(), "meld-178-one-judge", None);
        // One store per case: its rooms hold that case's rows alone, so each case stands on its own.
        let mk = |n: u32| -> ChatStore {
            let root = std::env::temp_dir().join(format!("chat-one-judge-{}-{}-{n}", std::process::id(), crate::cursor::now_ns()));
            let store = ChatStore::new(root.join("chat"), root.join("global"));
            store.ensure_dirs().unwrap();
            crate::testkit::write_roster(&store, json!({"alice": {}, "bob": {}}));
            let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
            for a in &asks {
                let room = a["room"].as_str().unwrap_or("main").to_string();
                let typed: crate::types::ChatRow = serde_json::from_value(a.clone()).unwrap();
                store.append_row(&room, &typed).unwrap();
                let _ = crate::rows::read_checked(&store, &room);
            }
            let mut asks_map = serde_json::Map::new();
            for a in &asks {
                asks_map.insert(a["id"].as_str().unwrap().to_string(),
                    json!({"room": a["room"], "from": a["from"], "ts": a["ts"], "told": 0, "generation": 1, "text": a["text"]}));
            }
            let mut proofs = serde_json::Map::new();
            for room in ["main", "elsewhere", "meld-178-one-judge"] {
                proofs.insert(room.to_string(), json!({"availability": "observed", "generation": 1, "complete": true}));
            }
            let owed_path = crate::owedasks::ledger_path(&store, "bob", "owed");
            std::fs::create_dir_all(owed_path.parent().unwrap()).unwrap();
            std::fs::write(&owed_path, json!({"scanned": now, "asks": asks_map, "proofs": proofs}).to_string()).unwrap();
            let mut faults = Vec::new();
            store_index(&store.chat_dir).lock().unwrap_or_else(|e| e.into_inner()).catch_up(&store, &mut faults);
            store
        };
        let both = |store: &ChatStore, rows: &[Value]| -> Vec<String> {
            for r in rows {
                let room = r.get("room").and_then(Value::as_str).unwrap_or("main").to_string();
                let typed: crate::types::ChatRow = serde_json::from_value(r.clone()).unwrap();
                store.append_row(&room, &typed).unwrap();
                let _ = crate::rows::read_checked(store, &room);
            }
            let mut faults = Vec::new();
            store_index(&store.chat_dir).lock().unwrap_or_else(|e| e.into_inner()).catch_up(store, &mut faults);
            let hook = crate::owedasks::due(store, "bob", || vec!["bob".to_string()], now + 10.0,
                &crate::owedasks::Settings { after_s: 0, seen_after_s: 0, horizon_s: 86_400, scan_every_s: 0, lock_wait_s: 1.0 })
                .unwrap().0.into_iter().filter_map(|(id, _)| id).collect::<Vec<_>>();
            let owed_items = crate::pending::Pending { store, settings: &store.settings() }.owed_asks("alice", now + 10.0);
            let owed = owed_items.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
            let mut owed = owed;
            owed.sort();
            let seen_by_pending = owed_items.iter().map(|i| format!("{} owed={} state={} to={}", i.id, i.owed, i.state, i.to)).collect::<Vec<_>>();
            assert_eq!(hook, owed, "the hook and pending part on {rows:?}; pending saw {seen_by_pending:?}");
            assert!(!hook.is_empty(), "both sides found nothing to judge on {rows:?}");
            hook
        };
        let all = || vec!["aaaaaaaaaaaa", "bbbbbbbbbbbb", "cccccccccccc", "eeeeeeeeeeee", "gggggggggggg", "hhhhhhhhhhhh"].into_iter().map(String::from).collect::<Vec<_>>();
        let store = mk(1);
        assert_eq!(both(&store, std::slice::from_ref(&early)), all(), "control: every ask is owed before any later row of bob's");
        let _ = std::fs::remove_dir_all(&store.global_dir);
        let mut expect = all(); expect.retain(|id| id != "aaaaaaaaaaaa");
        let store = mk(2);
        assert_eq!(both(&store, &[early.clone(), reply]), expect, "a reply closes only the ask it replies to");
        let _ = std::fs::remove_dir_all(&store.global_dir);
        let mut expect = all(); expect.retain(|id| !["aaaaaaaaaaaa", "bbbbbbbbbbbb", "gggggggggggg", "hhhhhhhhhhhh"].contains(&id.as_str()));
        let store = mk(3);
        assert_eq!(both(&store, &[early.clone(), named]), expect, "a post naming the asker after the ask closes the asks in its room");
        let _ = std::fs::remove_dir_all(&store.global_dir);
        let mut expect = all(); expect.retain(|id| id != "cccccccccccc");
        let store = mk(4);
        assert_eq!(both(&store, &[early.clone(), verdict.clone()]), expect, "the ask's verdict on its own tip closes it");
        let _ = std::fs::remove_dir_all(&store.global_dir);
        let store = mk(5);
        assert_eq!(both(&store, &[early.clone(), row("100000000004", "bob", &late, agreed(), "vacant", None)]), all(), "a verdict in a room no ask was made in closes nothing");
        let _ = std::fs::remove_dir_all(&store.global_dir);
        let store = mk(6);
        assert_eq!(both(&store, &[early.clone(), row("100000000005", "carol", &late, json!("done"), "main", Some("aaaaaaaaaaaa"))]), all(), "another seat's row closes nothing");
        let _ = std::fs::remove_dir_all(&store.global_dir);
        let _ = std::fs::remove_dir_all(&store.global_dir);
        let store = mk(8);
        assert_eq!(both(&store, &[early.clone(), row("100000000006", "bob", &late, json!("@alice noted"), "main", Some("ffffffffffff"))]), all(), "a row that answers another row closes no ask by naming the asker");
        let store = mk(7);
        let ack = store.ack_path("main");
        std::fs::create_dir_all(ack.parent().unwrap()).unwrap();
        std::fs::write(&ack, json!({"row": "gggggggggggg", "seat": "@Bob", "state": "done"}).to_string() + "\n").unwrap();
        let mut expect = all(); expect.retain(|id| id != "gggggggggggg");
        assert_eq!(both(&store, std::slice::from_ref(&early)), expect, "an ack closes its ask for both");
    }

    #[test]
    fn explicit_answer_cannot_settle_another_id_by_naming_its_sender() {
        use serde_json::json;
        let root = std::env::temp_dir().join(format!("chat-explicit-{}-{}", std::process::id(), crate::cursor::now_ns()));
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        store.ensure_dirs().unwrap();
        for row in [
            json!({"ts":"2026-01-01T00:00:00Z", "from":"b", "text":"@a done", "ack":"aaaaaaaaaaaa"}),
            json!({"ts":"2026-01-01T00:00:01Z", "from":"b", "text":"@a done", "tagged":[{"tag":"verdict","attrs":{"re":"aaaaaaaaaaaa","is":"answer"}}]}),
        ] {
            let legacy: FoldRow = serde_json::from_value(row.clone()).unwrap();
            assert!(legacy.answer_of().1.contains("a"), "existing rows keep their original meaning");
            let mut posted = serde_json::from_value(row).unwrap();
            let _lock = store.room_lock("main").unwrap();
            store.append_row_locked("main", &mut posted, false).unwrap();
            let stored = serde_json::to_value(posted).unwrap();
            let new: FoldRow = serde_json::from_value(stored.clone()).unwrap();
            let (ids, named) = new.answer_of();
            assert!(ids.contains("aaaaaaaaaaaa"));
            assert!(named.is_empty(), "{stored} answered {named:?} by name too");
            assert_eq!(new.answer_of(), crate::pending::answer_of(stored.as_object().unwrap()));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn owed_index_compact_preserves_query_and_compaction_parity() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-owedindex-parity-tooth-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(&dir, &dir);

        // Room A: ask1 answered by reply_to, ask2 answered by same-room @mention, ask3 still owed to seat-b,
        // ask4 withdrawn via inline ack, ask5 answered cross-room in Room B via later commit_key.
        let room_a = concat!(
            "{\"id\":\"a1\",\"from\":\"seat-a\",\"ts\":\"2026-12-07T00:01:00Z\",\"text\":\"@seat-b q1\"}\n",
            "{\"id\":\"r1\",\"from\":\"seat-b\",\"ts\":\"2026-12-07T00:01:05Z\",\"reply_to\":\"a1\",\"text\":\"done\"}\n",
            "{\"id\":\"a2\",\"from\":\"seat-a\",\"ts\":\"2026-12-07T00:02:00Z\",\"text\":\"@seat-b q2\"}\n",
            "{\"id\":\"r2\",\"from\":\"seat-b\",\"ts\":\"2026-12-07T00:02:05Z\",\"text\":\"@seat-a handled\"}\n",
            "{\"id\":\"a3\",\"from\":\"seat-a\",\"ts\":\"2026-12-07T00:03:00Z\",\"text\":\"@seat-b @seat-c q3\"}\n",
            "{\"id\":\"k3\",\"from\":\"seat-c\",\"ts\":\"2026-12-07T00:03:05Z\",\"ack\":\"a3\",\"ackstate\":\"done\",\"text\":\"ok\"}\n",
            "{\"id\":\"a4\",\"from\":\"seat-a\",\"ts\":\"2026-12-07T00:04:00Z\",\"text\":\"@seat-b q4\"}\n",
            "{\"id\":\"w4\",\"from\":\"seat-a\",\"ts\":\"2026-12-07T00:04:05Z\",\"ack\":\"a4\",\"ackstate\":\"withdrawn\",\"text\":\"cancel\"}\n",
            "{\"id\":\"a5\",\"from\":\"seat-a\",\"ts\":\"2026-12-07T00:05:00Z\",\"text\":\"@seat-d q5\"}\n",
        );
        let room_b = "{\"id\":\"b1\",\"from\":\"seat-d\",\"ts\":\"2026-12-07T00:06:00Z\",\"text\":\"@seat-a answered in room-b\"}\n";
        std::fs::write(store.room_path("room-a"), room_a).unwrap();
        std::fs::write(store.room_path("room-b"), room_b).unwrap();

        let mut faults = Vec::new();
        let mut to_b = BTreeSet::new();
        to_b.insert("seat-b".into());
        let mut to_d = BTreeSet::new();
        to_d.insert("seat-d".into());
        let res = query_batch(
            &store,
            &[
                Query::From(BTreeSet::from(["seat-a".to_string()])),
                Query::To { names: to_b, only_from_fold: Some("seat-a") },
                Query::To { names: to_d, only_from_fold: None },
            ],
            &mut faults,
        );
        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        // Only a3 (owed to seat-b) should survive for seat-a and seat-b; a5 was answered cross-room by seat-d.
        assert_eq!(res[0].len(), 1, "expected only a3 from seat-a, got {:?}", res[0].iter().map(|o| &o.rid).collect::<Vec<_>>());
        assert_eq!(res[0][0].rid, "a3");
        assert_eq!(res[0][0].to, BTreeSet::from(["seat-b".to_string()]));
        assert_eq!(res[1].len(), 1);
        assert_eq!(res[1][0].rid, "a3");
        assert!(res[2].is_empty(), "a5 should be answered cross-room by b1");

        // Dead-slot compaction runs past 4096 dead slots (dead slots > live), and the query answers the same.
        let mut bulk = String::new();
        for i in 0..4200 {
            bulk.push_str(&serde_json::json!({
                "id": format!("m{i}"), "from": "seat-x", "ts": "2026-12-07T01:00:00Z",
                "text": format!("@seat-y ask {i}"),
            }).to_string());
            bulk.push('\n');
            bulk.push_str(&serde_json::json!({
                "id": format!("mr{i}"), "from": "seat-y", "ts": "2026-12-07T01:00:01Z",
                "reply_to": format!("m{i}"), "text": "ok",
            }).to_string());
            bulk.push('\n');
        }
        bulk.push_str(&serde_json::json!({
            "id": "keep1", "from": "seat-x", "ts": "2026-12-07T01:05:00Z",
            "text": "@seat-y survivor",
        }).to_string());
        bulk.push('\n');
        std::fs::write(store.room_path("room-bulk"), bulk).unwrap();

        let mut to_y = BTreeSet::new();
        to_y.insert("seat-y".into());
        let res2 = query_batch(&store, &[Query::To { names: to_y, only_from_fold: Some("seat-x") }], &mut faults);
        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        assert_eq!(res2[0].len(), 1);
        assert_eq!(res2[0][0].rid, "keep1");
        assert_eq!(store_index(&store.chat_dir).lock().unwrap().dead, 0, "1100 cleared rows pass the setting's 1000");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owed_index_dm_room_never_infers_third_party_recipients_or_leaks_foreign_dm() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-owedindex-dm-privacy-v3-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dm")).unwrap();
        let store = ChatStore::new(&dir, &dir);

        let bob_dm = dm_room("bob");
        let eve_dm = dm_room("eve");
        let cyc_a = dm_room("cyc-a");
        let cyc_b = dm_room("cyc-b");

        // 1. Restored DM row in dm-bob lacking dm metadata (mentioning @eve + rfrom: eve),
        //    plus a forged-dm row ("dm": "eve"), plus a legitimate DM row ("dm": "bob").
        let bob_rows = concat!(
            "{\"id\":\"r-nodm\",\"from\":\"alice\",\"ts\":\"2026-12-08T10:00:01Z\",\"rfrom\":\"eve\",\"text\":\"@eve restored secret\"}\n",
            "{\"id\":\"r-forged\",\"from\":\"alice\",\"ts\":\"2026-12-08T10:00:02Z\",\"dm\":\"eve\",\"text\":\"forged dm secret\"}\n",
            "{\"id\":\"r-legit\",\"from\":\"alice\",\"ts\":\"2026-12-08T10:00:03Z\",\"dm\":\"bob\",\"text\":\"legit dm for bob\"}\n",
        );
        std::fs::write(store.room_path(&bob_dm), bob_rows).unwrap();

        // 2. Cyclic/unverifiable DM redirect lane containing a row mentioning @eve: must fail closed.
        store.write_dm_redirect(&cyc_a, &cyc_b).unwrap();
        store.write_dm_redirect(&cyc_b, &cyc_a).unwrap();
        std::fs::write(
            store.room_path(&cyc_a),
            "{\"id\":\"r-cyc\",\"from\":\"alice\",\"ts\":\"2026-12-08T10:00:04Z\",\"text\":\"@eve cyclic secret\"}\n",
        )
        .unwrap();

        let mut faults = Vec::new();
        let eve_q = BTreeSet::from(["eve".to_string(), format!("room:{eve_dm}")]);
        let bob_q = BTreeSet::from(["bob".to_string(), format!("room:{bob_dm}")]);
        let cyc_q = BTreeSet::from(["cyc-a".to_string(), format!("room:{cyc_a}")]);
        let res = query_batch(
            &store,
            &[
                Query::To { names: eve_q, only_from_fold: None },
                Query::To { names: bob_q, only_from_fold: None },
                Query::To { names: cyc_q, only_from_fold: None },
            ],
            &mut faults,
        );
        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        assert!(
            res[0].is_empty(),
            "owedindex inferred third-party recipient 'eve' from foreign DM rows: {:?}",
            res[0].iter().map(|o| (&o.room, &o.rid, &o.to)).collect::<Vec<_>>()
        );
        let bob_rids: BTreeSet<&str> = res[1].iter().map(|o| o.rid.as_str()).collect();
        assert!(
            bob_rids.contains("r-legit") && bob_rids.contains("r-nodm") && !bob_rids.contains("r-forged"),
            "bob query must include legit + restored own-lane rows and exclude foreign-dm row: {bob_rids:?}"
        );
        let nodm = res[1].iter().find(|o| o.rid == "r-nodm").unwrap();
        assert_eq!(
            nodm.to,
            BTreeSet::from([format!("room:{bob_dm}")]),
            "restored DM row lacking metadata must bind strictly to room:{bob_dm}, never @eve"
        );
        assert!(
            res[2].is_empty(),
            "unverifiable cyclic DM room must fail closed: {:?}",
            res[2].iter().map(|o| (&o.room, &o.rid)).collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotfix_7df0ea0fc148_same_inode_rewrite_reopens_the_fold() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "fleetd-owedindex-7df0ea0fc148-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("rooms")).unwrap();
        let store = ChatStore::new(&dir, &dir);
        let room_path = store.room_path("room-a");

        let row1 = "{\"id\":\"r1\",\"from\":\"sender\",\"ts\":\"2026-12-08T10:00:01Z\",\"text\":\"@alice ping\"}\n";
        let row2 = "{\"id\":\"r2\",\"from\":\"sender\",\"ts\":\"2026-12-08T10:00:01Z\",\"text\":\"@carol ping\"}\n";
        assert_eq!(row1.len(), row2.len(), "same-size in-place rewrite fixture");
        std::fs::write(&room_path, row1).unwrap();

        let mut faults = Vec::new();
        let first = query_batch(
            &store,
            &[Query::To { names: BTreeSet::from(["alice".to_string()]), only_from_fold: None }],
            &mut faults,
        );
        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        assert_eq!(first[0].len(), 1, "initial fold must index @alice row");
        assert_eq!(first[0][0].rid, "r1");

        let before = std::fs::metadata(&room_path).unwrap();
        let mut fh = std::fs::OpenOptions::new().write(true).open(&room_path).unwrap();
        fh.write_all(row2.as_bytes()).unwrap();
        fh.sync_all().unwrap();
        let bumped = before.modified().unwrap() + std::time::Duration::from_secs(5);
        fh.set_modified(bumped).unwrap();
        drop(fh);
        let after = std::fs::metadata(&room_path).unwrap();
        assert_eq!(
            (before.dev(), before.ino(), before.size()),
            (after.dev(), after.ino(), after.size()),
            "rewrite must preserve (dev, ino, size)"
        );
        assert_ne!(stat_ns(&before), stat_ns(&after), "rewrite must move stat clocks");

        let second = query_batch(
            &store,
            &[
                Query::To { names: BTreeSet::from(["alice".to_string()]), only_from_fold: None },
                Query::To { names: BTreeSet::from(["carol".to_string()]), only_from_fold: None },
            ],
            &mut faults,
        );
        assert!(faults.is_empty(), "unexpected faults after rewrite: {faults:?}");
        assert!(second[0].is_empty(), "overwritten @alice row must be dropped on reopen: {:?}", second[0].len());
        assert_eq!(second[1].len(), 1, "rewritten @carol row must be folded after same-inode rewrite");
        assert_eq!(second[1][0].rid, "r2");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_batch_uses_shared_ack_map_without_cloning_ack_acts() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-owedindex-ackmap-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("rooms")).unwrap();
        let store = ChatStore::new(&dir, &dir);
        let room_path = store.room_path("main");
        std::fs::write(
            &room_path,
            concat!(
                "{\"id\":\"r1\",\"from\":\"sender\",\"ts\":\"2026-12-13T17:00:01Z\",\"text\":\"@alice one\"}\n",
                "{\"id\":\"r2\",\"from\":\"sender\",\"ts\":\"2026-12-13T17:00:02Z\",\"text\":\"@alice two\"}\n",
                "{\"id\":\"r3\",\"from\":\"sender\",\"ts\":\"2026-12-13T17:00:03Z\",\"text\":\"@alice three\"}\n",
            ),
        )
        .unwrap();
        let ack_path = store.ack_path("main");
        std::fs::create_dir_all(ack_path.parent().unwrap()).unwrap();
        std::fs::write(
            &ack_path,
            concat!(
                "{\"row\":\"r1\",\"seat\":\"alice\",\"state\":\"DONE\",\"ts\":\"2026-12-13T17:00:10Z\"}\n",
                "{\"row\":\"r2\",\"seat\":\"sender\",\"state\":\"withdrawn\",\"ts\":\"2026-12-13T17:00:11Z\"}\n",
            ),
        )
        .unwrap();

        let mut faults = Vec::new();
        let res = query_batch(
            &store,
            &[Query::To { names: BTreeSet::from(["alice".to_string()]), only_from_fold: None }],
            &mut faults,
        );
        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        let rids: Vec<&str> = res[0].iter().map(|o| o.rid.as_str()).collect();
        assert_eq!(rids, vec!["r3"], "r1 is acked and r2 is withdrawn; only r3 remains owed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dm_row_without_dm_field_settles_on_cross_room_dm_reply() {
        // Test both fold orders: alice < bob (dm-alice folded before dm-bob -> reverse order)
        // and zed > bob (dm-bob folded before dm-zed -> forward order).
        for (sender, recip) in [("alice", "bob"), ("zed", "bob")] {
            let dir = std::env::temp_dir().join(format!(
                "fleetd-owedindex-dm-cross-{sender}-{recip}-{}-{}",
                std::process::id(),
                crate::cursor::now_ns()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let store = ChatStore::new(&dir, &dir);
            store.ensure_dirs().unwrap();

            let recip_dm = dm_room(recip);
            let sender_dm = dm_room(sender);
            for room in [&recip_dm, &sender_dm] {
                let p = store.room_path(room);
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
            }
            // Legacy/service DM row in recip's DM lane with NO `dm` JSON field.
            std::fs::write(
                store.room_path(&recip_dm),
                format!(
                    "{}\n",
                    serde_json::json!({
                        "id": "legacy-dm-1",
                        "from": sender,
                        "ts": "2026-12-15T10:00:00Z",
                        "text": "ping without dm field",
                    })
                ),
            )
            .unwrap();
            // Reply from recip to sender in sender's DM lane at a later timestamp.
            std::fs::write(
                store.room_path(&sender_dm),
                format!(
                    "{}\n",
                    serde_json::json!({
                        "id": "reply-dm-2",
                        "from": recip,
                        "dm": sender,
                        "ts": "2026-12-15T10:05:00Z",
                        "text": "got it",
                    })
                ),
            )
            .unwrap();

            let mut faults = Vec::new();
            let res = query_batch(
                &store,
                &[Query::To {
                    names: BTreeSet::from([recip.to_string(), format!("room:{recip_dm}")]),
                    only_from_fold: None,
                }],
                &mut faults,
            );
            let _ = std::fs::remove_dir_all(&dir);

            assert!(faults.is_empty(), "{sender}->{recip}: unexpected faults: {faults:?}");
            assert!(
                res[0].is_empty(),
                "{sender}->{recip}: legacy DM row without `dm` field must settle on cross-room DM reply, still owed: {:?}",
                res[0].iter().map(|o| &o.rid).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn scan_text_mentions_ignores_leading_punctuation_prose_fragments() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-owedindex-t948-prose-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("rooms")).unwrap();
        let store = ChatStore::new(&dir, &dir);
        std::fs::write(
            store.room_path("ops"),
            concat!(
                "{\"id\":\"r-only-prose\",\"from\":\"sender\",\"ts\":\"2026-12-20T10:00:01Z\",\"text\":\"owner @-notification LIVE on main; check @-address\"}\n",
                "{\"id\":\"r-mixed\",\"from\":\"sender\",\"ts\":\"2026-12-20T10:00:02Z\",\"text\":\"owner @-notification LIVE on main for @worker-a\"}\n",
            ),
        )
        .unwrap();

        let mut faults = Vec::new();
        let res = query_batch(
            &store,
            &[
                Query::From(BTreeSet::from(["sender".to_string()])),
                Query::To {
                    names: BTreeSet::from(["-notification".to_string(), "-address".to_string()]),
                    only_from_fold: None,
                },
            ],
            &mut faults,
        );
        let _ = std::fs::remove_dir_all(&dir);

        assert!(faults.is_empty(), "unexpected faults: {faults:?}");
        assert!(res[1].is_empty(), "hyphen prose fragments must never index as owed recipients: {:?}", res[1].iter().map(|o| (&o.rid, &o.to)).collect::<Vec<_>>());
        assert_eq!(res[0].len(), 1, "prose-only row must not mint an owed slot: {:?}", res[0].iter().map(|o| (&o.rid, &o.to)).collect::<Vec<_>>());
        assert_eq!(res[0][0].rid, "r-mixed");
        assert_eq!(res[0][0].to, BTreeSet::from(["worker-a".to_string()]));
    }

    /// danger: stuck: a .reborn window retention cut on one active room caused OwedIndex to clear_all and rescan the entire chat store from byte 0
    #[test]
    fn reborn_window_cut_rebases_owed_index_without_full_store_rescan() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "fleetd-owedindex-reborn-{}-{}",
            std::process::id(),
            crate::cursor::now_ns()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("rooms")).unwrap();
        let store = ChatStore::new(&dir, &dir);
        let pad = "x".repeat(1024);

        let mut old_prefix = String::new();
        for i in 0..220usize {
            let row = serde_json::json!({"id": format!("old{i:09x}"), "from": "alice", "ts": "2026-12-10T00:00:01Z", "text": format!("@bob aged ask {i} {pad}")});
            old_prefix.push_str(&row.to_string());
            old_prefix.push('\n');
        }
        let aged_ans = serde_json::json!({"id": "ans000000001", "from": "bob", "ts": "2026-12-10T01:00:00Z", "reply_to": "old000000000", "text": "@alice answered old"});
        old_prefix.push_str(&aged_ans.to_string());
        old_prefix.push('\n');
        let cut = old_prefix.len() as u64;

        let mut kept = String::new();
        for i in 0..900usize {
            let row = serde_json::json!({"id": format!("kep{i:09x}"), "from": "carol", "ts": "2026-12-20T00:00:01Z", "text": format!("chatter {i} {pad}")});
            kept.push_str(&row.to_string());
            kept.push('\n');
        }
        let kept_ask = serde_json::json!({"id": "askkept00001", "from": "alice", "ts": "2026-12-20T01:00:00Z", "text": "@bob please check kept"});
        kept.push_str(&kept_ask.to_string());
        kept.push('\n');
        let mut full = old_prefix;
        full.push_str(&kept);
        let main_path = store.room_path("project-chat");
        std::fs::write(&main_path, &full).unwrap();

        let mut other = String::new();
        for i in 0..900usize {
            let row = serde_json::json!({"id": format!("oth{i:09x}"), "from": "dave", "ts": "2026-12-20T00:00:01Z", "text": format!("other chatter {i} {pad}")});
            other.push_str(&row.to_string());
            other.push('\n');
        }
        let other_ask = serde_json::json!({"id": "askother0001", "from": "alice", "ts": "2026-12-20T01:00:01Z", "text": "@bob please check other"});
        other.push_str(&other_ask.to_string());
        other.push('\n');
        std::fs::write(store.room_path("other-room"), &other).unwrap();

        let query = || {
            let mut faults = Vec::new();
            let res = query_batch(&store, &[Query::To { names: BTreeSet::from(["bob".to_string()]), only_from_fold: None }], &mut faults);
            (res.into_iter().next().unwrap_or_default(), faults)
        };
        let (cold, faults) = query();
        assert!(faults.is_empty(), "{faults:?}");
        let cold_ids: BTreeSet<&str> = cold.iter().map(|o| o.rid.as_str()).collect();
        assert!(cold_ids.contains("askkept00001") && cold_ids.contains("askother0001") && !cold_ids.contains("old000000000"));

        // Perform a journal-proven .reborn cut dropping `old_prefix` to a new inode, then append 1 new ask.
        let old_md = std::fs::metadata(&main_path).unwrap();
        let old_id = (old_md.dev(), old_md.ino());
        let tmp = dir.join(".project-chat.rot");
        let new_ask = serde_json::json!({"id": "asknew000001", "from": "alice", "ts": "2026-12-20T02:00:00Z", "text": "@bob please check new"});
        let mut rotated = kept.clone();
        rotated.push_str(&new_ask.to_string());
        rotated.push('\n');
        std::fs::write(&tmp, &rotated).unwrap();
        std::fs::rename(&tmp, &main_path).unwrap();
        let new_md = std::fs::metadata(&main_path).unwrap();
        let new_id = (new_md.dev(), new_md.ino());
        assert_ne!(old_id, new_id);
        crate::rotate::record_reborn(&store, "project-chat", old_id, new_id, cut).unwrap();

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let (after, faults2) = query();
        let rebase_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        eprintln!("[METRIC owedindex_reborn_rebase] rchar={rebase_rchar}");
        assert!(faults2.is_empty(), "reborn rebase faults: {faults2:?}");
        let after_ids: BTreeSet<&str> = after.iter().map(|o| o.rid.as_str()).collect();
        assert_eq!(after_ids, BTreeSet::from(["askkept00001", "asknew000001", "askother0001"]));
        assert!(rebase_rchar < 256 * 1024, "reborn cut rescanned {rebase_rchar} B instead of rebasing OwedIndex (< 256 KiB)");

        // Fail-closed: an unrecorded replacement (no .reborn step) that drops an answer must still rescan cleanly.
        let tmp2 = dir.join(".project-chat.unrec");
        let fresh_only = serde_json::json!({"id": "askunrec0001", "from": "alice", "ts": "2026-12-20T03:00:00Z", "text": "@bob after unrecorded replace"});
        let mut f = std::fs::File::create(&tmp2).unwrap();
        writeln!(f, "{fresh_only}").unwrap();
        std::fs::rename(&tmp2, &main_path).unwrap();
        let (unrec, faults3) = query();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(faults3.is_empty(), "{faults3:?}");
        let unrec_ids: BTreeSet<&str> = unrec.iter().map(|o| o.rid.as_str()).collect();
        assert_eq!(unrec_ids, BTreeSet::from(["askunrec0001", "askother0001"]));
    }
}

