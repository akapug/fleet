use super::*;

const OLD: &str = "https://keeper.invalid";
const NEW: &str = "https://site.invalid";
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
    older: bool,
    needs_press: bool,
    sent: Vec<usize>,
    owner_is: Option<Value>,
    back_requests: usize,
    cut_after_save: usize,
    receipt_reads: usize,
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
            if disk.receipt.is_none() { return Err(rejected("not completed")); }
            disk.backed = true;
            self.save(&disk);
            return Ok(json!({"ok":true,"move":id,"back":true}));
        }
        if disk.given_up || disk.backed { return Err(rejected("this move was fenced")); }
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
        if part == of {
            // These fixture parts contain only ordinary keys and integral numbers;
            // use plain serialization independently of the keeper's wire formatter.
            let hashes = disk.parts.values().map(|f| crypto::sha256_hex(&serde_json::to_vec(f).unwrap())).collect::<Vec<_>>();
            let rows: usize = disk.parts.values().map(|f| f["messages"].as_array().map_or(0, Vec::len)).sum();
            disk.followers = body["followers"].as_array().unwrap().clone();
            let mut receipt = json!({"move":id,"hash":crypto::sha256_hex(hashes.join("\n").as_bytes()),"rows":rows,"ids":{"alpha":"chan_site"}});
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
    fn look(&mut self, origin: &str, inventory: &MoveInventory) -> Result<MoveLook> {
        assert_eq!(origin, NEW);
        assert_eq!(inventory.rooms, ["alpha"]);
        Ok(MoveLook { project: "project_site".into(), taken_agents: if self.taken { vec!["borrowed".into()] } else { vec![] }, older_fleets: if self.older { vec!["peer".into()] } else { vec![] } })
    }
    fn authorization(&mut self, request: &SignedTakeIn) -> Result<MoveAuthorization> {
        assert_eq!(request.path, "/auth/take-in/word");
        assert_eq!(Self::body(request), json!({"project":"project_site"}));
        Ok(if self.needs_press { MoveAuthorization::AwaitingPress { word: format!("{}.{}", now_ms() + 60_000, "a".repeat(64)) } } else { MoveAuthorization::TicketConfirmed })
    }
    fn request(&mut self, request: &SignedTakeIn) -> Result<Value> {
        assert_eq!(request.path, "/v1/take-in/project_site");
        self.response(&Self::body(request))
    }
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
    site.older = true;
    assert!(matches!(f.run(&home, MoveAction::Look, &mut site).unwrap(), MoveOutcome::Look { blockers, .. }
        if blockers.contains(&"older Fleet: peer".into()) && blockers.contains(&"no computer key: peer".into())));
    fs::remove_file(book).unwrap();
    site.older = false;
    site.needs_press = true;
    let MoveOutcome::PressRequired(link) = f.run(&home, MoveAction::Apply, &mut site).unwrap() else { panic!("expected the owner press"); };
    let url = format!("{NEW}/auth/take-in?project=project_site&key=");
    let (key, rest) = link.strip_prefix(&url).unwrap().split_once("&word=").unwrap();
    let (word, signature) = rest.split_once("&signature=").unwrap();
    let key: [u8; 32] = crypto::hex_decode_lower(key).unwrap().try_into().unwrap();
    assert_eq!(key, crypto::ed25519_public_key(&SEED));
    let signature = crypto::hex_decode_lower(signature).unwrap().try_into().unwrap();
    let words = format!("fleet-hub-record/1\nproject_site\ntake-in {NEW}\n{word}");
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
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut restarted).unwrap(), MoveOutcome::Moved(id) if site.disk().id.as_deref() == Some(id.as_str())));
    assert!(restarted.sent.is_empty());
    f.closed(NEW);
    assert_eq!(restarted.disk().parts.len(), 2);
    let old = f.cold();
    let (doc, _, _) = read_snapshot(&old.state_file("acme")).unwrap();
    assert_eq!(Move::read(&doc).unwrap().destination.ids["alpha"], "chan_site");
}

/// danger: lost-data: an already acknowledged part is not resent; a part whose answer was lost is safe to replay.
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
        assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut two).unwrap(), MoveOutcome::Moved(_)));
        assert_eq!(two.sent, expected);
        let disk = two.disk();
        let ids: BTreeSet<_> = disk.parts.values().flat_map(|p| p["messages"].as_array().unwrap().iter()).map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 200);
        assert_eq!(disk.receipt.unwrap()["rows"], 200);
    }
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
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut f.site()).unwrap(), MoveOutcome::Moved(_)));
    assert!(f.run(&f.cold(), MoveAction::GiveUp, &mut f.site()).is_err());
    f.closed(NEW);
}

/// danger: login: only permanent readers get a follower key, and a withdrawn grant cannot be replayed.
#[test]
fn keeper_move_preserves_two_fixture_fleets_without_expanding_grants() {
    let f = Fixture::new(200);
    let home = f.cold();
    f.name_agent(LOCAL_FLEET_ID, "keeper-agent");
    f.name_agent("peer", "peer-agent");
    let key = |seed: &[u8; 32]| crypto::hex_encode(&crypto::ed25519_public_key(seed));
    let peer_key = key(&[25; 32]);
    let book = fleets::fleets_book_path(&f.store.global_dir);
    let held = json!({"peer":{"acme":{"hash":"fixture","machine":peer_key}}});
    fs::write(&book, held.to_string()).unwrap();
    let mut site = f.site();
    site.fail_before = Some(2);
    assert!(f.run(&home, MoveAction::Apply, &mut site).is_err());
    assert_eq!(site.sent, [1, 2]);
    fs::write(&book, b"{}").unwrap();
    let mut cold = f.site();
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap_err().to_string().contains("follower grants changed"));
    assert!(cold.sent.is_empty());
    f.closed("being moved");
    fs::write(&book, held.to_string()).unwrap();
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved(_)));
    assert_eq!(cold.disk().followers, [
        json!({"key":key(&SEED),"name":LOCAL_FLEET_ID,"rooms":["alpha"]}),
        json!({"key":peer_key,"name":"peer","rooms":["alpha"]}),
    ]);
    assert_eq!(cold.disk().receipt.unwrap()["rows"], 200);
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
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved(_)));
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
    fs::write(&book, json!({"peer":{"acme":{"hash":"fixture","machine":key}}}).to_string()).unwrap();
    let mut site = f.site();
    site.lose_after = Some(1);
    assert!(f.run(&f.cold(), MoveAction::Apply, &mut site).is_err());
    let durable = fs::read(&site.path).unwrap();
    assert_eq!(site.disk().followers.len(), 1);
    f.closed("being moved");
    fs::write(&book, b"{}").unwrap();
    let mut cold = f.site();
    assert!(matches!(f.run(&f.cold(), MoveAction::Apply, &mut cold).unwrap(), MoveOutcome::Moved(_)));
    assert!(cold.sent.is_empty());
    assert_eq!(fs::read(&cold.path).unwrap(), durable);
    f.closed(NEW);
}

/// danger: lost-data: the site may be ready to fence, but line state cannot yet return home.
#[test]
fn keeper_review_refuses_back_before_contacting_the_site() {
    let f = Fixture::new(1);
    let home = f.cold();
    let mut site = f.site();
    assert!(matches!(f.run(&home, MoveAction::Apply, &mut site).unwrap(), MoveOutcome::Moved(_)));
    let state = home.state_file("acme");
    let before = fs::read(&state).unwrap();
    let err = f.run(&f.cold(), MoveAction::Back, &mut site).unwrap_err();
    assert!(err.to_string().contains("until the lines can return"));
    assert_eq!(site.back_requests, 0);
    assert!(!site.disk().backed);
    assert_eq!(fs::read(&state).unwrap(), before);
    f.closed(NEW);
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
    let MoveOutcome::Moved(id) = f.run(&f.cold(), MoveAction::Apply, &mut site).unwrap() else {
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
        assert_eq!(moved.move_id, frozen.move_id);
        assert_eq!(moved.destination.ids["alpha"], "chan_site");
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
