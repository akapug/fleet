
pub mod catalog;
mod changes_cache;
pub mod choices;
pub mod cli;
pub mod guest_rights;
pub mod hostbinding;
pub mod look;
pub mod models;
pub mod off_census;
pub mod ops;
pub mod products;
pub mod products_write;
pub mod rungs;
pub mod scoped;
pub mod shipmode;
pub mod stale;
pub mod swings;
pub mod timed;
pub mod val;
pub mod wordgrammar;

use std::collections::HashSet;
use std::path::Path;

use fleetd_infra::duty::{self, Call, Duty, Refusal, Writes};
use serde_json::Value as SerdeValue;

use catalog::Catalog;
use ops::{Fold, Server, WriteGate, ALL_OPS};
use products::Product;
use scoped::Scope;
use val::Value;

/// How many hours before a `--until` dose ends it is listed and its setter told.
const ENDING_NOTICE_H: f64 = 24.0;

/// Duty 11 handler for all 12 `settings.*` ops over `<global>/settings.json` (and optional fab home).
pub struct SettingsDuty {
    fold: Fold,
    seat_said: std::sync::OnceLock<SeatSaid>,
    area_keeper: std::sync::OnceLock<scoped::AreaKeeper>,
    room_talk: std::sync::OnceLock<RoomTalk>,
    keyless: std::sync::OnceLock<bool>,
}

fn keyless_argv(request: &serde_json::Map<String, SerdeValue>, has_choices: bool) -> bool {
    let Some(arr) = request.get("argv").and_then(SerdeValue::as_array) else {
        return false;
    };
    let Some(argv): Option<Vec<&str>> = arr.iter().map(SerdeValue::as_str).collect() else {
        return false;
    };
    match argv.as_slice() {
        [] | ["--json"] => has_choices,
        ["get", key] | ["get", key, "--json"] | ["explain", key] => !key.is_empty() && !key.starts_with('-'),
        ["explain", key, "--seat", seat] | ["explain", "--seat", seat, key] =>
            !key.is_empty() && !key.starts_with('-') && !seat.is_empty(),
        _ => false,
    }
}

/// What one seat reads for a key, and the settings words that do nothing: `explain KEY --seat S`, and every write or
/// explain of the two profile keys and `runnext.move_seats`. The front binds it to duty 2, which has the seats' records.
pub type SeatSaid = Box<dyn Fn(Option<&str>, &str) -> Vec<String> + Send + Sync>;

const MOVE_SEATS: &str = "runnext.move_seats";

/// `(asked, seat, key)` of a CLI call the seat reader adds lines to: `asked` is the call as the settings verbs know it.
fn seat_asked(call: &Call<'_>) -> Option<(serde_json::Map<String, SerdeValue>, Option<String>, String)> {
    let argv: Vec<&str> = call.request.get("argv")?.as_array()?.iter().filter_map(SerdeValue::as_str).collect();
    let profiles = [fleetd_infra::scoped_words::PROFILES, fleetd_infra::scoped_words::PROFILE_OF];
    let judged = |key: &&str| profiles.contains(key) || *key == MOVE_SEATS;
    let (seat, key) = match (call.op, argv.as_slice()) {
        ("settings.cli_read" | "settings.cli_owner", ["explain", key, "--seat", seat] | ["explain", "--seat", seat, key]) => (Some(*seat), *key),
        ("settings.cli_read" | "settings.cli_owner", ["explain", key]) if judged(key) => (None, *key),
        ("settings.cli_write", ["set" | "revert", key, ..]) if judged(key) => (None, *key),
        _ => return None,
    };
    let mut asked = call.request.clone();
    if seat.is_some() { asked.insert("argv".into(), serde_json::json!(["explain", key])); }
    Some((asked, seat.map(str::to_owned), key.to_owned()))
}

impl SettingsDuty {
    pub fn new(global: &Path) -> Self {
        let fab_home = fleetd_infra::fabhome::for_global(global);
        Self::with_homes(global, Some(&fab_home))
    }

    pub fn new_at(global: &Path, state_root: &Path) -> Self {
        let fab_home = crate::registry_bindings::resolve_fab_home(state_root, global);
        Self::with_homes(global, Some(&fab_home))
    }

    /// Build a `SettingsDuty` with explicit fleet global dir and fab home (used by tests).
    pub fn with_homes(global: &Path, fab_home: Option<&Path>) -> Self {
        let (fleet_cat, fab_cat) = Catalog::shipped_merged_arcs();

        let fleet = Product::fleet(global, fab_home, fleet_cat);
        let fab = fab_home.map(|h| Product::fab(h, Some(global), fab_cat));

        Self {
            fold: Fold {
                fleet: Some(fleet),
                fab,
            },
            seat_said: std::sync::OnceLock::new(),
            area_keeper: std::sync::OnceLock::new(),
            room_talk: std::sync::OnceLock::new(),
            keyless: std::sync::OnceLock::new(),
        }
    }

    /// Bind what `fleet settings explain KEY --seat S` asks; the first binding stands.
    pub fn bind_seat_said(&self, said: SeatSaid) {
        let _ = self.seat_said.set(said);
    }

    pub fn bind_area_keeper(&self, keeper: scoped::AreaKeeper) {
        let _ = self.area_keeper.set(keeper);
    }

    pub fn bind_room_talk(&self, talk: RoomTalk) {
        let _ = self.room_talk.set(talk);
    }

    pub fn admit_keyless_reads(&self) {
        let _ = self.keyless.set(true);
    }

    /// Whether this call is one the keyless door answers: `settings.cli_read`, an argv [`keyless_read`] holds, and the
    /// request carrying the front's same-uid proof as `env` (a client can never set it: the route's fields hold only
    /// `argv` and `product`).
    fn keyless(&self, call: &Call<'_>) -> bool {
        let product = match call.request.get("product") {
            None => Some("fleet"),
            Some(v) => v.as_str(),
        };
        let has_choices = product
            .and_then(|name| self.fold.get(name))
            .is_some_and(|p| choices::any(&p.cat));
        self.keyless.get() == Some(&true)
            && call.op == "settings.cli_read"
            && call.request.contains_key("env")
            && keyless_argv(call.request, has_choices)
    }

    pub fn fold(&self) -> &Fold {
        &self.fold
    }

    /// Both products' doses that end within `ENDING_NOTICE_H` (24h) of `now` and change what their key reads, soonest
    /// first, with that window in hours.
    pub fn ending(&self, now: f64) -> Result<(f64, Vec<products_write::Ending>), String> {
        let hours = ENDING_NOTICE_H;
        let mut rows = Vec::new();
        for product in [&self.fold.fleet, &self.fold.fab].into_iter().flatten() {
            rows.extend(product.ending(now, hours * 3600.0)?);
        }
        rows.sort_by(|a, b| a.until.cmp(&b.until).then_with(|| a.key.cmp(&b.key)));
        Ok((hours, rows))
    }

    /// The console's Settings page: how many keys `product` has and how many are not at their default, the areas with their
    /// counts, and of the rows `look` asks for at most `cap`, each with its value, source and catalog doc. Err names a
    /// product this front does not hold (fab's, without FAB_HOME).
    pub fn console_read(&self, product: &str, look: &look::Look<'_>, cap: usize) -> Result<SerdeValue, String> {
        let p = self
            .fold
            .get(product)
            .ok_or_else(|| format!("the {product} settings product is not held by this front"))?;
        let entries = p.entries(None);
        let rows: Vec<look::Row<'_>> = entries.iter().map(|(key, _, source)| look::Row { key, changed: source != "default", entry: p.cat.keys.get(key) }).collect();
        let shown = |i: usize| {
            let (key, value, source) = &entries[i];
            let doc = rows[i].entry.and_then(|e| e.get("doc")).and_then(Value::as_str).unwrap_or_default();
            serde_json::json!({"key": key, "value": val::to_serde(value), "source": source, "doc": doc})
        };
        let picked = look::pick(&rows, look);
        let mut out = serde_json::json!({
            "product": product, "version": p.version()?, "keys": rows.len(), "not_default": rows.iter().filter(|r| r.changed).count(),
            "areas": look::areas(&rows), "matched": picked.len(), "rows": picked.iter().take(cap).map(|&i| shown(i)).collect::<Vec<_>>(),
            "asked": rows.iter().position(|r| r.key == look.key).map(shown),
        });
        if !p.cat.entry_warnings().is_empty() {
            out["entry_warnings"] = serde_json::json!(p.cat.entry_warnings());
        }
        Ok(out)
    }
}

struct CallerGate<'a> {
    caps: HashSet<String>,
    seat: String,
    seat_id: Option<String>,
    fold: &'a Fold,
    area_keeper: Option<&'a scoped::AreaKeeper>,
    room_talk: Option<&'a RoomTalk>,
}

impl<'a> CallerGate<'a> {
    fn from_caller(caller: &SerdeValue, fold: &'a Fold) -> Self {
        let caps: HashSet<String> = caller
            .get("capabilities")
            .and_then(SerdeValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(SerdeValue::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let seat = caller
            .get("name")
            .and_then(SerdeValue::as_str)
            .or_else(|| caller.get("principal_id").and_then(SerdeValue::as_str))
            .unwrap_or("unknown")
            .to_string();
        let seat_id = caller
            .get("seat_id")
            .and_then(SerdeValue::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self {
            caps,
            seat,
            seat_id,
            fold,
            area_keeper: None,
            room_talk: None,
        }
    }

    fn with_area_keeper(mut self, area_keeper: Option<&'a scoped::AreaKeeper>) -> Self {
        self.area_keeper = area_keeper;
        self
    }
}

impl WriteGate for CallerGate<'_> {
    fn has_cap(&self, cap: &str) -> bool {
        self.caps.contains("*") || self.caps.contains(cap)
    }

    fn scope(&self) -> Option<Scope> {
        if !scoped::scoped_capabilities(&self.caps) {
            return None;
        }
        let enrolled_seat = self.seat_id.as_deref().map(|_| self.seat.as_str());
        Some(Scope::from_fold(self.fold, enrolled_seat).with_area_keeper(self.area_keeper.cloned()))
    }

    fn admit_key(&self, product: &Product, key: &str) -> Result<(), String> {
        self.admit_key_for(product, key, None)
    }

    fn admit_key_for(&self, product: &Product, key: &str, project: Option<&str>) -> Result<(), String> {
        let canon = product.cat.resolve_key(key).unwrap_or(key);
        // Above every grant, the whole one too: no caller of these ops writes it, only the owner's own page, which goes to
        // the writer itself (fleetd-console owner_writes.rs `set_setting`).
        if product.cat.entry(canon).and_then(|e| e.get("owner_only")).and_then(val::as_bool) == Some(true) {
            return Err(format!("{key} is the owner's alone: he sets it on his own console, and no seat, key or command does"));
        }
        if self.caps.contains("*") {
            return Ok(());
        }
        if canon == "seats.isolated_seats" && !self.caps.contains("seats.manage") {
            return Err(format!("{key} requires capability seats.manage in addition to settings write"));
        }
        if let Some(auth) = product.cat.authority_of(canon) {
            if matches!(auth.get("owner_only"), Some(Value::Bool(true))) {
                return Err(format!("{key} is owner-only; no agent or lead may set it"));
            }
            if let Some(req_cap) = auth.get("write").and_then(Value::as_str) {
                if !req_cap.is_empty() && !self.caps.contains(req_cap) {
                    // Project-scoped land keys (`PROJECT_LEAD_FAB_KEYS`) stay on
                    // `identity.add` so workers with `settings.set` cannot weaken a project's proof,
                    // while admitting:
                    // - `settings.write` holders,
                    // - that project's authored lead,
                    // - the unambiguous `land` area keeper (with `settings.set`), or
                    // - a `seats.manage` holder initializing an UNSET gate on a new project
                    //   (enforced under lock in `admit_value_for`: `old` empty, `new` non-empty).
                    let land_cmd_ok = self.can_write_project_land_cmd(product, canon, project)
                        || (product.name == "fab"
                            && PROJECT_LEAD_FAB_KEYS.contains(&canon)
                            && self.seat_id.is_some()
                            && project.is_some()
                            && self.caps.contains("seats.manage"));
                    if land_cmd_ok || (canon == guest_rights::KEY && self.caps.contains("identity.add")) {
                        return Ok(());
                    }
                    return Err(format!(
                        "{key} requires capability {req_cap} in addition to settings write"
                    ));
                }
            }
        }
        Ok(())
    }

    fn admit_value(&self, product: &Product, key: &str, old: &Value, new: &Value) -> Result<(), String> {
        self.admit_value_for(product, key, None, old, new)
    }

    fn admit_value_for(
        &self,
        product: &Product,
        key: &str,
        project: Option<&str>,
        old: &Value,
        new: &Value,
    ) -> Result<(), String> {
        let canon = product.cat.resolve_key(key).unwrap_or(key);
        if canon == guest_rights::KEY {
            return guest_rights::admit_caller_write(product, &self.seat, &self.caps, old, new);
        }
        // Locked check for `seats.manage` initial-set of `land.gate_cmd` / `land.quick_cmd`:
        // only an unset (`""`/null) gate may be initialized to a non-empty command (a list, as `land.request_askers` is, is none); overwriting,
        // weakening, or reverting an already-standing gate still requires `identity.add` / lead /
        // land-area-keeper / `settings.write`.
        if product.name == "fab"
            && PROJECT_LEAD_FAB_KEYS.contains(&canon)
            && !self.caps.contains("*")
            && !self.caps.contains("identity.add")
            && !self.can_write_project_land_cmd(product, canon, project)
        {
            let old_empty = matches!(old, Value::Null) || old.as_str().is_some_and(|s| s.trim().is_empty());
            let new_nonempty = new.as_str().is_some_and(|s| !s.trim().is_empty());
            if !(self.seat_id.is_some()
                && project.is_some()
                && self.caps.contains("seats.manage")
                && old_empty
                && new_nonempty)
            {
                return Err(format!(
                    "{key} requires capability identity.add in addition to settings write"
                ));
            }
        }
        if product.name == "fleet" && canon == "chat.shared_rooms" {
            if let Some(room) = self.room_talk.and_then(|talk| newly_shared(old, new).find(|room| talk(room))) {
                return Err(format!("{room} has messages, and a room that is shared shows none of them: share it under a new name"));
            }
        }
        Ok(())
    }
}

/// Whether this Fleet's own file of the room of that name holds messages.
pub type RoomTalk = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The rooms of the new `ROOM=PROJECT` words that no old word names.
fn newly_shared(old: &Value, new: &Value) -> impl Iterator<Item = String> {
    let rooms = |v: &Value| -> Vec<String> {
        let words = val::as_list(v).unwrap_or_default();
        words.iter().filter_map(|w| w.as_str()?.split_once('=')).map(|(room, _)| room.trim().to_owned()).collect()
    };
    let (old, new) = (rooms(old), rooms(new));
    new.into_iter().filter(move |room| !old.contains(room))
}

const PROJECT_LEAD_FAB_KEYS: &[&str] = &["land.gate_cmd", "land.quick_cmd", "land.request_askers", "land.teams"];

impl CallerGate<'_> {
    fn can_write_project_land_cmd(&self, product: &Product, canon: &str, project: Option<&str>) -> bool {
        product.name == "fab"
            && PROJECT_LEAD_FAB_KEYS.contains(&canon)
            && (self.caps.contains("settings.write")
                || (self.seat_id.is_some()
                    && project.is_some_and(|p| scoped::leads_project(self.fold, &self.seat, p)))
                || (self.seat_id.is_some()
                    && self.caps.contains("settings.set")
                    && self.area_keeper.is_some_and(|check| check(&self.seat, "land"))))
    }
}

impl Duty for SettingsDuty {
    fn number(&self) -> u8 {
        11
    }

    fn ops(&self) -> &[&'static str] {
        ALL_OPS
    }

    fn call(&self, call: &Call<'_>) -> Result<SerdeValue, Refusal> {
        let keyless = self.keyless(call);
        let gate = match call.caller {
            Some(caller) => CallerGate { room_talk: self.room_talk.get(), ..CallerGate::from_caller(caller, &self.fold).with_area_keeper(self.area_keeper.get()) },
            None if keyless => CallerGate::from_caller(&SerdeValue::Null, &self.fold),
            None => return Err(Refusal::with("authentication_required", "settings needs a key for this verb")),
        };
        let seat_asked = seat_asked(call);
        let req_obj = SerdeValue::Object(seat_asked.as_ref().map_or_else(|| call.request.clone(), |(asked, _, _)| asked.clone()));
        let req_val = val::from_serde(&req_obj);
        let server = Server {
            fold: &self.fold,
            who: &gate.seat,
            gate: Some(&gate),
        };
        let resp = server.dispatch(call.op, &req_val);
        if resp.get("ok").and_then(val::as_bool) == Some(true) {
            let mut data = resp.get("data").cloned().unwrap_or(Value::Null);
            if let (Some((_, seat, key)), Some(0)) = (&seat_asked, data.get("rc").and_then(val::as_i64)) {
                let key = self.fold.fleet.as_ref().and_then(|p| p.cat.resolve_key(key)).unwrap_or(key);
                let said = self.seat_said.get().map_or_else(|| vec!["  the seats' words: UNKNOWN, this front has no seat register".to_owned()], |f| f(seat.as_deref(), key));
                let mut doc = val::to_serde(&data);
                if let Some(out) = doc.get_mut("out").and_then(SerdeValue::as_array_mut) {
                    out.extend(said.into_iter().map(SerdeValue::String));
                }
                data = val::from_serde(&doc);
            }
            Ok(duty::raw_data(val::dumps_compact(&data)))
        } else {
            let code = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("internal_error");
            let detail = resp.get("detail").and_then(Value::as_str).map(str::to_string);
            let reason = static_error_code(code);
            Err(match detail {
                Some(d) => Refusal::with(reason, d),
                None => Refusal::new(reason),
            })
        }
    }

    fn writes(&self, _op: &str) -> Option<Writes> {
        None
    }
}

fn static_error_code(code: &str) -> &'static str {
    match code {
        "invalid_request" => "invalid_request",
        "unknown_key" => "unknown_key",
        "unsupported_field" => "unsupported_field",
        "unsupported_operation" => "unsupported_operation",
        "capability_denied" => "capability_denied",
        "refused" => "refused",
        "VERSION_CONFLICT" => "VERSION_CONFLICT",
        "AUTH_DENIED" => "AUTH_DENIED",
        "op_not_native" => "op_not_native",
        "authentication_required" => "authentication_required",
        _ => "internal_error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn seat_asked_reads_move_seats_words_like_the_profile_keys() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody {
            fn known(&self, _: &str) -> Option<bool> { None }
        }
        let asked = |op: &str, argv: &[&str]| {
            let doc = serde_json::json!({"argv": argv});
            let request = doc.as_object().unwrap();
            let call = fleetd_infra::duty::Call { op, request, caller: None, roster: &Nobody,
                                                  deadline: std::time::Instant::now() + std::time::Duration::from_secs(60) };
            seat_asked(&call).map(|(_, seat, key)| (seat, key))
        };
        assert_eq!(asked("settings.cli_read", &["explain", "runnext.move_seats"]),
                   Some((None, "runnext.move_seats".to_owned())));
        assert_eq!(asked("settings.cli_read", &["explain", "--seat", "seat-a", "runnext.move_seats"]),
                   Some((Some("seat-a".to_owned()), "runnext.move_seats".to_owned())));
        assert_eq!(asked("settings.cli_write", &["set", "runnext.move_seats", "seat-free", "--because", "x"]),
                   Some((None, "runnext.move_seats".to_owned())));
        assert_eq!(asked("settings.cli_read", &["explain", "runnext.tick_s"]), None);
        assert_eq!(asked("settings.cli_read", &["get", "runnext.move_seats"]), None);
    }

    #[test]
    fn settings_duty_shares_cached_merged_catalogs_across_calls() {
        let root = std::env::temp_dir().join(format!("settings-cat-cache-{}", std::process::id()));
        let d1 = SettingsDuty::new(&root);
        let d2 = SettingsDuty::new(&root);
        let f1 = d1.fold().fleet.as_ref().expect("fleet product");
        let f2 = d2.fold().fleet.as_ref().expect("fleet product");
        assert!(Arc::ptr_eq(&f1.cat, &f2.cat), "SettingsDuty::new must share cached fleet catalog");
        let b1 = d1.fold().fab.as_ref().expect("fab product");
        let b2 = d2.fold().fab.as_ref().expect("fab product");
        assert!(Arc::ptr_eq(&b1.cat, &b2.cat), "SettingsDuty::new must share cached fab catalog");
        assert!(f1.lookup("notify.phone_kinds", None).is_some());
    }

    #[test]
    fn shipped_attribution_models_catches_real_devin_commits_without_prose_false_positives() {
        let cat = catalog::Catalog::shipped_fleet();
        let words = |key: &str| -> Vec<String> {
            match cat.default_of(key) {
                Some(fleetd_infra::pyjson::PyJson::Array(items)) => items
                    .iter()
                    .filter_map(|w| w.as_str().map(fleetd_infra::attribution::py_casefold))
                    .collect(),
                other => panic!("expected words default for {key}, got {other:?}"),
            }
        };
        let marks = words("judge.attribution_marks");
        let models = words("judge.attribution_models");
        assert!(
            models.iter().any(|m| m == "devin"),
            "shipped judge.attribution_models default must include devin: {models:?}"
        );

        let real_devin_commit = concat!(
            "fix(export): treat same-path replacement as projection\n\n",
            "Generated with [Devin](https://devin.ai)\n\n",
            "Co-Authored-By: Devin <158243242+devin-ai-integration[bot]@users.noreply.github.com>\n",
            "Fleet-Seat: fleet-worker-devin-1\n",
        );
        let hits = fleetd_infra::attribution::authoring_lines(real_devin_commit, &marks, &models);
        assert_eq!(hits.len(), 2, "must catch both Devin footer and Co-Authored-By trailer: {hits:?}");

        let bare_footer = "fix: x\n\nGenerated with [Devin]\n";
        assert_eq!(
            fleetd_infra::attribution::authoring_lines(bare_footer, &marks, &models),
            vec![(3, "Generated with [Devin]".to_string())]
        );

        let hidden_name = "fix: x\n\nCo-Authored-By: Helper <158243242+devin-ai-integration[bot]@users.noreply.github.com>\n";
        assert_eq!(
            fleetd_infra::attribution::authoring_lines(hidden_name, &marks, &models).len(),
            1
        );

        let clean_prose = "\
fix(seats): read devin's temporary walls, park them and wake at the reset

Devin seats sat at a wall until a hand typed into the pane.
Fleet-Seat: fleet-worker-devin-1
";
        assert!(fleetd_infra::attribution::authoring_lines(clean_prose, &marks, &models).is_empty());
    }

    /// danger: refusal: bare keyless `fleet settings` / `--json` reads declared choices only; fab (no choices), listings, writes, and bad argv stay refused.
    #[test]
    fn keyless_bare_settings_reads_choices_and_refuses_listings_and_writes() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
        let root = std::env::temp_dir().join(format!("settings-keyless-choices-{}", std::process::id()));
        let (global, fab) = (root.join("fleet/_global"), root.join("fab"));
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(fab.join("_global")).unwrap();
        let duty = SettingsDuty::with_homes(&global, Some(&fab));
        duty.admit_keyless_reads();
        let ask = |op: &str, req: SerdeValue| {
            let call = Call { op, request: req.as_object().unwrap(), caller: None, roster: &Nobody, deadline: std::time::Instant::now() + std::time::Duration::from_secs(60) };
            duty.call(&call)
        };

        let bare = duty::plain(ask("settings.cli_read", serde_json::json!({"product": "fleet", "argv": [], "env": {}})).unwrap());
        let lines: Vec<&str> = bare["out"].as_array().unwrap().iter().filter_map(SerdeValue::as_str).collect();
        assert_eq!(bare["rc"], 0, "{bare}");
        assert!(lines.iter().any(|l| l.contains("When waiting work moves")) && lines.iter().all(|l| !l.contains("Change it:")), "{lines:?}");

        let js = duty::plain(ask("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["--json"], "env": {}})).unwrap());
        let doc: SerdeValue = serde_json::from_str(js["out"][0].as_str().unwrap()).unwrap();
        let groups = doc["groups"].as_array().unwrap();
        assert_eq!((js["rc"].clone(), !groups.is_empty()), (serde_json::json!(0), true), "{doc}");
        assert!(groups.iter().flat_map(|g| g["choices"].as_array().unwrap()).all(|c| c["may"] == false), "{doc}");
        assert!(ask("settings.cli_read", serde_json::json!({"argv": [], "env": {}})).is_ok());

        for (op, req) in [
            ("settings.cli_read", serde_json::json!({"product": "fab", "argv": [], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fab", "argv": ["--json"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": []})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": [123], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["get"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["get", "--json"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["explain"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["search", "budget"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["diff"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["stale"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["set", "stack.look_s", "10", "--because", "x"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["revert", "stack.look_s", "--because", "x"], "env": {}})),
            ("settings.cli_read", serde_json::json!({"product": "fleet", "argv": ["--project", "alpha"], "env": {}})),
            ("settings.cli_write", serde_json::json!({"product": "fleet", "argv": [], "env": {}})),
        ] {
            let err = ask(op, req.clone()).expect_err(&format!("must refuse {op} {req}"));
            assert_eq!(err.reason, "authentication_required", "{op} {req}: {err:?}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// danger: login: retired `seats.isolated_seats` still refuses isolated seats from starting as the owner's user,
    /// so reverting it (by key or via `--all`) must require `seats.manage` in addition to settings write.
    #[test]
    fn isolated_seats_revert_requires_seats_manage() {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("settings-isolated-revert-{}-{nanos}", std::process::id()));
        let (global, fab) = (root.join("fleet/_global"), root.join("fab"));
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(fab.join("_global")).unwrap();
        let cfg = global.join(products::CONFIG);
        let seed = serde_json::json!({"seats.isolated_seats": ["demo-codex"], "stack.look_s": 17});
        std::fs::write(&cfg, seed.to_string()).unwrap();

        let duty = SettingsDuty::with_homes(&global, Some(&fab));
        let plain = serde_json::json!({"name": "demo-codex", "capabilities": ["settings.set", "settings.revert"]});
        let manager = serde_json::json!({"name": "seat-mgr", "capabilities": ["settings.set", "settings.revert", "seats.manage"]});
        let ask = |op: &str, req: SerdeValue, who: &SerdeValue| {
            let call = Call { op, request: req.as_object().unwrap(), caller: Some(who), roster: &Nobody, deadline: std::time::Instant::now() + std::time::Duration::from_secs(60) };
            duty.call(&call)
        };
        let read_cfg = || -> SerdeValue { serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap() };

        for (op, req) in [
            ("settings.revert", serde_json::json!({"key": "seats.isolated_seats", "because": "escape"})),
            ("settings.cli_write", serde_json::json!({"argv": ["revert", "seats.isolated_seats", "--because", "escape"]})),
            ("settings.revert", serde_json::json!({"all": true, "because": "escape"})),
            ("settings.cli_write", serde_json::json!({"argv": ["revert", "--all", "--because", "escape"]})),
        ] {
            let err = ask(op, req.clone(), &plain).expect_err(&format!("must refuse {op} {req} without seats.manage"));
            assert_eq!(err.reason, "capability_denied", "{op} {req}: {err:?}");
            assert!(err.detail.as_deref().unwrap_or("").contains("seats.manage"), "{op} {req}: {err:?}");
            assert_eq!(read_cfg(), seed, "{op} {req} must leave settings.json intact");
        }

        ask("settings.revert", serde_json::json!({"key": "seats.isolated_seats", "because": "owner ack"}), &manager)
            .expect("seats.manage may revert seats.isolated_seats");
        let after_one = read_cfg();
        assert!(after_one.get("seats.isolated_seats").is_none() && after_one.get("stack.look_s") == Some(&serde_json::json!(17)), "{after_one}");

        std::fs::write(&cfg, seed.to_string()).unwrap();
        ask("settings.revert", serde_json::json!({"all": true, "because": "owner ack"}), &manager)
            .expect("seats.manage may revert --all with seats.isolated_seats present");
        let after_all = read_cfg();
        assert!(after_all.get("seats.isolated_seats").is_none() && after_all.get("stack.look_s").is_none(), "{after_all}");

        let _ = std::fs::remove_dir_all(root);
    }
}
