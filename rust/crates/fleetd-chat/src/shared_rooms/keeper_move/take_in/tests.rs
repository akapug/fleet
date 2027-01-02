use super::*;

const OLD: &str = "https://keeper.invalid";
const NEW: &str = "https://site.invalid";
const GARDEN_ROOM: &str = "cHJvajphZGEvZ2FyZGVu.chan_0032649ec32958b880a6";
const SEED: [u8; 32] = [37; 32];

struct Fixture { root: PathBuf, store: ChatStore }
impl Fixture {
    fn new(rows: usize) -> Self {
        let root = std::env::temp_dir().join(format!("fleet-move-fixture-{}-{}", std::process::id(), fresh_hex(8)));
        let home = root.join("keeper");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(root.join("site")).unwrap();
        let store = ChatStore::new(home.join("chat"), &home);
        store.ensure_dirs().unwrap();
        fs::write(home.join("settings.json"), r#"{"chat.shared_rooms":["alpha=acme"]}"#).unwrap();
        let f = Self { root, store };
        let home = f.cold();
        for n in 0..rows { assert!(matches!(f.post(&home, &format!("row-{n}")), Ok(Reply::New(_)))); }
        f
    }

    fn cold(&self) -> SharedRooms {
        SharedRooms { store: self.store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) }
    }

    fn site(&self) -> Site { Site { path: self.root.join("site/receipt.json"), ..Site::default() } }

    fn with_poll(&self, machine: &str) -> Arc<SharedRooms> {
        let home = Arc::new(self.cold());
        let shared = fleets::Shared::new(home.clone(), &self.store.global_dir);
        let peer = shared.fleet("fixture").unwrap().unwrap();
        assert!(shared.move_poll(&peer, Some(&format!("1 {machine}"))).unwrap().is_none());
        home
    }

    fn name_agent(&self, fleet: &str, id: &str) {
        let agent = Agent { id: id.into(), name: id.into(), fleet_id: fleet.into(), runs_on: Some(fleet.into()), paid_by: None, reads_answers: false, visit: None };
        let request = Request { caller: fleets::owner("Fixture owner".into()), now: now_ms(), fresh: fresh_hex(8),
            op: Op::Agents(OwnAgents { fleet_id: fleet.into(), list: vec![agent], more: false, strict: true, reason: "fixture membership".into() }) };
        assert!(matches!(self.cold().ask("acme", &request).unwrap(), Reply::New(_)));
    }

    fn run(&self, home: &SharedRooms, action: MoveAction, site: &mut Site) -> Result<MoveOutcome> {
        home.move_room("acme", OLD, NEW, action, &fleets::owner("Fixture owner".into()), &self.store.global_dir, &SEED, site)
    }

    fn post(&self, home: &SharedRooms, word: &str) -> Result<Reply> {
        self.say(home, word, fleets::owner("Fixture owner".into()))
    }

    fn say(&self, home: &SharedRooms, word: &str, caller: Caller) -> Result<Reply> {
        home.ask("acme", &Request { caller, now: now_ms(), fresh: fresh_hex(8), op: Op::Post { room: "alpha".into(), request_id: word.into(), mark: None,
            post: Post::Message { body: word.into(), mentions: vec![], reply_to: None, thread: false, attachments: vec![], meld: None, from: Speaker::default() } } })
    }

    fn closed(&self, why: &str) {
        let reader = self.cold();
        assert!(reader.shut("acme").unwrap().contains(why));
        let snapshot = fs::read(reader.state_file("acme")).unwrap();
        assert!(newer_files(&snapshot, "/project/core").is_some());
        let path = reader.room_file("acme", "alpha");
        let before = fs::read(&path).unwrap();
        assert!(!matches!(self.post(&reader, "not here"), Ok(Reply::New(_))));
        let peer = Caller { id: "peer".into(), name: "peer".into(), sort: Sort::Fleet, by: By::Key, via: Via::Fleet, caller: Some("peer".into()), visit: None };
        assert!(!matches!(self.say(&reader, "not from peer", peer), Ok(Reply::New(_))));
        assert_eq!(fs::read(path).unwrap(), before);
    }
}
impl Drop for Fixture { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }

#[derive(Default, Serialize, Deserialize)]
struct SiteDisk {
    id: Option<String>,
    parts: BTreeMap<usize, Value>,
    receipt: Option<Value>,
    followers: Vec<Value>,
    given_up: bool,
    backed: bool,
}

#[derive(Default)]
struct Site {
    path: PathBuf,
    lose_after: Option<usize>,
    fail_before: Option<usize>,
    no_fence: bool,
    lose_fence: bool,
    mismatch: Option<&'static str>,
    taken: bool,
    needs_press: bool,
    fail_word: bool,
    look_ids: Vec<String>,
    sent: Vec<usize>,
    owner_is: Option<Value>,
    back_requests: usize,
    cut_after_save: usize,
    receipt_reads: usize,
    expected_final_body: Option<String>,
}

impl Site {
    fn disk(&self) -> SiteDisk {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => SiteDisk::default(),
            Err(why) => panic!("{why}"),
        }
    }

    fn save(&self, disk: &SiteDisk) { replace(&self.path, &serde_json::to_vec(disk).unwrap()).unwrap(); }

    fn body(request: &SignedTakeIn) -> Value {
        assert_eq!(request.origin, NEW);
        let key = crypto::ed25519_public_key(&SEED);
        assert_eq!(request.key, crypto::hex_encode(&key));
        let sig = crypto::hex_decode_lower(&request.signature).unwrap().try_into().unwrap();
        let words = format!("fleet-take-in/1\n{NEW}\nPOST\n{}\n{}\n{}", request.path, request.time, crypto::sha256_hex(request.body.as_bytes()));
        assert!(crypto::ed25519_verify(&key, words.as_bytes(), &sig));
        serde_json::from_str(&request.body).unwrap()
    }

    fn final_answer(&self, mut receipt: Value) -> Value {
        if let Some(field) = self.mismatch { receipt[field] = json!("not the site's durable answer"); }
        json!({"ok":true,"done":true,"receipt":receipt})
    }

    fn response(&mut self, body: &Value) -> Result<Value> {
        let id = body["move"].as_str().unwrap();
        let mut disk = self.disk();
        if disk.id.as_deref().is_some_and(|was| was != id) { return Err(rejected("different move")); }
        if body["receipt"] == true {
            self.receipt_reads += 1;
            return Ok(disk.receipt.map_or(json!({"ok":true,"done":false,"receipt":null}), |r| self.final_answer(r)));
        }
        if body["give_up"] == true {
            if disk.receipt.is_some() { return Err(rejected("already completed")); }
            disk.id = Some(id.into());
            disk.given_up = true;
            disk.parts.clear();
            self.save(&disk);
            if self.lose_fence { return Err(rejected("lost give-up answer")); }
            return Ok(if self.no_fence { json!({"ok":true,"done":false}) } else { json!({"ok":true,"move":id,"given_up":true}) });
        }
        if body["back"] == true {
            self.back_requests += 1;
            let receipt = disk.receipt.as_ref().ok_or_else(refuse)?;
            assert_eq!(body, &json!({"move":id,"back":true,"hash":receipt["hash"],"rows":receipt["rows"]}));
            if self.no_fence { return Err(rejected("The room has changed since the move. Keep using it there.")); }
            disk.backed = true;
            self.save(&disk);
            if self.lose_fence { return Err(rejected("lost back answer")); }
            let mut proof = json!({"move":id,"hash":receipt["hash"],"rows":receipt["rows"],"at":123});
            if let Some(field) = self.mismatch { proof[field] = Value::Null; }
            return Ok(json!({"ok":true,"move":id,"back":proof}));
        }
        if disk.given_up || disk.backed { return Err(rejected("this move was fenced")); }
        assert!(body.get("grants_at").is_none());
        assert!(body.get("notices").is_none());
        let part = body["part"].as_u64().unwrap() as usize;
        let of = body["of"].as_u64().unwrap() as usize;
        self.sent.push(part);
        if self.fail_before == Some(part) { return Err(rejected("request did not arrive")); }
        assert!(!body.as_object().unwrap().contains_key("ids"));
        let file = body["file"].clone();
        assert!(!file.as_object().unwrap().contains_key("ids"));
        assert!(!body.as_object().unwrap().contains_key("owner_is"));
        assert!(!file.as_object().unwrap().contains_key("owner_is"));
        if let Some(was) = disk.parts.get(&part) { assert_eq!(was, &file); }
        else { assert_eq!(part, disk.parts.len() + 1); }
        disk.parts.insert(part, file);
        disk.id = Some(id.into());
        if part != of { assert!(body.get("followers").is_none()); }
        if part == of {
            // These fixture parts contain only ordinary keys and integral numbers;
            // use plain serialization independently of the keeper's wire formatter.
            let hashes = disk.parts.values().map(|f| crypto::sha256_hex(&serde_json::to_vec(f).unwrap())).collect::<Vec<_>>();
            let rows: usize = disk.parts.values().map(|f| f["messages"].as_array().map_or(0, Vec::len)).sum();
            disk.followers = body["followers"].as_array().unwrap().clone();
            let mut receipt = json!({"move":id,"hash":crypto::sha256_hex(hashes.join("\n").as_bytes()),"rows":rows,"ids":{"alpha":GARDEN_ROOM}});
            if let Some(owner) = &self.owner_is {
                receipt["owner_is"] = owner.clone();
                receipt["ids"][fleets::OWNER] = json!(format!("guest:fleet/{}/{}", crypto::hex_encode(&crypto::ed25519_public_key(&SEED)), fleets::OWNER));
            }
            disk.receipt = Some(receipt);
        }
        self.save(&disk);
        sender_cut_wait(self.cut_after_save, part);
        if self.lose_after == Some(part) { return Err(rejected("part committed but answer lost")); }
        Ok(disk.receipt.map_or(json!({"ok":true,"move":id,"done":false}), |r| self.final_answer(r)))
    }
}

impl MoveSite for Site {
    fn look(&mut self, origin: &str, inventory: &MoveInventory, move_id: &str, sign: &dyn Fn(&str) -> Result<SignedTakeIn>) -> Result<MoveLook> {
        assert_eq!(origin, NEW);
        assert_eq!(inventory.rooms, ["alpha"]);
        let request = sign("proj:ada/garden")?;
        assert!(sign("../other").is_err());
        assert_eq!(request.path, "/v1/take-in/proj%3Aada%2Fgarden");
        let names: BTreeSet<_> = inventory.agents.iter().collect();
        assert_eq!(Self::body(&request), json!({"move":move_id,"look":true,"names":names}));
        self.look_ids.push(move_id.into());
        Ok(MoveLook { needs_press: self.needs_press, project: "proj:ada/garden".into(), taken_agents: if self.taken { vec!["borrowed".into()] } else { vec![] } })
    }
    fn authorization(&mut self, request: &SignedTakeIn) -> Result<MoveAuthorization> {
        assert_eq!(request.path, "/auth/take-in/word");
        assert_eq!(Self::body(request), json!({"project":"proj:ada/garden"}));
        if self.fail_word { return Err(refuse()); }
        Ok(if self.needs_press { MoveAuthorization::AwaitingPress { word: format!("{}.{}", now_ms() + 60_000, "a".repeat(64)) } } else { MoveAuthorization::TicketConfirmed })
    }
    fn request(&mut self, request: &SignedTakeIn) -> Result<Value> {
        assert_eq!(request.path, "/v1/take-in/proj%3Aada%2Fgarden");
        let body = Self::body(request);
        if body.get("part").is_some() && body["part"] == body["of"] {
            if let Some(expected) = &self.expected_final_body { assert_eq!(&request.body, expected); }
        }
        self.response(&body)
    }
}

#[test]
fn keeper_route_requires_two_offline_homes_and_both_project_ids() {
    assert!(valid_move_route("acme", OLD, NEW, "proj:ada/garden"));
    assert!(valid_move_route("Ac_me-9", OLD, NEW, "proj:a_2-b/my_3-garden"));
    assert!(!valid_move_route("proj:ada/garden", OLD, NEW, "proj:ada/garden"));
    for target in ["", "garden", "ada/garden", "team:ada", "proj:/garden", "proj:ada/", "proj:Ada/garden",
        "proj:ada/Garden", "proj:ada/garden/x", "proj:ada/..", "proj:ada/garden?x", "proj:ada/garden#x",
        "proj:ada/garden&key=x", "proj:ada/garden\n", "proj:ada/gardén", "proj:ada%2Fgarden", "proj%3Aada%2Fgarden"] {
        assert!(!valid_move_route("acme", OLD, NEW, target), "{target:?}");
    }
    assert!(!valid_move_route("", OLD, NEW, "proj:ada/garden"));
    assert!(!valid_move_route("acme", OLD, NEW, "../other"));
    assert!(!valid_move_route("acme", OLD, OLD, "proj:ada/garden"));
    assert!(!valid_move_route("acme", "http://old.invalid", NEW, "proj:ada/garden"));
    assert!(!valid_move_route("acme", OLD, "https://other.example", "proj:ada/garden"));
}

#[test]
fn keeper_both_looks_and_saved_retry_use_the_same_move() {
    let f = Fixture::new(1);
    let mut site = f.site();
    site.lose_after = Some(1);
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut site).is_err());
    let id = site.disk().id.unwrap();
    assert_eq!(site.look_ids, [id.clone(), id.clone()]);
    let mut restarted = f.site();
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut restarted).unwrap(), MoveOutcome::Moved { id: got, .. } if got == id));
    assert!(restarted.look_ids.is_empty());
}

#[test]
fn keeper_move_look_and_press_do_not_write() {
    let f = Fixture::new(1);
    let home = f.cold();
    let state = home.state_file("acme");
    let before = fs::read(&state).unwrap();
    let mut site = f.site();
    site.taken = true;
    assert!(matches!(f.run(&home, MoveAction::Look, &mut site).unwrap(), MoveOutcome::Look { blockers, .. } if blockers == ["agent name taken: borrowed"]));
    assert!(matches!(f.run(&home, MoveAction::Apply, &mut site).unwrap(), MoveOutcome::Look { blockers, .. } if !blockers.is_empty()));
    site.taken = false;
    let book = fleets::fleets_book_path(&f.store.global_dir);
    fs::write(&book, r#"{"peer":{"acme":{"hash":"fixture"}}}"#).unwrap();
    assert!(matches!(f.run(&home, MoveAction::Look, &mut site).unwrap(), MoveOutcome::Look { blockers, .. }
        if blockers.contains(&"Fleet peer has no agent in this room any more: fleet room dismiss peer --project acme, or let it bring one back".into()) && !blockers.iter().any(|b| b.starts_with("older") || b.starts_with("no computer"))));
    fs::remove_file(book).unwrap();
    site.needs_press = true;
    assert!(matches!(f.run(&home, MoveAction::Look, &mut site).unwrap(), MoveOutcome::Look { blockers, .. }
        if blockers == ["destination owner approval required"]));
    site.fail_word = true;
    assert!(f.run(&home, MoveAction::Apply, &mut site).is_err());
    site.fail_word = false;
    let MoveOutcome::PressRequired { link, .. } = f.run(&home, MoveAction::Apply, &mut site).unwrap() else { panic!("expected the owner press"); };
    let url = format!("{NEW}/auth/take-in?project=proj%3Aada%2Fgarden&key=");
    let (key, rest) = link.strip_prefix(&url).unwrap().split_once("&word=").unwrap();
    let (word, signature) = rest.split_once("&signature=").unwrap();
    let key: [u8; 32] = crypto::hex_decode_lower(key).unwrap().try_into().unwrap();
    assert_eq!(key, crypto::ed25519_public_key(&SEED));
    let signature = crypto::hex_decode_lower(signature).unwrap().try_into().unwrap();
    let words = format!("fleet-hub-record/1\nproj:ada/garden\ntake-in {NEW}\n{word}");
    assert!(crypto::ed25519_verify(&key, words.as_bytes(), &signature));
    assert_eq!(fs::read(&state).unwrap(), before);
    assert!(!state.with_file_name(GUARD).exists());
    assert!(!state.with_file_name(PARTS).exists());
    assert!(!site.path.exists());
}

/// danger: lost-data: the destination committed the final part, but no final answer reached the keeper.
#[test]
fn keeper_move_lost_final_answer_stays_closed() {
    let f = Fixture::new(200);
    let mut site = f.site();
    site.lose_after = Some(2);
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut site).is_err());
    f.closed("being moved");
    assert_eq!(site.disk().receipt.unwrap()["rows"], 200);
    let home = SharedRooms::open(&f.store).unwrap();
    let shared = fleets::Shared::new(home.clone(), &f.store.global_dir);
    let seed = [21; 32];
    let public_key_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
    f.store.install_public_key("fixture-seat", &public_key_hex, false).unwrap();
    let caller = crate::postop::Caller { name: "fixture-seat".into(), public_key_hex, principal_id: None, project_id: None };
    let (settings, wake) = (f.store.settings(), crate::wait::WakePlane::new());
    let poster = crate::postop::Poster::new(&f.store, &settings, &wake, caller).with_shared(Some(&shared));
    let row = json!({"ts":"2026-12-30T00:00:01Z", "from":"fixture-seat", "id":"bb22cc33dd44", "text":"not stored"});
    let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &crate::store::canonical_row_bytes(&row).unwrap()));
    let before = fs::read(home.room_file("acme", "alpha")).unwrap();
    assert!(poster.commit(&row, "alpha", Some(&sig), false).unwrap_err().text.contains("being moved"));
    assert!(!f.store.room_path("alpha").exists());
    assert_eq!(fs::read(home.room_file("acme", "alpha")).unwrap(), before);
}

/// danger: lost-data: both processes restart without a final answer, the durable receipt completes the old home.
#[test]
fn keeper_move_restart_uses_durable_final_answer() {
    let f = Fixture::new(200);
    let mut site = f.site();
    site.lose_after = Some(2);
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut site).is_err());
    let mut restarted = f.site();
    assert!(f.run(&f.cold(), MoveAction::GiveUp, &mut restarted).is_err());
    f.closed("being moved");
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut restarted).unwrap(), MoveOutcome::Moved { id, .. } if site.disk().id.as_deref() == Some(id.as_str())));
    assert!(restarted.sent.is_empty());
    assert_eq!(restarted.receipt_reads, 1);
    f.closed(NEW);
    assert_eq!(restarted.disk().parts.len(), 2);
    let old = f.cold();
    let (doc, _, _) = read_snapshot(&old.state_file("acme")).unwrap();
    assert_eq!(Move::read(&doc).unwrap().destination.ids["alpha"], GARDEN_ROOM);
}

/// danger: lost-data: an already acknowledged part is not resent; a part whose answer was lost is safe to replay;
/// both processes restart without a final answer and the durable receipt completes the old home.
#[test]
fn keeper_move_replay_resumes_same_parts_once() {
    for (lose_after, fail_before, expected) in [(Some(1), None, vec![1, 2]), (None, Some(2), vec![2])] {
        let f = Fixture::new(200);
        let mut one = f.site();
        one.lose_after = lose_after;
        one.fail_before = fail_before;
        assert!(f.run(&f.cold(), MoveAction::Apply, &mut one).is_err());
        f.closed("being moved");
        let mut two = f.site();
        assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut two).unwrap(), MoveOutcome::Moved { .. }));
        assert_eq!(two.sent, expected);
        let disk = two.disk();
        let ids: BTreeSet<_> = disk.parts.values().flat_map(|p| p["messages"].as_array().unwrap().iter()).map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 200);
        assert_eq!(disk.receipt.unwrap()["rows"], 200);
    }

    // Both processes restart without a final answer: the durable receipt completes the old home, and a give-up that
    // could not be answered does not reopen it.
    let f = Fixture::new(200);
    let mut site = f.site();
    site.lose_after = Some(2);
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut site).is_err());
    let mut restarted = f.site();
    assert!(f.run(&f.cold(), MoveAction::GiveUp, &mut restarted).is_err());
    f.closed("being moved");
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut restarted).unwrap(), MoveOutcome::Moved { id, .. } if site.disk().id.as_deref() == Some(id.as_str())));
    assert!(restarted.sent.is_empty());
    assert_eq!(restarted.receipt_reads, 1);
    f.closed(NEW);
    assert_eq!(restarted.disk().parts.len(), 2);
    let old = f.cold();
    let (doc, _, _) = read_snapshot(&old.state_file("acme")).unwrap();
    assert_eq!(Move::read(&doc).unwrap().destination.ids["alpha"], GARDEN_ROOM);
}

/// danger: lost-data: a plain 200, a lost give-up answer, or a stale part cannot reopen two homes.
#[test]
fn keeper_move_give_up_needs_matching_fence_and_rejects_late_part() {
    let f = Fixture::new(200);
    let mut one = f.site();
    one.fail_before = Some(2);
    let home = f.cold();
    assert!(f.run(&home, MoveAction::Apply, &mut one).is_err());
    let path = home.state_file("acme");
    let (doc, _, _) = read_snapshot(&path).unwrap();
    let id = Move::read(&doc).unwrap().move_id;
    let payload: Payload = serde_json::from_slice(&fs::read(path.with_file_name(PARTS)).unwrap()).unwrap();
    let late = payload.part(&id, 2);
    let mut two = f.site();
    two.no_fence = true;
    assert!(f.run(&f.cold(), MoveAction::GiveUp, &mut two).is_err());
    f.closed("being moved");
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut two).is_err());
    two.lose_fence = true;
    assert!(f.run(&f.cold(), MoveAction::GiveUp, &mut two).is_err());
    f.closed("being moved");
    assert!(matches!(f.run(&f.cold(), MoveAction::GiveUp, &mut f.site()).unwrap(), MoveOutcome::Reopened(m) if m == id));
    assert!(matches!(f.post(&f.cold(), "again"), Ok(Reply::New(_))));
    assert!(f.site().response(&late).is_err());
    assert!(f.site().disk().parts.is_empty());
}

/// danger: lost-data: a move-bound but wrong hash, wrong count, or missing site IDs is not completion.
#[test]
fn keeper_move_wrong_receipt_stays_closed() {
    let f = Fixture::new(1);
    let mut site = f.site();
    site.mismatch = Some("hash");
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut site).is_err());
    for field in ["move", "hash", "rows", "ids"] {
        site.mismatch = Some(field);
        assert!(f.run(&f.cold(), MoveAction::Apply, &mut site).is_err());
        f.closed("being moved");
    }
    let saved = site.disk();
    let mut retry = f.site();
    for bad in ["chan_site", "cHJvajphZGEvb3RoZXI.chan_site", "cHJvajphZGEvZ2FyZGVu=.chan_site",
        "cHJvajphZGEvZ2FyZGVu..chan_site", "cHJvajphZGEvZ2FyZGVu.chan_site.extra",
        "cHJvajphZGEvZ2FyZGVu.chan_", "cHJvajphZGEvZ2FyZGVu.chan_a/b", "!.chan_site"] {
        let mut wrong = site.disk();
        wrong.receipt.as_mut().unwrap()["ids"]["alpha"] = json!(bad);
        site.save(&wrong);
        assert!(f.run(&f.cold(), MoveAction::Apply, &mut retry).is_err(), "accepted {bad}");
        f.closed("being moved");
    }
    site.save(&saved);
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut retry).unwrap(), MoveOutcome::Moved { .. }));
    assert!(retry.sent.is_empty());
    assert!(f.run(&f.cold(), MoveAction::GiveUp, &mut f.site()).is_err());
    f.closed(NEW);
}

/// danger: refusal: a follower's own mark makes the site refuse the whole file, and the old room stays closed.
#[test]
fn keeper_move_leaves_a_followers_mark_out_and_keeps_the_owners() {
    let f = Fixture::new(3);
    f.name_agent(LOCAL_FLEET_ID, "keeper-agent");
    f.name_agent("peer", "peer-agent");
    let machine = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
    fs::write(fleets::fleets_book_path(&f.store.global_dir), json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":machine}}}).to_string()).unwrap();
    let home = f.with_poll(&machine);
    let peer = Caller { id: "peer".into(), name: "peer".into(), sort: Sort::Fleet, by: By::Key, via: Via::Fleet, caller: Some("peer".into()), visit: None };
    for (caller, up_to) in [(fleets::owner("Fixture owner".into()), 2), (peer, 3)] {
        let request = Request { caller, now: now_ms(), fresh: fresh_hex(8), op: Op::Read { room: "alpha".into(), up_to } };
        home.ask("acme", &request).unwrap();
    }
    let held = read_snapshot(&home.state_file("acme")).unwrap().0.read_up_to["alpha"].keys().cloned().collect::<Vec<_>>();
    assert_eq!(held, ["fleet:peer", "owner"]);
    let mut site = f.site();
    assert!(matches!(f.run(&home, MoveAction::Apply, &mut site).unwrap(), MoveOutcome::Moved { .. }));
    let marks = site.disk().parts.values().flat_map(|p| p["read_marks"].as_array().cloned().unwrap_or_default()).map(|m| m["user_id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(marks, ["owner"]);
}

/// danger: login: only permanent readers get a follower key, and a withdrawn grant cannot be replayed.
#[test]
fn keeper_move_preserves_two_fixture_fleets_without_expanding_grants() {
    let f = Fixture::new(200);
    let home = f.cold();
    f.name_agent(LOCAL_FLEET_ID, "keeper-agent");
    f.name_agent("peer", "peer-agent");
    let path = home.state_file("acme");
    let mut busy = read_snapshot(&path).unwrap().0;
    busy.project.as_mut().unwrap().calls.insert("5:alpha/12:keeper-agent/peer-agent".into(), vec![(1, now_ms() - 180_000)]);
    replace(&path, &serde_json::to_vec(&busy).unwrap()).unwrap();
    let key = |seed: &[u8; 32]| crypto::hex_encode(&crypto::ed25519_public_key(seed));
    let peer_key = key(&[25; 32]);
    let book = fleets::fleets_book_path(&f.store.global_dir);
    let held = json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":peer_key}}});
    fs::write(&book, held.to_string()).unwrap();
    let mut site = f.site();
    assert!(matches!(f.run(&home, MoveAction::Apply, &mut site).unwrap(), MoveOutcome::Look { blockers, .. } if blockers == ["older Fleet, or one that has not asked yet: peer (a newer one asks within the hour)"]));
    assert!(site.sent.is_empty());
    let home = f.with_poll(&peer_key);
    site.fail_before = Some(2);
    assert!(f.run(&home, MoveAction::Apply, &mut site).is_err());
    assert_eq!(site.sent, [1, 2]);
    fs::write(&book, b"{}").unwrap();
    let mut cold = f.site();
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap_err().to_string().contains("follower grants changed"));
    assert!(cold.sent.is_empty());
    f.closed("being moved");
    fs::write(&book, held.to_string()).unwrap();
    // The same readers, keys and rooms, but no longer the same callers.
    let frozen = fs::read(&path).unwrap();
    let mut changed = read_snapshot(&path).unwrap().0;
    changed.project.as_mut().unwrap().rules.values.insert("who_may_call".into(), "owner".into());
    fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap_err().to_string().contains("follower grants changed"));
    assert!(cold.sent.is_empty());
    fs::write(&path, frozen).unwrap();
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved { .. }));
    assert_eq!(cold.disk().followers, [
        json!({"key":key(&SEED),"name":LOCAL_FLEET_ID,"rooms":["alpha"],"seats":["keeper-agent"],"call":["peer-agent"]}),
        json!({"key":peer_key,"name":"peer","rooms":["alpha"],"seats":["peer-agent"],"call":["keeper-agent"]}),
    ]);
    assert_eq!(cold.disk().receipt.unwrap()["rows"], 200);
    // The word a follower gets carries the computers this room had let in, for one that never met the other.
    let state = Move::read(&read_snapshot(&path).unwrap().0).unwrap();
    assert_eq!(state.sign("acme", "peer", &SEED).unwrap()["word"]["computers"], json!({LOCAL_FLEET_ID:key(&SEED),"peer":peer_key}));
}

/// danger: login: an old frozen move can finish, but cannot gain a single seat or call on retry.
#[test]
fn keeper_move_resumes_only_wholly_legacy_followers_without_upgrading() {
    let f = Fixture::new(200);
    f.name_agent(LOCAL_FLEET_ID, "keeper-agent");
    f.name_agent("peer", "peer-agent");
    let key = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
    let book = fleets::fleets_book_path(&f.store.global_dir);
    let held = json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":key}}});
    fs::write(&book, held.to_string()).unwrap();
    let home = f.with_poll(&key);
    let mut site = f.site();
    site.fail_before = Some(2);
    assert!(f.run(&home, MoveAction::Apply, &mut site).is_err());
    assert_eq!(site.sent, [1, 2]);
    let path = home.state_file("acme");
    let shelf = path.with_file_name(PARTS);
    let mut doc = read_snapshot(&path).unwrap().0;
    let mut moving = Move::read(&doc).unwrap();
    let mut payload: Payload = serde_json::from_slice(&fs::read(&shelf).unwrap()).unwrap();
    payload.resets_counters = false;
    payload.grants_at = None; // This shelf predates the local decision clock.
    let mut freeze = |payload: &Payload| {
        let bytes = serde_json::to_vec(payload).unwrap();
        moving.transfer.as_mut().unwrap().payload_hash = crypto::sha256_hex(&bytes);
        replace(&shelf, &bytes).unwrap();
        publish_move(&home, &path, &mut doc, &moving).unwrap();
    };
    let refused = || {
        let mut cold = f.site();
        assert!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap_err().to_string().contains("follower grants changed"));
        assert!(cold.sent.is_empty());
    };
    // Missing calls alone is a current-format denial, never a legacy marker.
    for row in &mut payload.followers { row.as_object_mut().unwrap().remove("call"); }
    freeze(&payload);
    refused();
    payload.followers[0].as_object_mut().unwrap().remove("seats");
    freeze(&payload);
    refused();
    payload.followers[1].as_object_mut().unwrap().remove("seats");
    payload.followers[0]["call"] = json!([]);
    freeze(&payload);
    refused();
    payload.followers[0].as_object_mut().unwrap().remove("call");
    freeze(&payload);
    let mut rotated = held.clone();
    rotated["peer"]["acme"]["machine"] = json!(crypto::hex_encode(&crypto::ed25519_public_key(&[26; 32])));
    fs::write(&book, rotated.to_string()).unwrap();
    refused();
    fs::write(&book, held.to_string()).unwrap();
    let mut cold = f.site();
    cold.expected_final_body = Some(wire_json(&payload.part(&moving.move_id, 2)).unwrap());
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved { .. }));
    assert_eq!(cold.sent, [2]);
    assert_eq!(cold.disk().followers, payload.followers);

    // A busy keeper's saved move resumes without gaining a call: the shelf's `call` keys are removed and
    // the payload_hash re-pinned, so the resume must not add grants.
    {
        let f = Fixture::new(1);
        f.name_agent(LOCAL_FLEET_ID, "keeper-agent");
        f.name_agent("peer", "peer-agent");
        let key = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
        fs::write(fleets::fleets_book_path(&f.store.global_dir), json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":key}}}).to_string()).unwrap();
        let home = f.with_poll(&key);
        let path = home.state_file("acme");
        let mut doc = read_snapshot(&path).unwrap().0;
        doc.project.as_mut().unwrap().calls.insert("5:alpha/12:keeper-agent/peer-agent".into(), vec![(1, now_ms() - 180_000)]);
        replace(&path, &serde_json::to_vec(&doc).unwrap()).unwrap();
        let mut site = f.site();
        site.fail_before = Some(1);
        assert!(f.run(&home, MoveAction::Apply, &mut site).is_err());
        let shelf = path.with_file_name(PARTS);
        let mut payload: Payload = serde_json::from_slice(&fs::read(&shelf).unwrap()).unwrap();
        assert!(payload.followers.iter().all(|f| f.get("call").is_some()));
        let mut doc = read_snapshot(&path).unwrap().0;
        let mut moving = Move::read(&doc).unwrap();
        for row in &mut payload.followers { row.as_object_mut().unwrap().remove("call"); }
        let mut old = serde_json::to_value(&payload).unwrap();
        old.as_object_mut().unwrap().remove("resets_counters");
        let bytes = serde_json::to_vec(&old).unwrap();
        moving.transfer.as_mut().unwrap().payload_hash = crypto::sha256_hex(&bytes);
        replace(&shelf, &bytes).unwrap();
        publish_move(&home, &path, &mut doc, &moving).unwrap();
        let mut cold = f.site();
        cold.expected_final_body = Some(wire_json(&payload.part(&moving.move_id, 1)).unwrap());
        assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved { .. }));
        assert_eq!(cold.disk().followers, payload.followers);
    }
}

/// danger: login: a quiet mark at freeze still governs a retry after expiry.
#[test]
fn keeper_move_replays_the_frozen_call_clock_not_the_retry_clock() {
    let f = Fixture::new(1);
    f.name_agent(LOCAL_FLEET_ID, "keeper-agent");
    f.name_agent("peer", "peer-agent");
    let key = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
    fs::write(fleets::fleets_book_path(&f.store.global_dir), json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":key}}}).to_string()).unwrap();
    let home = f.with_poll(&key);
    let path = home.state_file("acme");
    let shelf = path.with_file_name(PARTS);
    let mut doc = read_snapshot(&path).unwrap().0;
    let start = now_ms();
    let place = "5:alpha/peer-agent";
    doc.project.as_mut().unwrap().quiet.insert(place.into(), start + 60_000);
    replace(&path, &serde_json::to_vec(&doc).unwrap()).unwrap();
    let mut site = f.site();
    let MoveOutcome::Look { blockers, notices, .. } = f.run(&home, MoveAction::Look, &mut site).unwrap() else { panic!() };
    assert!(blockers.is_empty());
    assert_eq!(notices.len(), 2);
    assert!(notices.iter().all(|n| n.contains("lose calls") && n.contains("quiet")));
    site.needs_press = true;
    assert!(matches!(f.run(&home, MoveAction::Apply, &mut site).unwrap(), MoveOutcome::PressRequired { notices: shown, .. } if shown == notices));
    site.needs_press = false;
    site.fail_before = Some(1);
    assert!(f.run(&home, MoveAction::Apply, &mut site).is_err());
    assert_eq!(site.sent, [1]);
    let mut payload: Payload = serde_json::from_slice(&fs::read(&shelf).unwrap()).unwrap();
    let frozen = payload.grants_at.unwrap();
    assert!((start..=now_ms()).contains(&frozen));
    assert_eq!(payload.followers.len(), 2);
    assert!(payload.followers.iter().all(|row| row.get("call").is_none()));
    let mut doc = read_snapshot(&path).unwrap().0;
    let mut moving = Move::read(&doc).unwrap();
    assert_eq!(doc.rest[FIELD]["transfer"]["notices"], json!(notices));
    let original = wire_json(&payload.part(&moving.move_id, 1)).unwrap();
    // Age the entire fabricated snapshot by a day, without waiting or changing the wire.
    let yesterday = frozen - 86_400_000;
    let project = doc.project.as_mut().unwrap();
    project.quiet.insert(place.into(), yesterday + 1);
    for at in [Some(0), Some(u64::MAX), None, Some(yesterday)] {
        payload.resets_counters = at.is_some(); // A clockless shelf predates counter resets.
        payload.grants_at = at;
        let bytes = serde_json::to_vec(&payload).unwrap();
        moving.transfer.as_mut().unwrap().payload_hash = crypto::sha256_hex(&bytes);
        replace(&shelf, &bytes).unwrap();
        publish_move(&home, &path, &mut doc, &moving).unwrap();
        let mut retry = f.site();
        retry.expected_final_body = Some(original.clone());
        retry.fail_before = Some(1);
        assert!(f.run(&f.cold(), MoveAction::Apply, &mut retry).is_err());
        if at == Some(yesterday) || at.is_none() { assert_eq!(retry.sent, [1]); }
        else { assert!(retry.sent.is_empty()); }
        assert_eq!(fs::read(&shelf).unwrap(), bytes);
    }
    let mut cold = f.site();
    cold.expected_final_body = Some(original);
    // Finish with the expired mark, then repeat Apply after the shelf is gone.
    for _ in 0..2 {
        assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(),
            MoveOutcome::Moved { notices: shown, .. } if shown == notices));
        assert!(!shelf.exists());
    }
    assert_eq!(cold.sent, [1]);
    assert_eq!(cold.disk().followers, payload.followers);
}

/// danger: login: never turn a person's, limited or ambiguous grant into Fleet calls.
#[test]
fn keeper_move_calls_only_standing_cross_fleet_targets() {
    let f = Fixture::new(1);
    f.name_agent(LOCAL_FLEET_ID, "keeper-agent");
    f.name_agent("peer", "peer-agent");
    let root = &f.store.global_dir;
    let key = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
    fs::write(fleets::fleets_book_path(root), json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":key}}}).to_string()).unwrap();
    let mut p = read_snapshot(&f.cold().state_file("acme")).unwrap().0.project.unwrap();
    const DAY: u64 = 86_400_000;
    const NOW: u64 = 18 * DAY; // Monday, 00:00 UTC.
    let grants = |p: &Project| move_grants(root, p, "fixture-machine", Some(NOW)).unwrap();
    let denied = |p: &Project, reason: &str| {
        let (_, Grants { blockers, followers, notices }) = grants(p);
        assert_eq!(notices.len(), 2);
        assert!(notices.iter().all(|n| n.contains(reason)));
        assert!(blockers.is_empty());
        assert_eq!(followers.len(), 2);
        assert_eq!(followers[0]["seats"], json!(["keeper-agent"]));
        assert!(followers.iter().all(|f| f.get("call").is_none()));
    };
    for rule in ["owner", "admins", "nobody", "named:[\"peer\"]", "unknown"] {
        p.rules.values.insert("who_may_call".into(), rule.into());
        denied(&p, "calling rule");
    }
    p.rules.values.insert("who_may_call".into(), "everyone".into());
    let mut second = p.setup.rooms.list[0].clone();
    second.id = "beta".into();
    p.setup.rooms.list.push(second);
    let mut other = p.setup.agents.list.iter().find(|a| a.fleet_id == "peer").unwrap().clone();
    other.id = "another".into();
    other.name = "Display only".into();
    p.setup.agents.list.push(other);
    let (_, Grants { blockers, followers, .. }) = grants(&p);
    assert!(blockers.is_empty());
    assert_eq!(followers[0]["seats"], json!(["keeper-agent"]));
    assert_eq!(followers[1]["seats"], json!(["another", "peer-agent"]));
    assert_eq!(followers[0]["call"], json!(["another", "peer-agent"]));
    assert_eq!(followers[1]["call"], json!(["keeper-agent"]));
    for (name, value) in [("agent_calls_in_a_row", "0"), ("agent_calls_in_a_row", "1"), ("other_calls", "week:3")] {
        let mut limited = p.clone();
        limited.rules.values.insert(name.into(), value.into());
        denied(&limited, "limit");
    }
    let mut busy = p.clone();
    busy.calls.insert("5:alpha/7:another/keeper-agent".into(), vec![(1, NOW - 180_000)]);
    busy.calls.insert("other:another".into(), vec![(1, NOW + DAY), (2, NOW + 7 * DAY)]);
    busy.quiet.insert("5:alpha/another".into(), NOW);
    assert_eq!(grants(&busy).1.followers, followers);
    busy.work.insert("open".into(), fleetd_room::Work {
        n: 1, message: "asked".into(), room_id: "alpha".into(), agent_id: "another".into(),
        fleet_id: "peer".into(), accepted: false, at: NOW - DAY, steps: 1, back: vec![],
    });
    assert_eq!(grants(&busy).1.followers, followers);
    for until in [0, NOW + 1, u64::MAX] {
        busy.quiet.insert("5:alpha/another".into(), until);
        denied(&busy, "quiet");
    }
    let blocked = |p: &Project, line: &str| {
        let (_, Grants { blockers, followers, .. }) = grants(p);
        assert!(matches!(&blockers[..], [one] if one.starts_with(line)), "{blockers:?}");
        assert!(followers.iter().all(|f| f.get("seats").is_none()));
        assert!(followers.iter().all(|f| f.get("call").is_none()));
    };
    p.setup.rooms.list[1].only = Some(vec!["another".into()]);
    blocked(&p, "room beta is private");
    p.setup.rooms.list[1].only = None;
    p.setup.agents.list.last_mut().unwrap().fleet_id = "orphan".into();
    blocked(&p, "Fleet orphan has agents in this room but is not let in: fleet room dismiss orphan --project acme");
    p.setup.agents.list.last_mut().unwrap().fleet_id = "peer".into();
    for id in ["peer-agent", "PEER-agent", "*", "p-0123456789abcdef01234567"] {
        p.setup.agents.list.last_mut().unwrap().id = id.into();
        blocked(&p, &format!("agent {id} of Fleet peer cannot move"));
    }
    p.setup.agents.list.last_mut().unwrap().id = "another".into();
    p.setup.audience.viewers.push("another".into());
    blocked(&p, "agent another of Fleet peer cannot move");
}

/// danger: login: the site approver needs a signed caller identity, not a replacement historical author.
#[test]
fn keeper_review_signs_site_approver_separately_from_row_ids() {
    let f = Fixture::new(1);
    let home = f.cold();
    let row_path = home.room_file("acme", "alpha");
    let rows_before = fs::read(&row_path).unwrap();
    let mut site = f.site();
    site.owner_is = Some(json!("user_site_approver"));
    site.lose_after = Some(1);
    assert!(f.run(&home, MoveAction::Apply, &mut site).is_err());
    let mut cold = f.site();
    cold.mismatch = Some("owner_is");
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut cold).is_err());
    f.closed("being moved");
    cold.mismatch = None;
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved { .. }));
    assert!(cold.sent.is_empty());
    let disk = cold.disk();
    let receipt = disk.receipt.unwrap();
    let state = Move::read(&read_snapshot(&home.state_file("acme")).unwrap().0).unwrap();
    let signed = state.sign("acme", "peer", &SEED).unwrap();
    let word = &signed["word"];
    assert_eq!(word["owner_is"], "user_site_approver");
    assert_eq!(word["ids"], receipt["ids"]);
    assert_ne!(word["ids"][fleets::OWNER], word["owner_is"]);
    assert_eq!(disk.parts[&1]["messages"][0]["author_id"], fleets::OWNER);
    assert_eq!(fs::read(row_path).unwrap(), rows_before);

    let signature = crypto::hex_decode_lower(signed["sig"].as_str().unwrap()).unwrap().try_into().unwrap();
    let verifies = |word: &Value| {
        let bytes = format!("fleet-room-move/1\n{}", fleetd_infra::json::encode_compact_sorted(word).unwrap());
        crypto::ed25519_verify(&crypto::ed25519_public_key(&SEED), bytes.as_bytes(), &signature)
    };
    assert!(verifies(word));
    let mut changed = word.clone();
    changed["owner_is"] = json!("user_stranger");
    assert!(!verifies(&changed));
}

/// danger: lost-data: after a lost final reply, changed grants cannot erase an already committed move.
#[test]
fn keeper_review_recovers_commit_after_follower_is_dismissed() {
    let f = Fixture::new(1);
    f.name_agent("peer", "peer-agent");
    let book = fleets::fleets_book_path(&f.store.global_dir);
    let key = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
    fs::write(&book, json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":key}}}).to_string()).unwrap();
    let mut site = f.site();
    site.lose_after = Some(1);
    assert!(f.run(&f.with_poll(&key), MoveAction::Apply, &mut site).is_err());
    let durable = fs::read(&site.path).unwrap();
    assert_eq!(site.disk().followers.len(), 1);
    assert_eq!(site.disk().followers[0]["seats"], json!(["peer-agent"]));
    assert!(site.disk().followers[0].get("call").is_none());
    f.closed("being moved");
    fs::write(&book, b"{}").unwrap();
    let mut cold = f.site();
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved { .. }));
    assert!(cold.sent.is_empty());
    assert_eq!(fs::read(&cold.path).unwrap(), durable);
    f.closed(NEW);
}

/// danger: login: a reissued admission cannot receive the original line's signed answer.
#[test]
fn keeper_return_checks_the_original_admission_not_just_its_machine() {
    let f = Fixture::new(1);
    f.name_agent("peer", "peer-agent");
    let machine = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
    let book = fleets::fleets_book_path(&f.store.global_dir);
    let admit = |key: &[u8]| fs::write(&book, json!({"peer":{"acme":{"hash":crypto::sha256_hex(key),"machine":machine}}}).to_string()).unwrap();
    admit(b"fixture");
    let home = Arc::new(f.cold());
    let shared = fleets::Shared::new(home.clone(), &f.store.global_dir);
    let peer = shared.fleet("fixture").unwrap().unwrap();
    shared.move_poll(&peer, Some(&format!("2 {machine}"))).unwrap();
    let mut site = f.site();
    assert!(matches!(f.run(&home, MoveAction::Apply, &mut site).unwrap(), MoveOutcome::Moved { .. }));
    admit(b"replacement");
    assert!(f.run(&f.cold(), MoveAction::Back, &mut site).is_err());
    assert_eq!(site.back_requests, 0);
    f.closed(NEW);
    admit(b"fixture");
    assert!(matches!(f.run(&f.cold(), MoveAction::Back, &mut site).unwrap(), MoveOutcome::Reopened(_)));

    // A v1 follower cannot return, even if the site would let it: Back is refused before it contacts the site,
    // and the saved state is untouched.
    {
        let f = Fixture::new(1);
        f.name_agent("peer", "peer-agent");
        let machine = crypto::hex_encode(&crypto::ed25519_public_key(&[25; 32]));
        fs::write(fleets::fleets_book_path(&f.store.global_dir), json!({"peer":{"acme":{"hash":crypto::sha256_hex(b"fixture"),"machine":machine}}}).to_string()).unwrap();
        let home = f.with_poll(&machine);
        let mut site = f.site();
        assert!(matches!(f.run(&home, MoveAction::Apply, &mut site).unwrap(), MoveOutcome::Moved { .. }));
        let state = home.state_file("acme");
        let before = fs::read(&state).unwrap();
        let err = f.run(&f.cold(), MoveAction::Back, &mut site).unwrap_err();
        assert!(err.to_string().contains("until the lines can return"));
        assert_eq!(site.back_requests, 0);
        assert!(!site.disk().backed);
        assert_eq!(fs::read(&state).unwrap(), before);
        f.closed(NEW);
    }
}

/// danger: lost-data: a conflict, lost response or partial proof never opens the old writer.
#[test]
fn keeper_returns_only_on_the_exact_durable_answer() {
    let f = Fixture::new(200);
    let home = f.cold();
    let mut site = f.site();
    let file = home.room_file("acme", "alpha");
    let before = fs::read(&file).unwrap();
    let MoveOutcome::Moved { id, .. } = f.run(&home, MoveAction::Apply, &mut site).unwrap() else { panic!() };
    site.no_fence = true;
    assert!(f.run(&home, MoveAction::Back, &mut site).unwrap_err().to_string().contains("Keep using it there"));
    f.closed(NEW);
    site.no_fence = false;
    site.lose_fence = true;
    assert!(f.run(&home, MoveAction::Back, &mut site).is_err());
    assert!(site.disk().backed);
    f.closed(NEW);
    for field in ["move", "hash", "rows", "at"] {
        let mut again = f.site();
        again.mismatch = Some(field);
        assert!(f.run(&f.cold(), MoveAction::Back, &mut again).is_err());
        f.closed(NEW);
    }
    assert!(matches!(f.run(&f.cold(), MoveAction::Back, &mut f.site()).unwrap(), MoveOutcome::Reopened(got) if got == id));
    assert_eq!(fs::read(file).unwrap(), before);
    assert!(matches!(f.post(&home, "home again"), Ok(Reply::New(_))));
    assert!(f.run(&home, MoveAction::Back, &mut site).is_err());
}

#[test]
fn keeper_move_wire_matches_js_order_and_rejects_lossy_numbers() {
    let value = json!({"10": {"12": 1.0, "2": -0.0, "01": 7}, "2": "\n", "01": 4, "4294967295": 5, "4294967294": 6});
    // JSON.stringify(JSON.parse(...)) result, including integer-index ordering at both levels.
    assert_eq!(wire_json(&value).unwrap(), r#"{"2":"\n","10":{"2":0,"12":1,"01":7},"4294967294":6,"01":4,"4294967295":5}"#);
    assert!(wire_json(&json!({"nested":[9_007_199_254_740_993u64]})).is_err());
    assert!(wire_json(&json!(-9_007_199_254_740_993i64)).is_err());
    assert!(wire_json(&json!(0.5)).is_err());
}


const SENDER_CHILD: &str = "shared_rooms::keeper_move::take_in::tests::keeper_sender_cut_child";
const CUT_PARTS: usize = 3;
const CUT_ROWS: usize = CUT_PARTS * PART_ROWS;

/// Called after the stand-in site's atomic replacement has synced, before its
/// response is returned to move_room. No error or destructor runs at the cut.
fn sender_cut_wait(cut: usize, saved: usize) {
    use std::io::{Read, Write};
    if saved != cut { return; }
    let mut out = std::io::stdout().lock();
    out.write_all(&[saved as u8]).unwrap();
    out.flush().unwrap();
    drop(out);
    let _ = std::io::stdin().read(&mut [0]);
    panic!("fixture control pipe closed without killing the sender");
}

#[test]
#[ignore = "child entry, driven by keeper_sender_survives_sigkill_at_every_saved_part"]
fn keeper_sender_cut_child() {
    let root = PathBuf::from(std::env::var_os("FLEET_KEEPER_CUT_ROOT").expect("fixture root"));
    for key in ["HOME", "FAB_HOME", "TMPDIR"] {
        assert_eq!(std::env::var_os(key).as_deref(), Some(root.as_os_str()));
    }
    let cut: usize = std::env::var("FLEET_KEEPER_CUT_PART").unwrap().parse().unwrap();
    let keeper = root.join("keeper");
    // The parent owns cleanup; a successful child must leave both fixture homes.
    let f = std::mem::ManuallyDrop::new(Fixture { root, store: ChatStore::new(keeper.join("chat"), &keeper) });
    let mut site = f.site();
    site.cut_after_save = cut;
    let MoveOutcome::Moved { id, .. } = f.run(&f.cold(), MoveAction::Apply, &mut site).unwrap() else {
        panic!("sender got no terminal move outcome")
    };
    assert_eq!(cut, 0, "child passed the cut without stopping");
    let audit = json!({"id":id, "sent":site.sent, "receipt_reads":site.receipt_reads});
    replace(&f.root.join("sender-outcome.json"), &serde_json::to_vec(&audit).unwrap()).unwrap();
}

fn run_sender_process(root: &Path, cut: usize) {
    use std::io::{BufReader, Read};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", SENDER_CHILD, "--ignored", "--nocapture"])
        .env_clear().env("HOME", root).env("FAB_HOME", root).env("TMPDIR", root)
        .env("FLEET_KEEPER_CUT_ROOT", root).env("FLEET_KEEPER_CUT_PART", cut.to_string())
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, ready) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut byte = [0];
        while stdout.read_exact(&mut byte).is_ok() {
            if cut != 0 && byte[0] == cut as u8 { let _ = send.send(cut); }
            else { line.push(byte[0]); }
        }
        line
    });
    let checkpoint = ready.recv_timeout(Duration::from_secs(20));
    if cut != 0 || matches!(checkpoint, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    let stdout = reader.join().unwrap();
    let details = String::from_utf8_lossy(&stdout);
    if cut == 0 {
        assert!(status.success(), "restart failed: {status}: {details}");
    } else {
        assert_eq!(checkpoint, Ok(cut), "cut {cut}: site never reached the post-save checkpoint: {details}");
        assert_eq!(status.signal(), Some(9), "cut {cut}: sender was not killed by SIGKILL: {status}: {details}");
    }
}

/// danger: lost-data: a killed sender must not make its frozen keeper writable
/// or lose/repeat the part whose destination save preceded its reply.
#[test]
fn keeper_sender_survives_sigkill_at_every_saved_part() {
    for cut in 1..=CUT_PARTS {
        let f = Fixture::new(CUT_ROWS);
        let home = f.cold();
        let state_path = home.state_file("acme");
        let old_path = home.room_file("acme", "alpha");
        let before = fs::read(&old_path).unwrap();
        let audit_path = f.root.join("sender-outcome.json");
        run_sender_process(&f.root, cut);
        assert!(!audit_path.exists(), "cut {cut}: child declared completion");
        f.closed("being moved");
        let frozen = Move::read(&read_snapshot(&state_path).unwrap().0).unwrap();
        assert!(matches!(frozen.phase, Phase::Frozen));
        assert_eq!(frozen.transfer.unwrap().next, cut, "cut {cut}: keeper must not have acknowledged the interrupted part");
        let site = f.site();
        let saved = site.disk();
        assert_eq!(saved.id.as_deref(), Some(frozen.move_id.as_str()));
        assert_eq!(saved.parts.keys().copied().collect::<Vec<_>>(), (1..=cut).collect::<Vec<_>>());
        assert_eq!(saved.parts.values().map(|p| p["messages"].as_array().unwrap().len()).sum::<usize>(), cut * PART_ROWS);
        assert_eq!(saved.receipt.is_some(), cut == CUT_PARTS);
        assert_eq!(fs::read(&old_path).unwrap(), before);
        let site_before = fs::read(&site.path).unwrap();

        run_sender_process(&f.root, 0);
        let audit: Value = serde_json::from_slice(&fs::read(&audit_path).unwrap()).unwrap();
        let expected = if cut == CUT_PARTS { Vec::new() } else { (cut..=CUT_PARTS).collect() };
        assert_eq!(audit, json!({"id":frozen.move_id,"sent":expected,"receipt_reads":1}), "cut {cut}: restart actions");
        f.closed(NEW);
        let moved = Move::read(&read_snapshot(&state_path).unwrap().0).unwrap();
        assert!(matches!(moved.phase, Phase::Moved));
        assert_eq!(moved.destination.new_project, "proj:ada/garden");
        assert_eq!(moved.move_id, frozen.move_id);
        assert_eq!(moved.destination.ids["alpha"], GARDEN_ROOM);
        assert_eq!(fs::read(&old_path).unwrap(), before);
        let complete = site.disk();
        let messages: Vec<_> = complete.parts.values().flat_map(|p| p["messages"].as_array().unwrap()).collect();
        assert_eq!(messages.len(), CUT_ROWS);
        assert_eq!(messages.iter().map(|m| m["id"].as_str().unwrap()).collect::<BTreeSet<_>>().len(), CUT_ROWS);
        assert_eq!(messages.iter().map(|m| m["body"].as_str().unwrap().to_owned()).collect::<BTreeSet<_>>(),
            (0..CUT_ROWS).map(|n| format!("row-{n}")).collect());
        for (i, file) in saved.parts { assert_eq!(complete.parts[&i], file, "cut {cut}: replay changed part {i}"); }
        let receipt = complete.receipt.unwrap();
        assert_eq!(receipt["move"], frozen.move_id);
        assert_eq!(receipt["rows"], CUT_ROWS);
        let site_after = fs::read(&site.path).unwrap();
        if cut == CUT_PARTS { assert_eq!(site_before, site_after, "final cut must recover from the receipt without rewriting it"); }

        // A further real process has no work left, and cannot rewrite the receipt.
        run_sender_process(&f.root, 0);
        let audit: Value = serde_json::from_slice(&fs::read(&audit_path).unwrap()).unwrap();
        assert_eq!(audit, json!({"id":frozen.move_id,"sent":[],"receipt_reads":0}));
        assert_eq!(fs::read(&site.path).unwrap(), site_after);
        assert_eq!(fs::read(&old_path).unwrap(), before);
        eprintln!("sender cut {cut}/{CUT_PARTS}: SIGKILL confirmed; restart preserved all {CUT_ROWS} distinct messages; old keeper closed");
    }
}
