use super::*;

const FACE_USAGE: &str = "usage: fleet seat face '<glyph>' [--rechoose]\n\
Claim the one face this seat wears: the calling seat invents its own glyph; --rechoose replants a \
previously chosen face, once.";

pub(super) fn seat_mood(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let register = duty.register();
    let seats = || -> Result<Vec<(String, Value)>, String> {
        let names = register.names().map_err(|e| e.to_string())?;
        Ok(names.into_iter().map(|seat| {
            let project = register.get_map(&seat).ok().flatten().and_then(|m| m.get("project").cloned()).unwrap_or(Value::Null);
            (seat, project)
        }).collect())
    };
    // A settings file that does not read is surfaced, never read as the defaults (an owner's alive.mood off would turn on).
    let settings = match read_settings_map(&duty.global_dir) {
        Ok(map) => map,
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat mood: {e}")),
    };
    let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
    let left = || -> Result<std::collections::BTreeSet<String>, String> {
        let views = duty.seat_views()?;
        let rests = crate::lifecycle::rest_dir(&duty.global_dir);
        Ok(views.into_iter().filter(|v| crate::home::left(&rests, &v.seat, &v.record, v.state, now)).map(|v| v.seat).collect())
    };
    let setting = |key: &str| settings.get(key).cloned().or_else(|| crate::duty::settings::shipped_defaults().get(key).cloned());
    let longest_jobs = |seat: &str, since: f64| crate::seatwords::longest_seat_jobs(seat, &duty.global_dir, &setting, since, now);
    let ctx = crate::mood::Ctx {
        state_dir: duty.global_dir.join(".state"),
        knobs: crate::mood::Knobs::read(&settings),
        caller: call.caller_text("name"),
        seats: &seats,
        left: &left,
        roster: call.roster,
        longest_jobs: &longest_jobs,
        now,
    };
    crate::mood::verb(&ctx, rest)
}

pub(super) fn face(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--rechoose"]) {
        Scan::Help => return CliAnswer::refuse(2, FACE_USAGE.into()),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat face: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if words.is_empty() { return CliAnswer::refuse(2, FACE_USAGE.into()); }
    let (Some(seat_id), Some(key)) = (call.caller_text("seat_id"), call.caller_text("public_key_hex")) else {
        return CliAnswer::refuse(1, "fleet seat face: this caller has no enrolled seat key".into());
    };
    if seat_id.is_empty() { return CliAnswer::refuse(1, "fleet seat face: this caller has no enrolled seat key".into()); }
    let name = call.caller_text("name").unwrap_or("").to_owned();
    let Some(now) = UtcTimestamp::now().map(|t| t.as_unix_f64() as i64) else {
        return CliAnswer::refuse(1, "fleet seat face: the wall clock reads no UTC instant".into());
    };
    let state_dir = duty.faces_state_dir();
    let _ = crate::home::create_private_dir(&state_dir);
    let rules = match face_rules(&duty.global_dir, &duty.state_root) {
        Ok(rules) => rules,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat face: {why}")),
    };
    let (glyph, session) = (words.join(" "), call.request.get("session").and_then(Value::as_str));
    let names_now = || duty.names_now();
    let names = identity::Names { mine: &name, now: &names_now };
    if flags.contains("--rechoose") {
        return match identity::rechoose(&state_dir, key, &names, &glyph, &rules, now, session) {
            Ok(row) => {
                mirror_face(&duty.register(), &name, &row);
                let mut answer = CliAnswer::out(0, vec![format!("{name} re-chose {}, was {}", row.face.as_deref().unwrap_or("one"), row.previous_face.as_deref().filter(|f| !f.is_empty()).unwrap_or("one"))]);
                agentmint_face(duty, &name, row.face.as_deref(), &mut answer);
                answer
            }
            Err(err) => CliAnswer::refuse(1, rechoose_refusal(&name, &err, current_face(&state_dir, key).as_ref())),
        };
    }
    match identity::claim(&state_dir, key, &names, &glyph, &rules, now, session) {
        Ok(row) => {
            mirror_face(&duty.register(), &name, &row);
            let worn = row.face.as_deref().unwrap_or("");
            let mut answer = CliAnswer::out(0, vec![format!("{name} wears {worn}")]);
            if worn != glyph.trim() { answer.notes.push(format!("you typed {}: a face is kept in its Unicode NFKC form, which turns some look-alike marks into others", glyph.trim())); }
            agentmint_face(duty, &name, row.face.as_deref(), &mut answer);
            answer
        }
        Err(err) => CliAnswer::refuse(1, claim_refusal(&name, &err, current_face(&state_dir, key).as_ref())),
    }
}

fn claim_refusal(name: &str, err: &FaceError, row: Option<&identity::FaceRow>) -> String {
    match err {
        FaceError::Immutable => format!("fleet seat face: a face is claimed once; {name} already wears {}", worn(row, true)),
        FaceError::Taken { namespace, holder } => taken_line(namespace, holder.as_deref()),
        FaceError::NamesUnread(why) => names_unread_line(why),
        other => format!("fleet seat face: {}", other.word()),
    }
}

/// The `kaomoji_taken` refusal, naming the namespace that holds the face and, under the pair binding, the holder.
fn taken_line(namespace: &str, holder: Option<&str>) -> String {
    match holder {
        Some(holder) => format!("fleet seat face: that face is already claimed in {namespace} by {holder}, a name that looks like yours"),
        None => format!("fleet seat face: that face is already claimed in {namespace}"),
    }
}

fn names_unread_line(why: &str) -> String {
    format!("fleet seat face: another seat wears that face, and whether its name looks like yours is not known ({why}); nothing was written, claim it again")
}

fn worn(row: Option<&identity::FaceRow>, face: bool) -> String {
    row.and_then(|r| if face { r.face.as_ref() } else { r.previous_face.as_ref() }).filter(|t| !t.is_empty()).cloned().unwrap_or_else(|| "one".to_owned())
}

fn rechoose_refusal(name: &str, err: &FaceError, row: Option<&identity::FaceRow>) -> String {
    match err {
        FaceError::RechooseUsed => format!("fleet seat face --rechoose: {name} already re-chose once, from {} to {}; a face is re-chosen once", worn(row, false), worn(row, true)),
        FaceError::RechooseTooLate => format!("fleet seat face --rechoose: {name} planted {} after 2026-11-22T21:45Z, inventing its own face; only a face planted before then may be re-chosen", worn(row, true)),
        FaceError::RechooseSame => format!("fleet seat face --rechoose: {name} already wears {}; name a different face to re-choose", worn(row, true)),
        FaceError::NoFace => format!("fleet seat face --rechoose: {name} wears no face yet; claim one with `fleet seat face '<glyph>'`"),
        FaceError::Taken { namespace, holder } => taken_line(namespace, holder.as_deref()),
        FaceError::NamesUnread(why) => names_unread_line(why),
        other => format!("fleet seat face: {}", other.word()),
    }
}

fn current_face(state_dir: &Path, key: &str) -> Option<identity::FaceRow> {
    match identity::faces_read(&identity::path_for(state_dir)) { FacesRead::Read(rows) => identity::for_key(&rows, key), _ => None }
}

fn mirror_face(register: &Register, seat: &str, row: &identity::FaceRow) {
    let _ = register.update_map(seat, |map| {
        if map.get("face").and_then(Value::as_str) == row.face.as_deref() { return false; }
        for (key, value) in [("face", &row.face), ("face_at", &row.set_at), ("face_session", &row.session)] {
            map.insert(key.into(), value.clone().map(Value::from).unwrap_or(Value::Null));
        }
        true
    });
}

/// The face claim's settings (`identity::FaceRules`), each read as [`fleet_setting`] reads it.
pub(crate) fn face_rules(global: &Path, state_root: &Path) -> Result<identity::FaceRules, String> {
    let file = read_settings_map(global)?;
    identity::FaceRules::read(&|key| fleet_setting(&file, key, state_root))
}

/// The agent service's settings (crate::agentmint), each read as [`fleet_setting`] reads it.
fn agentmint_knobs(duty: &SeatsDuty) -> Result<crate::agentmint::Knobs, String> {
    let file = read_settings_map(&duty.global_dir)?;
    crate::agentmint::Knobs::read(&|key| fleet_setting(&file, key, &duty.state_root))
}

fn minted_line(seat: &str, minted: &crate::agentmint::Minted) -> String {
    match minted {
        crate::agentmint::Minted::Wrote { agent, path } => format!("agentmint: {seat} is {agent}; its key is written to {} (mode 600)", path.display()),
        crate::agentmint::Minted::Held { agent, path } => format!("agentmint: {seat} already holds a key at {}; kept as {agent}, nothing minted", path.display()),
    }
}

/// Keep the agent a seat's key belongs to in its record (crate::agentmint::AGENT_ID_FIELD), so a rename, which moves the
/// record whole, keeps it. A newly written key's agent replaces whatever was stored; a held key's is written only when
/// none is.
fn keep_agent_id(register: &Register, seat: &str, minted: &crate::agentmint::Minted) -> Result<(), String> {
    use crate::agentmint::{Minted, AGENT_ID_FIELD};
    let (agent, wrote) = match minted { Minted::Wrote { agent, .. } => (agent, true), Minted::Held { agent, .. } => (agent, false) };
    let was = match register.get_map(seat) {
        Ok(Some(map)) => map,
        Ok(None) => return Err(format!("{seat} has no record to keep {agent} in")),
        Err(e) => return Err(format!("{seat}'s record does not read ({e}), so {agent} is not kept in it")),
    };
    let stored = was.get(AGENT_ID_FIELD).and_then(Value::as_str);
    if stored == Some(agent.as_str()) || (!wrote && stored.is_some()) { return Ok(()); }
    let mut map = was.clone();
    map.insert(AGENT_ID_FIELD.into(), Value::from(agent.as_str()));
    record::put_changed(register, seat, &was, &map).map_err(|e| format!("{seat}'s record did not take {agent} ({e})"))
}

/// `agentmint.mint_on_add`: the seat just recorded becomes its own agent on the agent service (crate::agentmint). A mint that does not
/// happen leaves the seat added and says why.
pub(super) fn agentmint_on_add(duty: &SeatsDuty, register: &Register, seat: &str, record: &Map<String, Value>, answer: &mut CliAnswer) {
    let knobs = match agentmint_knobs(duty) {
        Ok(knobs) if !knobs.mint_on_add => return,
        Ok(knobs) => knobs,
        Err(why) => return answer.notes.push(format!("agentmint: {seat} is not an agent on the agent service: {why}; the seat is added, and `fleet seat agent-mint {seat}` mints it once that reads")),
    };
    let minted = register.names().map_err(|e| format!("the register does not read ({e})"))
        .and_then(|others| crate::agentmint::mint(&duty.global_dir, seat, record, &others, &knobs, &mut crate::agentmint::OwnerSlot::default()));
    match minted {
        Ok(minted) => {
            answer.lines.push(minted_line(seat, &minted));
            if let Err(why) = keep_agent_id(register, seat, &minted) { answer.notes.push(format!("agentmint: {why}")); }
            // A face the seat already wears (a re-add under a name whose claim stands) goes to its agent now, as agent-mint sends it.
            agentmint_face(duty, seat, face_worn(&worn_faces(duty).0, seat, record), answer);
        }
        Err(why) => answer.notes.push(format!("agentmint: {seat} is not an agent on the agent service: {why}; the seat is added, and `fleet seat agent-mint {seat}` tries again")),
    }
}

/// What [`agentmint_on_add`] and a later face claim would do for the seat `record` is about to record, from the gates they read
/// (crate::agentmint::plan, `agentmint.mint_on_add`, `agentmint.face_mirror`): its agent key line, then its face line. Nothing is
/// asked of the agent service and no key file is opened.
pub(super) fn agentmint_plan_on_add(duty: &SeatsDuty, register: &Register, seat: &str, record: &Map<String, Value>) -> [String; 2] {
    use crate::agentmint::Plan;
    let knobs = agentmint_knobs(duty);
    let (agent, key_comes) = match &knobs {
        Err(why) => (format!("agent key: not minted at add: {why}"), false),
        Ok(knobs) if !knobs.mint_on_add => match crate::agentmint::held(&duty.global_dir, seat, record, knobs) {
            Ok(Some(_)) => ("agent key: off (agentmint.mint_on_add false); the seat already holds one".to_owned(), true),
            _ => ("agent key: off (agentmint.mint_on_add false)".to_owned(), false),
        },
        Ok(knobs) => match register.names().map_err(|e| format!("the register does not read ({e})"))
            .and_then(|others| crate::agentmint::plan(&duty.global_dir, seat, record, &others, knobs)) {
            Ok(Plan::Held(crate::agentmint::Minted::Held { agent, path } | crate::agentmint::Minted::Wrote { agent, path })) =>
                (format!("agent key: already held at {}, kept as {agent}; nothing minted", path.display()), true),
            Ok(Plan::Mint { agent, .. }) =>
                (format!("agent key: minted at add as {agent} (agentmint.mint_on_add on); whether it is granted is decided by the agent service at mint"), true),
            Err(why) => (format!("agent key: not minted at add: {why}"), false),
        },
    };
    let worn = worn_faces(duty).0;
    let (face, when) = match face_worn(&worn, seat, record) {
        Some(face) => (format!("{face} already worn"), "at add"),
        None => ("none until `fleet seat face '<glyph>'`".to_owned(), "then"),
    };
    let sent = match &knobs {
        Err(why) => format!("whether it is sent to the agent service is not known ({why})"),
        Ok(knobs) if !knobs.face_mirror => "not sent to the agent service (agentmint.face_mirror off)".to_owned(),
        Ok(_) if key_comes => format!("sent to the agent service {when} (agentmint.face_mirror on)"),
        Ok(_) => "sent to the agent service only once the seat holds an agent key, which this add does not mint (agentmint.face_mirror on)".to_owned(),
    };
    [agent, format!("face: {face}; {sent}")]
}

/// A face the seat now wears, mirrored to its agent on the agent service with its own key (crate::agentmint::mirror_face), the
/// agent its record stores first. Silent for a seat that holds no key (it has no agent to wear it) and while
/// `agentmint.face_mirror` is off; every other face that is not sent is named.
fn agentmint_face(duty: &SeatsDuty, seat: &str, face: Option<&str>, answer: &mut CliAnswer) {
    let Some(face) = face.filter(|f| !f.is_empty()) else { return };
    let not_sent = |why: String| format!("agentmint: {seat}'s face is not mirrored: {why}");
    // The canonical face (identity::validate, the vendored kaomoji_id rule) at the claim's own limit.
    let rules = match face_rules(&duty.global_dir, &duty.state_root) { Ok(rules) => rules, Err(why) => return answer.notes.push(not_sent(why)) };
    let face = match identity::validate(face, rules.max_chars) { Ok(face) => face, Err(err) => return answer.notes.push(not_sent(format!("{face} is no face ({err})"))) };
    let record = match duty.register().get_map(seat) {
        Ok(record) => record.unwrap_or_default(),
        Err(e) => return answer.notes.push(not_sent(format!("its record does not read ({e})"))),
    };
    let knobs = match agentmint_knobs(duty) { Ok(knobs) => knobs, Err(why) => return answer.notes.push(not_sent(why)) };
    let unsent = match crate::agentmint::mirror_face(&duty.global_dir, seat, &record, &face, &knobs) {
        None => None,
        Some(Ok(line)) => { answer.lines.push(line); None }
        Some(Err(crate::agentmint::Unsent::ForGood(why))) => { answer.notes.push(why); None }
        Some(Err(crate::agentmint::Unsent::ForNow(why))) => {
            answer.notes.push(format!("{why}. It is sent again every {} s by itself, or now with `fleet seat agent-mint --faces {seat}`", knobs.face_retry_s));
            Some(json!({"face": face, "why": why}))
        }
    };
    if let Err(why) = keep_unsent(&duty.register(), seat, unsent) { answer.notes.push(format!("agentmint: {why}, so only `fleet seat agent-mint --faces {seat}` sends it again")); }
}

/// Keep a face the agent service refused for now in the seat's record ([`crate::agentmint::UNSENT_FIELD`]) for the next try,
/// or take the field out once there is none to send. A seat with no record keeps nothing, and a record that already reads so
/// is not written.
fn keep_unsent(register: &Register, seat: &str, unsent: Option<Value>) -> Result<(), String> {
    use crate::agentmint::UNSENT_FIELD;
    let Some(was) = register.get_map(seat).map_err(|e| format!("{seat}'s record does not read ({e})"))? else { return Ok(()) };
    if was.get(UNSENT_FIELD) == unsent.as_ref() { return Ok(()); }
    let mut map = was.clone();
    match unsent {
        Some(row) => map.insert(UNSENT_FIELD.into(), row),
        None => map.remove(UNSENT_FIELD),
    };
    record::put_changed(register, seat, &was, &map).map_err(|e| format!("{seat}'s record did not take what is still to send ({e})"))
}

/// The face each seat wears, by the name it has now (lowercased): its claim ([`SeatsDuty::faces_now`]), else its record's
/// mirror of that claim. The second value names a claims file that did not read.
fn worn_faces(duty: &SeatsDuty) -> (std::collections::BTreeMap<String, String>, Option<String>) {
    match duty.faces_now().0 {
        FacesRead::Read(rows) => (rows.into_values().filter_map(|row| Some((row.name?.to_lowercase(), row.face.filter(|f| !f.is_empty())?))).collect(), None),
        FacesRead::Unreadable(why) => (Default::default(), Some(format!("the faces file did not read ({why}); each face is read from its seat's record"))),
        _ => Default::default(),
    }
}

fn face_worn<'a>(faces: &'a std::collections::BTreeMap<String, String>, seat: &str, record: &'a Map<String, Value>) -> Option<&'a str> {
    faces.get(&seat.to_lowercase()).map(String::as_str).or_else(|| record.get("face").and_then(Value::as_str).filter(|f| !f.is_empty()))
}

const AGENT_MINT_USAGE: &str = "usage: fleet seat agent-mint <seat> [<seat> ...] [--dry-run] | --faces [<seat> ...] [--dry-run]\n\
Make each recorded seat its own agent on the agent service with its own key, through the owner key agentmint.owner_key_file names (agentmint.*); \
a seat that already holds a key is kept, the agent its key belongs to is kept in its record, and the face it wears is mirrored to that agent. \
--faces mints nothing: for every seat (or each one named) it mirrors the face of a seat that holds a key and says what it did for each. \
--dry-run calls nothing.";

/// `fleet seat agent-mint <seat>... [--dry-run]` (crate::agentmint): what `agentmint.mint_on_add` does at add, for seats already
/// recorded (the backfill), plus the face a seat that already holds a key wears. `--faces [<seat>...]` is the face backfill
/// alone, over every recorded seat when none is named. Each seat is the caller's own or needs seats.manage; one owner key
/// serves the batch.
pub(super) fn seat_agent_mint(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (seats, flags) = match parse(rest, &["--dry-run", "--faces"]) {
        Scan::Words(words, flags) if !words.is_empty() || flags.contains("--faces") => (words, flags),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat agent-mint: {flag} is not a flag it takes")),
        _ => return CliAnswer::refuse(2, AGENT_MINT_USAGE.into()),
    };
    let register = duty.register();
    let mut others = match register.names() {
        Ok(names) => names,
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat agent-mint: the register does not read ({e})")),
    };
    let seats = if seats.is_empty() { others.iter().cloned().collect() } else { seats };
    for seat in &seats {
        if !record::valid_name(seat) { return CliAnswer::refuse(2, format!("fleet seat agent-mint: {seat:?} is not a seat name")); }
        if let Some(denied) = may_act(duty, call, "agent-mint", seat, false) { return denied; }
    }
    let mut records = Vec::new();
    for seat in &seats {
        match register.get_map(seat) {
            Ok(Some(record)) => records.push((seat.as_str(), record)),
            Ok(None) => return CliAnswer::refuse(1, format!("fleet seat agent-mint: {seat} has no record; `fleet seat add` records it first")),
            Err(e) => return CliAnswer::refuse(1, format!("fleet seat agent-mint: {seat}'s record does not read ({e})")),
        }
    }
    let knobs = match agentmint_knobs(duty) {
        Ok(knobs) => knobs,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat agent-mint: {why}")),
    };
    let dry_run = flags.contains("--dry-run");
    if flags.contains("--faces") { return agent_faces(duty, &register, &records, &knobs, dry_run); }
    // One agent per seat: two seats of this batch, or one and a recorded seat, that fold to one agent id would share it.
    others.extend(seats.iter().cloned());
    for seat in &seats {
        if let Some(why) = crate::agentmint::fold_refusal(seat, &others) { return CliAnswer::refuse(1, format!("fleet seat agent-mint: {why}")); }
    }
    let (faces, unread) = worn_faces(duty);
    let mut answer = CliAnswer::out(0, Vec::new());
    answer.notes.extend(unread.map(|why| format!("agentmint: {why}")));
    let mut owner = crate::agentmint::OwnerSlot::default();
    for (seat, record) in &records {
        if dry_run {
            let planned = crate::agentmint::held(&duty.global_dir, seat, record, &knobs).and_then(|held| match held {
                Some(held) => Ok(minted_line(seat, &held)),
                None => Ok(format!("plan: {seat} -> agent:{} external, owner {}, key {}, cli_preference {}", crate::agentmint::seat_slug(seat).unwrap_or_default(),
                    if knobs.owner.is_empty() { "(agentmint.owner unset)" } else { knobs.owner.as_str() },
                    knobs.key_path(&duty.global_dir, seat).map_or_else(|why| why, |p| p.display().to_string()),
                    crate::agentmint::cli_preference(&knobs, record)?)),
            });
            let line = match planned {
                Ok(line) => line,
                Err(why) => { answer.rc = 1; answer.notes.push(format!("agentmint: {seat}: {why}")); continue; }
            };
            answer.lines.push(line);
            continue;
        }
        match crate::agentmint::mint(&duty.global_dir, seat, record, &others, &knobs, &mut owner) {
            Ok(minted) => {
                answer.lines.push(minted_line(seat, &minted));
                if let Err(why) = keep_agent_id(&register, seat, &minted) { answer.rc = 1; answer.notes.push(format!("agentmint: {why}")); }
                agentmint_face(duty, seat, face_worn(&faces, seat, record), &mut answer);
            }
            Err(why) => { answer.rc = 1; answer.notes.push(format!("agentmint: {seat} is not an agent on the agent service: {why}")); }
        }
    }
    answer
}

/// `fleet seat agent-mint --faces`: the face of each seat that holds a key, mirrored to its agent (the agent its record
/// stores, kept there now if it was not); nothing is minted. One line a seat says what was done, and a face that was not
/// sent makes the exit 1.
fn agent_faces(duty: &SeatsDuty, register: &Register, records: &[(&str, Map<String, Value>)], knobs: &crate::agentmint::Knobs, dry_run: bool) -> CliAnswer {
    if !knobs.face_mirror && !dry_run {
        return CliAnswer::refuse(1, "fleet seat agent-mint --faces: agentmint.face_mirror is off, so no face is sent; nothing asked".into());
    }
    let (faces, unread) = worn_faces(duty);
    let mut answer = CliAnswer::out(0, Vec::new());
    answer.notes.extend(unread.map(|why| format!("agentmint: {why}")));
    if records.is_empty() { answer.lines.push("agentmint: no seat is recorded; nothing asked".into()); }
    for (seat, record) in records {
        let held = match crate::agentmint::held(&duty.global_dir, seat, record, knobs) {
            Ok(Some(held)) => held,
            Ok(None) => { answer.lines.push(format!("agentmint: {seat} holds no key; nothing asked")); continue; }
            Err(why) => { answer.rc = 1; answer.notes.push(format!("agentmint: {seat}: {why}")); continue; }
        };
        let Some(face) = face_worn(&faces, seat, record) else {
            answer.lines.push(format!("agentmint: {seat} wears no face; nothing asked"));
            continue;
        };
        let crate::agentmint::Minted::Held { agent, .. } = &held else { continue };
        if dry_run { answer.lines.push(format!("plan: {seat} -> {agent} wears {face}")); continue; }
        if let Err(why) = keep_agent_id(register, seat, &held) { answer.rc = 1; answer.notes.push(format!("agentmint: {why}")); continue; }
        let said = (answer.lines.len(), answer.notes.len());
        agentmint_face(duty, seat, Some(face), &mut answer);
        if answer.notes.len() > said.1 || answer.lines.len() == said.0 { answer.rc = 1; }
    }
    answer
}

impl SeatsDuty {
    pub(super) fn faces_state_dir(&self) -> PathBuf { identity::state_dir_of(&self.global_dir) }

    /// The claimed faces, each under the name its key's seat has now. A claim is stored with the name of that day and a
    /// rename does not touch it, so a read by the stored name misses every seat renamed since. A key no seat holds keeps
    /// the stored name. The second value says why the names could not be checked, when the identity store did not read.
    pub(super) fn faces_now(&self) -> (FacesRead, Option<String>) {
        let mut read = identity::faces_read(&identity::path_for(&self.faces_state_dir()));
        let FacesRead::Read(rows) = &mut read else { return (read, None) };
        match self.names_now() {
            Ok(names) => for (key, name) in names { if let Some(row) = rows.get_mut(&key) { row.name = Some(name); } },
            Err(why) => return (read, Some(why)),
        }
        (read, None)
    }

    /// Each claimed face whose seat was renamed since the claim gets the name its seat has now, there and in the seat's record: what is said of each.
    pub(crate) fn keep_face_names(&self) -> Result<Vec<(String, String)>, String> {
        let state_dir = self.faces_state_dir();
        let FacesRead::Read(rows) = identity::faces_read(&identity::path_for(&state_dir)) else { return Ok(Vec::new()) };
        let held: std::collections::BTreeSet<&str> = rows.values().filter_map(|row| row.name.as_deref()).collect();
        // A name another claim already reads by is left: moving this one there would hide one of the two.
        let late: Vec<(String, String)> = self.names_now()?.into_iter()
            .filter(|(key, name)| rows.get(key).is_some_and(|row| row.name.as_deref() != Some(name.as_str())) && !held.contains(name.as_str()))
            .collect();
        if late.is_empty() { return Ok(Vec::new()); }
        let rules = face_rules(&self.global_dir, &self.state_root)?;
        let names_now = || self.names_now();
        Ok(late.into_iter().filter_map(|(key, name)| {
            let said = match identity::rename(&state_dir, &key, &identity::Names { mine: &name, now: &names_now }, &rules) {
                Ok(row) => {
                    let row = row?;
                    mirror_face(&self.register(), &name, &row);
                    format!("its face {} reads by its name again; the claim still said {}", row.face.as_deref().unwrap_or("?"), row.name.as_deref().unwrap_or("nobody"))
                }
                Err(err) => format!("its face keeps the old name: {}", err.word()),
            };
            Some((name, said))
        }).collect())
    }

    /// The face the seat's key wears now, by the name it has now; Err when a claim could be hidden.
    pub(crate) fn face_worn(&self, seat: &str) -> Result<Option<String>, String> {
        match self.faces_now() {
            (_, Some(why)) => Err(why),
            (FacesRead::Read(rows), None) => Ok(rows.into_values().find(|row| row.name.as_deref() == Some(seat)).and_then(|row| row.face)),
            (FacesRead::Absent, None) => Ok(None),
            _ => Err("the faces file does not read".to_owned()),
        }
    }

    /// The name each enrolled key (hex) has now, or why the identity store did not say.
    pub(super) fn names_now(&self) -> Result<std::collections::BTreeMap<String, String>, String> {
        let Some(store) = identity::store::shared::held_at(&self.state_root) else {
            // No store on this estate is nobody enrolled, so nobody renamed; one that is there and not open is unread.
            let there = std::fs::symlink_metadata(self.state_root.join("state.sqlite3")).is_ok();
            return if there { Err("the identity store is not open in this process".to_owned()) } else { Ok(Default::default()) };
        };
        let keys = store.read(|opened| opened.identities()).map_err(|err| format!("the identity store did not read ({})", err.text()))?;
        let text = |key: &[identity::store::Sql], i: usize| key.get(i).and_then(identity::store::Sql::as_text).map(str::to_owned);
        Ok(keys.iter().filter_map(|key| Some((text(key, 0)?, text(key, 1)?))).collect())
    }

    /// Send each face the agent service refused for now again (crate::facemirror): what changed, a line each. A refusal in
    /// the words already said is not said again, and nothing is asked while `agentmint.face_mirror` is off.
    pub fn resend_faces(&self) -> Result<Vec<(String, String)>, String> {
        if !agentmint_knobs(self)?.face_mirror { return Ok(Vec::new()); }
        let register = self.register();
        let names = register.names().map_err(|e| format!("the seat register did not read: {e}"))?;
        let kept = |seat: &str| register.get_map(seat).ok().flatten().filter(|record| record.contains_key(crate::agentmint::UNSENT_FIELD));
        let owed: Vec<_> = names.into_iter().filter_map(|seat| kept(&seat).map(|record| (seat, record))).collect();
        if owed.is_empty() { return Ok(Vec::new()); }
        let faces = worn_faces(self).0;
        let mut said = Vec::new();
        for (seat, record) in owed {
            let mut answer = CliAnswer::out(0, Vec::new());
            agentmint_face(self, &seat, face_worn(&faces, &seat, &record), &mut answer);
            let same = kept(&seat).is_some_and(|now| now.get(crate::agentmint::UNSENT_FIELD) == record.get(crate::agentmint::UNSENT_FIELD));
            if !same { said.extend(answer.lines.into_iter().chain(answer.notes).map(|line| (seat.clone(), line))); }
        }
        Ok(said)
    }
}
