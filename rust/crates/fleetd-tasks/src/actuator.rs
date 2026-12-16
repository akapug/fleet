//! The custody actuator: gen3 fleetd/custody.py's transactional task custody, ported as one JSON document
//! (`custody.store_file`, default `custody.json`) replaced whole under `<file>.lock`, since gen5 vendors no sqlite.
//! The document is gen3's schema mapped member for member:
//!
//! ```text
//! {"nouns":   {"row": {ID: REV}, "seat": {NAME: REV}},        -- CAS revisions, bumped on every body change and act
//!  "bodies":  {"row": {ID: BODY}, "seat": {NAME: BODY}},     -- the folded facts each revision covers
//!  "leases":  {ROW ID: {"receipt_id", "seat", "iid"}},       -- active custody only (gen3's custody table, active=1)
//!  "overrides":{"next": N, "items": {ID: {"receipt_id","row_id","old_holder","new_holder","by","reason","door",
//!                                     "kind","displaced","displaced_action","lead","undo","at","active","id"}}},
//!  "receipts":{"RID":  {"payload","state","before","after","at","iid"}},
//!  "effects": {"RID/op":{"receipt_id","body","state","why","iid"}}, -- the durable outbox
//!  "ledger":  [{"seq","kind","owner","agent","body","at"}],  -- the engine record when no record port is bound
//!  "status":  {"reading": {"generation","at","valid_until","policy_rev"},
//!              "seats":   {NAME: {"generation","rev","current","body"}}},
//!  "iid": N, "ledger_seq": N}
//! ```
//!
//! Members the task-write fence already reads (`nouns`, `leases[].seat`) keep their names so `Store::task_write`
//! fences claims against the same leases these acts take.
//!
//! Ported whole: the dated-reading acquisition (`snapshot`, gen3 `_refresh`/`_publish_status`/`_snapshot`), the
//! claim/handoff/park acts with CAS revisions, the `custody.trust` spectrum and replay-before-acquisition
//! (hotfixes c92164f3 + 69011f43), lane_advisor's `advise`/`policy_scope`/`row_ready`/`row_reason`/`row_block` and
//! capacity's `routing_headroom` (the admission judgement), the dated status index (`status`, `peek`), the durable
//! outbox (`deliver`, `retry_pending`), `expire_leases`, `release`, conditional `undo_claim`, `versions`, `digest`,
//! `acts`, `lease_of`, `fingerprint` and `claim_policy` — and the override door's custody half (`force`,
//! `_admit_force`, `_settle_force`, `recover_force`, `prepared_forces`, `moved`, the `overrides` table and its
//! `notice` effects; gen3 fleetd/override.py + fleetd/custody.py's force paths). The native owner
//! (`verbs::claim_forced`) supplies callbacks for the native witness and publish. Like `Store::task_write`, they
//! take the record only inside custody. The prepared receipt protects the witness between transactions.
//!
//! Deliberately NOT ported (each named where it would matter; the composition that binds the ports is a later
//! duty's, exactly as gen3's compose.py binds custody_live):
//!
//! - The override door's native side beyond `claim --force`: gen3's `Follow.revise`/`fleet step` owner moves
//!   (`kind="owner"`), the console's Force move (`door="console"`), `undo_claim`'s force branch and
//!   `recover_forces`' own sweep (verbs runs it, supplying the native witness). `force` itself takes any `kind`, so
//!   those doors land on this machinery when their verbs do. gen3's `Custody.fenced`/`overrides_since` readers land
//!   with their consumers (the console's fence read and duty 10's `override.forced` projection) — nothing calls
//!   them yet, so they are not dead weight here. gen3's `automeld.prepare` mark is not ported: gen5
//!   has no meld door (crate::override_door's doc says why).
//! - Adoption (`adopt`, `adopt_authorized`, `approve_adopt`, `recover_adoptions`, `report_adoption_causes`) and
//!   owner handoffs (`_sync_owner_handoff`, `owner_handoff` receipts, the `native_force`/`native_adopt`/`lead_of`
//!   ports). Receipts in gen3's prepared/adopt states can never be produced here; `deliver`, `status` and
//!   `expire_leases` still honour those states if a foreign document carries them, and `undo_claim` answers
//!   UNKNOWN for their receipts rather than guess a native undo.
//! - `task_write` itself stays on `custody::Store` (the claims book's sibling); its verb fence reads the same
//!   `leases` table these acts maintain.
//! - `custody_live`'s live-evidence composition: the reader port IS the complete fresh projection, so
//!   `_execution_fence` normalisation and the `TaskRows`/`ColdRow` derived-index optimisations are the reader's
//!   and the fold's respectively — `live_at` still rides the ANSWER's seat entries and never the noun body,
//!   as gen3 requires.
//! - Antigravity live-model group resolution (`capacity._antigravity_binding`'s vendor-cli driver/vendorread
//!   legs): the trusted `antigravity_group` projection and the provider/cli/family words are ported; a
//!   vendor-cli seat whose group only the live driver could prove reads UNKNOWN headroom, never a guessed pool.
//!   Agy pools carrying raw `remaining_pct` need gen3's `room_to_reset` projection — also UNKNOWN here.
//! - `pk.touched` front-record bookkeeping and `fresh_read` (only gen3's task_write claim path used it).
//! - `comment_archives`: gen3 resolves archive files at read time; a row carrying them reads UNKNOWN-blocked
//!   here rather than admit past a BLOCKED: comment it cannot see.

use crate::custody::Store;
use crate::settings::Settings;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json::encode_compact_sorted;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
pub(crate) use fleetd_infra::json::truthy;

/// gen3 fleetd/capacity.py's pool states this port names.
const UNKNOWN: &str = "UNKNOWN";
const SPENT: &str = "SPENT";
const SHARED: &str = "shared";
/// gen3 lane_advisor.WIDTHS plus its `anthropic` entry: family word to lane count when a seat declares neither.
const WIDTHS: [(&str, u64); 7] = [
    ("kimi", 1),
    ("k31", 1),
    ("flash", 12),
    ("deepseek", 12),
    ("codex", 6),
    ("claude", 6),
    ("anthropic", 6),
];
/// gen3 rowreason's typed blocker grammar.
const OPERATIONS: [&str; 4] = ["source", "test", "land", "dispatch"];
const SCOPES: [&str; 5] = ["task", "project", "repo", "lane", "seat"];
pub(crate) const NO_REASON: &str = "names no reason";
/// gen3 custody.TRUST, least to most strict.
const TRUST: [&str; 3] = ["yolo", "propose", "approve-every-change"];
/// Receipt states that mean a native move is still in flight (gen3's prepared set).
const PREPARED: [&str; 3] = ["prepared", "adopt-prepared", "adopt-returning"];
/// gen3 custody.STATUS_FIELDS / STATUS_COUNTS: what the dated seat index carries.
const STATUS_FIELDS: [&str; 12] = [
    "name",
    "project",
    "family",
    "rev",
    "running",
    "width",
    "parked",
    "walled",
    "program_alive",
    "why",
    "execution_why",
    "lanes_why",
];
const STATUS_COUNTS: [&str; 4] = [
    "running_rows",
    "execution_rows",
    "finished_rows",
    "native_claims",
];

/// The complete custody reader port: the estate's fresh projection, exactly what gen3's `read` callable answers.
pub type Read = Box<dyn Fn() -> Result<Value, String> + Send + Sync>;
/// The idempotent effect owner: `(effect id, fenced body) -> {"state": "OK"|...}`; delivery is at-least-once.
pub type Effect = Box<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;
/// The engine ledger's `note`: `(kind, owner, agent, body) -> {"state": "OK"|...}`; a non-OK refuses the act.
pub type Record = Box<dyn Fn(&str, &str, &str, &Value) -> Result<Value, String> + Send + Sync>;

/// A refused act: gen3's `Refused(state, why)`. Store and settings failures arrive as `UNKNOWN` through `From`.
struct Refused {
    state: &'static str,
    why: String,
}

fn refused(state: &'static str, why: impl Into<String>) -> Refused {
    Refused {
        state,
        why: why.into(),
    }
}

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        refused(UNKNOWN, why)
    }
}

fn answer(state: &str) -> Value {
    json!({"state": state, "why": Value::Null})
}

fn err_answer(state: &str, why: impl Into<String>) -> Value {
    json!({"state": state, "why": why.into()})
}

fn refused_answer(r: &Refused) -> Value {
    err_answer(r.state, r.why.as_str())
}

fn stamped_map(val: &Value, key: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in val.as_object().into_iter().flatten() {
        if let Some(m) = v.as_object() {
            let mut item = m.clone();
            item.insert(key.into(), Value::String(k.clone()));
            out.insert(k.clone(), Value::Object(item));
        }
    }
    out
}

/// Merge `fields` (an object) into an answer's top level, gen3's `answer(state, why, **fields)`.
fn fields(mut a: Value, extra: Value) -> Value {
    if let (Some(m), Value::Object(f)) = (a.as_object_mut(), extra) {
        for (k, v) in f {
            m.insert(k, v);
        }
    }
    a
}

/// gen3 `capacity._num`: a finite JSON number, or None.
fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite())
}

/// Python truthiness for the JSON values a reading carries.
/// Python `v != 0` for the count fields a reading carries (requests, running): False equals 0 there.
pub(crate) fn neq_zero(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    }
}

/// `str(v)` close enough for the topic/owner words a reading carries (strings pass through; scalars read as Python
/// prints them; containers read as compact JSON — a divergence only a non-string topic could expose).
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => n.to_string(),
        _ => encode_compact_sorted(v).unwrap_or_default(),
    }
}

/// `str(v).strip().casefold()` for a topic/title word; the first TRUTHY of topic, title, as gen3's `or` chains.
fn topic_of(row: &Value) -> String {
    let pick = if truthy(&row["topic"]) {
        &row["topic"]
    } else if truthy(&row["title"]) {
        &row["title"]
    } else {
        return String::new();
    };
    py_str(pick).trim().to_lowercase()
}

/// The settings an act or a status read binds, loaded fresh each time (gen3 reads `hooks.settings` live).
pub(crate) struct Live {
    pub(crate) trust: String,
    pub(crate) floor: f64,
    pub(crate) any_project: Vec<String>,
    pub(crate) provider_families: Vec<String>,
    #[allow(dead_code)]
    pub(crate) status_limit: u64,
    #[allow(dead_code)]
    pub(crate) status_stale_max_s: f64,
    #[allow(dead_code)]
    pub(crate) lease_grace_s: u64,
}

/// The custody actuator. Ports bind exactly as gen3's compose.py binds `custody_live`: `reading` is the complete
/// fresh projection, `effect` the idempotent effect owner, `record` the actuator engine's `note`.
pub struct Actuator {
    root: PathBuf,
    store: Store,
    read: Option<Read>,
    effect: Option<Effect>,
    record: Option<Record>,
}

impl Actuator {
    pub fn open(root: &Path, settings: &Settings) -> Actuator {
        Actuator {
            root: root.to_path_buf(),
            store: Store::open(root, settings),
            read: None,
            effect: None,
            record: None,
        }
    }

    /// The complete custody reader (gen3 `read=`).
    pub fn reading(
        mut self,
        read: impl Fn() -> Result<Value, String> + Send + Sync + 'static,
    ) -> Actuator {
        self.read = Some(Box::new(read));
        self
    }

    /// The idempotent effect owner (gen3 `effect=`).
    pub fn effect(
        mut self,
        effect: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Actuator {
        self.effect = Some(Box::new(effect));
        self
    }

    /// The engine ledger's note (gen3 `record=`); unbound, acts land in the store's own `ledger` table.
    pub fn record(
        mut self,
        record: impl Fn(&str, &str, &str, &Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Actuator {
        self.record = Some(Box::new(record));
        self
    }

    pub(crate) fn live(&self) -> Result<Live, String> {
        let s = Settings::load(&self.root)?;
        Ok(Live {
            trust: s.custody_trust,
            floor: s.custody_headroom_floor_pct,
            any_project: s.custody_any_project_seats,
            provider_families: s.capacity_provider_families,
            status_limit: s.custody_status_limit,
            status_stale_max_s: s.custody_status_stale_max_s,
            lease_grace_s: s.custody_lease_grace_s,
        })
    }

    fn live_refused(&self, what: &str) -> Result<Live, Refused> {
        self.live()
            .map_err(|e| refused(UNKNOWN, format!("{what} unread: {e}")))
    }

    fn read_evidence(&self, require_pools: bool) -> Result<Value, Refused> {
        let reader = self
            .read
            .as_ref()
            .ok_or_else(|| refused(UNKNOWN, "no complete custody reader bound"))?;
        let raw = reader().map_err(|e| refused(UNKNOWN, format!("custody reader failed: {e}")))?;
        let now = crate::clock::now();
        if !raw.is_object() || raw.get("complete") != Some(&Value::Bool(true)) {
            return Err(refused(UNKNOWN, "custody evidence coverage incomplete"));
        }
        let (at, until) = (num(&raw["at"]), num(&raw["valid_until"]));
        if at.is_none() || until.is_none() || !(at.unwrap() <= now && now < until.unwrap()) {
            return Err(refused(UNKNOWN, "custody evidence stale or undated"));
        }
        if !raw["rows"].is_object()
            || !raw["seats"].is_object()
            || (require_pools && !raw["pools"].is_array())
        {
            return Err(refused(UNKNOWN, "custody evidence schema unread"));
        }
        Ok(raw)
    }

    fn finish_act(&self, ran: Result<(Value, Option<String>), Refused>) -> Value {
        match ran {
            Ok((mut a, rid)) => {
                if let Some(rid) = rid {
                    a["delivery"] = self.deliver(&rid);
                }
                a
            }
            Err(r) => refused_answer(&r),
        }
    }

    fn list_table(
        &self,
        label: &str,
        limit: usize,
        read: impl FnOnce(&Value) -> Vec<Value>,
    ) -> Value {
        if limit > 1000 {
            return json!({"state": "FAIL", "why": format!("{label} limit must be 0..1000"), "items": Value::Null});
        }
        match self.store.doc() {
            Ok(doc) => fields(answer("OK"), json!({"items": read(&doc)})),
            Err(e) => json!({"state": UNKNOWN, "why": e, "items": Value::Null}),
        }
    }

    /// `actuators.enabled` read at the moment gen3 reads it: inside the act's transaction.
    fn enabled_now(&self) -> Result<bool, Refused> {
        Settings::load(&self.root)
            .map(|s| s.actuators_enabled)
            .map_err(|e| refused(UNKNOWN, format!("actuators setting unread: {e}")))
    }

    // -- the dated reading -------------------------------------------------------------------------------------------

    /// gen3 `Custody.snapshot`: one acquisition folded into nouns, bodies and the status index, under the store's
    /// lock. A refused or unreadable reading answers its state, never an empty estate.
    pub fn snapshot(&self) -> Value {
        self.store
            .change(|doc| self.refresh(doc).map(|snap| (snap, true)))
            .unwrap_or_else(|r| refused_answer(&r))
    }

    /// gen3 `_refresh`: validate the complete dated reading, fold rows and seats into nouns (a body change moves the
    /// CAS revision, an identical body never does), build the answer and republish the status index. Runs inside the
    /// caller's store change, so a refusal anywhere rolls the whole fold back.
    fn refresh(&self, doc: &mut Value) -> Result<Value, Refused> {
        let raw = self.read_evidence(true)?;
        let mut seat_revs = Map::new();
        for (kind, key, stamp) in [("row", "rows", "id"), ("seat", "seats", "name")] {
            for (ident, body) in raw[key].as_object().into_iter().flatten() {
                let Some(body) = body.as_object() else {
                    return Err(refused(UNKNOWN, format!("malformed {kind}")));
                };
                let mut folded = body.clone();
                folded.insert(stamp.to_owned(), Value::String(ident.clone()));
                if kind == "seat" {
                    // `live_at` rides the ANSWER's seat entries, never the noun body: a stamp inside the body would
                    // bump the seat's CAS revision on every acquisition (gen3 custody.py `_refresh`).
                    folded.remove("live_at");
                }
                self.put(doc, kind, ident, &Value::Object(folded))?;
                if kind == "seat" {
                    seat_revs.insert(ident.clone(), Value::from(noun_rev(doc, "seat", ident)?));
                }
            }
        }
        let snap = self.snapshot_of(doc, &raw)?;
        self.publish_status(doc, &raw, &snap, &seat_revs)?;
        Ok(snap)
    }

    /// gen3 `_put`: write the folded body and move the revision only when the body actually changed.
    fn put(&self, doc: &mut Value, kind: &str, ident: &str, body: &Value) -> Result<(), Refused> {
        if nested_obj_mut(doc, "bodies", kind)?.get(ident) == Some(body) {
            return Ok(());
        }
        let rev = noun_rev_opt(doc, kind, ident).map_or(1, |r| r + 1);
        nested_obj_mut(doc, "bodies", kind)?.insert(ident.to_owned(), body.clone());
        nested_obj_mut(doc, "nouns", kind)?.insert(ident.to_owned(), Value::from(rev));
        Ok(())
    }

    /// gen3 `_snapshot`: the answer a refresh hands its caller — folded nouns with revisions, the reading's pools,
    /// the active leases, the policy revision and values, and `live_at` re-attached to seat entries only.
    fn snapshot_of(&self, doc: &Value, raw: &Value) -> Result<Value, Refused> {
        let mut rows = Map::new();
        for ident in raw["rows"].as_object().into_iter().flat_map(Map::keys) {
            if let Some(noun) = noun(doc, "row", ident)? {
                rows.insert(ident.clone(), noun);
            }
        }
        let mut seats = Map::new();
        for (ident, entry) in raw["seats"].as_object().into_iter().flatten() {
            if let Some(mut seat) = noun(doc, "seat", ident)? {
                if let (Some(stamp), Value::Object(m)) = (entry.get("live_at"), &mut seat) {
                    m.insert("live_at".into(), stamp.clone());
                }
                seats.insert(ident.clone(), seat);
            }
        }
        let mut snap = json!({
            "state": "OK",
            "why": Value::Null,
            "rows": rows,
            "seats": seats,
            "pools": raw["pools"],
            "active": active_leases(doc),
            "policy_rev": raw.get("policy_rev").cloned().unwrap_or_else(|| Value::from(1)),
            "valid_until": raw["valid_until"],
        });
        if raw.get("policy").is_some_and(Value::is_object) {
            snap["policy"] = raw["policy"].clone();
        }
        Ok(snap)
    }

    /// gen3 `_publish_status`: the compact dated index a `status` read answers from, rewritten at every acquisition.
    /// Custody mutations invalidate it transactionally (`touch_status`), so a cooled seat never reads stale facts.
    fn publish_status(
        &self,
        doc: &mut Value,
        raw: &Value,
        snap: &Value,
        seat_revs: &Map<String, Value>,
    ) -> Result<(), Refused> {
        let status = table_obj_mut(doc, "status")?;
        let generation = status
            .get("reading")
            .and_then(|r| r.get("generation"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        status.insert(
            "reading".into(),
            json!({"generation": generation, "at": raw["at"], "valid_until": raw["valid_until"],
                   "policy_rev": snap["policy_rev"]}),
        );
        let mut leased: BTreeMap<&str, u64> = BTreeMap::new();
        for lease in snap["active"].as_array().into_iter().flatten() {
            if let Some(seat) = lease["seat"].as_str() {
                *leased.entry(seat).or_insert(0) += 1;
            }
        }
        let mut seats_out = Map::new();
        for (seat, target) in snap["seats"].as_object().into_iter().flatten() {
            let mut counts: Map<String, Value> = STATUS_COUNTS
                .iter()
                .map(|&k| {
                    let v = target.get(k).and_then(Value::as_array).map_or(Value::Null, |a| Value::from(a.len() as u64));
                    (k.to_owned(), v)
                })
                .collect();
            counts.insert("active_leases".into(), Value::from(leased.get(seat.as_str()).copied().unwrap_or(0)));
            let seat_body: Map<String, Value> = STATUS_FIELDS
                .iter()
                .filter_map(|k| target.get(*k).map(|v| ((*k).to_owned(), v.clone())))
                .collect();
            // `_snapshot` can settle a native owner handoff after acquisition; never label its pre-mutation facts
            // with the post-mutation fence. No such settlement exists in this build, so `current` is the fold's own.
            let current = target["rev"].as_u64() == seat_revs.get(seat).and_then(Value::as_u64);
            seats_out.insert(
                seat.clone(),
                json!({"generation": generation, "rev": target["rev"], "current": current,
                       "body": {"seat": seat_body, "counts": counts}}),
            );
        }
        status.insert("seats".into(), Value::Object(seats_out));
        Ok(())
    }

    /// gen3 `Custody.fingerprint`: (active leases, newest lease iid, receipts, newest receipt iid), the cheap
    /// change witness a held read compares. A read that cannot answer is an error, and the caller holds on its TTL.
    pub fn fingerprint(&self) -> Result<(usize, usize, usize, usize), String> {
        let doc = self.store.doc()?;
        let stats = |key: &str| {
            let m = doc[key].as_object();
            let count = m.map_or(0, Map::len);
            let iid = m.map_or(0, |m| m.values().filter_map(|v| v["iid"].as_u64()).max().unwrap_or(0));
            (count, iid as usize)
        };
        let (lease_count, lease_iid) = stats("leases");
        let (receipt_count, receipt_iid) = stats("receipts");
        Ok((lease_count, lease_iid, receipt_count, receipt_iid))
    }

    /// gen3 `Custody.peek`: a read-only reading for a disclosure — the reader's complete fresh document and the
    /// active leases, with no write transaction.
    pub fn peek(&self) -> Value {
        let got = (|| -> Result<Value, Refused> {
            let doc = self.read_evidence(false)?;
            let store = self.store.doc()?;
            Ok(json!({
                "state": "OK",
                "why": Value::Null,
                "rows": stamped_map(&doc["rows"], "id"),
                "seats": stamped_map(&doc["seats"], "name"),
                "active": active_leases(&store),
            }))
        })();
        got.unwrap_or_else(|r| refused_answer(&r))
    }

    /// gen3 `Custody.status`: the owner's dated selected-seat index. Cold, stale or invalidated evidence is UNKNOWN,
    /// never a request to scan; it reads the store only, never the estate reader.
    pub fn status(&self, seat: &str, limit: Option<u64>) -> Value {
        if seat.is_empty() {
            return err_answer("FAIL", "handoff status needs a caller seat or --seat NAME");
        }
        let live = match self.live_refused("custody status settings") {
            Ok(l) => l,
            Err(r) => return refused_answer(&r),
        };
        let limit = limit.unwrap_or(live.status_limit);
        let stale_max_s = live.status_stale_max_s;
        if stale_max_s < 1.0 {
            return err_answer(UNKNOWN, "custody status age limit unread");
        }
        let got = (|| -> Result<Value, Refused> {
            let doc = self.store.doc()?;
            let Some(meta) = doc["status"]["reading"].as_object() else {
                return Err(refused(UNKNOWN, "no dated custody status evidence acquired"));
            };
            // gen3 keeps generation as a column beside the {at,valid_until,policy_rev} body; the JSON document
            // carries it in the same object, so the schema check names all four.
            let mut keys: Vec<&str> = meta.keys().map(String::as_str).collect();
            keys.sort_unstable();
            if keys != ["at", "generation", "policy_rev", "valid_until"] {
                return Err(refused(UNKNOWN, "custody status evidence schema unread"));
            }
            let (at, until) = (num(&meta["at"]), num(&meta["valid_until"]));
            if at.is_none() || until.is_none() || until.unwrap() <= at.unwrap() {
                return Ok(json!({
                    "state": UNKNOWN, "why": "custody status evidence undated or invalid",
                    "at": meta["at"], "valid_until": meta["valid_until"], "policy_rev": meta["policy_rev"],
                }));
            }
            let age_s = crate::clock::now() - at.unwrap();
            let meta_out = json!({"at": meta["at"], "valid_until": meta["valid_until"],
                                  "policy_rev": meta["policy_rev"], "age_s": age_s, "stale_max_s": stale_max_s});
            if !(0.0..=stale_max_s).contains(&age_s) {
                return Ok(fields(err_answer(UNKNOWN, "custody status evidence stale or undated"), meta_out));
            }
            let generation = meta["generation"].as_u64().unwrap_or(0);
            let Some(rec) = doc["status"]["seats"].get(seat).filter(|r| r["generation"].as_u64() == Some(generation)) else {
                return Ok(fields(fields(err_answer("FAIL", "seat is not in the custody census"), json!({"seat": Value::Null})), meta_out));
            };
            let noun_rev = doc["nouns"]["seat"].get(seat).and_then(Value::as_u64);
            if rec["current"] != Value::Bool(true) || rec["rev"].as_u64() != noun_rev {
                return Ok(fields(err_answer(UNKNOWN, "custody status evidence invalidated by a mutation"), meta_out));
            }
            // A prepared native intent naming this seat (as target or source) cools the index, as gen3's trigger did.
            let pending = doc["receipts"].as_object().into_iter().flat_map(Map::values).any(|r| {
                PREPARED.contains(&r["state"].as_str().unwrap_or(""))
                    && (r["payload"]["seat"].as_str() == Some(seat) || r["payload"]["source"].as_str() == Some(seat))
            });
            if pending {
                return Ok(fields(err_answer(UNKNOWN, "selected seat has an unsettled native intent"), meta_out));
            }
            let (body, counts) = (&rec["body"], &rec["body"]["counts"]);
            let count_keys: BTreeSet<&str> = counts.as_object().into_iter().flat_map(Map::keys).map(String::as_str).collect();
            let expected: BTreeSet<&str> = STATUS_COUNTS.iter().copied().chain(std::iter::once("active_leases")).collect();
            let counts_ok = body["seat"].is_object()
                && body["seat"]["name"].as_str() == Some(seat)
                && body["seat"]["rev"].as_u64() == rec["rev"].as_u64()
                && count_keys == expected
                && counts.as_object().into_iter().flat_map(Map::values).all(|v| v.is_null() || v.as_u64().is_some())
                && counts["active_leases"].as_u64().is_some();
            if !counts_ok {
                return Err(refused(UNKNOWN, "custody status seat schema unread"));
            }
            let active_leases = counts["active_leases"].as_u64().unwrap_or(0);
            let take = limit.min(active_leases) as usize;
            let mut active: Vec<Value> = doc["leases"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, l)| l["seat"].as_str() == Some(seat))
                .map(|(row_id, l)| json!({"receipt_id": l["receipt_id"], "row_id": row_id, "seat": seat}))
                .collect();
            active.sort_by(|a, b| a["row_id"].as_str().cmp(&b["row_id"].as_str()));
            active.truncate(take);
            Ok(fields(
                fields(answer("OK"), json!({"seat": body["seat"], "counts": counts, "active": active,
                                            "limit": limit, "truncated": active_leases > take as u64})),
                meta_out,
            ))
        })();
        got.unwrap_or_else(|r| refused_answer(&r))
    }

    // -- the acts ----------------------------------------------------------------------------------------------------

    /// gen3 `lane_advisor.advise` as a served read: the gate chain over a snapshot the caller already took, answered
    /// as the advice document (`{state, why, prior_art, headroom, width}` on OK). `moving` is gen3's handoff flag.
    pub fn advise_doc(&self, row: &Value, seat: &Value, snap: &Value, moving: bool) -> Value {
        let live = match self.live_refused("custody settings") {
            Ok(l) => l,
            Err(r) => return refused_answer(&r),
        };
        match advise(row, seat, snap, crate::clock::now(), live.floor, moving, &live) {
            Ok(advice) => {
                let head = headroom(seat, &snap["pools"], crate::clock::now(), live.floor, &live.provider_families);
                fields(answer("OK"), json!({"prior_art": advice.prior_art, "headroom": head, "width": width(seat)}))
            }
            Err(r) => refused_answer(&r),
        }
    }

    /// gen3 `lane_advisor.advise`'s answer for queue_pull's wall pass (`wallhandoff::wall_handoff`): `{"state":
    /// "OK"}` when the admission judgement passes, else the refused state and why. The judgement is the same one
    /// the acts run — one admission law, never a second guess.
    pub(crate) fn advise_answer(&self, row: &Value, seat: &Value, snap: &Value, moving: bool) -> Value {
        self.live_refused("custody settings")
            .and_then(|live| advise(row, seat, snap, crate::clock::now(), live.floor, moving, &live))
            .map(|_| answer("OK"))
            .unwrap_or_else(|r| refused_answer(&r))
    }

    /// gen3 `Custody.claim`: take an unclaimed open row for `seat` under CAS revisions.
    #[allow(clippy::too_many_arguments)]
    pub fn claim(
        &self,
        row_id: &str,
        seat: &str,
        row_rev: u64,
        seat_rev: u64,
        policy_rev: u64,
        approve: bool,
        claim_policy: Option<Value>,
        actor: Option<&str>,
    ) -> Value {
        self.act(
            "claim",
            row_id,
            seat,
            row_rev,
            seat_rev,
            None,
            None,
            policy_rev,
            approve,
            false,
            claim_policy,
            actor,
        )
    }

    /// gen3 `Custody.handoff`: move a held row from `source` to `seat`. `propose` records the proposal without the
    /// rest proof's park acknowledgement (queue_pull's wall pass sets it for seats custody must not wake).
    #[allow(clippy::too_many_arguments)]
    pub fn handoff(
        &self,
        row_id: &str,
        source: &str,
        seat: &str,
        row_rev: u64,
        source_rev: u64,
        seat_rev: u64,
        policy_rev: u64,
        approve: bool,
        propose: bool,
        claim_policy: Option<Value>,
        actor: Option<&str>,
    ) -> Value {
        self.act(
            "handoff",
            row_id,
            seat,
            row_rev,
            seat_rev,
            Some(source),
            Some(source_rev),
            policy_rev,
            approve,
            propose,
            claim_policy,
            actor,
        )
    }

    /// gen3 `Custody.park`: ask the effect owner to park all of `seat`'s lanes; no handoff until it proves rest.
    pub fn park(&self, seat: &str, seat_rev: u64, approve: bool) -> Value {
        let live = match self.live_refused("custody settings") {
            Ok(l) => l,
            Err(r) => return refused_answer(&r),
        };
        let mode = match mode(&live.trust, approve, false) {
            Ok(m) => m,
            Err(r) => return refused_answer(&r),
        };
        let ran = self.store.change(|doc| -> Result<((Value, Option<String>), bool), Refused> {
            if !self.enabled_now()? {
                return Err(refused("FAIL", "actuators disabled"));
            }
            let snap = self.refresh(doc)?;
            let Some(old) = snap["seats"].get(seat) else {
                return Err(refused(UNKNOWN, "seat unread"));
            };
            if old["rev"].as_u64() != Some(seat_rev) {
                return Err(refused("FAIL", "seat CAS changed"));
            }
            let room = headroom(old, &snap["pools"], crate::clock::now(), live.floor, &live.provider_families);
            if !truthy(&old["walled"]) && room["state"] != "FAIL" {
                let state = if room["state"] == "UNKNOWN" { UNKNOWN } else { "FAIL" };
                return Err(refused(state, "no proven wall or exhausted pool"));
            }
            let payload = json!({"action": "park", "seat": seat, "seat_rev": seat_rev,
                                 "policy_rev": snap["policy_rev"], "mode": mode, "trust": live.trust});
            if mode == "propose" {
                let rid = record(doc, &payload, "proposed", None, None)?;
                return Ok((
                    (fields(answer("proposed"), json!({"receipt_id": rid, "apply": format!("fleet park-handoff --seat {seat} --apply")})), None),
                    true,
                ));
            }
            let rid = record(doc, &payload, "acted", None, None)?;
            enqueue(
                doc,
                &rid,
                "park",
                None,
                json!({"seat": seat,
                       "fence": {"seat": {seat: seat_rev}},
                       "source_fence": {"seat": {seat: old.get("source_rev").cloned().unwrap_or(Value::Null)}},
                       "policy_rev": snap["policy_rev"]}),
            )?;
            self.record_act(doc, "custody.acted", &rid, &payload, None)?;
            Ok((
                (json!({"state": "acted", "why": Value::Null, "receipt_id": rid, "forced": false}), Some(rid)),
                true,
            ))
        });
        self.finish_act(ran)
    }

    /// gen3 `Custody.undo_claim`: conditional undo — only while the receipt's own after-fence still holds.
    pub fn undo_claim(&self, receipt_id: &str, by: Option<&str>) -> Value {
        // gen3 routes force/owner_handoff receipts through their native witness doors and adopt through its own undo;
        // none are served here, so a foreign receipt of those actions reads UNKNOWN rather than a guessed undo.
        if let Ok(doc) = self.store.doc() {
            if let Some(rec) = receipt(&doc, receipt_id) {
                let action = rec["payload"]["action"].as_str().unwrap_or("");
                if action == "owner_handoff" {
                    if by != rec["payload"]["source"].as_str() {
                        return err_answer("FAIL", "only the original owner may cancel an uncommitted owner handoff");
                    }
                    return err_answer(UNKNOWN, "owner handoff undo is not served by this build");
                }
                if matches!(action, "force" | "adopt") {
                    return err_answer(UNKNOWN, "native move undo is not served by this build");
                }
            }
        }
        let ran = self.store.change(|doc| -> Result<(Value, bool), Refused> {
            let snap = self.refresh(doc)?;
            let Some(rec) = receipt(doc, receipt_id) else {
                return Err(refused(UNKNOWN, "receipt unread"));
            };
            if rec["state"].as_str() == Some("undone") {
                return Ok((fields(answer("undone"), json!({"receipt_id": receipt_id, "replay": true})), true));
            }
            let action = rec["payload"]["action"].as_str().unwrap_or("");
            if rec["state"].as_str() != Some("acted") || !matches!(action, "claim" | "handoff") {
                return Err(refused("FAIL", "receipt is not an active claim"));
            }
            let after_state = rec["after"].clone();
            if !after_state.is_object() || !same(doc, &after_state)? {
                return Err(refused("FAIL", "newer work advanced the row or seat revision"));
            }
            let row_id = rec["payload"]["row_id"].as_str().unwrap_or("").to_owned();
            let seat = rec["payload"]["seat"].as_str().unwrap_or("").to_owned();
            if snap["rows"].get(row_id.as_str()).is_none() || snap["seats"].get(seat.as_str()).is_none() {
                return Err(refused(UNKNOWN, "claimed noun missing from reading"));
            }
            let old = rec["before"]["old_lease"].clone();
            drop_lease(doc, &row_id, receipt_id)?;
            if old.is_object() {
                let old_row = old["row_id"].as_str().unwrap_or("");
                let old_seat = old["seat"].as_str().unwrap_or("");
                let old_rid = old["receipt_id"].as_str().unwrap_or("");
                if !old_row.is_empty() && !old_seat.is_empty() && !old_rid.is_empty() {
                    set_lease(doc, old_row, old_rid, old_seat)?;
                }
            }
            for (kind, ids) in after_state.as_object().into_iter().flatten() {
                for ident in ids.as_object().into_iter().flat_map(Map::keys) {
                    bump(doc, kind, ident);
                }
            }
            set_receipt_state(doc, receipt_id, "undone")?;
            cancel_pending(doc, receipt_id)?;
            self.record_act(
                doc,
                "custody.undone",
                receipt_id,
                &json!({"action": "undo", "row_id": row_id, "seat": seat, "mode": "act_into_digest"}),
                by,
            )?;
            Ok((fields(answer("undone"), json!({"receipt_id": receipt_id})), true))
        });
        ran.unwrap_or_else(|r| refused_answer(&r))
    }

    /// gen3 `Custody.expire_leases`: release active leases whose seat's program is gone, or — when `grace_s` is
    /// passed — that never claimed or committed inside the window. Returns one answer per lease judged.
    pub fn expire_leases(&self, snap: Option<&Value>, grace_s: Option<f64>, approve: bool) -> Value {
        let live = match self.live_refused("custody settings") {
            Ok(l) => l,
            Err(r) => return Value::Array(vec![refused_answer(&r)]),
        };
        let mode = match mode(&live.trust, approve, false) {
            Ok(m) => m,
            Err(r) => return Value::Array(vec![refused_answer(&r)]),
        };
        let now = crate::clock::now();
        let ran = self.store.change(|doc| -> Result<(Vec<Value>, bool), Refused> {
            if !self.enabled_now()? {
                return Ok((vec![err_answer("FAIL", "actuators disabled")], false));
            }
            let mut refreshed = false;
            let snap_owned;
            let snap = match snap {
                Some(s) => s,
                None => {
                    snap_owned = self.refresh(doc)?;
                    refreshed = true;
                    &snap_owned
                }
            };
            let mut results = Vec::new();
            for lease in snap["active"].as_array().into_iter().flatten() {
                let rid_old = lease["receipt_id"].as_str().unwrap_or("");
                let row_id = lease["row_id"].as_str().unwrap_or("");
                let seat = lease["seat"].as_str().unwrap_or("");
                // Still active? (gen3 re-reads the row inside the transaction.)
                if doc["leases"].get(row_id).and_then(|l| l["receipt_id"].as_str()) != Some(rid_old) {
                    continue;
                }
                let pending = receipt(doc, rid_old);
                if pending.as_ref().is_some_and(|r| PREPARED.contains(&r["state"].as_str().unwrap_or(""))) {
                    continue;
                }
                let (owner, row) = (snap["seats"].get(seat), snap["rows"].get(row_id));
                let mut reason: Option<&str> = None;
                if owner.is_some_and(|o| o.get("program_alive") == Some(&Value::Bool(false))) {
                    reason = Some("seat_program_gone");
                } else if let (Some(g), Some(row), Some(owner)) = (grace_s, row, owner) {
                    let resting = ["parked", "walled", "resting", "desired_down"].iter().any(|k| truthy(&owner[k]));
                    if !resting {
                        let running = owner["running_rows"].as_array().is_some_and(|r| r.iter().any(|x| x.as_str() == Some(row_id)));
                        let claimed = row["owner"].as_str() == Some(seat) || running || truthy(&row["first_commit"]);
                        if pending.is_some() && !claimed && now - pending.as_ref().and_then(|r| r["at"].as_f64()).unwrap_or(now) >= g {
                            reason = Some("lease_window_expired");
                        }
                    }
                }
                let Some(reason) = reason else { continue };
                let payload = json!({"action": "expire_lease", "row_id": row_id, "seat": seat,
                                     "lease_receipt": rid_old, "reason": reason, "mode": mode, "trust": live.trust});
                let (state, rid) = if mode == "propose" {
                    ("proposed", record(doc, &payload, "proposed", Some(lease), None)?)
                } else {
                    bump(doc, "row", row_id);
                    bump(doc, "seat", seat);
                    let after = versions(doc, row_id, &[seat.to_owned()])?;
                    let rid = record(doc, &payload, "acted", Some(lease), Some(&after))?;
                    drop_lease(doc, row_id, rid_old)?;
                    cancel_pending(doc, rid_old)?;
                    self.record_act(doc, "custody.lease_expired", &rid, &payload, None)?;
                    ("acted", rid)
                };
                results.push(fields(answer(state), json!({"receipt_id": rid, "row_id": row_id, "seat": seat, "reason": reason})));
            }
            Ok((results, refreshed))
        });
        match ran {
            Ok(results) => Value::Array(results),
            Err(r) => Value::Array(vec![refused_answer(&r)]),
        }
    }

    /// gen3 `Custody.deliver`: the retryable durable outbox. The effect owner must dedupe the exact key and
    /// validate the fence at admission; a fence that moved refuses the effect, never delivers it stale.
    pub fn deliver(&self, receipt_id: &str) -> Value {
        if self.effect.is_none() {
            return err_answer(UNKNOWN, "no idempotent effect owner bound; delivery pending");
        }
        self.store
            .change(|doc| self.deliver_in(doc, receipt_id).map(|a| (a, true)))
            .unwrap_or_else(|r| refused_answer(&r))
    }

    fn deliver_in(&self, doc: &mut Value, receipt_id: &str) -> Result<Value, Refused> {
        if let Some(rec) = receipt(doc, receipt_id) {
            if PREPARED.contains(&rec["state"].as_str().unwrap_or("")) {
                return Err(refused(UNKNOWN, "native move commit is not witnessed; effects remain pending"));
            }
            if rec["payload"]["action"].as_str() == Some("owner_handoff") {
                // gen3 proves the native witness here; no native reader is bound in this build.
                return Err(refused(UNKNOWN, "owner handoff delivery is not served by this build"));
            }
        }
        let has_fenced = pending_effects(doc, receipt_id)
            .iter()
            .any(|e| e["body"]["operation"].as_str() != Some("notice"));
        if has_fenced && !self.enabled_now()? {
            return Err(refused("FAIL", "actuators disabled"));
        }
        if has_fenced {
            // Re-read after the refresh: a fold may have settled or cancelled effects (gen3 re-queries).
            self.refresh(doc)?;
        }
        for eff in pending_effects(doc, receipt_id) {
            let id = eff["id"].as_str().unwrap_or("").to_owned();
            let body = eff["body"].clone();
            if !same(doc, &body["fence"])? {
                set_effect(doc, &id, "refused", Some("newer work"))?;
                return Ok(err_answer("FAIL", "delivery fence changed"));
            }
            let effect = self.effect.as_ref().ok_or_else(|| {
                refused(UNKNOWN, "no idempotent effect owner bound; delivery pending")
            })?;
            let got = effect(&id, &body)
                .map_err(|e| refused(UNKNOWN, format!("effect owner failed: {e}")))?;
            if got.get("state").and_then(Value::as_str) != Some("OK") {
                let why = got.get("why").and_then(Value::as_str).unwrap_or("effect not acknowledged");
                return Ok(err_answer(UNKNOWN, why));
            }
            set_effect(doc, &id, "done", None)?;
        }
        Ok(answer("OK"))
    }

    /// gen3 `Custody.retry_pending`: bounded restart recovery on the resident's existing clock.
    pub fn retry_pending(&self, limit: usize) -> Value {
        if !(1..=100).contains(&limit) {
            return Value::Array(vec![err_answer("FAIL", "pending batch must be 1..100")]);
        }
        let doc = match self.store.doc() {
            Ok(d) => d,
            Err(e) => return Value::Array(vec![err_answer(UNKNOWN, e)]),
        };
        // Distinct receipt ids with pending effects, oldest effect first, bounded.
        let mut order: Vec<(u64, &str)> = doc["effects"]
            .as_object()
            .into_iter()
            .flat_map(Map::values)
            .filter(|e| e["state"].as_str() == Some("pending"))
            .map(|e| (e["iid"].as_u64().unwrap_or(0), e["receipt_id"].as_str().unwrap_or("")))
            .collect();
        order.sort_unstable();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (_, rid) in order {
            if rid.is_empty() || !seen.insert(rid) {
                continue;
            }
            if out.len() >= limit {
                break;
            }
            let mut got = self.deliver(rid);
            if let Some(m) = got.as_object_mut() {
                m.insert("receipt_id".into(), Value::String(rid.to_owned()));
            }
            out.push(got);
        }
        Value::Array(out)
    }

    /// gen3 `Custody.versions`: the durable after-state revisions of an acted receipt — the CAS truth a batch
    /// caller carries forward instead of rescanning the estate for every act.
    pub fn versions(&self, receipt_id: &str) -> Option<Value> {
        let doc = self.store.doc().ok()?;
        let rec = receipt(&doc, receipt_id)?;
        let after = rec.get("after").filter(|v| v.is_object())?;
        Some(after.get("versions").filter(|v| v.is_object()).unwrap_or(after).clone())
    }

    /// gen3 `Custody.lease_of`: the seat holding `row_id`'s active custody lease, or None.
    pub fn lease_of(&self, row_id: &str) -> Result<Option<String>, String> {
        let doc = self.store.doc()?;
        Ok(doc["leases"][row_id]["seat"].as_str().map(str::to_owned))
    }

    // -- the override door (gen3 fleetd/custody.py `force` and its recovery) -----------------------------------------

    /// gen3 `Custody.force`: durable intent BEFORE the native append. Trust gates preparation exactly as gen3's
    /// `_mode` does: `propose` records the proposal and moves nothing (the answer names the `--apply` command); an
    /// approved or `yolo`/`act_into_digest` act prepares the receipt, drops the displaced lease, fences its holder
    /// through the `overrides` table and queues the `notice` effects — all in one store transaction. `native` binds
    /// the exact pre-row and planned append; `native_now` is the caller's freshest read of that row, compared where
    /// gen3's `native_force` reader compares its own (see the module doc for why the caller supplies it).
    /// `actor` is the proved caller the engine record names (gen3's `custody.calling(by)`).
    #[allow(clippy::too_many_arguments)]
    pub fn force(
        &self,
        row_id: &str,
        to: &str,
        force: &crate::override_door::Force,
        old: Option<&str>,
        lead: Option<&str>,
        kind: &str,
        undo: Option<String>,
        native: Option<NativeIntent>,
        native_now: impl FnOnce() -> Result<Value, String>,
        expected_lease: Option<&str>,
        approve: bool,
        apply: Option<String>,
        actor: Option<&str>,
    ) -> Value {
        let live = match self.live_refused("custody settings") {
            Ok(l) => l,
            Err(r) => return refused_answer(&r),
        };
        let act_mode = match mode(&live.trust, approve, false) {
            Ok(m) => m,
            Err(r) => return refused_answer(&r),
        };
        let trust = live.trust.clone();
        self.store
            .change(|doc| -> Result<(Value, bool), Refused> {
                let previous = fence_of(doc, row_id)?;
                if prepared_on(doc, row_id)?.is_some() {
                    return Err(refused(UNKNOWN, "a native force intent needs recovery before another move"));
                }
                if doc["leases"][row_id]["seat"].as_str() != expected_lease {
                    return Err(refused(UNKNOWN, "lease changed before force preparation"));
                }
                if let Some(n) = &native {
                    if native_now()? != n.before {
                        return Err(refused(UNKNOWN, "native row changed before force preparation"));
                    }
                }
                let lease = doc["leases"].get(row_id).cloned();
                let old = old.map(str::to_owned).or_else(|| {
                    lease.as_ref()?.get("seat")?.as_str().map(str::to_owned)
                });
                let previous_force = override_items(doc)
                    .into_iter()
                    .flatten()
                    .filter(|(_, r)| r["row_id"].as_str() == Some(row_id))
                    .filter_map(|(id, _)| id.parse::<u64>().ok())
                    .max();
                let payload = json!({
                    "action": "force", "row_id": row_id, "seat": to, "source": old.as_deref(),
                    "kind": kind, "at": crate::clock::now(),
                    "native": native.as_ref().map(|n| json!({
                        "source": n.source.clone(), "before": n.before.clone(), "after": n.after.clone()}))
                        .unwrap_or(Value::Null),
                    "previous_force": previous_force.map_or(Value::Null, Value::from),
                    "mode": act_mode, "trust": trust,
                    "force": {"by": force.by.clone(), "reason": force.reason.clone(), "door": force.door.clone()},
                });
                if act_mode == "propose" {
                    let rid = record(
                        doc,
                        &payload,
                        "proposed",
                        Some(&json!({"old_lease": lease.clone().unwrap_or(Value::Null)})),
                        Some(&json!({})),
                    )?;
                    let apply_cmd = apply.unwrap_or_else(|| {
                        crate::override_door::apply_command(kind, row_id, Some(to), &force.reason)
                    });
                    return Ok((
                        fields(answer("proposed"), json!({"receipt_id": rid, "apply": apply_cmd})),
                        true,
                    ));
                }
                let pending: Vec<Value> = lease
                    .as_ref()
                    .and_then(|l| l["receipt_id"].as_str())
                    .map(|lrid| {
                        pending_effect_entries(doc, lrid)
                            .into_iter()
                            .map(|(id, _)| Value::from(id.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                let rid = record(
                    doc,
                    &payload,
                    "prepared",
                    Some(&json!({
                        "old_lease": lease.clone().unwrap_or(Value::Null),
                        "previous_override": previous.clone().unwrap_or(Value::Null),
                        "pending": pending,
                    })),
                    Some(&json!({})),
                )?;
                if let Some(l) = &lease {
                    if let Some(lrid) = l["receipt_id"].as_str() {
                        cancel_pending(doc, lrid)?;
                    }
                    table_obj_mut(doc, "leases")?.remove(row_id);
                    if let Some(seat) = l["seat"].as_str().map(str::to_owned) {
                        touch_status(doc, &seat);
                    }
                }
                bump(doc, "row", row_id);
                let ovr = override_insert(
                    doc, &rid, row_id, old.as_deref(), to, force, kind, lease.as_ref(), lead,
                    undo.as_deref(),
                )?;
                // The receipt id contributes to the line length. Fit the actual append once, only after
                // approval, and persist that exact witness before the append can become visible.
                let mut planned = Value::Null;
                if let Some(n) = native {
                    planned = n.after;
                    let row = planned.as_object_mut().ok_or_else(|| refused(UNKNOWN, "native plan unread"))?;
                    row.insert("force_receipt".into(), Value::from(rid.as_str()));
                    crate::archive::Archive::of(&Settings::load(&self.root)?).fit(row)?;
                }
                let post = json!({"custody": force_local(doc, &rid)?, "native": planned});
                if let Some(r) = table_obj_mut(doc, "receipts")?.get_mut(&rid) {
                    r["after"] = post;
                }
                self.record_act(doc, "custody.acted", &rid, &payload, actor)?;
                Ok((
                    fields(
                        json!({"state": "acted", "why": Value::Null, "receipt_id": rid, "phase": "prepared"}),
                        json!({"override": ovr}),
                    ),
                    true,
                ))
            })
            .unwrap_or_else(|r| refused_answer(&r))
    }

    /// gen3 `Follow._append`'s forced leg: `_admit_force` inside the custody transaction, before the native lock.
    /// The receipt must be `prepared` with its native binding, the custody post-state must be exactly what `force`
    /// recorded, and `seat` must not be a holder an active override fenced off this row (gen3 `_fence_why`'s words).
    pub(crate) fn publish_and_settle_force(
        &self, receipt_id: &str, row_id: &str, seat: &str,
        publish: impl FnOnce(Map<String, Value>) -> Result<Value, String>,
    ) -> Value {
        self.store
            .change(|doc| -> Result<(Value, bool), Refused> {
                let rec = receipt(doc, receipt_id)
                    .filter(|r| {
                        r["state"].as_str() == Some("prepared")
                            && r["payload"]["row_id"].as_str() == Some(row_id)
                            && r["payload"]["seat"].as_str() == Some(seat)
                            && r["payload"].get("native").is_some_and(Value::is_object)
                    })
                    .ok_or_else(|| refused(UNKNOWN, "native force intent is not prepared"))?;
                if !same_force_local(doc, receipt_id, &rec["after"]["custody"])? {
                    return Err(refused(UNKNOWN, "newer custody work changed the force intent"));
                }
                if let Some(f) = fence_of(doc, row_id)? {
                    if f["old_holder"].as_str().is_some_and(|o| o.to_lowercase() == seat.to_lowercase()) {
                        return Err(refused(
                            "FAIL",
                            format!(
                                "{seat} is fenced off {row_id}: {} force-moved it to {} ({}). Undo: {}",
                                f["by"].as_str().unwrap_or(""),
                                f["new_holder"].as_str().unwrap_or(""),
                                f["reason"].as_str().unwrap_or(""),
                                f["undo"].as_str().unwrap_or("")
                            ),
                        ));
                    }
                }
                // Do not release custody between admission, the record CAS and settlement. In particular,
                // recovery cannot declare noncommit after admission but before the append.
                let planned = rec["after"]["native"].as_object().cloned()
                    .ok_or_else(|| refused(UNKNOWN, "native plan unread"))?;
                let current = publish(planned)?;
                let got = self.settle_force_in(doc, receipt_id, &current)?;
                Ok((got, true))
            })
            .unwrap_or_else(|r| refused_answer(&r))
    }

    /// Read the witness under custody, never before waiting for a publisher. Deliver after both locks release.
    pub(crate) fn recover_force(&self, receipt_id: &str, read: impl FnOnce() -> Result<Value, String>) -> Value {
        let got = self
            .store
            .change(|doc| {
                let current = read()?;
                self.settle_force_in(doc, receipt_id, &current).map(|a| (a, true))
            })
            .unwrap_or_else(|r| refused_answer(&r));
        if got["state"].as_str() == Some("committed") {
            let mut got = got;
            got["delivery"] = self.deliver(receipt_id);
            return got;
        }
        got
    }

    /// At most one native force may be outstanding on this row. An unread store is not an empty sweep.
    pub(crate) fn prepared_force(&self, row_id: &str) -> Result<Option<String>, String> {
        let doc = self.store.doc()?;
        Ok(prepared_on(&doc, row_id)?.map(str::to_owned))
    }

    /// gen3 `Custody.moved`: the row moved again — an override whose new holder no longer holds it lifts, the row
    /// body's owner's and the mover's status entries go stale. Best-effort, as gen3's `_moved` is.
    pub fn moved(&self, row_id: &str, owner: &str) {
        if row_id.is_empty() || owner.is_empty() {
            return;
        }
        let _ = self.store.change::<_, String>(|doc| Ok(((), Self::moved_in(doc, row_id, owner))));
    }

    /// Native moves lift the old fence in the same custody write, before another override can replace it.
    pub(crate) fn moved_in(doc: &mut Value, row_id: &str, owner: &str) -> bool {
        let mut changed = false;
        let body_owner = doc["bodies"]["row"][row_id]["owner"].as_str().map(str::to_owned);
        if let Some(seats) = doc.get_mut("status").and_then(|s| s.get_mut("seats")) {
            for seat in [body_owner.as_deref(), Some(owner)].into_iter().flatten() {
                if let Some(entry) = seats.get_mut(seat).filter(|e| e.is_object()) {
                    entry["current"] = Value::Bool(false);
                    changed = true;
                }
            }
        }
        if let Some(items) = doc.get_mut("overrides").and_then(|o| o.get_mut("items")).and_then(Value::as_object_mut) {
            for r in items.values_mut() {
                if r["row_id"] == row_id && r["active"] == Value::Bool(true)
                    && r["new_holder"].as_str().is_some_and(|h| h.to_lowercase() != owner.to_lowercase())
                {
                    r["active"] = Value::Bool(false);
                    changed = true;
                }
            }
        }
        changed
    }

    /// gen3 `_settle_force` (the `undo` answer branch is not ported — no undo verb serves it yet): `current` is the
    /// exact native row under the caller's witness. A committed native move stays committed; a pre-row match is the
    /// only noncommit proof — it restores the displaced lease, the previous override and the cancelled effects,
    /// and a changed row (including a later row retaining the witness) stays UNKNOWN.
    fn settle_force_in(&self, doc: &mut Value, receipt_id: &str, current: &Value) -> Result<Value, Refused> {
        let Some(rec) = receipt(doc, receipt_id) else {
            return Ok(err_answer(UNKNOWN, "force receipt unread"));
        };
        if rec["state"].as_str() == Some("undone") {
            return Ok(json!({"state": "undone", "why": Value::Null, "receipt_id": receipt_id, "replay": true}));
        }
        let native_bound = rec["payload"].get("native").is_some_and(Value::is_object);
        let post_ok = rec["after"].is_object() && rec["after"].get("custody").is_some();
        if !native_bound || !post_ok {
            return Ok(err_answer(UNKNOWN, "legacy force has no checked native post-state; use native handoff"));
        }
        let same_custody = same_force_local(doc, receipt_id, &rec["after"]["custody"])?;
        if rec["state"].as_str() == Some("committed") {
            return Ok(json!({"state": "committed", "why": Value::Null, "receipt_id": receipt_id, "replay": true}));
        }
        if rec["state"].as_str() != Some("prepared") || !same_custody {
            return Ok(err_answer(UNKNOWN, "newer custody work changed the force intent"));
        }
        let mut witness = rec["after"]["native"].clone();
        if witness.is_null() {
            // Receipts predating the fitted plan stored only the pre-archive row in the payload.
            witness = rec["payload"]["native"]["after"].clone();
            let row = witness.as_object_mut().ok_or_else(|| refused(UNKNOWN, "native plan unread"))?;
            row.insert("force_receipt".into(), Value::from(receipt_id));
        }
        if witness["force_receipt"].as_str() != Some(receipt_id) || witness["id"] != rec["payload"]["row_id"] {
            return Err(refused(UNKNOWN, "native plan does not match the receipt"));
        }
        if *current == witness {
            let new_after = json!({"custody": rec["after"]["custody"].clone(), "native": current.clone()});
            if let Some(r) = table_obj_mut(doc, "receipts")?.get_mut(receipt_id) {
                r["state"] = Value::from("committed");
                r["after"] = new_after;
            }
            // Recovery of an already published append owes the same bumps as normal settlement, exactly once.
            let row_id = rec["payload"]["row_id"].as_str().ok_or_else(|| refused(UNKNOWN, "force row unread"))?;
            bump(doc, "row", row_id);
            if let Some(seat) = rec["before"]["old_lease"]["seat"].as_str() {
                bump(doc, "seat", seat);
            }
            self.record_act(doc, "custody.force_committed", receipt_id, &rec["payload"], None)?;
            return Ok(json!({"state": "committed", "why": Value::Null, "receipt_id": receipt_id}));
        }
        if *current != rec["payload"]["native"]["before"] {
            return Ok(err_answer(UNKNOWN, "native row is newer or ambiguous; force noncommit is not proved"));
        }
        // Noncommit proved: the pre-row stands, so the force is undone and everything it displaced comes back.
        let lift: Vec<String> = override_items(doc)
            .into_iter()
            .flatten()
            .filter(|(_, r)| r["receipt_id"].as_str() == Some(receipt_id))
            .map(|(id, _)| id.clone())
            .collect();
        let items = overrides_items_mut(doc)?;
        for id in lift {
            if let Some(r) = items.get_mut(&id) {
                r["active"] = Value::Bool(false);
            }
        }
        if let Some(prev) = rec["before"]["previous_override"].get("id").and_then(Value::as_u64) {
            if let Some(r) = overrides_items_mut(doc)?.get_mut(&prev.to_string()) {
                r["active"] = Value::Bool(true);
            }
        }
        if let Some(old_lease) = rec["before"]["old_lease"].as_object() {
            if !old_lease.is_empty() {
                let row_id = rec["payload"]["row_id"].as_str().unwrap_or("").to_owned();
                table_obj_mut(doc, "leases")?.insert(row_id, Value::Object(old_lease.clone()));
                if let Some(seat) = old_lease.get("seat").and_then(Value::as_str).map(str::to_owned) {
                    touch_status(doc, &seat);
                }
            }
        }
        if let Some(pending) = rec["before"]["pending"].as_array() {
            for key in pending.iter().filter_map(Value::as_str) {
                if let Some(e) = table_obj_mut(doc, "effects")?.get_mut(key) {
                    if e["state"].as_str() == Some("cancelled") {
                        e["state"] = Value::from("pending");
                        e["why"] = Value::Null;
                    }
                }
            }
        }
        let row_id = rec["payload"]["row_id"].as_str().unwrap_or("").to_owned();
        bump(doc, "row", &row_id);
        if let Some(r) = table_obj_mut(doc, "receipts")?.get_mut(receipt_id) {
            r["state"] = Value::from("undone");
        }
        cancel_pending(doc, receipt_id)?;
        let mut payload = rec["payload"].as_object().cloned().unwrap_or_default();
        payload.insert("noncommit".into(), Value::Bool(true));
        self.record_act(doc, "custody.undone", receipt_id, &Value::Object(payload), None)?;
        Ok(json!({"state": "undone", "why": Value::Null, "receipt_id": receipt_id}))
    }

    /// gen3 `Custody.digest`: recent receipts, newest first, each in `_receipt`'s public shape.
    pub fn digest(&self, limit: usize) -> Value {
        self.list_table("digest", limit, |doc| {
            let mut recs: Vec<(&str, &Value)> = doc["receipts"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(rid, r)| (rid.as_str(), r))
                .collect();
            recs.sort_by(|(ra, a), (rb, b)| {
                b["at"].as_f64().partial_cmp(&a["at"].as_f64()).unwrap_or(std::cmp::Ordering::Equal).then_with(|| rb.cmp(ra))
            });
            recs.into_iter().take(limit).map(|(rid, rec)| receipt_public(rid, rec, doc)).collect()
        })
    }

    /// gen3 `Custody.acts`: the engine-side ledger of acts this store wrote, newest first.
    pub fn acts(&self, limit: usize) -> Value {
        self.list_table("acts", limit, |doc| {
            let mut rows: Vec<&Value> = doc["ledger"].as_array().into_iter().flatten().collect();
            rows.sort_by_key(|r| std::cmp::Reverse(r["seq"].as_u64().unwrap_or(0)));
            rows.into_iter().take(limit).cloned().collect()
        })
    }

    /// gen3 `Custody.claim_policy`: the policy one act reads, as the values it reads them by; None fences by revision.
    pub fn claim_policy(snap: &Value, row: &Value, seat: &Value) -> Option<Value> {
        snap.is_object().then(|| policy_scope(row, seat, &snap["policy"])).flatten()
    }

    // -- internals --------------------------------------------------------------------------------------------------

    /// gen3 `_act`: claim and handoff's shared propose/act/replay machinery.
    #[allow(clippy::too_many_arguments)]
    fn act(
        &self,
        action: &str,
        row_id: &str,
        seat: &str,
        row_rev: u64,
        seat_rev: u64,
        source: Option<&str>,
        source_rev: Option<u64>,
        policy_rev: u64,
        approve: bool,
        proposal_only: bool,
        claim_policy: Option<Value>,
        actor: Option<&str>,
    ) -> Value {
        let live = match self.live_refused("custody settings") {
            Ok(l) => l,
            Err(r) => return refused_answer(&r),
        };
        let mode = match mode(&live.trust, approve, proposal_only) {
            Ok(m) => m,
            Err(r) => return refused_answer(&r),
        };
        let mut payload = json!({
            "action": action, "row_id": row_id, "seat": seat,
            "row_rev": row_rev, "seat_rev": seat_rev,
            "source": source, "source_rev": source_rev,
            "policy_rev": policy_rev, "mode": mode, "trust": live.trust,
            "floor": live.floor,
        });
        if let Some(cp) = &claim_policy {
            payload["claim_policy"] = cp.clone();
        }
        let request_id = sha256_hex(encode_compact_sorted(&payload).unwrap_or_default().as_bytes());
        let proposal = action == "claim" && mode == "propose";
        let ran = self.store.change(|doc| -> Result<((Value, Option<String>), bool), Refused> {
            if !self.enabled_now()? {
                return Err(refused("FAIL", "actuators disabled"));
            }
            // Replay before acquisition for proposals (c92164f3): the outbox's repeated identical ask costs one
            // keyed receipt read, never a fresh estate reading.
            if proposal && receipt(doc, &request_id).is_some_and(|p| p["state"].as_str() == Some("proposed")) {
                return Ok(((fields(answer("proposed"), json!({"receipt_id": request_id, "replay": true})), None), false));
            }
            let snap = self.refresh(doc)?;
            let (Some(row), Some(dest)) = (snap["rows"].get(row_id), snap["seats"].get(seat)) else {
                return Err(refused(UNKNOWN, "row or seat absent from complete reading"));
            };
            // Any non-proposed replay (acted, undone, or a proposal whose receipt moved) pays the acquisition
            // first and requires the current row and seat (gen3 69011f43); the CAS the caller passed is never re-judged.
            if let Some(prior) = receipt(doc, &request_id) {
                let state = prior["state"].as_str().unwrap_or(UNKNOWN);
                let leaky = match state { "acted" | "proposed" | "undone" => state, _ => UNKNOWN };
                return Ok(((fields(answer(leaky), json!({"receipt_id": request_id, "replay": true})), None), true));
            }
            if (row["rev"].as_u64(), dest["rev"].as_u64()) != (Some(row_rev), Some(seat_rev)) {
                return Err(refused("FAIL", "CAS revision changed"));
            }
            policy_fence(&snap, row, dest, policy_rev, claim_policy.as_ref())?;
            let advice = advise(row, dest, &snap, crate::clock::now(), live.floor, source.is_some(), &live)?;
            let old_lease = active_leases(doc).into_iter().find(|l| l["row_id"].as_str() == Some(row_id));
            let mut participants = vec![seat.to_owned()];
            if let Some(src) = source {
                participants.push(src.to_owned());
                let Some(old) = snap["seats"].get(src) else {
                    return Err(refused("FAIL", "source seat CAS changed"));
                };
                if src == seat || old["rev"].as_u64() != source_rev {
                    return Err(refused("FAIL", "source seat CAS changed"));
                }
                if old["project"] != row["project"] {
                    return Err(refused("FAIL", "source project differs"));
                }
                if !old_lease.as_ref().is_some_and(|l| l["seat"].as_str() == Some(src)) {
                    return Err(refused("FAIL", "source has no active custody"));
                }
                // The rest proof is the default path; a forced move (fleetd/override.py, not ported) is the one
                // way past it — and it does not exist in this build, so the proof always stands.
                let room = headroom(old, &snap["pools"], crate::clock::now(), live.floor, &live.provider_families);
                if !truthy(&old["walled"]) && !truthy(&old["parked"]) && room["state"] != "FAIL" {
                    let state = if room["state"] == "UNKNOWN" { UNKNOWN } else { "FAIL" };
                    return Err(refused(state, "wall or exhausted pool not proven (--force --reason TEXT moves it anyway)"));
                }
                // A record saying parked alone cannot prove zero requests.
                if !proposal_only && (old.get("parked") != Some(&Value::Bool(true)) || neq_zero(&old["requests"]) || neq_zero(&old["running"])) {
                    return Err(refused(UNKNOWN, "park not acknowledged with zero running lanes and requests (--force --reason TEXT moves it anyway)"));
                }
            } else if truthy(&row["owner"]) {
                return Err(refused("FAIL", "idle refill requires an unclaimed row"));
            }
            let before = json!({"versions": versions(doc, row_id, &participants)?, "old_lease": old_lease, "prior_art": advice.prior_art});
            if mode == "propose" {
                let rid = record(doc, &payload, "proposed", Some(&before), None)?;
                let (requires, apply) = match source {
                    Some(src) => (
                        Value::String("source native claims released, native park acknowledged with zero lanes and requests".into()),
                        format!("fleet park-handoff --seat {src} --apply"),
                    ),
                    None => (Value::Null, format!("fleet run-next --seat {seat} --apply")),
                };
                return Ok((
                    (fields(answer("proposed"), json!({"receipt_id": rid, "prior_art": advice.prior_art, "requires": requires, "apply": apply})), None),
                    true,
                ));
            }
            bump(doc, "row", row_id);
            for name in &participants {
                bump(doc, "seat", name);
            }
            let after = versions(doc, row_id, &participants)?;
            let rid = record(doc, &payload, "acted", Some(&before), Some(&after))?;
            if let Some(l) = &old_lease {
                drop_lease(doc, row_id, l["receipt_id"].as_str().unwrap_or(""))?;
            }
            set_lease(doc, row_id, &rid, seat)?;
            // The wake's fence is the act's own after-revisions; its source fence names the source facts the move
            // relied on (gen3 `_act`'s `_enqueue`).
            let source_fence_seats: Map<String, Value> = participants
                .iter()
                .map(|name| (name.clone(), snap["seats"].get(name.as_str()).and_then(|s| s.get("source_rev")).cloned().unwrap_or(Value::Null)))
                .collect();
            enqueue(
                doc,
                &rid,
                "wake",
                None,
                json!({"seat": seat, "row_id": row_id, "prior_art": advice.prior_art,
                       "fence": after, "source": source,
                       "source_fence": {"row": {row_id: row.get("source_rev").cloned().unwrap_or(Value::Null)},
                                        "seat": source_fence_seats},
                       "policy_rev": policy_rev, "floor": live.floor}),
            )?;
            // Last in the transaction: the record is the one write that cannot be undone with the act.
            self.record_act(doc, "custody.acted", &rid, &payload, actor)?;
            Ok((
                (json!({"state": "acted", "why": Value::Null, "receipt_id": rid, "forced": false}), Some(rid)),
                true,
            ))
        });
        self.finish_act(ran)
    }

    /// gen3 `_record_act`: one engine ledger row for a custody act, inside the act's own transaction. A missing or
    /// failed record refuses the act and rolls it back; with no `record` port the row lands in the store's `ledger`.
    fn record_act(
        &self,
        doc: &mut Value,
        kind: &str,
        rid: &str,
        payload: &Value,
        actor: Option<&str>,
    ) -> Result<(), Refused> {
        // dict(receipt_id=rid, **payload): the payload's own keys win a collision, as Python's do.
        let body = fields(json!({"receipt_id": rid}), payload.clone());
        // The agent column is the ACTOR, not the seat the act is about (task/12912); a proved caller wins, an
        // unbound internal act keeps the payload's seat.
        let agent = actor.or_else(|| payload["seat"].as_str()).unwrap_or("");
        if let Some(record) = &self.record {
            let got = record(kind, "custody", agent, &body)
                .map_err(|e| refused(UNKNOWN, format!("engine record failed: {e}")))?;
            if got.get("state").and_then(Value::as_str) != Some("OK") {
                return Err(refused(UNKNOWN, got.get("why").and_then(Value::as_str).unwrap_or("engine record not acknowledged")));
            }
            return Ok(());
        }
        let seq = next_iid(doc, "ledger_seq");
        let at = crate::clock::now();
        // The ledger is the one table that is a list, not a map; it materializes empty like the rest.
        let list = doc
            .as_object_mut()
            .ok_or_else(|| refused(UNKNOWN, "custody store unread"))?
            .entry("ledger".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| refused(UNKNOWN, "custody store ledger unread"))?;
        list.push(json!({"seq": seq, "kind": kind, "owner": "custody", "agent": agent, "body": body, "at": at}));
        Ok(())
    }
}

/// gen3 `_mode`: the mode this act runs under, from the per-user trust setting alone. No act chooses its own
/// authority.
fn mode(trust: &str, approve: bool, proposal_only: bool) -> Result<&'static str, Refused> {
    if !TRUST.contains(&trust) {
        return Err(refused(UNKNOWN, format!("custody trust unread: {trust:?}")));
    }
    if proposal_only || trust == "approve-every-change" {
        return Ok("propose");
    }
    Ok(if trust == "yolo" || approve { "act_into_digest" } else { "propose" })
}

// -- doc accessors (the store document's own tables) ---------------------------------------------------------------

/// A top-level document table as a mutable object; absent tables materialize empty, malformed ones refuse.
fn table_obj_mut<'a>(doc: &'a mut Value, key: &str) -> Result<&'a mut Map<String, Value>, Refused> {
    doc.as_object_mut()
        .ok_or_else(|| refused(UNKNOWN, "custody store unread"))?
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| refused(UNKNOWN, format!("custody store {key} unread")))
}

fn nested_obj_mut<'a>(doc: &'a mut Value, outer: &str, inner: &str) -> Result<&'a mut Map<String, Value>, Refused> {
    table_obj_mut(doc, outer)?
        .entry(inner.to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| refused(UNKNOWN, format!("custody store {inner} unread")))
}

fn table<'a>(doc: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    doc.get(key)?.as_object()
}

/// A noun's folded body plus its revision (`{"rev": N, ...body}`), or None when the noun is absent.
fn noun(doc: &Value, kind: &str, ident: &str) -> Result<Option<Value>, Refused> {
    let Some(rev) = noun_rev_opt(doc, kind, ident) else { return Ok(None) };
    let Some(body) = doc["bodies"][kind].get(ident).filter(|v| !v.is_null()) else { return Ok(None) };
    let mut out = body.as_object().cloned().unwrap_or_default();
    out.insert("rev".into(), Value::from(rev));
    Ok(Some(Value::Object(out)))
}

fn noun_rev_opt(doc: &Value, kind: &str, ident: &str) -> Option<u64> {
    doc["nouns"][kind].get(ident).and_then(Value::as_u64)
}

fn noun_rev(doc: &Value, kind: &str, ident: &str) -> Result<u64, Refused> {
    noun_rev_opt(doc, kind, ident)
        .ok_or_else(|| refused(UNKNOWN, format!("custody noun {kind}/{ident} unread")))
}

/// gen3 `_versions`: {"row": {ID: REV}, "seat": {NAME: REV}} — every named noun must exist.
fn versions(doc: &Value, row_id: &str, seats: &[String]) -> Result<Value, Refused> {
    let row_rev = noun_rev(doc, "row", row_id)?;
    let mut seat_map = Map::new();
    for s in seats {
        seat_map.insert(s.clone(), Value::from(noun_rev(doc, "seat", s)?));
    }
    Ok(json!({"row": {row_id: row_rev}, "seat": seat_map}))
}

/// gen3 `_same`: every noun a fence names exists at exactly that revision.
fn same(doc: &Value, fence: &Value) -> Result<bool, Refused> {
    let Some(entries) = fence.as_object() else { return Ok(true) };
    for (kind, ids) in entries {
        let Some(ids) = ids.as_object() else { return Ok(false) };
        for (ident, rev) in ids {
            if noun_rev_opt(doc, kind, ident).is_none_or(|rev_now| num(rev) != Some(rev_now as f64)) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The active leases as gen3's `SELECT * FROM custody WHERE active=1` rows: {receipt_id,row_id,seat,active}.
fn active_leases(doc: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = table(doc, "leases")
        .into_iter()
        .flatten()
        .map(|(row_id, l)| json!({"receipt_id": l["receipt_id"], "row_id": row_id, "seat": l["seat"], "active": 1}))
        .collect();
    out.sort_by(|a, b| a["row_id"].as_str().cmp(&b["row_id"].as_str()));
    out
}

/// Insert or replace the active lease on `row_id` (gen3's `INSERT INTO custody ... active=1`); the status index's
/// lease triggers cool the seat's entry transactionally.
fn set_lease(doc: &mut Value, row_id: &str, receipt_id: &str, seat: &str) -> Result<(), Refused> {
    let iid = next_iid(doc, "iid");
    table_obj_mut(doc, "leases")?.insert(
        row_id.to_owned(),
        json!({"receipt_id": receipt_id, "seat": seat, "row_id": row_id, "iid": iid}),
    );
    touch_status(doc, seat);
    Ok(())
}

/// Retire the lease on `row_id` when it is `receipt_id`'s (gen3's `UPDATE custody SET active=0 WHERE receipt_id=?`).
fn drop_lease(doc: &mut Value, row_id: &str, receipt_id: &str) -> Result<(), Refused> {
    let matched = doc["leases"]
        .get(row_id)
        .filter(|l| l["receipt_id"].as_str() == Some(receipt_id))
        .map(|l| l["seat"].as_str().map(str::to_owned));
    if let Some(held) = matched {
        table_obj_mut(doc, "leases")?.remove(row_id);
        if let Some(seat) = held {
            touch_status(doc, &seat);
        }
    }
    Ok(())
}

/// gen3's status triggers: a mutation naming `seat` marks its dated status entry no longer current.
fn touch_status(doc: &mut Value, seat: &str) {
    if let Some(entry) = doc
        .get_mut("status")
        .and_then(|status| status.get_mut("seats"))
        .and_then(|seats| seats.get_mut(seat))
    {
        entry["current"] = Value::Bool(false);
    }
}

/// gen3 `_bump`: the revision moves even when the body is unchanged — custody revisions are never rolled back.
/// Reads go through `get`, never `doc["nouns"][kind]` IndexMut: an absent kind must stay absent — indexing it
/// mutably would materialize `"row": null`, which `Store::read`'s noun census then refuses as "not a count".
/// (The act path always refreshes first, so the nouns exist there; the force path may not have.)
fn bump(doc: &mut Value, kind: &str, ident: &str) {
    let rev = doc
        .get("nouns")
        .and_then(|nouns| nouns.get(kind))
        .and_then(|revs| revs.get(ident))
        .and_then(Value::as_u64);
    if let Some(rev) = rev {
        if let Some(slot) = doc["nouns"][kind].get_mut(ident) {
            *slot = Value::from(rev.saturating_add(1));
        }
    }
    if kind == "row" {
        let owner = doc
            .get("bodies")
            .and_then(|bodies| bodies.get("row"))
            .and_then(|rows| rows.get(ident))
            .and_then(|body| body.get("owner"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(owner) = owner {
            touch_status(doc, &owner);
        }
    }
}

/// gen3 `_record`: sha256 of the canonical payload is the receipt id; INSERT OR IGNORE keeps the first record.
fn record(
    doc: &mut Value,
    payload: &Value,
    state: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<String, Refused> {
    let rid = sha256_hex(encode_compact_sorted(payload).unwrap_or_default().as_bytes());
    if table(doc, "receipts").is_some_and(|r| r.contains_key(&rid)) {
        return Ok(rid);
    }
    let iid = next_iid(doc, "iid");
    table_obj_mut(doc, "receipts")?.insert(
        rid.clone(),
        json!({"payload": payload, "state": state,
               "before": before.cloned().unwrap_or(Value::Null),
               "after": after.cloned().unwrap_or(Value::Null),
               "at": crate::clock::now(), "iid": iid}),
    );
    Ok(rid)
}

/// gen3 `_enqueue`: INSERT OR IGNORE on `receipt_id/operation` — a repeated identical ask never double-queues.
fn enqueue(doc: &mut Value, rid: &str, operation: &str, tag: Option<&str>, args: Value) -> Result<(), Refused> {
    let key = format!("{rid}/{}", tag.unwrap_or(operation));
    if table(doc, "effects").is_some_and(|e| e.contains_key(&key)) {
        return Ok(());
    }
    let iid = next_iid(doc, "iid");
    let mut body = args.as_object().cloned().unwrap_or_default();
    body.insert("operation".into(), Value::String(operation.to_owned()));
    table_obj_mut(doc, "effects")?.insert(
        key,
        json!({"receipt_id": rid, "body": body, "state": "pending", "why": Value::Null, "iid": iid}),
    );
    Ok(())
}

fn next_iid(doc: &mut Value, counter: &str) -> u64 {
    let root = doc.as_object_mut().expect("store doc is an object");
    let next = root.get(counter).and_then(Value::as_u64).unwrap_or(0) + 1;
    root.insert(counter.to_owned(), Value::from(next));
    next
}

/// A stored receipt, raw shape plus its id: {id, payload, state, before, after, at, iid}.
fn receipt(doc: &Value, rid: &str) -> Option<Value> {
    let mut out = doc["receipts"].get(rid)?.as_object()?.clone();
    out.insert("id".into(), Value::String(rid.to_owned()));
    Some(Value::Object(out))
}

/// A receipt as `digest` prints it, gen3's `_receipt` shape: {id, payload, state, before_state, after_state, at,
/// effects:[{id,state,why}]}.
fn receipt_public(rid: &str, rec: &Value, doc: &Value) -> Value {
    let mut effects: Vec<(&String, &Value)> = table(doc, "effects")
        .into_iter()
        .flatten()
        .filter(|(_, e)| e["receipt_id"].as_str() == Some(rid))
        .collect();
    effects.sort_by_key(|(_, e)| e["iid"].as_u64().unwrap_or(0));
    json!({"id": rid, "payload": rec["payload"], "state": rec["state"],
           "before_state": rec["before"], "after_state": rec["after"], "at": rec["at"],
           "effects": effects.iter().map(|(id, e)| json!({"id": id, "state": e["state"], "why": e["why"]})).collect::<Vec<_>>()})
}

fn pending_effect_entries<'a>(doc: &'a Value, rid: &str) -> Vec<(&'a String, &'a Value)> {
    table(doc, "effects")
        .into_iter()
        .flatten()
        .filter(|(_, e)| e["receipt_id"].as_str() == Some(rid) && e["state"].as_str() == Some("pending"))
        .collect()
}

/// Pending effects for one receipt, oldest first, each carrying its map key as `id`.
fn pending_effects(doc: &Value, rid: &str) -> Vec<Value> {
    let mut out: Vec<(u64, Value)> = pending_effect_entries(doc, rid)
        .into_iter()
        .map(|(id, e)| {
            let mut v = e.clone();
            if let Value::Object(m) = &mut v {
                m.insert("id".into(), Value::String(id.clone()));
            }
            (e["iid"].as_u64().unwrap_or(0), v)
        })
        .collect();
    out.sort_by_key(|(iid, _)| *iid);
    out.into_iter().map(|(_, v)| v).collect()
}

fn set_effect(doc: &mut Value, id: &str, state: &str, why: Option<&str>) -> Result<(), Refused> {
    if let Some(e) = table_obj_mut(doc, "effects")?.get_mut(id) {
        e["state"] = Value::String(state.to_owned());
        e["why"] = why.map_or(Value::Null, |w| Value::String(w.to_owned()));
    }
    Ok(())
}

fn set_receipt_state(doc: &mut Value, rid: &str, state: &str) -> Result<(), Refused> {
    if let Some(r) = table_obj_mut(doc, "receipts")?.get_mut(rid) {
        r["state"] = Value::String(state.to_owned());
    }
    Ok(())
}

fn cancel_pending(doc: &mut Value, rid: &str) -> Result<(), Refused> {
    let ids: Vec<String> = pending_effect_entries(doc, rid).into_iter().map(|(id, _)| id.clone()).collect();
    for id in ids {
        set_effect(doc, &id, "cancelled", None)?;
    }
    Ok(())
}

// -- the overrides table (gen3 fleetd/custody.py `_override`/`_fence_of`/`_force_local`) -----------------------------

/// gen3's `native=` binding on `Custody.force`: the exact pre-row and the planned append the native owner will
/// publish, plus the ledger source identity (`os.path.realpath` of gen3's follow ledger; gen5's record path). The
/// native owner supplies `native_now` to check the pre-row under custody before recording this intent.
pub struct NativeIntent {
    pub source: String,
    pub before: Value,
    pub after: Value,
}

/// The pending receipt protects the native witness. Never skip an intent that cannot be attributed to a row.
pub(crate) fn prepared_on<'a>(doc: &'a Value, row_id: &str) -> Result<Option<&'a str>, String> {
    let Some(receipts) = doc.get("receipts") else { return Ok(None) };
    let mut pending = None;
    for (rid, r) in receipts.as_object().ok_or("custody receipts unread")? {
        if r["state"] != "prepared" { continue; }
        let row = r["payload"]["row_id"].as_str().filter(|id| !id.is_empty() && !rid.is_empty())
            .ok_or("prepared receipt lacks its row or receipt id")?;
        if row == row_id && pending.replace(rid.as_str()).is_some() {
            return Err("multiple prepared forces on the same row".to_owned());
        }
    }
    Ok(pending)
}

/// The `overrides` table's `items` map, when the document carries one.
fn override_items(doc: &Value) -> Option<&Map<String, Value>> {
    doc["overrides"]["items"].as_object()
}

/// The `overrides.items` map, materialized empty like the rest of the document's tables.
fn overrides_items_mut(doc: &mut Value) -> Result<&mut Map<String, Value>, Refused> {
    doc.as_object_mut()
        .ok_or_else(|| refused(UNKNOWN, "custody store unread"))?
        .entry("overrides".to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| refused(UNKNOWN, "custody store overrides unread"))?
        .entry("items".to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| refused(UNKNOWN, "custody store overrides unread"))
}

/// gen3 `_fence_of`: the latest ACTIVE override for `row_id` (items are keyed by their id, so the highest id wins).
fn fence_of(doc: &Value, row_id: &str) -> Result<Option<Value>, Refused> {
    let mut best: Option<(u64, Value)> = None;
    for (id, rec) in override_items(doc).into_iter().flatten() {
        if rec["row_id"].as_str() != Some(row_id) || rec["active"] != Value::Bool(true) {
            continue;
        }
        let n = id.parse::<u64>().unwrap_or(0);
        if best.as_ref().is_none_or(|(b, _)| n > *b) {
            best = Some((n, rec.clone()));
        }
    }
    Ok(best.map(|(_, r)| r))
}

/// gen3 `Custody.fenced`'s match, over an already-read document (the claims fence `Store::task_write` runs inside
/// its own lock): the active override whose `old_holder` is `seat`, case-folded as gen3's is.
pub(crate) fn fenced_seat(doc: &Value, row_id: &str, seat: &str) -> Option<Value> {
    if row_id.is_empty() || seat.is_empty() {
        return None;
    }
    let f = fence_of(doc, row_id).ok()??;
    f["old_holder"]
        .as_str()
        .is_some_and(|o| o.to_lowercase() == seat.to_lowercase())
        .then_some(f)
}

/// A status refresh (or work on another row) advances shared noun revisions. They cannot prove a change
/// of custody. Older receipts include those snapshots; compare only the authoritative row-local state.
/// The native row itself is checked separately, in full, against the pre-row and fitted append.
fn same_force_local(doc: &Value, rid: &str, expected: &Value) -> Result<bool, Refused> {
    let mut expected = expected.as_object().cloned().ok_or_else(|| refused(UNKNOWN, "custody witness unread"))?;
    expected.remove("row");
    expected.remove("seats");
    Ok(force_local(doc, rid)? == Value::Object(expected))
}

/// Active leases, live override and displaced lease effects for this row only.
fn force_local(doc: &Value, rid: &str) -> Result<Value, Refused> {
    let Some(rec) = receipt(doc, rid) else {
        return Err(refused(UNKNOWN, "force receipt unread"));
    };
    let p = &rec["payload"];
    let row_id = p["row_id"].as_str().unwrap_or("");
    let leases: Vec<Value> = doc["leases"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.as_str() == row_id)
        .map(|(k, l)| {
            json!({"receipt_id": l["receipt_id"], "row_id": k, "seat": l["seat"],
                   "active": 1, "iid": l["iid"]})
        })
        .collect();
    let fence = fence_of(doc, row_id)?;
    let override_id = fence.and_then(|f| f["id"].as_u64());
    let effects: Vec<Value> = rec["before"]["old_lease"]["receipt_id"]
        .as_str()
        .map(|lrid| {
            let mut v: Vec<Value> = table(doc, "effects")
                .into_iter()
                .flatten()
                .filter(|(_, e)| e["receipt_id"].as_str() == Some(lrid))
                .map(|(_, e)| json!({"id": e["iid"], "state": e["state"], "why": e["why"]}))
                .collect();
            v.sort_by_key(|e| e["id"].as_u64().unwrap_or(0));
            v
        })
        .unwrap_or_default();
    Ok(json!({
        "leases": leases,
        "override": override_id.map_or(Value::Null, Value::from),
        "effects": effects,
    }))
}

/// gen3 `_override`: inside the force transaction — every active override on the row deactivates, the displaced
/// act's identity is read for `displaced_action`, the record is inserted under the next override id, and the
/// `notice` effects queue to the old holder and the lead (never the forcer, never twice).
#[allow(clippy::too_many_arguments)]
fn override_insert(
    doc: &mut Value,
    rid: &str,
    row_id: &str,
    old: Option<&str>,
    new: &str,
    force: &crate::override_door::Force,
    kind: &str,
    lease: Option<&Value>,
    lead: Option<&str>,
    undo: Option<&str>,
) -> Result<Value, Refused> {
    let stale: Vec<String> = override_items(doc)
        .into_iter()
        .flatten()
        .filter(|(_, r)| r["row_id"].as_str() == Some(row_id) && r["active"] == Value::Bool(true))
        .map(|(id, _)| id.clone())
        .collect();
    let items = overrides_items_mut(doc)?;
    for id in stale {
        if let Some(r) = items.get_mut(&id) {
            r["active"] = Value::Bool(false);
        }
    }
    let displaced_action = lease
        .and_then(|l| l["receipt_id"].as_str())
        .and_then(|lrid| receipt(doc, lrid))
        .and_then(|prior| {
            let p = &prior["payload"];
            (p["mode"].as_str() != Some("propose") && !truthy(&p["force"]))
                .then(|| format!("custody.{}", p["action"].as_str().unwrap_or("claim")))
        });
    let id = doc["overrides"]["next"].as_u64().unwrap_or(1);
    doc["overrides"]["next"] = Value::from(id + 1);
    let rec = json!({
        "id": id, "receipt_id": rid, "row_id": row_id,
        "old_holder": old, "new_holder": new,
        "by": force.by.clone(), "reason": force.reason.clone(), "door": force.door.clone(),
        "kind": kind,
        "displaced": lease.and_then(|l| l["receipt_id"].as_str()),
        "displaced_action": displaced_action,
        "lead": lead,
        "undo": undo.map_or_else(|| format!("fleet undo custody:{rid}"), str::to_owned),
        "at": crate::clock::now(), "active": true,
    });
    overrides_items_mut(doc)?.insert(id.to_string(), rec.clone());
    let mut told: Vec<String> = Vec::new();
    for seat in [old, lead].into_iter().flatten() {
        if seat.is_empty()
            || seat.to_lowercase() == force.by.to_lowercase()
            || told.iter().any(|t| t == &seat.to_lowercase())
        {
            continue;
        }
        told.push(seat.to_lowercase());
        enqueue(
            doc,
            rid,
            "notice",
            Some(&format!("notice/{seat}")),
            json!({"seat": seat, "row_id": row_id,
                   "text": crate::override_door::notice(&rec),
                   "next": "fleet digest", "fence": {}}),
        )?;
    }
    Ok(rec)
}

// -- the admission judgement (gen3 lane_advisor + capacity + rowreason) ----------------------------------------------

/// gen3 `lane_advisor.advise`'s OK payload: what the act's before-state and wake effect carry forward.
struct Advice {
    prior_art: Vec<Value>,
}

/// `lane_advisor.width` for the verb layer's candidate ordering (custodyserve's wall_handoff reliability leg).
pub(crate) fn width_of(seat: &Value) -> Option<u64> {
    width(seat)
}

/// `lane_advisor.serves` for the verb layer's candidate filtering.
pub(crate) fn serves_of(seat: &Value, row: &Value, any_project: &[String]) -> bool {
    serves(seat, row, any_project)
}

/// `lane_advisor.row_ready` as (state, why) for the effect fence's recheck.
pub(crate) fn row_ready_state(row: &Value, seat: &str, moving: bool) -> Result<(), (String, String)> {
    row_ready(row, seat, moving).map_err(|r| (r.state.to_owned(), r.why))
}

/// `capacity.routing_headroom` for the effect fence's recheck.
pub(crate) fn headroom_of(
    seat: &Value,
    pools: &Value,
    now: f64,
    floor: f64,
    provider_words: &[String],
) -> Value {
    headroom(seat, pools, now, floor, provider_words)
}

/// gen3 `lane_advisor.width`: the seat's declared lanes, or its family's default.
pub(crate) fn width(seat: &Value) -> Option<u64> {
    let cap = if seat.get("width").is_some() {
        &seat["width"]
    } else if seat.get("cap").is_some() {
        &seat["cap"]
    } else {
        let family = seat["family"].as_str()?;
        return WIDTHS.iter().find(|(f, _)| *f == family).map(|(_, w)| *w);
    };
    cap.as_u64().filter(|c| *c > 0)
}

/// gen3 `lane_advisor.serves`: the seat's own project's rows always; every project's when its name is in
/// `custody.any_project_seats`.
fn serves(seat: &Value, row: &Value, any_project: &[String]) -> bool {
    if !seat.is_object() || !row.is_object() || !truthy(&row["project"]) {
        return false;
    }
    if row["project"] == seat["project"] {
        return true;
    }
    seat["name"]
        .as_str()
        .is_some_and(|n| !n.is_empty() && any_project.iter().any(|a| a == n))
}

/// gen3 `lane_advisor.policy_scope`: the policy one act reads, as the values it reads them by.
fn policy_scope(row: &Value, seat: &Value, policy: &Value) -> Option<Value> {
    if !policy.is_object() || !row.is_object() || !seat.is_object() {
        return None;
    }
    let words: Vec<&str> = policy["capacity.provider_families"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let fam_map = families(&words);
    let named = seat["family"].as_str().filter(|f| !f.is_empty()).map(|f| {
        let mut out = vec![f.to_owned()];
        out.extend(fam_map.iter().filter(|(_, fam)| fam.as_str() == f).map(|(p, _)| p.clone()));
        out.sort();
        out.dedup();
        out
    });
    let mut scope = json!({
        "custody.headroom_floor_pct": policy.get("custody.headroom_floor_pct").cloned().unwrap_or(Value::Null),
        "capacity.provider_families": named,
    });
    if row["project"] != seat["project"] {
        let allowed = seat["name"].as_str().is_some_and(|n| {
            policy["custody.any_project_seats"].as_array().is_some_and(|a| a.iter().any(|w| w.as_str() == Some(n)))
        });
        scope["custody.any_project_seats"] = Value::Bool(allowed);
    }
    if truthy(&seat["antigravity_group"]) {
        scope["vendorread.antigravity_model_groups"] =
            policy.get("vendorread.antigravity_model_groups").cloned().unwrap_or(Value::Null);
    }
    Some(scope)
}

/// gen3 `tokensource.families`: {provider: family} from `provider=family` words; the last word wins a provider.
fn families(words: &[&str]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for word in words {
        if let Some((provider, family)) = word.split_once('=') {
            let (p, f) = (provider.trim(), family.trim());
            if !p.is_empty() && !f.is_empty() {
                out.insert(p.to_owned(), f.to_owned());
            }
        }
    }
    out
}

/// gen3 `tokensource.family_word`: the family a provider's pool is named for, else the provider's own word.
fn family_word<'a>(provider: &'a str, fam_map: &'a BTreeMap<String, String>) -> &'a str {
    fam_map.get(provider).map(String::as_str).unwrap_or(provider)
}

/// gen3 `policy_fence`: refuse when the policy an act's caller read has changed. A `claim_policy` fences by the
/// values the claim reads; a bare `policy_rev` fences by the whole revision.
fn policy_fence(
    snap: &Value,
    row: &Value,
    seat: &Value,
    policy_rev: u64,
    claim_policy: Option<&Value>,
) -> Result<(), Refused> {
    if let Some(cp) = claim_policy {
        let computed = policy_scope(row, seat, &snap["policy"]);
        if computed.as_ref() != Some(cp) {
            return Err(refused("FAIL", "policy this claim read changed"));
        }
        return Ok(());
    }
    if num(&snap["policy_rev"]) != Some(policy_rev as f64) {
        return Err(refused("FAIL", "policy changed"));
    }
    Ok(())
}

/// gen3 `lane_advisor.row_ready`: the row must be open and `rowreason.row_reason` must find no claim, dispatch,
/// lane, blocker or foreign owner.
fn row_ready(row: &Value, seat: &str, moving: bool) -> Result<(), Refused> {
    if row.get("status").is_none_or(Value::is_null) {
        return Err(refused(UNKNOWN, "row state unread"));
    }
    if row["status"].as_str() != Some("open") {
        return Err(refused("FAIL", "row is not open"));
    }
    let mut owned = row.clone();
    if moving || !truthy(&owned["owner"]) {
        if let Value::Object(m) = &mut owned {
            m.insert("owner".into(), Value::String(seat.to_owned()));
        }
    }
    match row_reason(&owned, seat) {
        Err(why) => Err(refused(UNKNOWN, why)),
        Ok(Some((why, unknown))) => Err(refused(if unknown { UNKNOWN } else { "FAIL" }, why)),
        Ok(None) => Ok(()),
    }
}

/// gen3 `rowreason.row_reason`: (why, unknown) for why `row` cannot be dispatched for `seat` now, or None. Err: the row's
/// ownership or blocker schema did not read. Duty 10's width reading asks it per held row (fleetd/bones/widthread.py).
pub fn row_reason(row: &Value, seat: &str) -> Result<Option<(String, bool)>, &'static str> {
    let refs: Vec<&str> = row["refs"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    for &r in &refs {
        if let Some(holder) = r.strip_prefix("claimed:") {
            if !holder.eq_ignore_ascii_case(seat) {
                return Ok(Some((format!("leased to {holder}"), false)));
            }
        }
    }
    let dispatched = matches!(row["plan_outbox"]["state"].as_str(), Some("pending" | "accepted"))
        || refs.iter().any(|r| r.starts_with("dispatch:"));
    if dispatched {
        return Ok(Some(("dispatch already carries it".into(), false)));
    }
    if row["status"].as_str() == Some("in_progress") {
        return Ok(Some(("in progress".into(), false)));
    }
    for &r in &refs {
        if let Some(lane) = r.strip_prefix("lane:").filter(|l| !l.is_empty()) {
            return Ok(Some((format!("waiting on lane {lane}"), false)));
        }
    }
    if let Some((why, unknown)) = row_block(row).map_err(|()| "row ownership or blocker schema unread")? {
        return Ok(Some((format!("blocked ({why})"), unknown)));
    }
    let owner = py_str(&row["owner"]);
    if !owner.eq_ignore_ascii_case(seat) {
        return Ok(Some((format!("owned by {}", if owner.is_empty() { "nobody" } else { owner.as_str() }), false)));
    }
    Ok(None)
}

/// Public wrapper over [`row_block`] returning `Option<(why, unknown)>` without a unit `Err`.
pub fn row_blocker(row: &Value) -> Option<(String, bool)> {
    row_block(row).ok().flatten()
}

/// gen3 `rowreason.row_block`: the row's own operation blocker or a `BLOCKED:` comment. An archived comment
/// history cannot be resolved from a flat reading, so its presence is UNKNOWN, never clear.
pub(crate) fn row_block(row: &Value) -> Result<Option<(String, bool)>, ()> {
    let empty = Vec::new();
    let blockers = match row.get("operation_blockers") {
        None | Some(Value::Null) => &empty,
        Some(Value::Array(a)) => a,
        Some(_) => return Ok(Some(("task blocker is untyped".into(), true))),
    };
    for block in blockers {
        let typed = block.is_object()
            && OPERATIONS.contains(&block["operation"].as_str().unwrap_or(""))
            && block["scope"].as_object().is_some_and(|s| {
                !s.is_empty()
                    && s.keys().all(|k| SCOPES.contains(&k.as_str()))
                    && s.values()
                        .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            });
        if !typed {
            return Ok(Some(("task blocker is untyped".into(), true)));
        }
        if block["state"].as_str() != Some("clear") {
            let op = block["operation"].as_str().unwrap_or("");
            let state = block["state"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("UNKNOWN");
            let why = block["why"]
                .as_str()
                .map(str::trim)
                .filter(|w| !w.is_empty());
            return Ok(Some(match why {
                Some(w) => (format!("{op} {state}: {w}"), false),
                None => (format!("{op} {state} {NO_REASON}"), true),
            }));
        }
    }
    // gen3 3e207e913c (rowreason.row_block): the row's current act, the field `fleet step ID --act 'BLOCKED (proven): ...'`
    // writes, holds it when it STARTS with the marker; an act that mentions a block further on is no block.
    if let Some(found) = row["next"].as_str().and_then(|act| blocked_line(act.lines().next().unwrap_or(""))) {
        return Ok(Some((format!("blocked: {found}"), false)));
    }
    if row["comment_archives"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        return Ok(Some(("task comment archives unread".into(), true)));
    }
    for comment in row["comments"]
        .as_array()
        .into_iter()
        .flat_map(|a| a.iter())
    {
        let text = comment["text"].as_str().unwrap_or("");
        if let Some(found) = blocked_comment(text) {
            return Ok(Some((format!("blocked: {found}"), false)));
        }
    }
    Ok(None)
}

/// gen3 rowreason's `BLOCKED` regex `(?im)^[ \t]*BLOCKED(?:[ \t]*\(proven\))?[ \t]*:[ \t]*(\S.*)$`, hand-scanned per line.
fn blocked_comment(text: &str) -> Option<String> {
    text.lines().find_map(blocked_line)
}

/// One line of gen3's `BLOCKED` grammar: `BLOCKED:` or `BLOCKED (proven):` (the spelling `fleet step --act` writes, gen3
/// 3e207e913c), then the reason, at most 200 characters of it.
fn blocked_line(line: &str) -> Option<String> {
    let t = line.trim_start_matches([' ', '\t']);
    let rest = t.strip_prefix("BLOCKED")?.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix("(proven)").map_or(rest, |r| r.trim_start_matches([' ', '\t']));
    let captured = rest.strip_prefix(':')?.trim_start_matches([' ', '\t']);
    captured.chars().next().filter(|c| !c.is_whitespace())?;
    Some(captured.trim().chars().take(200).collect())
}

/// Whether a row's stand-down holds it from an offer to an idle seat (gen3 taskrows.standdown_blocks_offer, the work-offer
/// rung's read): (why, unknown), or None when it carries none or it has lapsed. Only a missing key or null is absence; a
/// stand-down without `until` is live; one whose `until` has passed still holds while its `reason_test` is owed, at most
/// `lift_max_s` past it (`tasks.standdown.principal_lift_max_h`, task/10836); any other shape is a stand-down that did not
/// read, and holds as UNKNOWN (gen3's UNREADABLE blocks). The field-size budget gen3's writer keeps is not re-judged here.
pub fn standdown_hold(row: &Value, now: f64, lift_max_s: f64) -> Option<(String, bool)> {
    let raw = row.get("standdown").filter(|v| !v.is_null())?;
    let unreadable = |why: &str| Some((format!("stood down, but the stand-down does not read ({why})"), true));
    let Some(sd) = raw.as_object() else { return unreadable("not a mapping") };
    let text = |k: &str| sd.get(k).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
    let Some(reason) = text("reason") else { return unreadable("no reason") };
    if ["reason_test", "until_why"].iter().any(|k| sd.get(*k).is_some_and(|v| !v.is_null()) && text(k).is_none()) {
        return unreadable("a blank reason_test or until_why");
    }
    let reason: String = reason.chars().take(200).collect();
    let until = match sd.get("until") {
        None | Some(Value::Null) => return Some((format!("stood down: {reason}"), false)),
        Some(v) => match v.as_f64().filter(|u| u.is_finite()) {
            Some(u) => u,
            None => return unreadable("an until that is no instant"),
        },
    };
    if until > now {
        return Some((format!("stood down: {reason}"), false));
    }
    (text("reason_test").is_some() && now < until + lift_max_s).then(|| (format!("stood down, reason re-test owed: {reason}"), false))
}

/// gen3 `lane_advisor.advise`: no optimistic default for coverage, freshness, project, width or custody.
fn advise(
    row: &Value,
    seat: &Value,
    snap: &Value,
    now: f64,
    floor: f64,
    moving: bool,
    live: &Live,
) -> Result<Advice, Refused> {
    if snap["state"].as_str() != Some("OK") {
        let why = snap["why"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| "custody unread".into());
        return Err(refused(UNKNOWN, why));
    }
    if !row.is_object() || !seat.is_object() {
        return Err(refused(UNKNOWN, "row or seat unread"));
    }
    if !truthy(&row["project"])
        || !(truthy(&seat["project"]) || serves(seat, row, &live.any_project))
    {
        return Err(refused(UNKNOWN, "project boundary unread"));
    }
    if !serves(seat, row, &live.any_project) {
        return Err(refused("FAIL", "cross-project routing refused"));
    }
    if truthy(&seat["parked"]) || truthy(&seat["walled"]) {
        return Err(refused("FAIL", "seat is parked or walled"));
    }
    if seat.get("program_alive") == Some(&Value::Bool(false)) {
        return Err(refused("FAIL", "seat program is gone"));
    }
    let (Some(running), Some(cap)) = (seat["running"].as_u64(), width(seat)) else {
        return Err(refused(UNKNOWN, "seat width or running count unread"));
    };
    if !snap["active"].is_array() || !snap["rows"].is_object() {
        return Err(refused(UNKNOWN, "active ownership coverage unread"));
    }
    let seat_name = seat["name"].as_str().unwrap_or("");
    // Unstarted leases reserve slots too; running lease ids can identify overlap.
    let running_ids: BTreeSet<&str> = seat["running_rows"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let reserved = snap["active"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["seat"].as_str() == Some(seat_name) && !running_ids.contains(a["row_id"].as_str().unwrap_or("")))
        .count() as u64;
    if running + reserved >= cap {
        return Err(refused("FAIL", "seat width exhausted"));
    }
    let room = headroom(seat, &snap["pools"], now, floor, &live.provider_families);
    if room["state"].as_str() != Some("OK") {
        let leaky = if room["state"].as_str() == Some("FAIL") { "FAIL" } else { UNKNOWN };
        return Err(refused(leaky, room["why"].as_str().unwrap_or("pool headroom unread")));
    }
    row_ready(row, seat_name, moving)?;
    let topic = topic_of(row);
    let row_id = row["id"].as_str().unwrap_or("");
    for lease in snap["active"].as_array().into_iter().flatten() {
        if lease["row_id"].as_str() == Some(row_id) {
            if moving {
                continue;
            }
            return Err(refused("FAIL", "row already has active custody"));
        }
        let Some(other) = snap["rows"].get(lease["row_id"].as_str().unwrap_or("")) else {
            return Err(refused(UNKNOWN, "active lease has no row evidence"));
        };
        if !topic.is_empty() && other["project"] == row["project"] && topic_of(other) == topic {
            return Err(refused("FAIL", "duplicate active topic"));
        }
    }
    // `_related` without TaskRows' derived index: every row in the reading is related evidence.
    let mut prior = Vec::new();
    for other in snap["rows"].as_object().into_iter().flat_map(Map::values) {
        if other["id"].as_str() == Some(row_id) || other["project"] != row["project"] {
            continue;
        }
        let other_topic = topic_of(other);
        let busy = other["status"].as_str() == Some("in_progress")
            || truthy(&other["lane"])
            || other["refs"].as_array().into_iter().flatten().any(|x| x.as_str().is_some_and(|s| s.starts_with("lane:")));
        if busy && !topic.is_empty() && other_topic == topic {
            return Err(refused("FAIL", "topic already running outside a custody lease"));
        }
        if !topic.is_empty() && other_topic == topic {
            prior.push(json!({"id": other["id"], "title": other["title"],
                              "refs": other.get("refs").cloned().unwrap_or_else(|| json!([]))}));
        }
    }
    Ok(Advice { prior_art: prior })
}

// -- capacity.routing_headroom ---------------------------------------------------------------------------------------

/// gen3 `capacity.routing_headroom`: measured family supply for admission. UNKNOWN is never capacity.
fn headroom(seat: &Value, pools: &Value, now: f64, floor: f64, provider_words: &[String]) -> Value {
    let words: Vec<&str> = provider_words.iter().map(String::as_str).collect();
    let fam_map = families(&words);
    let Some(rooms) = pools.as_array().filter(|_| seat.is_object()) else {
        return json!({"state": UNKNOWN, "why": "pool or seat reading unavailable", "remaining": Value::Null});
    };
    let family = seat["family"].as_str();
    let agy_matches = antigravity_rooms(seat, rooms, &fam_map);
    let is_agy = agy_matches.is_some();
    let matched: Vec<&Value> = agy_matches.unwrap_or_else(|| {
        rooms
            .iter()
            .filter(|p| {
                p.is_object()
                    && family.is_some()
                    && p["family"].as_str() == family
                    && p.get("scope").and_then(Value::as_str).unwrap_or(SHARED) == SHARED
                    && !truthy(&p["quota_group"])
            })
            .collect()
    });
    if matched.len() != 1 {
        let why = if is_agy {
            "no unique Antigravity pool for the seat's proven model group".to_owned()
        } else {
            format!("no unique shared pool for family {}", family.unwrap_or("UNKNOWN"))
        };
        return json!({"state": UNKNOWN, "why": why, "remaining": Value::Null});
    }
    let pool = matched[0];
    if is_agy && pool.get("remaining_pct").is_some() {
        // gen3's room_to_reset projection is not ported; an agy raw held publication reads UNKNOWN, never guessed.
        return json!({"state": UNKNOWN, "remaining": Value::Null, "why": "Antigravity pool projection unread"});
    }
    let left = num(&pool["left_pct"]).or_else(|| num(&pool["remaining_pct"])).or_else(|| num(&pool["remaining"]));
    let until = num(&pool["valid_until"]).or_else(|| num(&pool["fresh_until"]));
    let mut out = json!({
        "state": UNKNOWN,
        "remaining": left,
        "family": seat["family"],
        "pool": pool.get("pool_id").or_else(|| pool.get("name")).cloned().unwrap_or(Value::Null),
    });
    if is_agy && (pool.get("quota_known") != Some(&Value::Bool(true)) || pool.get("takeability_known") != Some(&Value::Bool(true))) {
        out["remaining"] = Value::Null;
        out["why"] = json!("Antigravity group quota or takeability unread");
        return out;
    }
    if until.is_some_and(|u| u > now)
        && truthy(&pool["lifted_only"])
        && !is_agy
        && (pool.get("quota_known") == Some(&Value::Bool(false)) || left.is_none() || pool["state"].as_str() == Some(UNKNOWN))
    {
        out["state"] = json!("OK");
        out["remaining"] = Value::Null;
        out["lanes"] = json!(1);
        out["why"] = json!(format!(
            "wall lifted on {}, level UNKNOWN: one lane's worth, never counted as headroom",
            pool.get("lifted").map(py_str).unwrap_or_default()
        ));
        return out;
    }
    if until.is_none_or(|u| u <= now)
        || pool["state"].as_str() == Some(UNKNOWN)
        || pool.get("quota_known") == Some(&Value::Bool(false))
        || left.is_none()
    {
        out["remaining"] = if is_agy { Value::Null } else { json!(left) };
        out["why"] = json!(pool.get("why").and_then(Value::as_str).unwrap_or("pool headroom stale or unread"));
        return out;
    }
    let left = left.unwrap();
    if floor < 0.0 || !floor.is_finite() {
        out["why"] = json!("headroom floor unread");
        return out;
    }
    if left < floor || left <= 0.0 || pool["act"].as_str() == Some("spent") || pool["state"].as_str() == Some(SPENT) {
        out["state"] = json!("FAIL");
        out["why"] = json!(format!("pool remaining {left}% below admission floor {floor}%"));
        return out;
    }
    if let Some(burn) = num(&pool["burn_pct_h"]).or_else(|| num(&pool["actual_pct_per_h"])) {
        let credit = num(&pool["credit_pct"]).unwrap_or(0.0);
        if burn > 0.0 && (left + credit) / burn < 1.0 {
            out["state"] = json!("FAIL");
            out["why"] = json!("pool pace empties supply inside one hour");
            return out;
        }
    }
    out["state"] = json!("OK");
    out["why"] = Value::Null;
    out
}

/// gen3 `capacity._antigravity_binding`, the portable half: the trusted `antigravity_group` projection, then the
/// provider/cli/family words. The vendor-cli live-driver legs are unserved (see the module header), so a group only
/// the driver could prove stays unproven and its headroom reads UNKNOWN.
fn antigravity_bound(seat: &Value, fam_map: &BTreeMap<String, String>) -> (bool, Value) {
    if seat.get("antigravity_group").is_some() {
        return (true, seat["antigravity_group"].clone());
    }
    let known = seat["provider"].as_str() == Some("antigravity")
        || seat["cli"].as_str() == Some("agy")
        || seat["family"].as_str().is_some_and(|f| family_word(f, fam_map) == "antigravity");
    // harness == "vendor-cli" would consult the live driver for the launched model's group; unserved, the answer is
    // (known, no group) — the same "cannot tell" branch gen3 takes when the driver names no model.
    (known, Value::Null)
}

/// gen3 `_antigravity_rooms`: the native room with the seat's named meter, or None when the seat is not antigravity.
fn antigravity_rooms<'a>(seat: &Value, rooms: &'a [Value], fam_map: &BTreeMap<String, String>) -> Option<Vec<&'a Value>> {
    let (agy, group) = antigravity_bound(seat, fam_map);
    if !agy {
        return None;
    }
    if !truthy(&group) {
        return Some(Vec::new());
    }
    Some(
        rooms
            .iter()
            .filter(|r| {
                r.is_object()
                    && r["family"].as_str() == Some("antigravity")
                    && r["quota_group"] == group
                    && truthy(&r["pool_id"])
                    && (r.get("homed") != Some(&Value::Bool(true))
                        || (truthy(&seat["project"]) && r["project"] == seat["project"]))
                    && (!truthy(&seat["pool"]) || seat["pool"] == r["pool_id"] || seat["pool"] == r["name"])
            })
            .collect(),
    )
}
