//! Duty 6's SessionStart seam, served by duty 9's native join over the front's identity store
//! (`fleetd_hooks::sessionstart`). The front owns the identities, the domain and both duties, so it is the one place that
//! joins them: a key the caller's file proves is resolved here to its enrolled seat, and the join it asks for is
//! duty 9's (`fleetd_chat::nativejoin`).

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use fleetd_chat::beacons;
use fleetd_chat::nativejoin::{self, Context, Request, WaitAuthority};
use fleetd_chat::store::ChatStore;
use fleetd_chat::ChatDuty;
use fleetd_hooks::{EnrolledSeat, JoinAsk, Joined, SessionStartSeam, SessionStartSeams};
use fleetd_infra::duty::{Call, Duty, Refusal, Writes};
use fleetd_seats::census::{self, ProcFs, RealProc};
use serde_json::{Map, Value};

use crate::auth::{Identities, Identity};
use fleetd_infra::json::truthy;

struct Seam {
    global: PathBuf,
    state_root: PathBuf,
    /// The front's identities and its domain record's path, opened at the first SessionStart that names a key: a start
    /// of the front reads its own records once (the server's), never again for this seam.
    held: OnceLock<Held>,
    chat: Arc<ChatDuty>,
    resume_receipt_global: Option<PathBuf>,
}

struct Held {
    identities: Identities,
    /// The front's domain record, read for its id at each join (the front mints it at start).
    domain_file: PathBuf,
}

/// One identity/domain seam for the SessionStart writer and the signed chat duty on the same wake plane.
pub fn seam(global: PathBuf, state_root: PathBuf, chat: Arc<ChatDuty>) -> (SessionStartSeams, Arc<dyn Duty>) {
    let named_home = ["FLEET_HOME", "MELD_HOME"].into_iter().filter_map(std::env::var_os)
        .find(|p| !p.is_empty()).map(PathBuf::from);
    let resume_receipt_global = receipt_global(&global, named_home.as_deref());
    let seam = Arc::new(Seam { global, state_root, held: OnceLock::new(), chat, resume_receipt_global });
    (SessionStartSeams(seam.clone()), seam)
}

impl Duty for Seam {
    fn number(&self) -> u8 { self.chat.number() }
    fn ops(&self) -> &[&'static str] { self.chat.ops() }
    fn verbs(&self) -> &[&'static str] { self.chat.verbs() }
    fn writes(&self, op: &str) -> Option<Writes> { self.chat.writes(op) }
    fn stop(&self) { self.chat.stop(); }
    fn serving(&self) { self.chat.serving(); }
    fn warm(&self) -> bool { self.chat.warm() }
    fn settled(&self, token: &str, delivered: bool) { self.chat.settled(token, delivered); }
    /// What duty 9 reads of its caller's environment (whether a chat call is its seat's own run): the trait's empty default
    /// would hand it none, and every such call would read as unproven.
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] { self.chat.caller_env(request) }
    fn caller_env_filter(&self, request: &Map<String, Value>) -> fleetd_infra::duty::CallerEnv { self.chat.caller_env_filter(request) }
    /// Duty 9's own readings (the rooms held parsed, the row-index parses, the wait plane, the publisher, the beacons).
    #[cfg(unix)]
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> { self.chat.census() }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.op != "chat.wait" || call.request.get("follow") == Some(&Value::Bool(true)) {
            return self.chat.call(call);
        }
        let Some(id) = call.caller.and_then(|row| serde_json::from_value::<Identity>(row.clone()).ok()) else {
            return self.chat.call(call);
        };
        let Some(seat) = enrolled(&id) else { return self.chat.call(call) };
        let still_current = || self.by_key(&id.public_key_hex).as_ref() == Some(&seat);
        self.chat.wait_with_authority(call, Some(WaitAuthority {
            context: &self.context(&seat), native_joined: id.native_joined, still_current: &still_current,
        }))
    }
}

fn receipt_global(global: &Path, named_home: Option<&Path>) -> Option<PathBuf> {
    // A routed global names the estate. An opaque service root does not: only an explicit
    // daemon fleet home can supply that binding, never HOME, FAB_HOME or a caller override.
    let fleet_home = crate::listen::home_from_global(global).or(named_home)?;
    if !fleet_home.is_absolute() || fleet_home.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    Some(fleet_home.parent()?.join(".fab/_global"))
}

/// An identity as the join's context: its name, and each provenance member the store holds.
fn enrolled(id: &Identity) -> Option<EnrolledSeat> {
    let name = id.name.clone().filter(|n| !n.is_empty())?;
    id.seat_id.as_deref().filter(|s| !s.is_empty())?;
    let text = |v: &Option<String>| v.clone().map_or(Value::Null, Value::String);
    let mut provenance = Map::new();
    provenance.insert("public_key_hex".into(), Value::String(id.public_key_hex.clone()));
    provenance.insert("project_id".into(), text(&id.project_id));
    provenance.insert("repo_id".into(), text(&id.repo_id));
    provenance.insert("principal_id".into(), Value::String(id.principal_id.clone()));
    provenance.insert("seat_id".into(), text(&id.seat_id));
    provenance.insert("session_id".into(), text(&id.session_id));
    provenance.insert("incarnation_id".into(), text(&id.incarnation_id));
    Some(EnrolledSeat { name, provenance })
}

impl Seam {
    fn held(&self) -> &Held {
        self.held.get_or_init(|| {
            let settings = crate::settings::Settings::load(&self.global).unwrap_or_else(|_| crate::settings::Settings::defaults());
            Held {
                identities: Identities::at(&self.state_root, &self.global),
                domain_file: self.state_root.join(&settings.domain_file),
            }
        })
    }

    fn store(&self) -> &ChatStore {
        self.chat.store()
    }

    /// The join's context: the seat's provenance and this front's domain id (empty when the record does not read, which
    /// the join refuses as UNKNOWN provenance).
    fn context(&self, seat: &EnrolledSeat) -> Context {
        let domain_id = fleetd_infra::fs::read_regular(&self.held().domain_file)
            .ok()
            .and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())
            .and_then(|d| d.get("domain_id").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        Context { name: seat.name.clone(), provenance: seat.provenance.clone(), domain_id }
    }

    fn bind(&self, seat: &EnrolledSeat) -> Result<(), String> {
        let key = seat.provenance.get("public_key_hex").and_then(Value::as_str).unwrap_or_default();
        let store = fleetd_seats::identity::store::shared::at(&self.state_root).map_err(|e| format!("identity bind: {}", e.text()))?;
        let limits = *store.limits();
        store
            .write(|s| fleetd_seats::identity::store::bind::bind_native(s, key, &limits))
            .map(|_| ())
            .map_err(|e| format!("identity bind: {}", e.text()))
    }

    fn request(ask: &JoinAsk) -> Request {
        Request { runtime: ask.runtime.clone(), room: ask.room.clone(), room_source: ask.room_source.clone(), cwd: ask.cwd.clone() }
    }

    fn answer(joined: nativejoin::Joined) -> Joined {
        Joined { seat: joined.seat, room: joined.room }
    }
}

impl SessionStartSeam for Seam {
    fn by_key(&self, public_key_hex: &str) -> Option<EnrolledSeat> {
        self.held().identities.by_key(public_key_hex).as_deref().and_then(enrolled)
    }

    fn by_name(&self, name: &str) -> Option<EnrolledSeat> {
        self.held().identities.by_name(name).as_deref().and_then(enrolled)
    }

    fn plan(&self, seat: &EnrolledSeat, ask: &JoinAsk) -> Result<Joined, String> {
        let held = |key: &str| self.held().identities.by_key(key).is_some();
        nativejoin::plan(self.store(), &self.context(seat), &Self::request(ask), &held).map(Self::answer)
    }

    fn join(&self, seat: &EnrolledSeat, ask: &JoinAsk) -> Result<Joined, String> {
        let held = |key: &str| self.held().identities.by_key(key).is_some();
        nativejoin::join(self.store(), &self.context(seat), &Self::request(ask), &held, &|| self.bind(seat)).map(Self::answer)
    }

    fn room_of(&self, cwd: &str) -> Option<String> {
        fleetd_chat::readop::room_of(&self.store().global_dir, cwd)
    }

    fn roster(&self) -> Map<String, Value> {
        let (rows, _failed) = fleetd_chat::roster::roster_checked(self.store());
        rows
    }

    fn pane_woken(&self, seat: &str) -> bool {
        fleetd_chat::roster::register_record(self.store(), seat).is_some_and(|record| {
            let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
            fleetd_seats::recipe::hookless(harness, Some(&record))
        })
    }

    fn arm_names(&self, seat: &str) -> Vec<String> {
        fleetd_chat::roster::register_record(self.store(), seat).map(|record| fleetd_seats::recipe::arm_names(&record)).unwrap_or_default()
    }

    fn covering(&self, seat: &str, session: &str) -> Option<String> {
        if self.chat.parked(seat) {
            return Some("a wait parked on fleetd".into());
        }
        let store = self.store();
        let settings = store.settings();
        let proc = RealProc::default();
        let now = fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let where_ = beacons::registry_dir(&store.global_dir);
        let (mut rows, _blind) = beacons::entries(&where_, seat, now, &proc.root, &settings);
        rows.sort_by_key(|r| r.pid);
        rows.iter().filter_map(|r| beacons::row_body(&where_, r)).find_map(|row| {
            let spec = row.get("waiter").and_then(Value::as_object);
            let flag = |k: &str| spec.and_then(|s| s.get(k)).is_some_and(truthy);
            let pid = row.get("pid").and_then(Value::as_u64)?;
            let waiting = row.get("session").and_then(Value::as_str) == Some(session)
                && !row.get("phase").and_then(Value::as_str).is_some_and(|p| beacons::NOT_WAITING.contains(&p))
                && row.get("ended").is_none_or(Value::is_null)
                && !flag("any")
                && beacons::alive(&row, &proc.root);
            let pid32 = i32::try_from(pid).ok()?;
            let session_of = proc.stat(pid32).ok().flatten().map(|s| s.session)?;
            (waiting && census::waiter_wakes(&proc, pid32, flag("follow"), session_of)).then(|| format!("waiter pid {pid}"))
        })
    }

    fn chat_dir(&self) -> PathBuf {
        self.store().chat_dir.clone()
    }

    fn resume_receipt_global(&self) -> Option<&Path> {
        self.resume_receipt_global.as_deref()
    }
}

/// Python's truth of a JSON value.
#[cfg(test)]
mod tests {
    use super::*;

    /// The seam is duty 9 in the front's registry: every reading the chat duty reports, the census reads through it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_seam_reports_duty_9s_census() {
        let root = std::env::temp_dir().join(format!("fleetd-sessionseam-census-{}", std::process::id()));
        let (chat_dir, state_root) = (root.join("chat"), root.join("state"));
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        let chat = Arc::new(ChatDuty::new(&chat_dir, &state_root));
        let owners = |r: Vec<fleetd_infra::heap::Reading>| r.into_iter().map(|r| r.owner).collect::<Vec<_>>();
        let inner = owners(chat.census());
        let (_, duty) = seam(root.join("global"), state_root, Arc::clone(&chat));
        let outer = owners(duty.census());
        // Asked through the seam too: whether a chat call is its seat's own run (fleetd_chat::delivery::OWN_CALL).
        for (field, asks) in [("session", true), ("ring", true), ("room", false)] {
            let request = Map::from_iter([(field.to_owned(), Value::String("x".into()))]);
            assert_eq!(duty.caller_env_filter(&request).admits(fleetd_chat::delivery::OWN_CALL), asks, "{field}");
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(inner.iter().any(|o| o == "chat.rows.hold"), "{inner:?}");
        assert_eq!(outer, inner);
    }

    #[test]
    fn resume_receipts_follow_the_bound_estate_not_an_opaque_root() {
        let expected = PathBuf::from("/fixture/user/.fab/_global");
        for global in ["/fixture/user/nondefault/_global", "/fixture/user/nondefault/_global/fleetd-front"] {
            assert_eq!(receipt_global(Path::new(global), None), Some(expected.clone()));
        }
        let isolated = Path::new("/fixture/opaque/state/front");
        assert_eq!(receipt_global(isolated, Some(Path::new("/fixture/user/nondefault"))), Some(expected));
        assert_eq!(receipt_global(isolated, None), None);
        assert_eq!(receipt_global(isolated, Some(Path::new("relative/estate"))), None);
    }

    /// The front holds its own identity store open for its life (`shared::at`, as its proof check does); a native join's
    /// bind lands in that store, through that opening, and the store then reads the identity native.
    #[test]
    fn the_native_bind_lands_in_the_store_the_front_holds_open() {
        use fleetd_seats::identity::store::{shared, write, Context as IdContext, Driver, Enrolment, Sql};

        let root = std::env::temp_dir().join(format!("g5-front-bind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let held = shared::at(&root).unwrap();
        let public = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_public_key(b"fleet-front-native-bind-fixture!"));
        held.write(|s| {
            s.driver.execute_in_tx(&mut |tx| {
                tx.execute("INSERT INTO teams VALUES (?)", &[Sql::Text("team".into())])?;
                tx.execute("INSERT INTO projects VALUES (?,?)", &[Sql::Text("proj".into()), Sql::Text("team".into())])?;
                tx.execute("INSERT INTO principals VALUES (?)", &[Sql::Text("p-admin".into())])?;
                let admin = IdContext {
                    principal_id: "p-admin".into(),
                    project_id: "proj".into(),
                    repo_id: None,
                    session_id: "s-admin".into(),
                    capabilities: vec!["identity.add".into()],
                    seat_id: None,
                    incarnation_id: None,
                    team_id: Some("team".into()),
                    name: None,
                    public_key_hex: None,
                };
                let wanted = vec!["identity.bind".to_owned()];
                let enrolment = Enrolment { kind: "seat", name: "seat-a", public_key: &public, wanted: &wanted, role: Some("seat") };
                write::enrol(tx, &admin, &enrolment).map(|_| ())
            })
        })
        .unwrap();
        let chat = Arc::new(ChatDuty::new(&root.join("chat"), &root));
        let seam = Seam { global: root.join("global"), state_root: root.clone(), held: OnceLock::new(), chat, resume_receipt_global: None };
        let mut provenance = Map::new();
        provenance.insert("public_key_hex".into(), Value::String(public.clone()));
        let seat = EnrolledSeat { name: "seat-a".into(), provenance };
        assert_eq!(seam.bind(&seat), Ok(()));
        let native = |held: &shared::Shared| {
            held.read(|s| s.identities()).unwrap().into_iter().find(|r| r[0].as_text() == Some(public.as_str())).unwrap()[9].as_int()
        };
        assert_eq!(native(&held), Some(1), "the store the front holds reads the identity native");
        assert_eq!(seam.bind(&seat), Ok(()), "a second join binds nothing and is not refused");
        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }
}
