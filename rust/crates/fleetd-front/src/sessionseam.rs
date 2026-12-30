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

/// The launch recipe is not authority. Apply the same home, confined key, seed
/// and enrollment checks as an unsigned SessionStart, then require the exact
/// seat being started. Keep no strong cycle through chat's seat readers.
pub fn bind_starts(seats: &fleetd_seats::SeatsDuty, global: &Path, session: &SessionStartSeams) {
    use fleetd_hooks::sessionstart::{Caller, KeySeat, Reading};
    let weak = Arc::downgrade(&session.0);
    let global = global.to_owned();
    seats.bind_start_join(Arc::new(move |name, start, dir| {
        let seam = SessionStartSeams(weak.upgrade().ok_or("chat unavailable")?);
        let caller = Caller::read(&start.env, &Reading {
            key_dir: Some(dir), fleet_home: global.parent(), seam: Some(&seam), authenticated: None,
        });
        let KeySeat::Enrolled(seat) = &caller.seat else { return Err("launch key not proven".into()) };
        if seat.name != name || seam.0.by_name(name).as_ref() != Some(seat) {
            return Err("launch key does not identify this seat".into());
        }
        let ask = JoinAsk {
            pane_only: true,
            ..caller.join_ask(&seam, (!start.cwd.is_empty()).then_some(start.cwd.as_str()))
        };
        seam.0.join(seat, &ask).map(|_| ())
    }));
}

impl Duty for Seam {
    fn number(&self) -> u8 { self.chat.number() }
    /// The chat duty itself: the console asks it for the shared rooms, and the trait's default would say there are none.
    fn as_any(&self) -> Option<&dyn std::any::Any> { self.chat.as_any() }
    fn ops(&self) -> &[&'static str] { self.chat.ops() }
    fn verbs(&self) -> &[&'static str] { self.chat.verbs() }
    fn writes(&self, op: &str) -> Option<Writes> { self.chat.writes(op) }
    fn stop(&self) { self.chat.stop(); }
    fn serving(&self) { self.chat.serving(); }
    fn warm(&self) -> bool { self.chat.warm() }
    fn wait_places(&self, call: &Call<'_>) -> usize { self.chat.wait_places(call) }
    fn settled(&self, token: &str, delivered: bool) { self.chat.settled(token, delivered); }
    /// What duty 9 reads of its caller's environment (whether a chat call is its seat's own run): the trait's empty default
    /// would hand it none, and every such call would read as unproven.
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] { self.chat.caller_env(request) }
    fn caller_env_filter(&self, request: &Map<String, Value>) -> fleetd_infra::duty::CallerEnv { self.chat.caller_env_filter(request) }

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
        Request { pane_only: ask.pane_only, runtime: ask.runtime.clone(), room: ask.room.clone(), room_source: ask.room_source.clone(), cwd: ask.cwd.clone() }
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
            fleetd_seats::recipe::fleet_wakes(harness, Some(&record))
        })
    }

    fn windowless(&self, seat: &str) -> bool {
        fleetd_chat::roster::register_record(self.store(), seat).is_some_and(|record| fleetd_seats::recipe::headless(&record))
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

    /// The seam is duty 9 in the front's registry, and says whether a chat call is its seat's own run (fleetd_chat::delivery::OWN_CALL).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_seam_knows_a_seats_own_chat_call() {
        let root = std::env::temp_dir().join(format!("fleetd-sessionseam-census-{}", std::process::id()));
        let (chat_dir, state_root) = (root.join("chat"), root.join("state"));
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        let chat = Arc::new(ChatDuty::new(&chat_dir, &state_root));
        let (_, duty) = seam(root.join("global"), state_root, Arc::clone(&chat));
        for (field, asks) in [("session", true), ("ring", true), ("room", false)] {
            let request = Map::from_iter([(field.to_owned(), Value::String("x".into()))]);
            assert_eq!(duty.caller_env_filter(&request).admits(fleetd_chat::delivery::OWN_CALL), asks, "{field}");
        }
        let _ = std::fs::remove_dir_all(&root);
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
        use fleetd_seats::identity::store::shared;

        let root = std::env::temp_dir().join(format!("g5-front-bind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let held = shared::at(&root).unwrap();
        let public = enrol(&held);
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

    fn enrol(held: &fleetd_seats::identity::store::shared::Shared) -> String {
        use fleetd_seats::identity::store::{write, Context as IdContext, Driver, Enrolment, Sql};
        use fleetd_infra::crypto::{hex_encode, ed25519_public_key, dregg_seed_key, SDK_KEY_PATH};
        let public = hex_encode(&ed25519_public_key(&dregg_seed_key(&[42; 64], SDK_KEY_PATH)));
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
        public
    }

    #[test]
    fn a_fresh_start_joins_once_and_an_unread_ask_rings() {
        use fleetd_infra::duty::{Roster, WORDS_OP};
        use fleetd_seats::{host::{PaneHost, Pane, Start, Draft, HostError}, identity::store::shared, record, SeatsDuty};
        use serde_json::json;
        use std::{fs, os::unix::fs::OpenOptionsExt, sync::Mutex, time::{Instant, Duration}};
        struct Toy(Mutex<Vec<String>>);
        impl PaneHost for Toy {
            fn name(&self) -> &str { "orca" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
            fn start(&self, _: &Start) -> Result<String, HostError> { Ok("term_1".into()) }
            fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
            fn stop(&self, _: &str) -> Result<(), HostError> { panic!() }
            fn draft(&self, _: &str) -> Option<Draft> { None }
            fn send(&self, _: &str, _: &str, _: bool) -> Result<(), HostError> { panic!() }
        }
        impl Roster for Toy { fn known(&self, _: &str) -> Option<bool> { Some(false) } }
        impl fleetd_chat::deafwake::Seams for Toy {
            fn type_wake(&self, seat: &str, text: &str) -> fleetd_seats::duty::TypeAs {
                assert_eq!(seat, "seat-a");
                self.0.lock().unwrap().push(text.into());
                fleetd_seats::duty::TypeAs::Sent("typed".into())
            }
            fn lead(&self, _: &str) -> Option<String> { None }
            fn post(&self, _: &str, _: &str) -> Result<bool, String> { Ok(true) }
        }
        let user = std::env::temp_dir().join(format!("g5-roster-{}-{}", std::process::id(), fleetd_chat::store::now_ts()));
        fs::create_dir(&user).unwrap();
        let global = user.join(".fleet/_global");
        let root = global.join("fleetd-front");
        let chat_dir = root.join("chat");
        for dir in [global.join("keys"), global.join("cultures/plain"), root.join("seats"), root.join("run"), chat_dir.join("dm"), user.join("proc"), user.join("wt")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(global.join("cultures/plain/rules.md"), "# plain").unwrap();
        fs::write(global.join("settings.json"), json!({"fleet.culture":"plain", "ram.work_tmp":"", "seats.key_dir":"keys"}).to_string()).unwrap();
        fs::write(root.join("settings.json"), json!({"chat.reach_s":300, "custody.any_project_seats":["seat-a","bob"]}).to_string()).unwrap();
        fs::write(root.join("domain.json"), r#"{"domain_id":"toy"}"#).unwrap();
        let held = shared::at(&root).unwrap();
        let public = enrol(&held);
        let key = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(global.join("keys/seat-a.json")).unwrap();
        serde_json::to_writer(key, &json!({"seed_hex":fleetd_infra::crypto::hex_encode(&[42;64]), "public_key_hex":public})).unwrap();
        let config = global.join("seats/seat-a/devin-cli/config");
        fs::create_dir_all(&config).unwrap();
        let mut rec = json!({"v":2,"seat":"seat-a","harness":"vendor-cli","family":"vendor-devin-a","config_home":config,
            "agent_cmd":format!("env XDG_CONFIG_HOME={} devin --config {}/config.json --permission-mode dangerous", config.display(), config.display()),
            "pane_host":"orca","worktree":user.join("wt")});
        let register = record::Register::new(root.join("seats"), global.join("seats")).with_global_dir(global.clone());
        record::put_map(&register, "seat-a", rec.as_object_mut().unwrap()).unwrap();
        let mut seats = SeatsDuty::new(&global, &root, Some(chat_dir.clone()))
            .with_runtime(user.join("proc"), Arc::new(|_| Default::default()), Arc::new(|| Ok(vec![])))
            .with_pane_host(Arc::new(|_| Ok(Box::new(Toy(Mutex::default())))));
        seats.timings.start_confirm_s = Some(0.0);
        seats.timings.blocking_prompt_watch_s = Some(0.0);
        let chat = Arc::new(ChatDuty::new(&chat_dir, &root));
        let (session, _signed) = seam(global.clone(), root.clone(), chat.clone());
        bind_starts(&seats, &global, &session);
        let alarm = Toy(Mutex::default());
        let start = |name: &str| {
            let req = json!({"op":WORDS_OP,"words":["seat","start",name,"--no-first-turn"]});
            let caller = json!({"name":"lead","capabilities":["seats.manage"]});
            seats.call(&Call { op:WORDS_OP, request:req.as_object().unwrap(), caller:Some(&caller), roster:&alarm,
                deadline:Instant::now()+Duration::from_secs(60) }).unwrap()
        };
        assert!(session.0.roster().is_empty());
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        record::archive_mark(&global, "seat-a", "retired", "lead", "owner", now()).unwrap();
        assert_eq!(start("seat-a")["rc"], 1);
        assert!(session.0.roster().is_empty());
        record::archive_end(&global, "seat-a", "lead", "owner", None, now()).unwrap();
        // A valid enrolled key at the wrong seat's path proves neither a join for
        // that seat nor permission to join on the holder's behalf.
        rec["seat"] = json!("seat-b");
        record::put_map(&register, "seat-b", rec.as_object_mut().unwrap()).unwrap();
        fs::copy(global.join("keys/seat-a.json"), global.join("keys/seat-b.json")).unwrap();
        let wrong = start("seat-b");
        assert_eq!(wrong["rc"], 0, "{wrong}");
        assert!(wrong["lines"].to_string().contains("does not identify this seat"), "{wrong}");
        assert!(session.0.roster().is_empty());
        // The ask can be waiting before the pane exists. Joining must not count it as read.
        let now = now();
        chat.sweep_reach(now, &alarm).unwrap();
        let mut row = fleetd_chat::types::ChatRow::new(fleetd_chat::store::now_ts(), "bob", "@seat-a [ACT] fresh-unread");
        row.id = Some("ff2200000002".into());
        row.to = Some(vec!["seat-a".into()]);
        fleetd_chat::store::sign_row(&mut row, &[74;32]).unwrap();
        chat.store().append_row("main", &row).unwrap();
        let ans = start("seat-a");
        assert_eq!(ans["rc"], 0, "{ans}");
        let rows = session.0.roster();
        assert_eq!(rows.len(), 1, "{ans}");
        assert_eq!(rows["seat-a"]["sessions"].as_array().unwrap().len(), 1);
        assert!(rows["seat-a"].get("last_seen").is_none(), "a pane start is not a presence beat");
        for session in [None, rows["seat-a"]["session"].as_str()] {
            let (cursor, fault) = fleetd_chat::cursor::checked(chat.store(), "main", "seat-a", session, false);
            assert!(fault.is_none() && cursor.is_none(), "a pane start must not baseline pending mentions");
        }
        chat.sweep_reach(now + 400., &alarm).unwrap();
        chat.sweep_reach(now + 500., &alarm).unwrap();
        let typed = alarm.0.lock().unwrap();
        assert_eq!(typed.len(), 1);
        assert!(typed[0].contains("fresh-unread"));
        drop(typed);
        let again = start("seat-a");
        assert_eq!(again["rc"], 0, "{again}");
        assert!(!again["lines"].to_string().contains("chat join failed"), "{again}");
        let repeated = session.0.roster();
        assert_eq!(repeated.len(), 1);
        assert_eq!(repeated["seat-a"]["sessions"], rows["seat-a"]["sessions"]);
        fs::remove_dir_all(user).unwrap();
    }

    #[test]
    fn a_recovered_opening_joins_through_the_real_seam_even_without_cwd() {
        use fleetd_seats::{census::{Census, Kind, Row}, identity::store::shared, record, SeatsDuty};
        use serde_json::json;
        use std::{fs, os::unix::fs::OpenOptionsExt};

        let user = std::env::temp_dir().join(format!("g5-opening-join-{}-{}", std::process::id(), fleetd_chat::store::now_ts()));
        fs::create_dir(&user).unwrap();
        let global = user.join(".fleet/_global");
        let root = global.join("fleetd-front");
        let chat_dir = root.join("chat");
        let pid = 2444_i32;
        for dir in [global.join("keys"), global.join("cultures/plain"), root.join("seats"), root.join("run"), chat_dir.join("dm"), user.join("proc").join(pid.to_string())] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(global.join("cultures/plain/rules.md"), "# plain").unwrap();
        fs::write(global.join("settings.json"), json!({"fleet.culture":"plain", "ram.work_tmp":"", "seats.key_dir":"keys"}).to_string()).unwrap();
        fs::write(root.join("settings.json"), json!({"chat.reach_s":300}).to_string()).unwrap();
        fs::write(root.join("domain.json"), r#"{"domain_id":"toy"}"#).unwrap();
        let held = shared::at(&root).unwrap();
        let public = enrol(&held);
        let key = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(global.join("keys/seat-a.json")).unwrap();
        serde_json::to_writer(key, &json!({"seed_hex":fleetd_infra::crypto::hex_encode(&[42;64]), "public_key_hex":public})).unwrap();

        let mut rec = json!({
            "v": 2, "seat": "seat-a", "harness": "vendor-cli", "cli": "devin",
            "family": "vendor-devin-a", "model": "devin-pro", "pane_host": "orca"
        });
        let register = record::Register::new(root.join("seats"), global.join("seats")).with_global_dir(global.clone());
        record::put_map(&register, "seat-a", rec.as_object_mut().unwrap()).unwrap();

        fs::write(user.join("proc").join(pid.to_string()).join("stat"), format!("{pid} (devin) S 1 {}70 0 0", "0 ".repeat(17))).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let intent = json!({
            "seat": "seat-a",
            "args": ["seat-a", "--now"],
            "how": "now",
            "by": "lead",
            "at": "2026-12-30T14:00:00Z",
            "resident": {"pid": 2_147_480_000_i64, "born": 1},
            "opening": {"at": now, "session": "sess-recovered", "before": [], "carried": false, "typed_turn": null, "release_commit": null}
        });
        fs::write(root.join("seats/seat-a.1.relaunch.pending"), intent.to_string()).unwrap();

        let mut seats = SeatsDuty::new(&global, &root, Some(chat_dir.clone()))
            .with_runtime(user.join("proc"), Arc::new(move |_| {
                let mut c = Census::default();
                c.rows.push(Row {
                    pid, ppid: 1, starttime: 70, comm: "devin".into(), kind: Kind::Vendor, cli: "vendor",
                    seat: Some("seat-a".into()), home: None, session: None, session_via: None, attribution: "env",
                    family_env: None, session_shared: false, harness_pid: None, cwd: None,
                    pane: Some("pane-new".into()), leader: Some(pid), parent_pid: None, headless: false, child: false,
                });
                c.by_seat.insert("seat-a".into(), vec![pid]);
                c
            }), Arc::new(|| Ok(vec![])));
        seats.timings.blocking_prompt_watch_s = Some(0.0);
        let chat = Arc::new(ChatDuty::new(&chat_dir, &root));
        let (session, _signed) = seam(global.clone(), root.clone(), chat);
        bind_starts(&seats, &global, &session);

        let said = seats.lost_relaunches_as_kernel();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("its new window had opened (handle=pane-new, pid 2444)"), "{said:?}");
        assert!(!said[0].contains("chat join failed"), "{said:?}");
        let rows = session.0.roster();
        assert_eq!(rows.len(), 1, "{said:?}");
        let rt = rows["seat-a"]["runtime"].as_object().unwrap();
        assert_eq!(rt.get("backend").and_then(Value::as_str), Some("vendor-cli"), "{rt:?}");
        assert_eq!(rt.get("agent_harness").and_then(Value::as_str), Some("devin"), "{rt:?}");
        assert_eq!(rt.get("family").and_then(Value::as_str), Some("vendor-devin-a"), "{rt:?}");
        assert_eq!(rt.get("model").and_then(Value::as_str), Some("devin-pro"), "{rt:?}");
        assert!(rows["seat-a"].get("cwd").is_none(), "{rows:?}");
        assert!(rows["seat-a"].get("last_seen").is_none(), "a recovered pane join is not a presence beat");
        fs::remove_dir_all(user).unwrap();
    }
}
