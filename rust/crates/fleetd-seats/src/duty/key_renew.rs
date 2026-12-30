//! The resident makes the key, so nobody is handed it, and the caller needs what `identity.add` asks and nothing more. In this
//! order, and each step only when the one before it was seen: the new key beside the old, bound to the same identity, one
//! signed call with it, the old file linked into `.trash`, the new one in its place, the chat row, the old key's end, one signed
//! call with the old key that must be refused. Before the swap a failure puts everything back; after it the same command
//! finishes the work. No line here holds more of a key than the first letters of its public half.

use super::*;
use super::identity_admin::seat_key_dir;
use crate::identity::store::renew::{self, Step};
use crate::identity::store::{shared, Context, StoreError};
use crate::identity::{check_private, SeatKey};
use std::os::unix::fs::MetadataExt;

const USAGE: &str = "usage: fleet seat key-renew <seat> [--dry-run|--apply]\n  Gives an enrolled seat a new signing key and ends the old one. Its name, rights, rooms and session stay. A preview until --apply.\n  The caller holds identity.add.";

/// As much of a key as is ever shown: twelve letters of its public half.
fn short(public: &str) -> &str { public.get(..12).unwrap_or(public) }

pub(super) fn seat_key_renew(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--apply", "--dry-run"]) {
        Scan::Help => return CliAnswer::refuse(2, USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat key-renew: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    let [seat] = &words[..] else { return CliAnswer::refuse(2, USAGE.into()) };
    if !record::valid_name(seat) { return CliAnswer::refuse(2, USAGE.into()); }
    let apply = flags.contains("--apply") && !flags.contains("--dry-run");
    match renew(duty, call, seat, apply) {
        Ok(lines) => CliAnswer::out(0, lines),
        Err(why) => CliAnswer::refuse(1, format!("fleet seat key-renew {seat}: {why}")),
    }
}

fn load(path: &Path) -> Result<SeatKey, String> {
    check_private(path, "seat key").map_err(|e| e.to_string())?;
    SeatKey::load(path).map_err(|e| e.to_string())
}

fn renew(duty: &SeatsDuty, call: &Call<'_>, seat: &str, apply: bool) -> Result<Vec<String>, String> {
    let refused = |why: String| format!("refused - {why}; nothing was changed");
    let told = |e: StoreError| e.text();
    let context = call.caller.and_then(|caller| Context::from_caller(caller).ok()).ok_or_else(|| refused("this caller has no proved identity".into()))?;
    let held: BTreeSet<String> = context.capabilities.iter().cloned().collect();
    if duty.holds_any(&held, &["identity.add".into()]).map_err(|e| refused(e.detail.unwrap_or_else(|| e.reason.into())))?.is_none() {
        return Err(refused(format!("{} holds no identity.add", context.name.as_deref().unwrap_or("this caller"))));
    }
    let dir = seat_key_dir(&duty.global_dir).and_then(|dir| dir.ok_or_else(|| "seats.key_dir names no key directory".into())).map_err(refused)?;
    // A leading dot alone is not reserved: `.renew-sage` can be another seat. Never stage at a seat's `.json` path.
    let (place, fresh, trash) = (dir.join(format!("{seat}.json")), dir.join(format!(".renew-{seat}.stage")), dir.join(".trash"));
    let store = shared::at(&duty.state_root).map_err(told).map_err(refused)?;
    let limits = *store.limits();
    // One renewal at a time, held to the end: the second is refused before it reads a key.
    let _one = if apply && dir.is_dir() {
        Some(fleetd_infra::fs::LockGuard::try_exclusive(&dir.join(".renew.lock")).map_err(|e| refused(format!("another key renewal is running ({e}); ask again when it is done")))?)
    } else { None };
    let keys = store.read(|s| renew::look(s, &context, seat)).map_err(told).map_err(refused)?;
    if keys.principal_id == context.principal_id {
        return Err(refused("a key does not renew itself, its own answer would be lost; another holder of identity.add does it".into()));
    }
    let in_file = load(&place).map_err(|why| refused(format!("{why}. This command renews a key whose file is on this machine; a seat that has none here gets one from the machine its key is on, or by `{} tick seat_keys`", super::fleetd_word())))?;
    let swapped = keys.new.as_deref() == Some(in_file.public_hex());
    if !swapped && in_file.public_hex() != keys.old {
        return Err(refused(format!("its key file holds {}, and the seat is enrolled with {}", short(in_file.public_hex()), short(&keys.old))));
    }
    // Before Finish, the store's two live rows identify a retry. After Finish, a second name
    // for the archived file identifies the two checks still owed, not another rotation.
    let pending = |new: &str| trash.join(format!("{seat}.{}.pending", short(new)));
    let resume = keys.new.is_none() && pending(&keys.old).try_exists().map_err(|e| refused(e.to_string()))?;
    if !apply {
        return Ok(vec![
            "preview, nothing written".into(),
            if resume { format!("  {seat}: the old key ended; finish checking the change to {} without rotating again", short(&keys.old)) }
            else if swapped { format!("  {seat}: the new key {} is in place and the old one, {}, still passes: this ends it", short(in_file.public_hex()), short(&keys.old)) }
            else { format!("  {seat}: a new key beside {}, seen to sign, put in its place; then the old one is ended and seen refused", short(&keys.old)) },
            format!("  its name, rights, rooms and session stay; the old file goes to {}", trash.display()),
            format!("  `fleet seat key-renew {seat} --apply` does it"),
        ]);
    }
    let chat = duty.seams.chat.as_ref().ok_or_else(|| refused("this front has no chat to move the seat's row in".into()))?;
    // Acquire a short per-step write lease rather than holding one across loopback `session.whoami`
    // RPCs, which would block `hand_over_within`/`retire_within` and freeze the front's snapshot.
    let step = |new: &str, step: Step| {
        let lease = store.hold().map_err(told)?;
        let _gate = (step == Step::Finish).then(|| {
            fleetd_infra::session_gate::enter_write_many(store.root(), std::slice::from_ref(&keys.session_id))
        });
        store.write_under(&lease, |s| renew::take(s, &context, seat, &keys.old, new, step, &limits)).map_err(told)
    };
    let socket = duty.state_root.join("run").join("fleetd.sock");
    let whoami = |key: &Path| chat.whoami(&socket, key).map_err(|e| e.to_string());
    let proved = |key: &Path, public: &str| {
        let said = whoami(key)?;
        let is = |field: &str, want: &str| said["data"][field].as_str() == Some(want);
        if is("public_key_hex", public) && is("principal_id", &keys.principal_id) && is("session_id", &keys.session_id) { return Ok(()); }
        Err(format!("a call signed with the new key was answered {}", said["error"].as_str().unwrap_or("as another identity")))
    };

    let new = if resume || swapped { in_file.public_hex().to_owned() } else {
        if let Some(left) = &keys.new { step(left, Step::Abandon).map_err(refused)?; }
        let gone = |path: &Path| match std::fs::remove_file(path) {
            Err(e) if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Err(format!("{}: {e}", path.display())),
            _ => Ok(()),
        };
        gone(&fresh).and_then(|()| crate::keycheck::mint_own_key(&fresh)).map_err(refused)?;
        let new = load(&fresh).map_err(refused)?.public_hex().to_owned();
        let at = UtcTimestamp::now().map(|t| t.format_utc_seconds().replace([':', '-'], "")).unwrap_or_default();
        let kept = trash.join(format!("{seat}.{at}.{}.json", short(&keys.old)));
        let mut linked = false;
        let mut swap = || -> Result<(), String> {
            step(&new, Step::Begin)?;
            proved(&fresh, &new)?;
            crate::home::create_private_dir(&trash).map_err(|e| e.to_string())?;
            std::fs::hard_link(&place, &kept).map_err(|e| format!("{}: {e}", kept.display()))?;
            linked = true;
            fleetd_infra::fs::sync_dir(&trash).map_err(|e| format!("{}: {e}", trash.display()))?;
            std::fs::rename(&fresh, &place).map_err(|e| format!("{}: {e}", place.display()))
        };
        if let Err(why) = swap() {
            let back = [step(&new, Step::Abandon), gone(&fresh), if linked { gone(&kept) } else { Ok(()) }].into_iter().filter_map(Result::err).collect::<Vec<_>>();
            return Err(if back.is_empty() { format!("{}; the old key passes as before and the new one was put away", refused(why)) }
                else { format!("refused - {why}; the old key passes as before. NOT put away: {}. Run it again", back.join("; ")) });
        }
        new
    };

    let marker = pending(&new);
    let previous = if resume { load(&marker)?.public_hex().to_owned() } else { keys.old.clone() };
    let end = || -> Result<PathBuf, String> {
        fleetd_infra::fs::sync_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let tail = format!(".{}.json", short(&previous));
        let names = |dir: &Path| -> Result<Vec<PathBuf>, String> {
            std::fs::read_dir(dir).and_then(|all| all.map(|e| e.map(|e| e.path())).collect()).map_err(|e| format!("{}: {e}", dir.display()))
        };
        let kept = names(&trash)?.into_iter().find(|path| {
            path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&format!("{seat}.")) && n.ends_with(&tail))
                && load(path).is_ok_and(|key| key.public_hex() == previous)
        }).ok_or("the old key's file is not in .trash")?;
        let of = |path: &Path| std::fs::symlink_metadata(path).map(|m| (m.dev(), m.ino()));
        let archived = of(&kept).map_err(|e| e.to_string())?;
        if resume {
            if of(&marker).map_err(|e| e.to_string())? != archived { return Err("the pending check names another file".into()); }
            return Ok(kept);
        }
        // The key's other names (a seat renamed while it ran keeps its old one): a program started with one reads the new key there too.
        for other in names(&dir)?.into_iter().filter(|path| of(path).ok() == Some(archived)) {
            gone_then_link(&place, &fresh, &other).map_err(|e| format!("{}: {e}", other.display()))?;
        }
        // What the old key signed stays verifiable as this seat's (fleetd-chat store.rs load_keyring).
        duty.write_enrolled_public_half(&dir.join("public").join(format!("{seat}@{}.json", short(&keys.old))), seat, &keys.old).map_err(|e| e.detail.unwrap_or_else(|| e.reason.into()))?;
        chat.renew_key(seat, &keys.old, &new).map_err(|e| e.to_string())?;
        identity::renew_key(&duty.faces_state_dir(), &keys.old, &new).map_err(|e| format!("its face: {}", e.word()))?;
        // Persist the pending check before the transaction; a cut here still has both rows.
        if let Err(e) = std::fs::hard_link(&kept, &marker) {
            if e.kind() != std::io::ErrorKind::AlreadyExists || of(&marker).ok() != Some(archived) { return Err(e.to_string()); }
        }
        fleetd_infra::fs::sync_dir(&trash).map_err(|e| e.to_string())?;
        step(&new, Step::Finish)?;
        Ok(kept)
    };
    let kept = end().map_err(|why| if resume { format!("the old key ended but its check is pending: {why}") } else {
        format!("BOTH KEYS OF {seat} STILL PASS, the old {} and the new {} - {why}. The new key is in place. Run `fleet seat key-renew {seat} --apply` again: it ends the old one", short(&previous), short(&new))
    })?;
    let old = whoami(&kept)?;
    if old["error"] != "authentication_required" {
        return Err(format!("the old key {} was ended, and a call signed with it was NOT refused ({}): it may still pass", short(&previous), old["error"].as_str().unwrap_or("it was served")));
    }
    // A start of the seat may have bound its row to the old key again just before the end; after it none can.
    chat.renew_key(seat, &previous, &new).map_err(|e| format!("the old key {} is ended and refused, but the seat's chat row was not looked at again: {e}", short(&previous)))?;
    proved(&place, &new).map_err(|why| format!("the old key {} is ended and refused, but {why}", short(&previous)))?;
    std::fs::remove_file(&marker).and_then(|()| fleetd_infra::fs::sync_dir(&trash)).map_err(|e| format!("both checks passed but clearing the pending mark failed: {e}"))?;
    Ok(vec![
        format!("{seat} signs with a new key, {}; the old one, {}, was tried and is refused", short(&new), short(&previous)),
        "its name, rights, rooms and session are the same. No restart: every call reads the key file; a call that was open on the old key is refused once and goes through when asked again".into(),
        format!("old file: {}. An ended key is never taken again, so the way back is another new key: `fleet seat key-renew {seat} --apply`", kept.display()),
    ])
}

/// `other` becomes one more name of the file at `place`, by way of `through`, never absent in between.
fn gone_then_link(place: &Path, through: &Path, other: &Path) -> std::io::Result<()> {
    let _ = std::fs::remove_file(through);
    std::fs::hard_link(place, through)?;
    std::fs::rename(through, other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::store::{add, model, Driver, Limits, Sql};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct HandoverProbingChat {
        store: Arc<shared::Shared>,
        whoami_calls: Arc<AtomicUsize>,
    }

    impl crate::record::seams::ChatIdentityRename for HandoverProbingChat {
        fn rename_identity(&self, _: &str, _: &str, _: &str, _: &str) -> Result<(), crate::Error> { Ok(()) }
        fn enrolled(&self, _: &str) -> Result<Option<(String, String)>, crate::Error> { Ok(None) }
        fn others(&self) -> Result<Vec<(String, String, String)>, crate::Error> { Ok(vec![]) }
        fn roster(&self) -> Result<crate::record::RosterView, crate::Error> { Ok(Default::default()) }
        fn renew_key(&self, _: &str, _: &str, _: &str) -> Result<(), crate::Error> { Ok(()) }
        fn whoami(&self, _socket: &Path, key_path: &Path) -> Result<serde_json::Value, crate::Error> {
            self.whoami_calls.fetch_add(1, Ordering::SeqCst);
            // Prove no StoreLease is held across loopback `session.whoami` RPCs: handover must succeed immediately.
            assert!(
                self.store.hand_over_within(Duration::from_millis(50)),
                "StoreLease must not be held across loopback session.whoami RPC"
            );
            self.store.take_back().expect("take back store after handover probe");
            let key = SeatKey::load(key_path).map_err(|e| crate::Error::refused(e.to_string()))?;
            let public = key.public_hex().to_owned();
            let live = self
                .store
                .read(|s| {
                    let rows = s.identities()?;
                    Ok(rows.into_iter().find_map(|row| {
                        let k = row.first().and_then(Sql::as_text)?;
                        if k == public {
                            Some((
                                k.to_owned(),
                                row.get(4).and_then(Sql::as_text).unwrap_or("").to_owned(),
                                row.get(5).and_then(Sql::as_text).unwrap_or("").to_owned(),
                            ))
                        } else {
                            None
                        }
                    }))
                })
                .map_err(|e| crate::Error::refused(e.text()))?;
            Ok(match live {
                Some((public_key_hex, principal_id, session_id)) => serde_json::json!({
                    "ok": true,
                    "data": {
                        "public_key_hex": public_key_hex,
                        "principal_id": principal_id,
                        "session_id": session_id,
                    }
                }),
                None => serde_json::json!({"ok": false, "error": "authentication_required"}),
            })
        }
    }

    // danger: login: holding StoreLease across loopback whoami blocks handover and can serve revoked keys from a stale snapshot
    #[test]
    fn key_renew_releases_store_lease_before_loopback_whoami_rpcs() {
        let base = std::env::temp_dir().join(format!("key-renew-lease-{}", model::new_id()));
        let global = base.join("_global");
        let state = global.join("fleetd-front");
        let keys_dir = global.join("keys");
        for d in [&base, &global, &state, &keys_dir] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"seats.key_dir": keys_dir.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let store = shared::at(&state).expect("open store");
        let limits = Limits::default();
        let text = |s: &str| Sql::Text(s.to_owned());
        store
            .write(|s| {
                s.driver.execute_in_tx(&mut |tx| {
                    tx.execute("INSERT INTO teams VALUES (?)", &[text("team")])?;
                    tx.execute("INSERT INTO projects VALUES (?,?)", &[text("proj"), text("team")])?;
                    tx.execute("INSERT INTO principals VALUES (?)", &[text("p-lead")])?;
                    tx.execute(
                        "INSERT INTO sessions VALUES (?,?,?,?,'ACTIVE')",
                        &[text("proj"), text("s-lead"), text("p-lead"), Sql::Null],
                    )?;
                    tx.execute(
                        "INSERT INTO grants VALUES ('g-add','p-lead','proj',NULL,'identity.add',0)",
                        &[],
                    )?;
                    tx.execute(
                        "INSERT INTO grants VALUES ('g-ev','p-lead','proj',NULL,'events.append',0)",
                        &[],
                    )?;
                    Ok(())
                })
            })
            .unwrap();

        let sage_path = keys_dir.join("sage.json");
        crate::keycheck::mint_own_key(&sage_path).expect("mint sage key");
        let sage_pub = SeatKey::load(&sage_path).unwrap().public_hex().to_owned();

        let lead_ctx = Context {
            principal_id: "p-lead".into(),
            project_id: "proj".into(),
            repo_id: None,
            session_id: "s-lead".into(),
            capabilities: vec!["identity.add".into(), "events.append".into()],
            seat_id: None,
            incarnation_id: None,
            team_id: None,
            name: Some("lead".into()),
            public_key_hex: None,
        };
        let mut add_req = serde_json::Map::new();
        add_req.insert("kind".into(), serde_json::json!("seat"));
        add_req.insert("name".into(), serde_json::json!("sage"));
        add_req.insert("public_key".into(), serde_json::json!(sage_pub));
        add_req.insert("capabilities".into(), serde_json::json!(["events.append"]));
        store
            .write(|s| add::add(s, &lead_ctx, &add_req, None, &limits))
            .expect("enrol sage");

        let whoami_calls = Arc::new(AtomicUsize::new(0));
        let mut duty = SeatsDuty::new(&global, &state, None);
        duty.seams.chat = Some(Arc::new(HandoverProbingChat {
            store: Arc::clone(&store),
            whoami_calls: Arc::clone(&whoami_calls),
        }));

        struct EmptyRoster;
        impl fleetd_infra::duty::Roster for EmptyRoster {
            fn known(&self, _: &str) -> Option<bool> { Some(false) }
        }
        let caller_val = serde_json::json!({
            "principal_id": "p-lead",
            "project_id": "proj",
            "session_id": "s-lead",
            "name": "lead",
            "capabilities": ["identity.add"]
        });
        let req = serde_json::Map::new();
        let call = Call {
            op: "cli.run",
            request: &req,
            caller: Some(&caller_val),
            roster: &EmptyRoster,
            deadline: std::time::Instant::now() + Duration::from_secs(30),
        };
        let out = renew(&duty, &call, "sage", true).expect("key-renew succeeds");
        assert!(whoami_calls.load(Ordering::SeqCst) >= 3, "expected all 3 whoami checks to probe handover");
        assert!(out[0].contains("sage signs with a new key"), "{out:?}");

        store.close();
        let _ = std::fs::remove_dir_all(&base);
    }
}
