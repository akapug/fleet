//! ```text
//! {"nouns":   {"row": {ID: REV}, "seat": {NAME: REV}},        -- CAS revisions, bumped on every body change and act
//!  "bodies":  {"row": {ID: BODY}, "seat": {NAME: BODY}},     -- the folded facts each revision covers
//!  "leases":  {ROW ID: {"receipt_id", "seat", "iid"}},       -- active custody only (prior's custody table, active=1)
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

use crate::custody::Store;
use crate::settings::Settings;
use fleetd_infra::attribution::strip_prefix_ci;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json::encode_compact_sorted;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
pub(crate) use fleetd_infra::json::truthy;

const UNKNOWN: &str = "UNKNOWN";
const SPENT: &str = "SPENT";
const SHARED: &str = "shared";
const WIDTHS: [(&str, u64); 7] = [
    ("kimi", 1),
    ("k31", 1),
    ("flash", 12),
    ("deepseek", 12),
    ("codex", 6),
    ("claude", 6),
    ("anthropic", 6),
];
const OPERATIONS: [&str; 4] = ["source", "test", "land", "dispatch"];
const SCOPES: [&str; 5] = ["task", "project", "repo", "lane", "seat"];
pub(crate) const NO_REASON: &str = "names no reason";
const TRUST: [&str; 3] = ["yolo", "propose", "approve-every-change"];
const PREPARED: [&str; 3] = ["prepared", "adopt-prepared", "adopt-returning"];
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

pub type Read = Box<dyn Fn() -> Result<Value, String> + Send + Sync>;
/// The idempotent effect owner: `(effect id, fenced body) -> {"state": "OK"|...}`; delivery is at-least-once.
pub type Effect = Box<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;
/// The engine ledger's `note`: `(kind, owner, agent, body) -> {"state": "OK"|...}`; a non-OK refuses the act.
pub type Record = Box<dyn Fn(&str, &str, &str, &Value) -> Result<Value, String> + Send + Sync>;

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

fn fields(mut a: Value, extra: Value) -> Value {
    if let (Some(m), Value::Object(f)) = (a.as_object_mut(), extra) {
        for (k, v) in f {
            m.insert(k, v);
        }
    }
    a
}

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

pub(crate) struct Live {
    pub(crate) trust: String,
    pub(crate) floor: f64,
    pub(crate) any_project: Vec<String>,
    pub(crate) provider_families: Vec<String>,
    pub(crate) status_limit: u64,
    pub(crate) status_stale_max_s: f64,
    pub(crate) actuators_enabled: bool,
}

/// The custody actuator.
pub struct Actuator {
    root: PathBuf,
    store: Store,
    read: Option<Read>,
    effect: Option<Effect>,
    record: Option<Record>,
    /// The seat paths the front knows, so a stored holder name is read as the seat it is now ([`Self::same_seat`]).
    domain: Option<crate::custodyserve::Domain>,
}

impl Actuator {
    /// Whether a stored holder name and a seat name are one seat today (`SeatsDuty::same_seat`): a renamed holder still
    /// matches its rows. An unreadable chat setting or record is the string comparison.
    fn same_seat(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        let domain = self.domain.clone().or_else(|| {
            let st = Settings::load(&self.root).ok()?;
            Some(crate::custodyserve::Domain { state_root: self.root.clone(), chat_dir: self.root.join(&st.chat_dir) })
        });
        domain.is_some_and(|d| d.seats(&self.root).same_seat(a, b))
    }

    pub fn open(root: &Path, settings: &Settings) -> Actuator {
        Actuator {
            root: root.to_path_buf(),
            store: Store::open(root, settings),
            read: None,
            effect: None,
            record: None,
            domain: None,
        }
    }

    /// Bind the seat domain: where the seat records, roster and rest state live.
    pub fn with_domain(mut self, domain: crate::custodyserve::Domain) -> Actuator {
        self.domain = Some(domain);
        self
    }

    pub fn reading(
        mut self,
        read: impl Fn() -> Result<Value, String> + Send + Sync + 'static,
    ) -> Actuator {
        self.read = Some(Box::new(read));
        self
    }

    pub fn effect(
        mut self,
        effect: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Actuator {
        self.effect = Some(Box::new(effect));
        self
    }

    /// The store's path: what a pass ([`crate::custody::pass_scope`]) is keyed on.
    pub(crate) fn store_path(&self) -> &Path {
        self.store.path()
    }

    pub(crate) fn live(&self) -> Result<Live, String> {
        let s = match crate::custody::in_pass(self.store.path(), |p| p.settings(&self.root)) {
            Some(got) => got?,
            None => Settings::load(&self.root)?,
        };
        Ok(Live {
            trust: s.custody_trust,
            floor: s.custody_headroom_floor_pct,
            any_project: s.custody_any_project_seats,
            provider_families: s.capacity_provider_families,
            status_limit: s.custody_status_limit,
            status_stale_max_s: s.custody_status_stale_max_s,
            actuators_enabled: s.actuators_enabled,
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
        match self.store.doc_summary() {
            Ok(doc) => fields(answer("OK"), json!({"items": read(&doc)})),
            Err(e) => json!({"state": UNKNOWN, "why": e, "items": Value::Null}),
        }
    }

    fn enabled_now(&self) -> Result<bool, Refused> {
        self.live()
            .map(|s| s.actuators_enabled)
            .map_err(|e| refused(UNKNOWN, format!("actuators setting unread: {e}")))
    }

    fn store_summary_refused(&self) -> Result<std::sync::Arc<Value>, Refused> {
        self.store
            .doc_summary()
            .map_err(|e| refused(UNKNOWN, format!("{e}; nothing was written")))
    }

    fn require_enabled(&self) -> Result<(), Refused> {
        if !self.enabled_now()? {
            return Err(refused("FAIL", "actuators disabled"));
        }
        Ok(())
    }

    fn read_refresh_evidence(&self) -> Result<Value, Refused> {
        let raw = self.read_evidence(true)?;
        for (kind, key) in [("row", "rows"), ("seat", "seats")] {
            if raw[key]
                .as_object()
                .into_iter()
                .flat_map(Map::values)
                .any(|body| !body.is_object())
            {
                return Err(refused(UNKNOWN, format!("malformed {kind}")));
            }
        }
        Ok(raw)
    }

    // -- the dated reading -------------------------------------------------------------------------------------------

    pub fn snapshot(&self) -> Value {
        // Validate the store via its stat-keyed summary (0 disk reads when unchanged, fail-closed on
        // symlink/unreadable/corrupt store) and acquire+validate estate evidence before locking and
        // strict-parsing the multi-MiB custody.json.
        if let Err(r) = self.store_summary_refused() {
            return refused_answer(&r);
        }
        let raw = match self.read_refresh_evidence() {
            Ok(raw) => raw,
            Err(r) => return refused_answer(&r),
        };
        self.store
            .change(|doc| self.refresh_with(doc, &raw).map(|snap| (snap, true)))
            .unwrap_or_else(|r| refused_answer(&r))
    }

    fn refresh(&self, doc: &mut Value) -> Result<Value, Refused> {
        let raw = self.read_refresh_evidence()?;
        self.refresh_with(doc, &raw)
    }

    fn refresh_with(&self, doc: &mut Value, raw: &Value) -> Result<Value, Refused> {
        let protected = crate::custody::protected_row_ids(doc);
        let mut seat_revs = Map::new();
        for (kind, key, stamp) in [("row", "rows", "id"), ("seat", "seats", "name")] {
            for (ident, body) in raw[key].as_object().into_iter().flatten() {
                let Some(body) = body.as_object() else {
                    return Err(refused(UNKNOWN, format!("malformed {kind}")));
                };
                if kind == "row"
                    && !protected.contains(ident.as_str())
                    && crate::custody::is_finished_row_body(body)
                {
                    if nested_obj_mut(doc, "bodies", "row")?.remove(ident).is_some() {
                        let rev = noun_rev_opt(doc, "row", ident).map_or(1, |r| r + 1);
                        nested_obj_mut(doc, "nouns", "row")?.insert(ident.to_owned(), Value::from(rev));
                    }
                    continue;
                }
                let mut folded = body.clone();
                folded.insert(stamp.to_owned(), Value::String(ident.clone()));
                if kind == "seat" {
                    folded.remove("live_at");
                }
                self.put(doc, kind, ident, &Value::Object(folded))?;
                if kind == "seat" {
                    seat_revs.insert(ident.clone(), Value::from(noun_rev(doc, "seat", ident)?));
                }
            }
        }
        crate::custody::prune_finished_bodies(doc);
        let snap = self.snapshot_of(doc, raw)?;
        self.publish_status(doc, raw, &snap, &seat_revs)?;
        Ok(snap)
    }

    fn put(&self, doc: &mut Value, kind: &str, ident: &str, body: &Value) -> Result<(), Refused> {
        if nested_obj_mut(doc, "bodies", kind)?.get(ident) == Some(body) {
            return Ok(());
        }
        let rev = noun_rev_opt(doc, kind, ident).map_or(1, |r| r + 1);
        nested_obj_mut(doc, "bodies", kind)?.insert(ident.to_owned(), body.clone());
        nested_obj_mut(doc, "nouns", kind)?.insert(ident.to_owned(), Value::from(rev));
        Ok(())
    }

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

    pub fn fingerprint(&self) -> Result<(usize, usize, usize, usize), String> {
        let doc = self.store.doc_summary()?;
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
            let doc = self.store.doc_summary()?;
            let Some(meta) = doc["status"]["reading"].as_object() else {
                return Err(refused(UNKNOWN, "no dated custody status evidence acquired"));
            };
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

    pub fn advise_doc(&self, row: &Value, seat: &Value, snap: &Value, moving: bool) -> Value {
        let live = match self.live_refused("custody settings") {
            Ok(l) => l,
            Err(r) => return refused_answer(&r),
        };
        match advise(row, seat, snap, crate::clock::now(), live.floor, moving, &live, Some(self.root.as_path())) {
            Ok(advice) => {
                let head = headroom(seat, &snap["pools"], crate::clock::now(), live.floor, &live.provider_families);
                fields(answer("OK"), json!({"prior_art": advice.prior_art, "headroom": head, "width": width(seat)}))
            }
            Err(r) => refused_answer(&r),
        }
    }

    pub(crate) fn advise_answer(&self, row: &Value, seat: &Value, snap: &Value, moving: bool) -> Value {
        self.live_refused("custody settings")
            .and_then(|live| advise(row, seat, snap, crate::clock::now(), live.floor, moving, &live, Some(self.root.as_path())))
            .map(|_| answer("OK"))
            .unwrap_or_else(|r| refused_answer(&r))
    }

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

    pub fn park(&self, seat: &str, seat_rev: u64, approve: bool) -> Value {
        let live = match self.live_refused("custody settings") {
            Ok(l) => l,
            Err(r) => return refused_answer(&r),
        };
        let mode = match mode(&live.trust, approve, false) {
            Ok(m) => m,
            Err(r) => return refused_answer(&r),
        };
        if let Err(r) = self.store_summary_refused().and_then(|_| self.require_enabled()) {
            return refused_answer(&r);
        }
        let raw = match self.read_refresh_evidence() {
            Ok(raw) => raw,
            Err(r) => return refused_answer(&r),
        };
        let ran = self.store.change(|doc| -> Result<((Value, Option<String>), bool), Refused> {
            self.require_enabled()?;
            let snap = self.refresh_with(doc, &raw)?;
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
                // One standing proposal per seat and state: the policy revision in the payload moves with every
                // settings change, so it alone never writes another.
                let mut rows: Vec<&str> = snap["rows"].as_object().into_iter().flatten()
                    .filter(|(_, row)| row["owner"].as_str() == Some(seat)).map(|(id, _)| id.as_str()).collect();
                rows.sort_unstable();
                let held = json!({ "rows": rows });
                let standing = table(doc, "receipts").into_iter().flatten().find(|(_, r)| {
                    r["state"] == "proposed" && r["payload"]["action"] == "park" && r["payload"]["seat"] == seat
                        && r["payload"]["seat_rev"] == seat_rev && r["before"] == held
                }).map(|(rid, _)| rid.clone());
                let rid = match standing {
                    Some(rid) => rid,
                    None => record(doc, &payload, "proposed", Some(&held), None)?,
                };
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

    /// It gives the row back; it does not keep it free. Under `custody.trust` `yolo` the custody-outbox tick
    /// (custodyserve `refill_on`) claims without being asked, so its next pass may hand the same row to a seat again under
    /// a new receipt. To hold a row back, change the row or the trust, not only its claim.
    pub fn undo_claim(&self, receipt_id: &str, by: Option<&str>) -> Value {
        // The answers the stored receipt decides alone come first: they read no estate and write nothing.
        let summary = match self.store_summary_refused() {
            Ok(doc) => doc,
            Err(r) => return refused_answer(&r),
        };
        let Some(rec) = receipt(&summary, receipt_id) else {
            return err_answer(UNKNOWN, "receipt unread");
        };
        let Some(payload) = rec["payload"].as_object() else {
            return err_answer(UNKNOWN, format!("receipt {receipt_id} payload is not an object"));
        };
        let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
        if action == "owner_handoff" && by != payload.get("source").and_then(Value::as_str) {
            return err_answer("FAIL", "only the original owner may cancel an uncommitted owner handoff");
        }
        if action == "adopt" && !by.is_some_and(|by| adoption_party(&rec["payload"], by)) {
            return err_answer("FAIL", "only the previous owner or project lead may return this adoption");
        }
        if rec["state"].as_str() == Some("undone") {
            return fields(answer("undone"), json!({"receipt_id": receipt_id, "replay": true}));
        }
        if matches!(action, "owner_handoff" | "force" | "adopt") {
            return err_answer(UNKNOWN, format!("{action} undo is not served by this build"));
        }
        let raw = match self.read_refresh_evidence() {
            Ok(raw) => raw,
            Err(r) => return refused_answer(&r),
        };
        let ran = self.store.change(|doc| -> Result<(Value, bool), Refused> {
            let snap = self.refresh_with(doc, &raw)?;
            let Some(rec) = receipt(doc, receipt_id) else {
                return Err(refused(UNKNOWN, "receipt unread"));
            };
            if rec["state"].as_str() == Some("undone") {
                return Ok((fields(answer("undone"), json!({"receipt_id": receipt_id, "replay": true})), true));
            }
            undoable(doc, &rec)?;
            let after_state = rec["after"].clone();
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

    pub fn may_return_adoption(&self, receipt_id: &str, caller: &str) -> Result<bool, String> {
        let summary = self.store_summary_refused().map_err(|r| r.why)?;
        Ok(receipt(&summary, receipt_id).is_some_and(|rec| adoption_party(&rec["payload"], caller)))
    }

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
        // Validate the store summary and actuators.enabled before locking/parsing the multi-MiB
        // custody.json; empty caller-supplied active lists and disabled/failed-reader calls avoid
        // acquiring the store lock or reading custody.json when unchanged.
        if let Err(r) = self.store_summary_refused().and_then(|_| self.require_enabled()) {
            return Value::Array(vec![refused_answer(&r)]);
        }
        if let Some(s) = snap {
            if s["active"].as_array().is_none_or(Vec::is_empty) {
                return Value::Array(Vec::new());
            }
        }
        let raw = match snap {
            Some(_) => None,
            None => match self.read_refresh_evidence() {
                Ok(raw) => Some(raw),
                Err(r) => return Value::Array(vec![refused_answer(&r)]),
            },
        };
        let ran = self.store.change(|doc| -> Result<(Vec<Value>, bool), Refused> {
            if !self.enabled_now()? {
                return Ok((vec![err_answer("FAIL", "actuators disabled")], false));
            }
            let mut refreshed = false;
            let snap_owned;
            let snap = match (snap, raw.as_ref()) {
                (Some(s), _) => s,
                (None, Some(r)) => {
                    snap_owned = self.refresh_with(doc, r)?;
                    refreshed = true;
                    &snap_owned
                }
                (None, None) => {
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
                        let claimed = row["owner"].as_str().is_some_and(|holder| self.same_seat(holder, seat)) || running || truthy(&row["first_commit"]);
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

    pub fn retry_pending(&self, limit: usize) -> Value {
        if !(1..=100).contains(&limit) {
            return Value::Array(vec![err_answer("FAIL", "pending batch must be 1..100")]);
        }
        let doc = match self.store.doc_summary() {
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

    pub fn versions(&self, receipt_id: &str) -> Option<Value> {
        let doc = self.store.doc_summary().ok()?;
        let rec = receipt(&doc, receipt_id)?;
        let after = rec.get("after").filter(|v| v.is_object())?;
        Some(after.get("versions").filter(|v| v.is_object()).unwrap_or(after).clone())
    }

    pub fn lease_of(&self, row_id: &str) -> Result<Option<String>, String> {
        let doc = self.store.doc_summary()?;
        Ok(doc["leases"][row_id]["seat"].as_str().map(str::to_owned))
    }


    #[allow(clippy::too_many_arguments)]
    pub fn force(
        &self,
        row_id: &str,
        to: &str,
        force: &crate::override_door::Force,
        old: Option<&str>,
        lead: Option<&str>,
        kind: &str,
        undo: String,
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
                    &undo,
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
            recs.into_iter()
                .take(limit)
                .map(|(rid, rec)| {
                    let mut item = receipt_public(rid, rec, doc);
                    if undoable(doc, rec).is_ok() {
                        item["undo"] = Value::String(format!("fleet undo custody:{rid}"));
                    }
                    item
                })
                .collect()
        })
    }

    pub fn claim_policy(snap: &Value, row: &Value, seat: &Value) -> Option<Value> {
        snap.is_object().then(|| policy_scope(row, seat, &snap["policy"])).flatten()
    }

    // -- internals --------------------------------------------------------------------------------------------------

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
        // Validate the store summary and actuators.enabled before acquiring evidence or locking and
        // parsing the multi-MiB custody store.
        let summary = match self.store_summary_refused() {
            Ok(s) => s,
            Err(r) => return refused_answer(&r),
        };
        if let Err(r) = self.require_enabled() {
            return refused_answer(&r);
        }
        // Propose-mode replay fast path: answer from the stat-keyed summary without acquiring fresh
        // evidence or locking and parsing the full custody store.
        if proposal && receipt(&summary, &request_id).is_some_and(|p| p["state"].as_str() == Some("proposed")) {
            return fields(answer("proposed"), json!({"receipt_id": request_id, "replay": true}));
        }
        let raw = match self.read_refresh_evidence() {
            Ok(raw) => raw,
            Err(r) => return refused_answer(&r),
        };
        if raw["rows"].get(row_id).is_none() || raw["seats"].get(seat).is_none() {
            return err_answer(UNKNOWN, "row or seat absent from complete reading");
        }
        let ran = self.store.change(|doc| -> Result<((Value, Option<String>), bool), Refused> {
            self.require_enabled()?;
            if proposal && receipt(doc, &request_id).is_some_and(|p| p["state"].as_str() == Some("proposed")) {
                return Ok(((fields(answer("proposed"), json!({"receipt_id": request_id, "replay": true})), None), false));
            }
            let snap = self.refresh_with(doc, &raw)?;
            let (Some(row), Some(dest)) = (snap["rows"].get(row_id), snap["seats"].get(seat)) else {
                return Err(refused(UNKNOWN, "row or seat absent from complete reading"));
            };
            if let Some(prior) = receipt(doc, &request_id) {
                let state = prior["state"].as_str().unwrap_or(UNKNOWN);
                let leaky = match state { "acted" | "proposed" | "undone" => state, _ => UNKNOWN };
                return Ok(((fields(answer(leaky), json!({"receipt_id": request_id, "replay": true})), None), true));
            }
            if (row["rev"].as_u64(), dest["rev"].as_u64()) != (Some(row_rev), Some(seat_rev)) {
                return Err(refused("FAIL", "CAS revision changed"));
            }
            policy_fence(&snap, row, dest, policy_rev, claim_policy.as_ref())?;
            let advice = advise(row, dest, &snap, crate::clock::now(), live.floor, source.is_some(), &live, Some(self.root.as_path()))?;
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

fn versions(doc: &Value, row_id: &str, seats: &[String]) -> Result<Value, Refused> {
    let row_rev = noun_rev(doc, "row", row_id)?;
    let mut seat_map = Map::new();
    for s in seats {
        seat_map.insert(s.clone(), Value::from(noun_rev(doc, "seat", s)?));
    }
    Ok(json!({"row": {row_id: row_rev}, "seat": seat_map}))
}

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

fn active_leases(doc: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = table(doc, "leases")
        .into_iter()
        .flatten()
        .map(|(row_id, l)| json!({"receipt_id": l["receipt_id"], "row_id": row_id, "seat": l["seat"], "active": 1}))
        .collect();
    out.sort_by(|a, b| a["row_id"].as_str().cmp(&b["row_id"].as_str()));
    out
}

fn set_lease(doc: &mut Value, row_id: &str, receipt_id: &str, seat: &str) -> Result<(), Refused> {
    let iid = next_iid(doc, "iid");
    table_obj_mut(doc, "leases")?.insert(
        row_id.to_owned(),
        json!({"receipt_id": receipt_id, "seat": seat, "row_id": row_id, "iid": iid}),
    );
    touch_status(doc, seat);
    Ok(())
}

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

fn touch_status(doc: &mut Value, seat: &str) {
    if let Some(entry) = doc
        .get_mut("status")
        .and_then(|status| status.get_mut("seats"))
        .and_then(|seats| seats.get_mut(seat))
    {
        entry["current"] = Value::Bool(false);
    }
}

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

/// Whether `rec` is a claim or handoff that acted and still stands as it left the row and the seat, or why it cannot be
/// undone: what `undo_claim` asks before it moves anything and `digest` asks before it offers the command.
fn undoable(doc: &Value, rec: &Value) -> Result<(), Refused> {
    let action = rec["payload"]["action"].as_str().unwrap_or("");
    if rec["state"].as_str() != Some("acted") || !matches!(action, "claim" | "handoff") {
        return Err(refused("FAIL", "receipt is not an active claim"));
    }
    if !rec["after"].is_object() || !same(doc, &rec["after"])? {
        return Err(refused("FAIL", "newer work advanced the row or seat revision"));
    }
    Ok(())
}

fn adoption_party(payload: &Value, caller: &str) -> bool {
    !caller.is_empty()
        && payload["action"].as_str() == Some("adopt")
        && ["source", "lead"].iter().any(|k| payload[*k].as_str().is_some_and(|s| s.to_lowercase() == caller.to_lowercase()))
}

/// A stored receipt, raw shape plus its id: {id, payload, state, before, after, at, iid}.
fn receipt(doc: &Value, rid: &str) -> Option<Value> {
    let mut out = doc["receipts"].get(rid)?.as_object()?.clone();
    out.insert("id".into(), Value::String(rid.to_owned()));
    Some(Value::Object(out))
}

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
    undo: &str,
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
        "undo": undo,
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
pub(crate) fn row_ready_state_in(
    row: &Value,
    seat: &str,
    moving: bool,
    global: Option<&Path>,
) -> Result<(), (String, String)> {
    row_ready_in(row, seat, moving, global).map_err(|r| (r.state.to_owned(), r.why))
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
        "capacity.provider_families": named,
    });
    if row["project"] != seat["project"] {
        let allowed = seat["name"].as_str().is_some_and(|n| {
            policy["custody.any_project_seats"].as_array().is_some_and(|a| a.iter().any(|w| w.as_str() == Some(n)))
        });
        scope["custody.any_project_seats"] = Value::Bool(allowed);
    }
    Some(scope)
}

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

fn family_word<'a>(provider: &'a str, fam_map: &'a BTreeMap<String, String>) -> &'a str {
    fam_map.get(provider).map(String::as_str).unwrap_or(provider)
}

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

fn row_ready_in(row: &Value, seat: &str, moving: bool, global: Option<&Path>) -> Result<(), Refused> {
    let Some(status) = row.as_object().and_then(crate::record::work_status) else {
        return Err(refused(UNKNOWN, "row state unread"));
    };
    if status != "open" {
        return Err(refused("FAIL", "row is not open"));
    }
    let mut owned = row.clone();
    if moving || !truthy(&owned["owner"]) {
        if let Value::Object(m) = &mut owned {
            m.insert("owner".into(), Value::String(seat.to_owned()));
        }
    }
    match row_reason_in(&owned, seat, global) {
        Err(why) => Err(refused(UNKNOWN, why)),
        Ok(Some((why, unknown))) => Err(refused(if unknown { UNKNOWN } else { "FAIL" }, why)),
        Ok(None) => Ok(()),
    }
}

pub fn row_reason_in(row: &Value, seat: &str, global: Option<&Path>) -> Result<Option<(String, bool)>, &'static str> {
    match row.as_object() {
        Some(map) => row_reason_map_in(map, seat, global),
        None => Ok(Some(("owned by nobody".to_owned(), false))),
    }
}

/// Same as [`row_reason_in`], reading a row map in place without cloning into a `Value`.
pub fn row_reason_map_in(row: &Map<String, Value>, seat: &str, global: Option<&Path>) -> Result<Option<(String, bool)>, &'static str> {
    row_reason_map_in_at(row, seat, global, f64::NAN)
}

pub fn row_reason_map_in_at(row: &Map<String, Value>, seat: &str, global: Option<&Path>, now: f64) -> Result<Option<(String, bool)>, &'static str> {
    if let Some(hold) = row_hold_map_in_at(row, Some(seat), global, now)? {
        return Ok(Some(hold));
    }
    let owner = row.get("owner").map(py_str).unwrap_or_default();
    if !owner.eq_ignore_ascii_case(seat) {
        return Ok(Some((format!("owned by {}", if owner.is_empty() { "nobody" } else { owner.as_str() }), false)));
    }
    if let Some(hold) = crate::brief::no_cure_hold(global, row) {
        return Ok(Some((hold.why(), false)));
    }
    Ok(None)
}

/// Why no seat may be offered the row, None when one may. The lead checks work before proposing an owner: no claim (even the
/// current holder's) can be reused, and an unread blocker is not evidence of readiness.
pub(crate) fn offer_hold_in_at(row: &Value, global: Option<&Path>, now: f64) -> Option<String> {
    let map = row.as_object()?;
    match row_hold_map_in_at(map, None, global, now) {
        Ok(hold) => hold.map(|(why, _)| why),
        Err(why) => Some(why.to_owned()),
    }
}

pub(crate) fn row_hold_map_in_at(row: &Map<String, Value>, seat: Option<&str>, global: Option<&Path>, now: f64) -> Result<Option<(String, bool)>, &'static str> {
    let refs: Vec<&str> = row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    for &r in &refs {
        if let Some(holder) = r.strip_prefix("claimed:") {
            if !seat.is_some_and(|name| holder.eq_ignore_ascii_case(name)) {
                return Ok(Some((format!("leased to {holder}"), false)));
            }
        }
    }
    let dispatched = matches!(
        row.get("plan_outbox").and_then(|o| o.get("state")).and_then(Value::as_str),
        Some("pending" | "accepted")
    ) || refs.iter().any(|r| r.starts_with("dispatch:"));
    if dispatched {
        return Ok(Some(("dispatch already carries it".into(), false)));
    }
    // A seat's own word that it started (a ledger row's status), never a native record's clock (record::work_status).
    if crate::record::work_status(row) == Some("in_progress") {
        return Ok(Some(("in progress".into(), false)));
    }
    for &r in &refs {
        if let Some(lane) = r.strip_prefix("lane:").filter(|l| !l.is_empty()) {
            return Ok(Some((format!("waiting on lane {lane}"), false)));
        }
    }
    if let Some((why, unknown)) = row_block_map_at_now(row, global, now).map_err(|()| "row ownership or blocker schema unread")? {
        return Ok(Some((format!("blocked ({why})"), unknown)));
    }
    Ok(None)
}

/// Wrapper over [`row_block_map_at_now`] returning `Option<(why, unknown)>` without a unit `Err`.
pub fn row_blocker_in(row: &Value, global: Option<&Path>, now: Option<f64>) -> Option<(String, bool)> {
    match row.as_object() {
        Some(map) => row_block_map_at_now(map, global, now.unwrap_or(f64::NAN)).ok().flatten(),
        None => None,
    }
}

pub(crate) fn row_block(row: &Value) -> Result<Option<(String, bool)>, ()> {
    row_block_at(row, None)
}

pub(crate) fn row_block_at(row: &Value, global: Option<&Path>) -> Result<Option<(String, bool)>, ()> {
    match row.as_object() {
        Some(map) => row_block_map_at(map, global),
        None => Ok(None),
    }
}

pub(crate) fn row_block_map_at(row: &Map<String, Value>, global: Option<&Path>) -> Result<Option<(String, bool)>, ()> {
    row_block_map_at_now(row, global, f64::NAN)
}

pub(crate) fn row_block_map_at_now(row: &Map<String, Value>, global: Option<&Path>, now: f64) -> Result<Option<(String, bool)>, ()> {
    row_block_map_in_at(row, global, crate::archive::home_dir, now)
}

fn fleet_global_dir() -> Option<PathBuf> {
    fleetd_infra::fabhome::fleet_home_in(&|k| std::env::var(k).ok()).map(|h| h.join("_global"))
}

#[cfg(test)]
fn row_block_in(row: &Value, archives: impl FnOnce() -> Option<PathBuf>) -> Result<Option<(String, bool)>, ()> {
    match row.as_object() {
        Some(map) => row_block_map_in_at(map, None, archives, f64::NAN),
        None => Ok(None),
    }
}

fn row_block_map_in_at(
    row: &Map<String, Value>,
    global: Option<&Path>,
    archives: impl FnOnce() -> Option<PathBuf>,
    now: f64,
) -> Result<Option<(String, bool)>, ()> {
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
    let found = match block_words(row, global, archives) {
        Ok((archived_events, extra)) => fleetd_bones::row_block::active_row_block_at(row, &archived_events, |by| {
            fleetd_bones::row_block::is_row_owner_or_extra(row, by, &extra)
        }, now),
        Err(why) => return Ok(Some((why, true))),
    };
    Ok(found.map(|reason| (format!("blocked: {reason}"), false)))
}

/// The `BLOCKED:` words that stand on `row`, with their author and time, by the reading [`row_block_map_at`] takes.
pub(crate) fn word_block(row: &Map<String, Value>, global: &Path) -> Result<Option<fleetd_bones::row_block::ActiveBlock>, String> {
    let (archived_events, extra) = block_words(row, Some(global), crate::archive::home_dir)?;
    Ok(fleetd_bones::row_block::active_block(row, &archived_events, |by| {
        fleetd_bones::row_block::is_row_owner_or_extra(row, by, &extra)
    }))
}

/// The archived block signals of `row`, and who beside its owner may lift a block. Err: an archive did not read.
fn block_words(
    row: &Map<String, Value>,
    global: Option<&Path>,
    archives: impl FnOnce() -> Option<PathBuf>,
) -> Result<(Vec<fleetd_bones::row_block::CommentEvent>, Vec<String>), String> {
    let archives_dir = archives();
    let archived_events = if row.get("comment_archives").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
        let as_value = Value::Object(row.clone());
        match archives_dir.as_deref().ok_or_else(String::new).and_then(|dir| crate::archive::archived_block_events(&as_value, dir)) {
            Ok(events) => events,
            Err(why) if why.is_empty() => return Err("task comment archives unread: no fab home is named".into()),
            Err(why) => return Err(format!("task comment archives unread: {why}")),
        }
    } else {
        Vec::new()
    };
    let env_global;
    let global_root = match global {
        Some(root) => Some(root),
        None => {
            env_global = fleet_global_dir();
            env_global.as_deref()
        }
    };
    let project = row.get("project").or_else(|| row.get("about")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    Ok((archived_events, unblock_authority(global_root, project)))
}

#[derive(Clone, Default)]
struct UnblockCacheEntry {
    reg_stamp: Option<fleetd_infra::filecache::FileStamp>,
    set_stamp: Option<fleetd_infra::filecache::FileStamp>,
    authored_stamp: Option<fleetd_infra::filecache::FileStamp>,
    base_allowed: Vec<String>,
    project_leads: std::collections::HashMap<String, Option<String>>,
}

const UNBLOCK_CACHE_MAX: usize = 32;

fn unblock_cache() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, UnblockCacheEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, UnblockCacheEntry>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Mutex::new(std::collections::HashMap::new())
    })
}

/// Authorized non-owner unblockers for `(root, project)`: project lead, integrator seat, and human owner names.
/// Cached per `<global>` by `FileStamp` on `registry.json`, `settings.json`, and `registry-authored.json` so hot loops pay 0 reads.
pub(crate) fn unblock_authority(root: Option<&Path>, project: Option<&str>) -> Vec<String> {
    let mut allowed = vec!["owner".to_owned()];
    let Some(root) = root else {
        return allowed;
    };
    let reg_stamp = fleetd_infra::filecache::FileStamp::of_file(&root.join("registry.json"));
    let set_stamp = fleetd_infra::filecache::FileStamp::of_file(&root.join("settings.json"));
    let authored_stamp = fleetd_infra::filecache::FileStamp::of_file(&fleetd_seats::team::authored_path(root));
    if reg_stamp.is_none() && set_stamp.is_none() && authored_stamp.is_none() {
        return allowed;
    }
    let mut guard = unblock_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let fresh = guard
        .get(root)
        .is_some_and(|e| e.reg_stamp == reg_stamp && e.set_stamp == set_stamp && e.authored_stamp == authored_stamp);
    if !fresh {
        if guard.len() >= UNBLOCK_CACHE_MAX && !guard.contains_key(root) {
            guard.clear();
        }
        let mut base = fleetd_seats::wake::rest::owner_names(root);
        if let Ok(st) = crate::settings::Settings::load(root) {
            if !st.integrator_seat.trim().is_empty() {
                base.push(st.integrator_seat.trim().to_owned());
            }
        }
        guard.insert(
            root.to_path_buf(),
            UnblockCacheEntry {
                reg_stamp,
                set_stamp,
                authored_stamp,
                base_allowed: base,
                project_leads: std::collections::HashMap::new(),
            },
        );
    }
    let entry = guard.get_mut(root).expect("just inserted");
    allowed.extend(entry.base_allowed.iter().cloned());
    if let Some(proj) = project {
        if let Some(lead) = cached_project_lead(root, entry, proj) {
            allowed.push(lead);
        }
    }
    allowed
}

fn cached_project_lead(root: &Path, entry: &mut UnblockCacheEntry, proj: &str) -> Option<String> {
    entry
        .project_leads
        .entry(proj.to_owned())
        .or_insert_with(|| {
            let st = crate::settings::Settings::load(root).ok()?;
            let pop = crate::lanes::projects(root).ok()?;
            crate::lanes::lead_of(root, proj, &pop, &st.lanes).ok().or_else(|| {
                let key = crate::custodyserve::project_key(root, Some(proj))?;
                (key != proj).then(|| crate::lanes::lead_of(root, &key, &pop, &st.lanes).ok()).flatten()
            })
        })
        .clone()
}

/// Authored project lead for `project` under `root`, cached per `FileStamp` alongside [`unblock_authority`].
pub(crate) fn project_lead(root: &Path, project: Option<&str>) -> Option<String> {
    let proj = project.map(str::trim).filter(|p| !p.is_empty())?;
    let reg_stamp = fleetd_infra::filecache::FileStamp::of_file(&root.join("registry.json"));
    let set_stamp = fleetd_infra::filecache::FileStamp::of_file(&root.join("settings.json"));
    let authored_stamp = fleetd_infra::filecache::FileStamp::of_file(&fleetd_seats::team::authored_path(root));
    if reg_stamp.is_none() && set_stamp.is_none() && authored_stamp.is_none() {
        return None;
    }
    let mut guard = unblock_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let fresh = guard
        .get(root)
        .is_some_and(|e| e.reg_stamp == reg_stamp && e.set_stamp == set_stamp && e.authored_stamp == authored_stamp);
    if !fresh {
        if guard.len() >= UNBLOCK_CACHE_MAX && !guard.contains_key(root) {
            guard.clear();
        }
        let mut base = fleetd_seats::wake::rest::owner_names(root);
        if let Ok(st) = crate::settings::Settings::load(root) {
            if !st.integrator_seat.trim().is_empty() {
                base.push(st.integrator_seat.trim().to_owned());
            }
        }
        guard.insert(
            root.to_path_buf(),
            UnblockCacheEntry {
                reg_stamp,
                set_stamp,
                authored_stamp,
                base_allowed: base,
                project_leads: std::collections::HashMap::new(),
            },
        );
    }
    let entry = guard.get_mut(root).expect("just inserted");
    cached_project_lead(root, entry, proj)
}

/// Whether `by` is the authored project lead for `project` under `root`.
pub fn is_project_lead(root: &Path, project: Option<&str>, by: &str) -> bool {
    let actor = by.trim();
    !actor.is_empty()
        && project_lead(root, project).is_some_and(|lead| lead.trim().eq_ignore_ascii_case(actor))
}

/// Rename-aware [`is_project_lead`], matching `seat_aliases` via `fleetd_bones::seat_passes::lifecycle::same_seat`.
pub fn is_project_lead_with_aliases(
    root: &Path,
    project: Option<&str>,
    by: &str,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> bool {
    let actor = by.trim();
    !actor.is_empty()
        && project_lead(root, project)
            .is_some_and(|lead| fleetd_bones::seat_passes::lifecycle::same_seat(actor, &lead, seat_aliases))
}

/// Whether `by` is an authorized lead/integrator/human-owner unblocker for `project` under `root`.
pub(crate) fn is_lead_unblocker(root: &Path, project: Option<&str>, by: &str) -> bool {
    let actor = by.trim();
    !actor.is_empty() && unblock_authority(Some(root), project).iter().any(|a| a.eq_ignore_ascii_case(actor))
}

#[derive(Clone, Debug, PartialEq)]
pub struct RowHold {
    /// `"hold"` or `"drop"`.
    pub kind: &'static str,
    pub by: String,
    pub at: Option<f64>,
    pub why: String,
    /// What takes this mark off, by the place the row carries it in: one sentence with its command, for a refusal to print.
    pub lift: String,
}

/// What a row nothing takes a mark off leaves to who still wants its work.
pub const NEW_ROW: &str = "work that is still wanted is a new row: `fab task add TITLE --act TEXT --due WHEN`.";

pub fn way_on_for_a_second_seat(id: &str) -> String {
    format!("A hold on {id} is that seat's work under way, not work nobody is doing and no block on yours: file your own row and claim a lane on it (`fab task add TITLE --act TEXT --due WHEN`, then `fab work claim <lane> --task {id}`).")
}

fn trim_directive_lead(line: &str) -> &str {
    let mut s = line.trim_start_matches([' ', '\t']);
    for bullet in ["- ", "* ", "> "] {
        if let Some(rest) = s.strip_prefix(bullet) {
            s = rest.trim_start_matches([' ', '\t']);
        }
    }
    s.trim_start_matches(['*', '_']).trim_start_matches([' ', '\t'])
}

/// Whether `line` opens with a `HOLD` / `ON HOLD` / `DROP` / `DROPPED` directive (not ordinary prose mentioning hold/drop).
fn hold_or_drop_line(line: &str) -> Option<(&'static str, String)> {
    let s = trim_directive_lead(line);
    let (kind, after) = [("ON HOLD", "hold"), ("HOLD", "hold"), ("DROPPED", "drop"), ("DROP", "drop")]
        .into_iter()
        .find_map(|(kw, kind)| strip_prefix_ci(s, kw).map(|r| (kind, r)))?;
    let rest = after.trim_start_matches(['*', '_']);
    // Bare directive on its own line (`HOLD`, `DROP`, `HOLD!`, `**HOLD**`).
    let trimmed = rest.trim();
    if trimmed.is_empty() || trimmed.chars().all(|c| matches!(c, '!' | '.' | '*' | '_')) {
        return Some((kind, format!("marked {kind}")));
    }
    // Optional `(qualifier)` followed by `:` (e.g. `HOLD (lead): reason`).
    let mut body = rest.trim_start_matches([' ', '\t']);
    if let Some(after_open) = body.strip_prefix('(') {
        let close = after_open.find(')')?;
        body = after_open[close + 1..].trim_start_matches([' ', '\t', '*', '_']);
    }
    let reason = if let Some(r) = body.strip_prefix(':') {
        r.trim_start_matches([' ', '\t', '*', '_'])
    } else if let Some(r) = body.strip_prefix('—').or_else(|| body.strip_prefix('–')).or_else(|| body.strip_prefix("--")) {
        r.trim_start_matches([' ', '\t'])
    } else if rest.starts_with(" - ") || rest.starts_with("\t- ") {
        body.strip_prefix('-')?.trim_start_matches([' ', '\t'])
    } else {
        return None;
    };
    let clean: String = reason.trim().chars().take(200).collect();
    Some((kind, if clean.is_empty() { format!("marked {kind}") } else { clean }))
}

pub(crate) fn mark_comment(text: &str) -> bool {
    text.lines().any(|line| hold_or_drop_line(line).is_some() || unhold_line(line))
}

/// Whether `line` opens with a directive that lifts a prior comment HOLD (`UNHOLD`, `HOLD LIFTED`, `CLEAR HOLD`, `RESUME:`).
fn unhold_line(line: &str) -> bool {
    let s = trim_directive_lead(line);
    let Some(after) = ["UNHOLD", "HOLD LIFTED", "CLEAR HOLD", "RESUME"]
        .into_iter()
        .find_map(|k| strip_prefix_ci(s, k))
    else {
        return false;
    };
    let rest = after.trim_start_matches(['*', '_']);
    let trimmed = rest.trim();
    trimmed.is_empty()
        || trimmed.starts_with(':')
        || trimmed.starts_with('—')
        || trimmed.starts_with('–')
        || trimmed.starts_with("--")
        || rest.starts_with(" - ")
        || trimmed.chars().all(|c| matches!(c, '!' | '.' | '*' | '_'))
}

pub fn row_hold_or_drop(row: &Map<String, Value>, now: f64, lift_max_s: f64) -> Option<RowHold> {
    let text = mark_text;
    let id = row.get("id").and_then(Value::as_str).unwrap_or("ID");
    if let Some(placed) = row.get("placed").and_then(Value::as_object) {
        if placed.get("state").and_then(Value::as_str) == Some("held") {
            return Some(RowHold {
                kind: "hold",
                by: text(placed.get("by")).unwrap_or_else(|| "door".to_owned()),
                at: placed.get("at").and_then(Value::as_f64),
                why: text(placed.get("why")).unwrap_or_else(|| "held by door".to_owned()),
                lift: format!("Once the hold is over, its holder ends it: `fab task place {id} --release WHY`. {}", way_on_for_a_second_seat(id)),
            });
        }
    }
    if let Some((why, _)) = standdown_hold_map(row, now, lift_max_s) {
        let sd = row.get("standdown").and_then(Value::as_object);
        return Some(RowHold {
            kind: "hold",
            by: sd.and_then(|s| text(s.get("by"))).unwrap_or_else(|| "unknown".to_owned()),
            at: sd.and_then(|s| s.get("ts").and_then(Value::as_f64)),
            why,
            lift: format!("Once the hold is over, the row's owner or its project's lead ends it: `fab task standdown {id} --end WHY`. {}", way_on_for_a_second_seat(id)),
        });
    }
    written_mark(row, false)
}

/// The DROP an open row carries, whatever hold stands beside it: [`row_hold_or_drop`] answers the first mark it finds, so
/// its "hold" does not say that the row is not dropped too. A later HOLD comment takes no DROP off: nothing lifts a drop.
pub fn row_drop(row: &Map<String, Value>) -> Option<RowHold> {
    written_mark(row, true)
}

fn mark_text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The mark a row carries in words: its labels and refs, the first line of `next`, then its comments. With `drops_only`
/// a HOLD is passed over.
fn written_mark(row: &Map<String, Value>, drops_only: bool) -> Option<RowHold> {
    let text = mark_text;
    let counts = |kind: &str| !drops_only || kind == "drop";
    let id = row.get("id").and_then(Value::as_str).unwrap_or("ID");
    for field in ["labels", "refs"] {
        for tag in row.get(field).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            let t = tag.trim();
            let lift = match field {
                "labels" => format!("Once that is over, the row's owner takes the label off: `fab task update {id} --remove-label {t}`."),
                // A ref-marked DROP already prints NEW_ROW, and a ref takes nothing off: the second seat's way on
                // stands alone there rather than beside a sentence that tells it the same thing twice.
                _ => format!("Nothing takes a ref off; {NEW_ROW} {}", way_on_for_a_second_seat(id)),
            };
            if counts("hold") && ["hold", "held", "on-hold"].iter().any(|k| t.eq_ignore_ascii_case(k)) {
                return Some(RowHold {
                    kind: "hold",
                    by: text(row.get("by")).unwrap_or_else(|| "unknown".to_owned()),
                    at: row.get("at").and_then(Value::as_f64),
                    why: format!("{field} marks {t}"),
                    lift,
                });
            }
            if ["drop", "dropped"].iter().any(|k| t.eq_ignore_ascii_case(k)) {
                return Some(RowHold {
                    kind: "drop",
                    by: text(row.get("by")).unwrap_or_else(|| "unknown".to_owned()),
                    at: row.get("at").and_then(Value::as_f64),
                    why: format!("{field} marks {t}"),
                    lift,
                });
            }
        }
    }
    if let Some(first) = row.get("next").and_then(Value::as_str).and_then(|n| n.lines().next()) {
        if let Some((kind, why)) = hold_or_drop_line(first).filter(|(kind, _)| counts(kind)) {
            return Some(RowHold {
                kind,
                by: text(row.get("by")).unwrap_or_else(|| "unknown".to_owned()),
                at: row.get("at").and_then(Value::as_f64),
                why,
                lift: format!("Its next step opens with that word; once that is over, the row's owner writes the step anew: `fleet step {id} --act TEXT --due WHEN`. {}", way_on_for_a_second_seat(id)),
            });
        }
    }
    let mut active: Option<RowHold> = None;
    for comment in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        let Some(body) = comment.get("text").and_then(Value::as_str) else { continue };
        for line in body.lines() {
            if let Some((kind, why)) = hold_or_drop_line(line).filter(|(kind, _)| counts(kind)) {
                let by = text(comment.get("by")).unwrap_or_else(|| "unknown".to_owned());
                let lift = match kind {
                    "hold" => format!("Once the hold is over, {by} or the row's owner lifts it: `fab task comment {id} \"HOLD LIFTED: WHY\"`. {}", way_on_for_a_second_seat(id)),
                    _ => format!("Nothing lifts a drop; {NEW_ROW}"),
                };
                active = Some(RowHold {
                    kind,
                    by,
                    at: comment.get("at").or_else(|| comment.get("ts")).and_then(Value::as_f64),
                    why,
                    lift,
                });
                // Nothing lifts a drop, so no later line hides it: a HOLD over it, once lifted, left no mark at all.
                if kind == "drop" {
                    return active;
                }
            } else if unhold_line(line) {
                active = None;
            }
        }
    }
    active
}

pub fn standdown_hold(row: &Value, now: f64, lift_max_s: f64) -> Option<(String, bool)> {
    row.as_object().and_then(|row| standdown_hold_map(row, now, lift_max_s))
}

/// [`standdown_hold`] over a row already read as a mapping: a seat's rows arrive as a `Map` (the task fold's `ViewMap`),
/// and wrapping each one back in a `Value` to ask this would clone the row per candidate at every look (task/6062).
pub fn standdown_hold_map(row: &Map<String, Value>, now: f64, lift_max_s: f64) -> Option<(String, bool)> {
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
    standdown_end(sd, lift_max_s).is_some_and(|end| now < end).then(|| (format!("stood down, reason re-test owed: {reason}"), false))
}

/// When a stand-down that reads stops holding by itself: its `until`, or `lift_max_s` past it while it names a
/// `reason_test`. The record stores no end, so every reader derives it here. None: no `until`, so only a writer ends it.
pub fn standdown_end(standdown: &Map<String, Value>, lift_max_s: f64) -> Option<f64> {
    let until = standdown.get("until").and_then(Value::as_f64).filter(|u| u.is_finite())?;
    let owed = standdown.get("reason_test").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty());
    Some(if owed { until + lift_max_s.max(0.0) } else { until })
}

pub fn standdown_default_end(standdown: &Map<String, Value>, default_s: f64, since: f64) -> Option<f64> {
    if standdown.get("until").is_some_and(|v| !v.is_null()) { return None; }
    if !standdown.get("reason_test").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()) { return None; }
    let ts = standdown.get("ts").and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|t| t.trim().parse::<f64>().ok()))).unwrap_or(0.0);
    Some(ts.max(since) + default_s.max(0.0))
}

/// [`standdown_hold_map`]'s why over a record's own map without cloning: what a pass over many rows asks.
pub fn stood_down(row: &Map<String, Value>, now: f64, lift_max_s: f64) -> Option<String> {
    standdown_hold_map(row, now, lift_max_s).map(|(why, _)| why)
}

/// The ids of `rows` a live stand-down holds at `now` ([`stood_down`]).
pub fn stood_down_ids(rows: &BTreeMap<String, std::sync::Arc<Map<String, Value>>>, now: f64, lift_max_s: f64) -> BTreeSet<String> {
    rows.iter().filter(|(_, row)| stood_down(row, now, lift_max_s).is_some()).map(|(id, _)| id.clone()).collect()
}

pub fn standdown_rests_until(row: &Map<String, Value>, now: f64, lift_max_s: f64) -> Option<f64> {
    standdown_hold_map(row, now, lift_max_s).filter(|(_, unknown)| !unknown)?;
    row.get("standdown").and_then(Value::as_object)
        .and_then(|sd| sd.get("until")).and_then(Value::as_f64)
        .filter(|u| u.is_finite() && *u > now)
}

fn advise(
    row: &Value,
    seat: &Value,
    snap: &Value,
    now: f64,
    floor: f64,
    moving: bool,
    live: &Live,
    global: Option<&Path>,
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
    row_ready_in(row, seat_name, moving, global)?;
    if let Some(map) = row.as_object() {
        if let Some(hold) = crate::brief::no_cure_hold(global, map) {
            return Err(refused("FAIL", hold.why()));
        }
        if let Some(hold) = row_hold_or_drop(map, now, crate::resident::idleassigned::STANDDOWN_LIFT_S) {
            return Err(refused(
                "FAIL",
                format!("marked {} by {}: {}", hold.kind, hold.by, hold.why),
            ));
        }
    }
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
        // A seat's own started word, never a native record's clock (record::work_status).
        let busy = other.as_object().and_then(crate::record::work_status) == Some("in_progress")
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

fn antigravity_bound(seat: &Value, fam_map: &BTreeMap<String, String>) -> (bool, Value) {
    if seat.get("antigravity_group").is_some() {
        return (true, seat["antigravity_group"].clone());
    }
    let known = seat["provider"].as_str() == Some("antigravity")
        || seat["cli"].as_str() == Some("agy")
        || seat["family"].as_str().is_some_and(|f| family_word(f, fam_map) == "antigravity");
    (known, Value::Null)
}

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

#[cfg(test)]
mod work_status_tests {
    use super::*;

    // danger: refusal: a row its seat stood down is handed out again once the line that says so moves to an archive.
    #[test]
    fn an_archived_block_holds_a_row_and_a_quiet_history_does_not() {
        let dir = std::env::temp_dir().join(format!("g5-archived-block-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let archived = |first: &str, trigger: usize| {
            let mut row = json!({"id": "project-b/7", "status": "open", "comments": [{"text": first}, {"text": "x".repeat(300)}, {"text": "last"}]});
            crate::archive::Archive { dir: Some(dir.clone()), trigger, cap: 4096 }.fit(row.as_object_mut().unwrap()).unwrap();
            assert!(!row["comment_archives"].as_array().unwrap().is_empty(), "{row}");
            row
        };
        let read = |row: &Value| row_block_in(row, || Some(dir.clone())).unwrap();
        // The second trigger is under one reference's own size, so the references fold into an index.
        for trigger in [330, 120] {
            assert_eq!(read(&archived("shipped 1616cbac", trigger)), None, "{trigger}");
            assert_eq!(read(&archived("BLOCKED: waits for the box", trigger)), Some(("blocked: waits for the box".into(), false)), "{trigger}");
        }
        let mut other = archived("deployed", 330);
        other["id"] = json!("project-b/8");
        assert!(read(&other).is_some_and(|(_, unknown)| unknown), "another task's archive is no proof");
        let lost = archived("landed", 330);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(read(&lost).is_some_and(|(why, unknown)| unknown && why.contains("is missing")));
    }

    /// A native record's clock (`active`, revised after it ran late; `late`) is folded to `in_progress` by
    /// union::task_row, but it is no seat at work: the placement door reads record::work_status, as the board and
    /// row_hold do. A seat's own ledger word `in_progress` and a met native record still refuse.
    #[test]
    fn a_native_rows_clock_is_not_a_seat_at_work_at_the_placement_door() {
        let folded = |state: &str, status: &str| json!({"id": "task/1", "project": "proj", "owner": "seat-zed",
                                                         "state": state, "status": status, "refs": []});
        for state in ["active", "late"] {
            assert!(row_ready_in(&folded(state, "in_progress"), "seat-zed", false, None).is_ok(), "{state}");
        }
        assert!(row_ready_in(&folded("open", "open"), "seat-zed", false, None).is_ok());
        let refused_why = |row: &Value| row_ready_in(row, "seat-zed", false, None).err().map(|r| r.why);
        assert_eq!(refused_why(&folded("met", "in_progress")).as_deref(), Some("row is not open"));
        let ledger = json!({"id": "task/2", "project": "proj", "owner": "seat-zed", "status": "in_progress", "refs": []});
        assert_eq!(refused_why(&ledger).as_deref(), Some("row is not open"));
        assert_eq!(refused_why(&json!({"id": "task/3", "owner": "seat-zed"})).as_deref(), Some("row state unread"));
    }

    #[test]
    fn own_helper_cap_blocked_comment_holds_nothing_while_real_blocks_hold() {
        let dir = std::env::temp_dir().join(format!("g5-cap-block-{}", std::process::id()));
        let read = |row: &Value| row_block_in(row, || Some(dir.clone())).unwrap();
        let make = |reason: &str| json!({
            "id": "task/9001", "status": "open", "owner": "seat-a",
            "comments": [{"by": "seat-a", "at": 1000.0, "text": format!("BLOCKED: {reason}")}]
        });
        for own_cap in [
            "subagent cap (spawn) — seat seat-a at 18 live subagents, cap 17.",
            "seat is at 29 live subagents against a cap of 27, so the spawn door refuses a new helper.",
            "CAPACITY IS AT ITS LIMIT — fleet capacity answered 13 running against a limit of 13.",
            "CAPACITY IS FULL AND THE RAISE IS REFUSED FOR MY FAMILY. THE CAP ANSWERED \"subagent cap (spawn): seat seat-a has 13 live subagents\"",
            "helper cap 5/5 full this turn — build helper queued for the next free slot",
            "seat is at 26 live subagents against a cap of 27 and every free place is spoken for.",
            "full house — all helper slots busy",
        ] {
            assert_eq!(read(&make(own_cap)), None, "own-cap reason must hold nothing: {own_cap}");
        }
        for real_block in [
            "no key configured on host",
            "build only after numbered v0.1.2 publication",
            "The carry assumes Current inherits an uncapped Prior train.",
            "criterion 2 is a readback due 2026-12-21T04:00Z; Owner capacity nudges since 12-19",
            "waits on qwen2-13984-* lanes in flight (console umbrella, criterion unmet); seat holds no running helper for it",
            "the card is booked until the reset",
            "no quota left on account",
        ] {
            assert!(read(&make(real_block)).is_some(), "real block must still hold: {real_block}");
        }
    }

    #[test]
    fn unblocked_comment_by_owner_or_lead_lifts_block_and_reblock_holds_again() {
        let dir = std::env::temp_dir().join(format!("g5-unblock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let read = |row: &Value| row_block_in(row, || Some(dir.clone())).unwrap();

        // Owner UNBLOCKED: lifts the block.
        let by_owner = json!({
            "id": "task/9002", "status": "open", "owner": "seat-a", "lead": "lead-a",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: waiting on release"},
                {"by": "seat-a", "at": 200.0, "text": "UNBLOCKED: release is live"}
            ]
        });
        assert_eq!(read(&by_owner), None, "owner UNBLOCKED: must lift block");

        // Project lead UNBLOCKED: lifts the block.
        let by_lead = json!({
            "id": "task/9003", "status": "open", "owner": "seat-a", "lead": "lead-a",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: waiting on release"},
                {"by": "lead-a", "at": 200.0, "text": "UNBLOCKED: lead verified release"}
            ]
        });
        assert_eq!(read(&by_lead), None, "lead UNBLOCKED: must lift block");

        // Unrelated bystander UNBLOCKED: does NOT lift the block.
        let by_stranger = json!({
            "id": "task/9004", "status": "open", "owner": "seat-a", "lead": "lead-a",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: waiting on release"},
                {"by": "random-peer", "at": 200.0, "text": "UNBLOCKED: try again"}
            ]
        });
        assert_eq!(
            read(&by_stranger),
            Some((
                "blocked: waiting on release. An UNBLOCKED by random-peer was not accepted: only the row's owner, its lead, its project's lead, the integrator, or the owner may lift it.".into(),
                false
            )),
            "non-owner non-lead UNBLOCKED: must not lift block, and the row names who may say it (task/25934 item (hh))"
        );

        // Re-blocked after UNBLOCKED: holds again.
        let reblocked = json!({
            "id": "task/9005", "status": "open", "owner": "seat-a", "lead": "lead-a",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: waiting on release"},
                {"by": "lead-a", "at": 200.0, "text": "UNBLOCKED: release is live"},
                {"by": "seat-a", "at": 300.0, "text": "BLOCKED: second fault found"}
            ]
        });
        assert_eq!(
            read(&reblocked),
            Some(("blocked: second fault found".into(), false)),
            "re-block after UNBLOCKED: must hold again"
        );

        // Archived BLOCKED: is lifted by an inline UNBLOCKED: from owner.
        let mut archived = json!({
            "id": "task/9006", "status": "open", "owner": "seat-a",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: old archived wait"},
                {"by": "seat-a", "at": 150.0, "text": "x".repeat(300)},
                {"by": "seat-a", "at": 200.0, "text": "UNBLOCKED: old wait cleared"}
            ]
        });
        crate::archive::Archive { dir: Some(dir.clone()), trigger: 260, cap: 4096 }
            .fit(archived.as_object_mut().unwrap())
            .unwrap();
        assert!(!archived["comment_archives"].as_array().unwrap().is_empty());
        assert_eq!(read(&archived), None, "inline UNBLOCKED: must lift archived BLOCKED:");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_after_blocked_comment_lifts_block_while_sweep_return_does_not() {
        let dir = std::env::temp_dir().join(format!("g5-handoff-unblock-{}", std::process::id()));
        let read = |row: &Value| row_block_in(row, || Some(dir.clone())).unwrap();

        // Native handoff to a new owner after BLOCKED: lifts the block.
        let handed = json!({
            "id": "task/9010", "status": "open", "owner": "seat-b",
            "ev": "handoff", "by": "lead-a", "at": 200.0, "custody_updated": 200.0,
            "comments": [{"by": "seat-a", "at": 100.0, "text": "BLOCKED: needs seat-b context"}]
        });
        assert_eq!(read(&handed), None, "handoff after BLOCKED: must lift block");

        // Later comment by seat-b does NOT resurrect seat-a's pre-handoff BLOCKED:.
        let commented_after_handoff = json!({
            "id": "task/9011", "status": "open", "owner": "seat-b",
            "ev": "comment", "by": "seat-b", "at": 300.0, "custody_updated": 200.0,
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: needs seat-b context"},
                {"by": "seat-b", "at": 300.0, "text": "starting work on this now"}
            ]
        });
        assert_eq!(read(&commented_after_handoff), None, "later comment must not revive pre-handoff BLOCKED:");

        // Legacy handoff comment after BLOCKED: lifts the block.
        let legacy_handed = json!({
            "id": "task/9012", "status": "open", "owner": "seat-b",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: needs seat-b"},
                {"by": "lead-a", "at": 200.0, "text": "handed from seat-a to seat-b: moving to new owner"}
            ]
        });
        assert_eq!(read(&legacy_handed), None, "legacy handoff comment after BLOCKED: must lift block");

        // Re-blocked after handoff holds again.
        let reblocked_after_handoff = json!({
            "id": "task/9013", "status": "open", "owner": "seat-b",
            "ev": "comment", "by": "seat-b", "at": 300.0, "custody_updated": 200.0,
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: old block"},
                {"by": "seat-b", "at": 300.0, "text": "BLOCKED: new block after handoff"}
            ]
        });
        assert_eq!(
            read(&reblocked_after_handoff),
            Some(("blocked: new block after handoff".into(), false)),
            "BLOCKED: written after handoff must hold again"
        );

        // Machine ordered-rest bounce (fleetd sweep returning row to the SAME seat) does NOT lift a real block.
        let sweep_return = json!({
            "id": "task/9014", "status": "open", "owner": "seat-a",
            "ev": "handoff", "by": "fleetd", "at": 200.0, "custody_updated": 200.0,
            "comments": [{"by": "seat-a", "at": 100.0, "text": "BLOCKED: waits on owner approval"}]
        });
        assert_eq!(
            read(&sweep_return),
            Some(("blocked: waits on owner approval".into(), false)),
            "fleetd ordered-rest return to same owner must not lift real block"
        );
    }

    #[test]
    fn unblock_authority_reads_fleet_global_not_fab_archives_parent() {
        let base = std::env::temp_dir().join(format!("g5-fleet-global-unblock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let fleet_global = base.join("fleet/_global");
        let repo = base.join("repo-alpha");
        let fab_global = base.join("fab/_global");
        std::fs::create_dir_all(&fleet_global).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(fab_global.join("dispatch-briefs")).unwrap();

        std::fs::write(
            fleet_global.join("registry.json"),
            json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": repo.to_string_lossy()}}}).to_string(),
        ).unwrap();
        std::fs::write(
            fleet_global.join("registry-authored.json"),
            json!({"projects": {"alpha": {"path": repo.to_string_lossy(), "team": {"v": 1, "members": [{"seat": "alpha-lead", "family": "claude", "role": "lead"}], "shares": {"claude": 100}}}}}).to_string(),
        ).unwrap();
        std::fs::write(
            fleet_global.join("settings.json"),
            json!({"seats.integrator_seat": "integrator-a", "chat.owner_names": ["Boss"]}).to_string(),
        ).unwrap();
        // Fab's own _global holds no registry.json and no fleet seats/owner settings (live hub topology).
        std::fs::write(fab_global.join("settings.json"), json!({"land.admit.backlog_minutes": 0}).to_string()).unwrap();

        let make = |unblocker: &str| json!({
            "id": "task/9020", "status": "open", "owner": "seat-a", "project": "alpha",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: waits on v0.1.2"},
                {"by": unblocker, "at": 200.0, "text": "UNBLOCKED: v0.1.2 is live"}
            ]
        });
        let rules = crate::resident::offer::Rules::of_root(&fleet_global);
        let fab_archives = fab_global.join("dispatch-briefs");
        for authorized in ["alpha-lead", "integrator-a", "Boss"] {
            let row = make(authorized);
            assert_eq!(
                row_block_map_in_at(row.as_object().unwrap(), Some(&fleet_global), || Some(fab_archives.clone()), f64::NAN).unwrap(),
                None,
                "row_block_map_in must resolve {authorized} from fleet_global even when archives live under fab_global"
            );
            assert_eq!(
                row_reason_in(&row, "seat-a", Some(&fleet_global)).unwrap(),
                None,
                "row_reason_in must lift block on UNBLOCKED: by {authorized}"
            );
            assert_eq!(
                rules.held_why(row.as_object().unwrap(), 300.0),
                None,
                "offer::Rules::held_why must lift block on UNBLOCKED: by {authorized}"
            );
            assert_eq!(
                rules.why_not_offer(&row, 300.0),
                None,
                "offer::Rules::why_not_offer must lift block on UNBLOCKED: by {authorized}"
            );
        }
        let stranger = make("random-peer");
        assert!(
            row_reason_in(&stranger, "seat-a", Some(&fleet_global)).unwrap().is_some(),
            "unrelated bystander UNBLOCKED: must not lift row_reason_in block"
        );
        assert!(
            rules.held_why(stranger.as_object().unwrap(), 300.0).is_some(),
            "unrelated bystander UNBLOCKED: must not lift block"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn row_blocker_in_matches_divergence_outcomes() {
        let own_cap = json!({
            "id": "task/1", "owner": "seat-a",
            "comments": [{"by": "seat-a", "at": 100.0, "text": "BLOCKED: subagent cap full (5/5)"}]
        });
        let unblocked_by_owner = json!({
            "id": "task/2", "owner": "seat-a",
            "comments": [
                {"by": "seat-a", "at": 100.0, "text": "BLOCKED: waits on key"},
                {"by": "seat-a", "at": 200.0, "text": "UNBLOCKED: key landed"}
            ]
        });
        let handoff_after_block = json!({
            "id": "task/3", "owner": "seat-b", "ev": "handoff", "by": "lead-x", "at": 200.0,
            "comments": [{"by": "seat-a", "at": 100.0, "text": "BLOCKED: needs seat-b"}]
        });
        let control_real_block = json!({
            "id": "task/4", "owner": "seat-a",
            "comments": [{"by": "seat-a", "at": 100.0, "text": "BLOCKED: waits on owner approval"}]
        });
        assert!(row_blocker_in(&own_cap, None, None).is_none());
        assert!(row_blocker_in(&unblocked_by_owner, None, None).is_none());
        assert!(row_blocker_in(&handoff_after_block, None, None).is_none());
        assert!(row_blocker_in(&control_real_block, None, None).is_some());
    }
}
