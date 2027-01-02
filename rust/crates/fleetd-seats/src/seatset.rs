
use super::{may_act, registry_json, SeatsDuty};
use crate::keycheck::ROLE_RIGHTS;
use crate::record;
use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub(super) const USAGE: &str = "usage: fleet seat set <seat> --project NAME | --node ALIAS | --family WORD | --role WORD [--with-rights] | --drop-right CAPABILITY --why TEXT | --area TEXT|none | --effort LEVEL|none | --cwd PATH [--move] | --directory PATH \
| --external-proxy-port PORT [--unit UNIT] | --pane-host NAME | --qualified N --why TEXT [--until T] [--pool ID] \
| --until T|none | --repo PATH | --model M | --launcher PATH|none | --proxy-exe PATH|none | --engine-held TEXT|none [--until T] \
| --chats-to-training TEXT|true|false|none | --test none --because WHY | --stays | (--env KEY=VALUE | --unset-env KEY)...\n\
--stays makes an expert a seat that stays: no clock stops it, and its topic is still asked.\n\
--test none takes a test mark off an agent that stays: no end refuses its starts, and its next start says no TEST.\n\
--role WORD records the role and names the rights it would bring (seats.role_grants) without giving one;\n\
--with-rights on the same call gives them to the seat's key.\n\
--drop-right CAPABILITY takes that one right from the seat's key and leaves its others, the key and its id.\n\
Whoever could give the right may take it, never from a key holding a right the caller does not hold.\n\
--why TEXT is recorded with it in the identity log.\n\
--cwd PATH moves the seat's working folder everywhere its record spells it: worktree, the cwd and\n\
room_worktree it carries, minted_home.cwd, and a wall park's binding, re-bound so a parked seat still wakes.\n\
--cwd NEW --move also moves the room itself: `git worktree move` in the repository that owns it, `git worktree\n\
repair` for each worktree nested in it, and a Claude seat's transcript folder for that cwd, then the record as --cwd\n\
writes it. A failure at any step moves everything back and writes nothing. NEW must not be there yet. A seat that\n\
is running is never moved under its process: the move is checked now and waits on its record (pending_move), and\n\
its next relaunch or start applies it after the old process has ended and before the new one starts; a move that\n\
fails there starts it in its old room, keeps the move pending and tells the integrator. --cwd OLD --move withdraws it.\n\
NEW in another repository's <repo>-wt room directory gets a fresh room there the same way, and OLD stays as it is.\n\
A room that is gone is made fresh by --cwd NEW --move (NEW may be the record's own path): a detached worktree at\n\
origin/main of the repository whose <repo>-wt room directory holds NEW, the seat-room door\n\
(`fab work claim` makes lane rooms). NEW must not be there, or be empty.\n\
A running seat whose room is gone is refused: a missing room is no proof its process is gone, and nothing is written.\n\
--launcher PATH records the seat's own launcher, an executable on the host this verb runs on: a start\n\
runs `PATH --fleet SEAT CWD -- [--resume SESSION] [FIRST TURN]` in the seat's pane, and that script is its\n\
recipe (a direct-vendor node seat: its node kit's launch script). `none` clears it.\n\
--proxy-exe PATH records the seat's own proxy binary (its record's `proxy_exe`), an absolute executable\n\
file on the host this verb runs on: starts, restarts and reboots run that exact binary instead of\n\
`seats.proxy_exe_families`, `seats.proxy_exe` or a template unit running another binary. Writing it does\n\
not touch a running proxy. `none` clears it.\n\
--until T|none, --repo PATH and --model M are a DRIVEN vendor-cli seat's driver fields: the coordinator's stop instant, the clone it confirms a claimed sha in, and the model\n\
its command runs. --model moves the record's model, the `--model` token in `agent_cmd` and the model its\n\
`require_cmd` names, because those three are one fact; --repo moves the clone and the `cd` the command\n\
opens with. T is YYYY-MM-DDTHH:MM:SSZ or epoch seconds, and `none` clears it. A seat whose record names\n\
no driver_state refuses all three. Each spawn refusal for a driven seat names this verb as its cure.\n\
--directory PATH records the seat's own folder (its record's `directory`, fleet/656): the folder a reader\n\
of the seat's proxy config.yaml resolves, so a record imported from a scratch state root can be pointed at\n\
the folder that exists. PATH is absolute and an existing directory on the host the verb runs on.\n\
--unit UNIT, beside --external-proxy-port, records the user unit that runs that proxy (its record's `proxy_unit`): a\n\
start that finds the port down asks the user manager to start it, and never stops it.\n\
--engine-held TEXT [--until T] states that the seat's model engine holds its turn (its local engine is down, its gate waits\n\
on it): the seat keeps its program and its turn, reads Cut off naming TEXT on seat state, seat status and the boards, and\n\
seat-events pages no seat-stall for it. Nothing is stopped, frozen or typed. The seat itself (or the engine gate its\n\
harness runs) may say it; `none` ends it, and a passed --until ends it by itself.\n\
--env KEY=VALUE and --unset-env KEY, each repeatable and together one leg, edit the leading environment\n\
assignments of the record's agent_cmd: a KEY it spells is replaced in place (or dropped), a KEY it does not\n\
spell is added at the front in the order asked, and every other byte of the command stays. A line that opens\n\
`cd DIR &&` takes them after it, so they reach the program. require_cmd moves with it where it spells the\n\
same assignment (KEY with the same old value). KEY is [A-Z_][A-Z0-9_]*; a VALUE is shell-quoted when it needs\n\
it and may hold no NUL or line break. A KEY naming KEY, TOKEN, SECRET, PASS or AUTH has its values printed as\n\
<redacted>. A record with no agent_cmd refuses.";

const LEGS: [&str; 19] = ["--test", "--project", "--node", "--family", "--cwd", "--directory", "--external-proxy-port", "--pane-host",
    "--qualified", "--repo", "--model", "--launcher", "--proxy-exe", "--engine-held", "--role", "--effort", "--chats-to-training", "--area", "--drop-right"];

pub(super) fn unchanged(subject: &str, state: &str) -> CliAnswer {
    CliAnswer::out(0, vec![format!("{subject}: already {state}: nothing was written and nobody was told")])
}

pub(super) enum Parsed {
    /// Positionals, and each flag seen: a valued flag's value, a bare flag's None.
    Words(Vec<String>, BTreeMap<String, Option<String>>),
    /// A help ask or a malformed flag: the verb answers its usage (exit 2).
    Usage(String),
    NotServed(String),
}

pub(super) fn parse(args: &[String], valued: &[&str], flags: &[&str]) -> Parsed {
    let (mut out, mut seen, mut i) = (Vec::new(), BTreeMap::new(), 0);
    while i < args.len() {
        let word = args[i].as_str();
        if super::HELP.contains(&word) { return Parsed::Usage(format!("{word} asks for usage")); }
        if valued.contains(&word) {
            if i + 1 >= args.len() || seen.contains_key(word) { return Parsed::Usage(format!("{word} wants one value")); }
            seen.insert(word.to_owned(), Some(args[i + 1].clone()));
            i += 2;
        } else if flags.contains(&word) {
            seen.insert(word.to_owned(), None);
            i += 1;
        } else if word.starts_with("--") {
            if let Some(h) = args[i + 1..].iter().find(|w| super::HELP.contains(&w.as_str())) { return Parsed::Usage(format!("{h} asks for usage")); }
            return Parsed::NotServed(format!("{word} is not served here"));
        } else {
            out.push(word.to_owned());
            i += 1;
        }
    }
    Parsed::Words(out, seen)
}

pub(super) fn not_served(note: String) -> CliAnswer { CliAnswer { lines: Vec::new(), notes: vec![note], rc: 2 } }

pub(super) fn serve(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let mut valued: Vec<&str> = LEGS.to_vec();
    valued.extend(["--until", "--why", "--pool", "--unit", "--because"]);
    let (rest, env) = match env_asks(rest) {
        Ok(got) => got,
        Err(answer) => return answer,
    };
    let (words, flags) = match parse(&rest, &valued, &["--move", "--with-rights", "--stays"]) {
        Parsed::Words(w, f) => (w, f),
        Parsed::Usage(why) => return CliAnswer::refuse(2, format!("fleet seat set: {why}\n{USAGE}")),
        Parsed::NotServed(note) => return not_served(note),
    };
    let has = |k: &str| flags.contains_key(k);
    let val = |k: &str| flags.get(k).cloned().flatten().unwrap_or_default();
    let mut legs: Vec<&str> = LEGS.iter().copied().filter(|l| has(l)).collect();
    // --until is a leg of its own only beside no leg that takes it as a companion (--qualified, --engine-held).
    let until_companion = has("--qualified") || has("--engine-held");
    if has("--until") && !until_companion { legs.push("--until"); }
    if !env.is_empty() { legs.push("--env"); }
    if has("--stays") { legs.push("--stays"); }
    let extras = (has("--why") && !has("--drop-right")) || has("--pool") || (has("--because") && !has("--test"));
    if words.len() != 1 || !record::valid_name(&words[0]) || legs.len() != 1 || (extras && !has("--qualified")) || (has("--unit") && !has("--external-proxy-port")) || (has("--move") && !has("--cwd")) || (has("--with-rights") && !has("--role")) {
        return CliAnswer::refuse(2, format!("fleet seat set: one seat and one of --project NAME, --node ALIAS, --family WORD, --role WORD [--with-rights], --drop-right CAPABILITY --why TEXT, --area TEXT|none, --cwd PATH [--move], \
--directory PATH, --external-proxy-port PORT [--unit UNIT], --pane-host NAME, --qualified N --why TEXT, --until T|none, --repo PATH, --model M, \
--launcher PATH|none, --proxy-exe PATH|none, --engine-held TEXT|none, --test none --because WHY, --stays or (--env KEY=VALUE | --unset-env KEY)...\n{USAGE}"));
    }
    let seat = words[0].as_str();
    if !until_companion && (has("--until") || has("--repo") || has("--model")) { return set_driver(duty, call, seat, &flags); }
    match legs[0] {
        "--node" => set_node(duty, call, seat, &val("--node")),
        "--family" => set_family(duty, call, seat, &val("--family")),
        "--role" => set_role(duty, call, seat, &val("--role"), has("--with-rights")),
        "--drop-right" => drop_right(duty, call, seat, &val("--drop-right"), &val("--why")),
        "--area" => set_area(duty, call, seat, &val("--area")),
        "--effort" => set_effort(duty, call, seat, &val("--effort")),
        "--cwd" if has("--move") => move_cwd(duty, call, seat, &val("--cwd")),
        "--cwd" => set_cwd(duty, call, seat, &val("--cwd")),
        "--directory" => set_directory(duty, call, seat, &val("--directory")),
        "--external-proxy-port" => set_external_proxy(duty, call, seat, &val("--external-proxy-port"), flags.get("--unit").cloned().flatten()),
        "--qualified" => set_qualified(duty, call, seat, &flags),
        "--pane-host" => set_pane_host(duty, call, seat, &val("--pane-host")),
        "--launcher" => set_launcher(duty, call, seat, &val("--launcher")),
        "--proxy-exe" => set_proxy_exe(duty, call, seat, &val("--proxy-exe")),
        "--engine-held" => set_engine_held(duty, call, seat, &flags),
        "--chats-to-training" => set_chats_to_training(duty, call, seat, &val("--chats-to-training")),
        "--env" => set_env(duty, call, seat, &env),
        "--stays" => super::expertwake::stays(duty, call, seat),
        "--test" => end_test(duty, call, seat, &val("--test"), &val("--because")),
        _ => set_project(duty, call, seat, &val("--project")),
    }
}

fn denied(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> Option<CliAnswer> { may_act(duty, call, "set", seat, false) }

const CONFIG_YAML_MAX_BYTES: u64 = 1 << 20;

fn refuse(why: impl std::fmt::Display) -> CliAnswer { CliAnswer::refuse(1, format!("fleet seat set: {why}; nothing was written")) }

fn is_abs_path(path: &str) -> bool { !path.is_empty() && !path.contains('\0') && Path::new(path).is_absolute() }

fn read_record(duty: &SeatsDuty, seat: &str) -> Result<Map<String, Value>, CliAnswer> {
    match duty.register().get_map(seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => Ok(rec),
        Ok(Some(rec)) => Err(refuse(format!("{seat}'s record does not read ({}), and writing over it would drop every field it holds", crate::pytext::py_str(rec.get("error"))))),
        Ok(None) => Err(CliAnswer::refuse(1, format!("fleet seat set: unknown seat '{seat}': `fleet seat add` records one, and this verb creates none"))),
        Err(err) => Err(refuse(format!("{seat}'s record does not read ({err}), and writing over it would drop every field it holds"))),
    }
}

fn fenced_put(duty: &SeatsDuty, seat: &str, judge: impl FnOnce(&Map<String, Value>) -> Result<Map<String, Value>, CliAnswer>) -> Result<Map<String, Value>, CliAnswer> {
    let _fence = duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose().map_err(refuse)?;
    let before = read_record(duty, seat)?;
    let fields = judge(&before)?;
    let mut after = before.clone();
    after.extend(fields);
    record::put_map(&duty.register(), seat, &mut after).map_err(refuse)?;
    Ok(before)
}

fn was(value: Option<&Value>) -> String {
    if crate::pytext::py_truthy(value) { crate::pytext::py_str(value) } else { "(none)".into() }
}

fn put_one_checked(
    duty: &SeatsDuty, seat: &str, key: &str, label: &str, value: Value, also: Map<String, Value>,
    check: impl FnOnce(&Map<String, Value>) -> Result<(), CliAnswer>,
) -> CliAnswer {
    let mut fields = also.clone();
    fields.insert(key.to_owned(), value.clone());
    let shown = crate::pytext::py_str(Some(&value));
    let wanted = fields.clone();
    let before = match fenced_put(duty, seat, |rec| {
        check(rec)?;
        if wanted.iter().all(|(k, want)| rec.get(k) == Some(want)) {
            return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its {label}, {shown}")));
        }
        Ok(wanted)
    }) { Ok(b) => b, Err(answer) => return answer };
    let with_it: String = also.iter().map(|(name, want)| format!(", and its {name} is {} (was {})", crate::pytext::py_str(Some(want)), was(before.get(name)))).collect();
    CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s {label} is {shown} (was {}){with_it}; every other field of its record is unchanged \
(the register stamps the write's own time)", was(before.get(key)))])
}

fn put_one(duty: &SeatsDuty, seat: &str, key: &str, label: &str, value: Value, also: Map<String, Value>) -> CliAnswer {
    put_one_checked(duty, seat, key, label, value, also, |_| Ok(()))
}

fn project_names(global: &Path) -> Result<Vec<String>, String> {
    let path = registry_json(global).map_err(|e| format!("the project registry is unreadable ({e})"))?;
    let bytes = crate::wake::read::read_regular(&path).map_err(|e| format!("the project registry {} is unreadable ({e})", path.display()))?
        .ok_or_else(|| format!("the project registry {} is absent", path.display()))?;
    let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("the project registry {} is unreadable ({e})", path.display()))?;
    let Some(doc) = doc.as_object() else { return Err(format!("the project registry {} is absent", path.display())); };
    let Some(projects) = doc.get("projects").and_then(Value::as_object) else { return Err("the project registry holds no projects mapping".into()); };
    Ok(projects.iter().filter_map(|(key, rec)| rec.as_object().map(|r| r.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key).to_owned())).collect())
}

fn name_is_malformed(name: &str) -> bool { name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') }

fn set_project(duty: &SeatsDuty, call: &Call<'_>, seat: &str, project: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    if name_is_malformed(project) { return CliAnswer::refuse(1, format!("fleet seat set: --project {} is not a project name", crate::pytext::py_repr(project))); }
    let names = match project_names(&duty.global_dir) {
        Ok(n) => n,
        Err(why) => return refuse(format!("{why}, so --project {} cannot be checked", crate::pytext::py_repr(project))),
    };
    if !names.iter().any(|n| n == project) {
        return refuse(format!("--project {} names no registered project (`fleet projects list` names them)", crate::pytext::py_repr(project)));
    }
    let mut answer = put_one(duty, seat, "project", "project", json!(project), Map::new());
    let folder = duty.register().get_map(seat).ok().flatten().and_then(|rec| rec.get("worktree").and_then(Value::as_str).map(str::to_owned));
    if let Some(folder) = folder.filter(|_| answer.rc == 0) {
        answer.lines.push(format!("fleet seat set: {seat} still works in {folder}; `fleet seat set {seat} --cwd PATH --move` moves it to a folder of {project}"));
    }
    answer
}

pub(crate) fn node_alias(node: &str) -> bool {
    let b = node.as_bytes();
    !b.is_empty() && b.len() <= 63 && b[0].is_ascii_alphanumeric() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn set_node(duty: &SeatsDuty, call: &Call<'_>, seat: &str, node: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    if !node_alias(node) {
        return refuse(format!("--node {} is not a host alias (letters, digits, '.', '_', '-'; no user, port or path)", crate::pytext::py_repr(node)));
    }
    put_one(duty, seat, "node", "node", json!(node), Map::new())
}

fn set_family(duty: &SeatsDuty, call: &Call<'_>, seat: &str, family: &str) -> CliAnswer {
    let held: std::collections::BTreeSet<String> = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    match duty.may_manage(&held) {
        Ok(true) => {}
        Ok(false) => return CliAnswer::refuse(2, format!("fleet seat set: refused - --family is the seat's custody and needs seats.manage; {} may not name {seat}'s family; nothing was written",
            call.caller_text("name").filter(|n| !n.is_empty()).unwrap_or("this caller"))),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat set: refused - {}", err.detail.unwrap_or_else(|| err.reason.to_owned()))),
    }
    if !crate::seatwords::family_word(family) {
        return refuse(format!("--family {} is not a family word (lowercase letters, digits, - and _, up to 32)", crate::pytext::py_repr(family)));
    }
    put_one(duty, seat, "family", "family", json!(family), Map::new())
}

/// `--role WORD [--with-rights]`: the role word the record names, by which the first turn reads its purpose line. The rights
/// it would bring (`seats.role_grants`) are named, and given to the seat's key only with `--with-rights`: the record says
/// which were given ([`ROLE_RIGHTS`]), and the seat-key check gives no other. The seat itself or a `seats.manage` holder, and
/// a role that gives capabilities asks the promote capability, as `fleet seat add --role` does. What the key holds stands
/// whatever the role: [`drop_right`] takes one right.
fn set_role(duty: &SeatsDuty, call: &Call<'_>, seat: &str, role: &str, with_rights: bool) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let word = role.trim().to_lowercase();
    if !crate::identity::valid_label(&word) {
        return refuse(format!("--role {} is not a role word", crate::pytext::py_repr(role)));
    }
    if let Some(no) = super::enrolment::role_refusal(duty, call, Some(&word), "fleet seat set") { return no; }
    let gives = super::enrolment::role_gives(duty, &word);
    let wrote = fenced_put(duty, seat, |rec| {
        let mut fields = Map::from_iter([("role".to_owned(), json!(word))]);
        // The same role named again takes back nothing that was given with it; another role starts with nothing given.
        let kept = crate::keycheck::role_word(rec).as_deref() == Some(word.as_str()) || (gives.is_empty() && !rec.contains_key(ROLE_RIGHTS));
        if with_rights && !gives.is_empty() {
            fields.insert(ROLE_RIGHTS.into(), json!(gives));
        } else if !kept {
            fields.insert(ROLE_RIGHTS.into(), json!([]));
        }
        if fields.iter().all(|(key, want)| rec.get(key) == Some(want)) {
            return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its role, {word}")));
        }
        Ok(fields)
    });
    let mut answer = match wrote {
        Ok(before) => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s role is {word} (was {}); beside the rights given with it, every other field of its record is unchanged \
(the register stamps the write's own time)", was(before.get("role")))]),
        Err(answer) => answer,
    };
    if answer.rc == 0 {
        answer.lines.extend(if with_rights {
            super::enrolment::role_grant_now(duty, call, seat, &word)
                .or_else(|| Some(format!("fleet seat set: role {word} brings no rights ({}), so --with-rights gave none", crate::identity::ROLE_GRANTS)))
        } else {
            super::enrolment::role_rights_named(duty, call, seat, &word)
        });
    }
    answer
}

/// `--drop-right CAPABILITY --why TEXT`: take one right from the seat's key; the key, its id and its other rights stand. The
/// store judges the caller by the rule that gives the right, and logs who took it and why (store/promote.rs `take`), so
/// this asks no `seats.manage` of its own. A right the seat's name earns is refused: the seat-key check would give it back.
/// The record's [`ROLE_RIGHTS`] is struck first, so no pass between the two gives the right again.
fn drop_right(duty: &SeatsDuty, call: &Call<'_>, seat: &str, cap: &str, why: &str) -> CliAnswer {
    let cap = cap.trim();
    let no = |text: String| CliAnswer::refuse(1, format!("fleet seat set: --drop-right {cap}: {text}; nothing was written"));
    if why.trim().is_empty() { return no("say why with --why TEXT; it is recorded with your name".into()); }
    let settings = match super::settings::start_settings_map(&duty.global_dir) {
        Ok(map) => map,
        Err(err) => return no(format!("the settings did not read ({err})")),
    };
    let setting = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
    let fab_global = super::start::fab_home(duty.global_dir.parent().unwrap_or(&duty.global_dir)).join("_global");
    match crate::keycheck::name_rights(&setting, &duty.global_dir, &fab_global, seat) {
        Ok(earned) if earned.iter().any(|c| c == cap) => return no(format!("{seat} has it by its name or its team, not by a role or a grant, and the seat-key check would give it back")),
        Ok(_) => {}
        Err(why) => return no(why),
    }
    let held: Vec<String> = match super::identity_admin::take_right(duty, call, seat, cap, why, true) {
        Ok(plan) => serde_json::from_value(plan["held"].clone()).unwrap_or_default(),
        Err(why) => return no(why),
    };
    // Which rights stay given with its role. A record that names none yet gets what its key holds of them, never more.
    let struck = |rec: &Map<String, Value>| -> Option<Vec<String>> {
        let role = crate::keycheck::role_of(rec)?;
        let given = role.rights.unwrap_or_else(|| super::enrolment::role_gives(duty, &role.word).into_iter()
            .filter(|c| held.iter().any(|h| h == c)).map(str::to_owned).collect());
        given.iter().any(|c| c == cap).then(|| given.into_iter().filter(|c| c != cap).collect())
    };
    let recorded = match duty.register().peek_map(seat) {
        Ok(rec) => rec.is_some_and(|rec| struck(&rec).is_some()),
        Err(err) => return no(format!("{seat}'s record does not read ({err})")),
    };
    if recorded {
        let wrote = fenced_put(duty, seat, |rec| Ok(struck(rec).map(|rights| (ROLE_RIGHTS.to_owned(), json!(rights))).into_iter().collect()));
        if let Err(answer) = wrote { return answer; }
    }
    match super::identity_admin::take_right(duty, call, seat, cap, why, false) {
        Ok(Value::Null) if recorded => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s key held no {cap}; its record no longer gives it with its role")]),
        Ok(Value::Null) => unchanged(&format!("fleet seat set {seat}"), &format!("without {cap}")),
        Ok(_) => {
            let stay: Vec<&str> = held.iter().map(String::as_str).filter(|c| *c != cap).collect();
            CliAnswer::out(0, vec![format!("fleet seat set: {cap} taken from {seat}'s key by {} ({}); it keeps {}. `fleet seat grant {seat} {cap}` gives it back",
                call.caller_text("name").filter(|n| !n.is_empty()).unwrap_or("this caller"), why.trim(), stay.join(", "))])
        }
        Err(err) => CliAnswer::refuse(1, format!("fleet seat set: {seat}'s key still holds {cap}: {err}{}", if recorded { "; its record no longer gives it with its role" } else { "" })),
    }
}

fn set_area(duty: &SeatsDuty, call: &Call<'_>, seat: &str, raw: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let trimmed = raw.trim();
    if trimmed.is_empty() { return refuse("--area wants TEXT or none"); }
    let value = if trimmed.eq_ignore_ascii_case("none") { Value::Null } else { Value::String(trimmed.to_owned()) };
    let done = fenced_put(duty, seat, |rec| {
        if rec.get("area").unwrap_or(&Value::Null) == &value {
            let state = if value.is_null() { "standing in no realm".to_owned() } else { format!("standing in the realm {trimmed:?}") };
            return Err(unchanged(&format!("fleet seat set {seat}"), &state));
        }
        Ok(Map::from_iter([("area".to_owned(), value.clone())]))
    });
    match done {
        Ok(_) if value.is_null() => CliAnswer::out(0, vec![format!("fleet seat set: {seat} stands in no realm; every other field of its record is unchanged")]),
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat} stands in the realm {trimmed:?}; every other field of its record is unchanged")]),
        Err(answer) => answer,
    }
}

fn set_effort(duty: &SeatsDuty, call: &Call<'_>, seat: &str, level: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let word = level.trim().to_lowercase();
    if word == "none" {
        return put_one_checked(duty, seat, "effort", "effort", Value::Null, Map::new(), |rec| {
            if rec.get("effort").is_none_or(Value::is_null) {
                return Err(unchanged(&format!("fleet seat set {seat}"), "its effort, none"));
            }
            Ok(())
        });
    }
    if !fleetd_infra::role_traits::valid_effort(&word) {
        return refuse(format!(
            "--effort {} is none of {}, none",
            crate::pytext::py_repr(level),
            fleetd_infra::role_traits::EFFORT_LEVELS.join(", ")
        ));
    }
    put_one(duty, seat, "effort", "effort", json!(word), Map::new())
}

/// A path leg's value: absolute, no NUL, and an existing directory on the host this verb runs on.
fn path_refused(path: &str, flag: &str) -> Option<CliAnswer> {
    if !is_abs_path(path) { return Some(refuse(format!("{flag} {} is not an absolute path", crate::pytext::py_repr(path)))); }
    if !Path::new(path).is_dir() { return Some(refuse(format!("{flag} {} is not a directory on this host", crate::pytext::py_repr(path)))); }
    None
}

fn set_directory(duty: &SeatsDuty, call: &Call<'_>, seat: &str, path: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat).or_else(|| path_refused(path, "--directory")) { return no; }
    put_one(duty, seat, "directory", "directory", json!(path), Map::new())
}

/// The record fields beside `worktree` that spell the seat's working folder: each moves with it when the record holds it,
/// and none is created where the record has none.
const CWD_TWINS: [&str; 2] = ["cwd", "room_worktree"];

fn set_cwd(duty: &SeatsDuty, call: &Call<'_>, seat: &str, path: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat).or_else(|| path_refused(path, "--cwd")) { return no; }
    let mut said: Vec<String> = Vec::new();
    let done = fenced_put(duty, seat, |rec| {
        let (fields, moved) = cwd_fields(seat, rec, path)?;
        said = moved;
        Ok(fields)
    });
    match done {
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s cwd is {path}, moved in {}; every other field of its record is unchanged \
(the register stamps the write's own time)", said.join(", "))]),
        Err(answer) => answer,
    }
}

/// The record fields --cwd writes to make `path` the seat's one working folder, and a line for each that moves; the
/// Unchanged answer when none does, a refusal when its wall episode cannot be re-bound.
fn cwd_fields(seat: &str, rec: &Map<String, Value>, path: &str) -> Result<(Map<String, Value>, Vec<String>), CliAnswer> {
    let to = json!(path);
    let mut fields = Map::new();
    fields.insert("worktree".into(), to.clone());
    for key in CWD_TWINS.into_iter().filter(|k| rec.get(*k).is_some_and(|v| !v.is_null())) {
        fields.insert(key.into(), to.clone());
    }
    if let Some(stamp) = rec.get("minted_home").and_then(Value::as_object).filter(|s| s.contains_key("cwd")) {
        let mut moved = stamp.clone();
        moved.insert("cwd".into(), to.clone());
        fields.insert("minted_home".into(), Value::Object(moved));
    }
    let moved: Vec<&String> = fields.iter().filter(|(k, want)| rec.get(*k) != Some(*want)).map(|(k, _)| k).collect();
    if moved.is_empty() {
        return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its cwd, {path}, everywhere its record spells it")));
    }
    let said = moved.into_iter().map(|key| match key.as_str() {
        "minted_home" => format!("minted_home.cwd (was {})", was(rec.get("minted_home").and_then(|s| s.get("cwd")))),
        k => format!("{k} (was {})", was(rec.get(k))),
    }).collect();
    Ok((fields, said))
}

/// Whether `seat` runs in its room, by the program fact the seat state verdict reads (the console's own read, the one
/// `fleet seat list` and /seats show): Ok(None) when it says NOT running, Ok(Some(what it reads)) when it runs, Err when
/// it does not read. A room moved under a live process leaves it working in a folder that is gone.
fn running(duty: &SeatsDuty, seat: &str) -> Result<Option<String>, String> {
    match duty.verdict_with_fresh_panes(seat) {
        Ok((_, facts)) if facts.program == crate::Fact::word(crate::state::NOT_RUNNING) => Ok(None),
        Ok((v, facts)) => Ok(Some(format!("{} (its program {})", v.state,
            match &facts.program { crate::Fact::Word(w) => w.clone(), crate::Fact::Bool(b) => b.to_string(), crate::Fact::Unknown => "unread".into() }))),
        Err(why) => Err(why.to_string()),
    }
}

/// The record field a running seat's `--cwd NEW --move` waits in: `{"from": OLD, "to": NEW, "asked_at", "by"}`, and once a try failed, `failed` (why) and `tries`.
pub(crate) const PENDING_MOVE: &str = "pending_move";
pub(crate) const MOVED_AT: &str = "moved_at";

/// The NEW a seat's pending move names, if any.
pub(crate) fn pending_to(rec: &Map<String, Value>) -> Option<String> {
    rec.get(PENDING_MOVE).and_then(|p| p.get("to")).and_then(Value::as_str).filter(|t| is_abs_path(t)).map(str::to_owned)
}

/// Whether a pane start's watch answers Claude Code's folder-trust page for a room move into `to` (mirrors
/// `duty::start::trust_page_answer`): only when `.claude.json` has not declined `to` or its repo, the destination
/// belongs to a registered project checkout, and `seats.blocking_prompts` answers every linked-worktree trust heading.
fn move_trust_answered(
    duty: &SeatsDuty,
    doc: &Value,
    from: &str,
    to: &str,
    repo: Option<&Path>,
    probes: &[std::path::PathBuf],
) -> bool {
    if probes.iter().any(|p| crate::home::trust_declined(doc, p)) {
        return false;
    }
    let target_repo = repo
        .map(Path::to_path_buf)
        .or_else(|| crate::home::proven_checkout(Path::new(to)).map(|(r, _)| r))
        .or_else(|| {
            (!crate::seattree::of_another_repo(from, to))
                .then(|| crate::home::proven_checkout(Path::new(from)).map(|(r, _)| r))
                .flatten()
        });
    let Some(target_repo) = target_repo else { return false };
    if crate::team::registered_checkout(&duty.global_dir, &target_repo) != Ok(true) {
        return false;
    }
    let host_settings = super::settings::DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    crate::cliprompt::answers_trust(&host_settings, true, duty.timings.blocking_prompt_watch_s).is_ok()
}

/// Whether a Claude seat's own home trusts the folder a room move would start it in: `.claude.json` `projects` holding `hasTrustDialogAccepted: true` for `to` or for the repository that holds it, or `seats.blocking_prompts` answering the folder-trust page for a registered project checkout (with no explicit decline in `.claude.json`).
fn move_untrusted(duty: &SeatsDuty, rec: &Map<String, Value>, from: &str, to: &str, repo: Option<&Path>) -> Option<String> {
    if !crate::duty::claude_harness(rec) {
        return None;
    }
    let home = rec.get("config_home").and_then(Value::as_str).filter(|h| is_abs_path(h))?;
    let doc = match crate::home::read_trust_doc(&Path::new(home).join(crate::home::CLAUDE_STATE)) {
        Ok(doc) => doc,
        Err(err) => return Some(format!("{to} is not trusted in this home ({err}); the move waits")),
    };
    let mut probes: Vec<std::path::PathBuf> = vec![Path::new(to).to_path_buf(), crate::home::future_realpath(Path::new(to))];
    if let Some(repo) = repo {
        probes.push(repo.to_path_buf());
        probes.push(crate::home::future_realpath(repo));
    } else if !crate::seattree::of_another_repo(from, to) {
        if let Some((repo, _)) = crate::home::proven_checkout(Path::new(from)) {
            probes.push(repo);
        }
    }
    if let Some((repo, _)) = crate::home::proven_checkout(Path::new(to)) {
        probes.push(repo);
    }
    if probes.iter().any(|p| crate::home::trusted(&doc, p))
        || move_trust_answered(duty, &doc, from, to, repo, &probes)
    {
        None
    } else {
        Some(format!("{to} is not trusted in this home; the move waits"))
    }
}

/// One row to who asked for a move that waits on the trust of the seat's own home, keyed so one ask tells once.
fn tell_move_waits(duty: &SeatsDuty, seat: &str, to: &str, by: &str, asked: &str, why: &str) {
    let settings = super::read_settings_map(&duty.global_dir).unwrap_or_default();
    let who = (record::valid_name(by) && !by.eq_ignore_ascii_case("owner")).then(|| by.to_owned()).or_else(|| {
        let rec = duty.register().get_map(seat).ok().flatten().unwrap_or_default();
        crate::realms::keeper_of(duty.global(), None, &[crate::here!()])
            .filter(|k| !k.eq_ignore_ascii_case(seat))
            .or_else(|| {
                rec.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).and_then(|p| crate::standin::lead_now(&duty.global_dir, p, record::now_epoch()).ok().flatten())
                    .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case(seat))
            })
            .or_else(|| duty.lead_candidates(&rec, &|k| settings.get(k).cloned()).into_iter().find(|l| !l.eq_ignore_ascii_case(seat)))
            .or_else(|| {
                ["seats.integrator_seat", "tasks.trunk_keeper.escalation_seat"].iter()
                    .find_map(|k| settings.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
            })
    });
    if let (Some(tell), Some(who)) = (&duty.seat_tell, who) {
        let body = format!("[ACT] @{who} {seat}'s room move to {to} waits: {why}. It keeps starting in its old room until this home trusts {to} or the repository that holds it; `fleet seat status {seat}` shows the move, and `fleet seat set {seat} --cwd OLD --move` withdraws it");
        let _ = tell(&who, &body, &format!("seats/pending-move-trust/{seat}@{asked}"));
    }
}

/// A move asked into a folder this seat's own Claude home does not trust: the move waits on its record (pending_move) and
/// who asked is told once; the seat keeps starting in its old room. None: the home trusts the folder (or another
/// harness, or no home named), so the move goes on as before.
fn wait_for_trust(duty: &SeatsDuty, seat: &str, rec: &Map<String, Value>, old: &str, new: &str, by: &str, repo: Option<&Path>) -> Option<Result<String, CliAnswer>> {
    let why = move_untrusted(duty, rec, old, new, repo)?;
    if pending_from(rec, old) && pending_to(rec).as_deref().is_some_and(|w| same_target_path(w, new)) {
        return Some(Err(unchanged(&format!("fleet seat set {seat}"), &format!("waiting to move to {new} at its next relaunch or start ({why})"))));
    }
    let asked = record::now_ts();
    let mut after = rec.clone();
    after.insert(PENDING_MOVE.into(), json!({"from": old, "to": new, "asked_at": asked, "by": by}));
    if let Err(e) = record::put_map(&duty.register(), seat, &mut after) {
        return Some(Err(refuse(format!("{seat}'s record did not write ({e})"))));
    }
    tell_move_waits(duty, seat, new, by, &asked, &why);
    Some(Ok(format!("fleet seat set: {seat}'s move from {old} to {new} waits on its record ({PENDING_MOVE}): {why}. Nothing moved now; it starts in {old} until this home trusts {new} or the repository that holds it, and its next relaunch or start applies the move then; `fleet seat set {seat} --cwd {old} --move` withdraws the move")))
}

/// What `fleet seat status` says of a pending or unverified move.
pub(crate) fn pending_phrase(rec: &Map<String, Value>) -> Option<String> {
    if let Some(to) = pending_to(rec) {
        let p = &rec[PENDING_MOVE];
        let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("?").to_owned();
        let failed = p.get("failed").and_then(Value::as_str).map(|f| format!("; its last try failed: {f}")).unwrap_or_default();
        return Some(format!("move to {to} pending since {} by {}: it applies at its next relaunch or start{failed}", text("asked_at"), text("by")));
    }
    let m = rec.get(MOVED_AT).and_then(Value::as_object)?;
    let to = m.get("to").and_then(Value::as_str).filter(|t| is_abs_path(t))?;
    Some(format!("moved to {to}, awaiting first turn"))
}

// writes: fleet's own
pub(crate) fn link_old_room(old: &str, new: &str) -> String {
    match std::os::unix::fs::symlink(new, old) {
        Ok(()) => format!(", linked {old} -> {new}"),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match std::fs::read_link(old) {
            Ok(target)
                if target == Path::new(new)
                    || (target.is_absolute() && same_target_path(&target.to_string_lossy(), new)) =>
            {
                format!(", link {old} -> {new} already stands")
            }
            Ok(target) => format!(", left {old} untouched (already links to {})", target.display()),
            Err(_) => format!(", left {old} untouched (already exists)"),
        },
        Err(e) => format!(", link {old} -> {new} not made ({e})"),
    }
}

pub(crate) fn note_move_typed(duty: &SeatsDuty, seat: &str, now: f64) {
    let Ok(_fence) = duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose() else { return };
    let Ok(Some(mut rec)) = duty.register().get_map(seat) else { return };
    let Some(Value::Object(mut m)) = rec.get(MOVED_AT).cloned() else { return };
    if m.get("typed_at").is_some_and(Value::is_f64) {
        return;
    }
    m.insert("typed_at".into(), json!(now));
    rec.insert(MOVED_AT.into(), Value::Object(m));
    let _ = record::put_map(&duty.register(), seat, &mut rec);
}

pub(crate) fn clear_moved_at(duty: &SeatsDuty, seat: &str, moved_at: f64) {
    let Ok(_fence) = duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose() else { return };
    let Ok(Some(mut rec)) = duty.register().get_map(seat) else { return };
    if rec.get(MOVED_AT).and_then(|m| m.get("at")).and_then(Value::as_f64) != Some(moved_at) {
        return;
    }
    rec.remove(MOVED_AT);
    let _ = record::put_map(&duty.register(), seat, &mut rec);
}

pub(crate) fn note_moved_told(duty: &SeatsDuty, seat: &str, moved_at: f64, now: f64) -> bool {
    let Ok(_fence) = duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose() else { return false };
    let Ok(Some(mut rec)) = duty.register().get_map(seat) else { return false };
    let Some(Value::Object(mut m)) = rec.get(MOVED_AT).cloned() else { return false };
    if m.get("at").and_then(Value::as_f64) != Some(moved_at) || m.get("told_at").is_some_and(Value::is_f64) {
        return false;
    }
    m.insert("told_at".into(), json!(now));
    rec.insert(MOVED_AT.into(), Value::Object(m));
    record::put_map(&duty.register(), seat, &mut rec).is_ok()
}

/// `--cwd NEW --move`: the room the record names (`worktree`) moved to NEW through the repository that owns it, its
/// nested worktrees repaired, a Claude seat's transcript folder for that cwd moved beside it, and then the record written
/// as [`set_cwd`] writes it, all inside one hold of the seat's custody fence. A seat that runs is never moved under its
/// process: its ask is checked whole now and recorded as [`PENDING_MOVE`], and its next start applies it.
fn move_cwd(duty: &SeatsDuty, call: &Call<'_>, seat: &str, new: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    if !is_abs_path(new) { return refuse(format!("--cwd {} is not an absolute path", crate::pytext::py_repr(new))); }
    match room_move(duty, seat, new, Some(call.caller_text("name").unwrap_or("caller"))) {
        Ok(line) => CliAnswer::out(0, vec![line]),
        Err(answer) => answer,
    }
}

/// Whether `new` names the same existing room as `old`, accounting for trailing slashes, `.`/`..`,
/// and symlinked ancestors (while never treating a leaf symlink as the worktree itself).
fn same_existing_room(old: &str, new: &str) -> bool {
    if old.trim_end_matches('/') == new.trim_end_matches('/') { return true; }
    let leaf_not_symlink = std::fs::symlink_metadata(new).is_ok_and(|m| !m.file_type().is_symlink());
    if !leaf_not_symlink { return false; }
    matches!((std::fs::canonicalize(old), std::fs::canonicalize(new)), (Ok(a), Ok(b)) if a == b)
}

/// Whether two destination spellings resolve to the same path, accounting for trailing slashes,
/// `.`/`..`, and symlinked ancestors.
fn same_target_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
        || crate::seattree::resolve_room_path(a, false) == crate::seattree::resolve_room_path(b, false)
}

/// Whether another seat already holds `new` as its registered room or pending move destination.
fn destination_claimed(duty: &SeatsDuty, seat: &str, new: &str) -> Option<String> {
    let reg = duty.register();
    let names = reg.names().ok()?;
    for other in names.into_iter().filter(|n| n != seat) {
        let Ok(Some(rec)) = reg.get_map(&other) else { continue };
        if rec.get("worktree").and_then(Value::as_str).is_some_and(|w| is_abs_path(w) && same_target_path(w, new)) {
            return Some(format!("{new} is already seat {other}'s room"));
        }
        if pending_to(&rec).is_some_and(|to| same_target_path(&to, new)) {
            return Some(format!("{new} is already claimed by seat {other}'s pending move"));
        }
    }
    None
}

/// The move itself. `asker` is the verb's caller, for whom a running seat's move is recorded pending; None is a start
/// that proved the seat's process gone ([`apply_pending_move`]), which moves at once and clears the pending field. Every
/// check runs before anything moves; a failure after the move moves the room (and the transcript folder) back, so OLD and
/// its record stand as they were.
fn room_move(duty: &SeatsDuty, seat: &str, new: &str, asker: Option<&str>) -> Result<String, CliAnswer> {
    let _fence = duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose().map_err(refuse)?;
    let rec = read_record(duty, seat)?;
    if let Some(node) = crate::census::remote_node(&Value::Object(rec.clone())) {
        return Err(refuse(format!("{seat} runs on node {node}, not this host, so --move cannot verify or move its room here")));
    }
    let Some(old) = rec.get("worktree").and_then(Value::as_str).filter(|o| is_abs_path(o)).map(str::to_owned) else {
        return Err(refuse(format!("{seat}'s record names no worktree to move")));
    };
    // The start read the target before taking custody. Never act on a withdrawn or replaced request,
    // or let a plain --cwd rebind turn a deferred A -> B into a move of an unrelated C -> B.
    if asker.is_none() {
        if pending_to(&rec).as_deref() != Some(new) {
            return Err(refuse(format!("{seat}'s pending move changed before it could be applied")));
        }
        if !same_existing_room(&old, new) && !pending_from(&rec, &old) {
            return Err(refuse(format!("{seat}'s pending move does not name its current room {old} as the source; ask again to move that room")));
        }
    }
    let runs = || match asker {
        Some(_) => running(duty, seat).map_err(|why| refuse(format!("whether {seat} is running does not read ({why}), so its room is neither moved, made nor recorded pending; ask again"))),
        None => Ok(None),
    };
    // A gone room has nothing to move: it is made fresh at NEW (the seat-room door). A missing room is no proof its
    // process is gone, so a running seat is refused here and nothing is written. A start reaches here only after the
    // guard above bound its pending move to this record's room, so both paths compose.
    if std::fs::symlink_metadata(&old).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        if let Some(reads) = runs()? {
            return Err(refuse(format!("{seat}'s room {old} is not there, but {seat} reads {reads}: a missing room is no proof its process is gone, \
and a room is never made, its transcript folder moved or its record rebound under a running seat, so nothing was made or written; \
ask again once it rests (`fleet seat stop {seat}` ends it)")));
        }
        let mut planned = None;
        if let Some(by) = asker {
            // Only when the fresh room could be made (else room_make names the cure for the plan or the claim).
            if let Ok(plan) = crate::seattree::plan_room_make(new) {
                if destination_claimed(duty, seat, &plan.new).is_none() {
                    if let Some(w) = wait_for_trust(duty, seat, &rec, &old, new, by, Some(&plan.main)) { return w; }
                }
                planned = Some(plan);
            }
        }
        return room_make(duty, seat, &rec, &old, new, planned);
    }
    if same_existing_room(&old, new) {
        // The room is where the move would put it: a pending move is withdrawn (or was done by another hand).
        if rec.contains_key(PENDING_MOVE) {
            let mut after = rec.clone();
            let was = pending_to(&rec).unwrap_or_default();
            after.remove(PENDING_MOVE);
            record::put_map(&duty.register(), seat, &mut after).map_err(refuse)?;
            return Ok(format!("fleet seat set: {seat} is already in its room {new}, so its pending move to {was} was withdrawn"));
        }
        return Err(unchanged(&format!("fleet seat set {seat}"), &format!("in its room {new}")));
    }
    let runs = runs()?;
    // NEW among another repository's rooms: the seat gets a fresh room there, and OLD stays as it is with all it holds.
    if crate::seattree::of_another_repo(&old, new) {
        let Some(by) = asker else { return room_make(duty, seat, &rec, &old, new, None) };
        let made = crate::seattree::plan_room_make(new).map_err(|why| refuse(format!("{seat}'s room cannot move: {why}")))?;
        if let Some(conflict) = destination_claimed(duty, seat, &made.new) { return Err(refuse(format!("{seat}'s room cannot move: {conflict}"))); }
        cwd_fields(seat, &rec, &made.new)?;
        transcript_move(&rec, &old, &made.new).map_err(|why| refuse(format!("{seat}'s room cannot move: {why}")))?;
        if let Some(w) = wait_for_trust(duty, seat, &rec, &old, &made.new, by, Some(&made.main)) { return w; }
        if let Some(reads) = runs {
            return pend(duty, seat, &rec, &crate::seattree::RoomMove { main: made.main, old, new: made.new, nested: Vec::new(), relink: false }, by, &reads);
        }
        return room_make(duty, seat, &rec, &old, new, Some(made));
    }
    let plan = crate::seattree::plan_room_move(&old, new).map_err(|why| refuse(format!("{seat}'s room cannot move: {why}")))?;
    if let Some(conflict) = destination_claimed(duty, seat, &plan.new) {
        return Err(refuse(format!("{seat}'s room cannot move: {conflict}")));
    }
    let (fields, said) = cwd_fields(seat, &rec, &plan.new)?;
    let mut talk = transcript_move(&rec, &plan.old, &plan.new).map_err(|why| refuse(format!("{seat}'s room cannot move: {why}")))?;
    if let Some(by) = asker {
        if let Some(w) = wait_for_trust(duty, seat, &rec, &plan.old, &plan.new, by, Some(&plan.main)) { return w; }
    }
    if let (Some(by), Some(reads)) = (asker, runs) {
        return pend(duty, seat, &rec, &plan, by, &reads);
    }
    // A rehomed seat whose transcript has not been carried yet must carry from OLD_HOME under OLD's slug BEFORE
    // moving worktree to NEW, then move that carried transcript folder along with the room.
    let mut carried_rehome = false;
    if let (Some(from), Some(home), Some(sid)) = (
        rec.get("rehomed_from").and_then(Value::as_str).filter(|s| !s.is_empty()),
        rec.get("config_home").and_then(Value::as_str).filter(|h| is_abs_path(h)),
        rec.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()),
    ) {
        super::rehome::carry_session(&rec, Some(from), Path::new(home), sid)
            .map_err(|why| refuse(format!("{seat}'s session did not reach its new home{why}")))?;
        carried_rehome = true;
        talk = transcript_move(&rec, &plan.old, &plan.new).map_err(|why| refuse(format!("{seat}'s room cannot move: {why}")))?;
    }
    if let Err(why) = crate::seattree::move_room(&plan) { return Err(refuse(format!("{seat}'s room did not move: {why}"))); }
    let undo_room = |why: String| refuse(match crate::seattree::move_back(&plan) {
        Ok(()) => format!("{why}; the room was moved back to {}", plan.old),
        Err(b) => format!("{why}; restoring the room failed too ({b}); check {} and {} before starting {seat}", plan.old, plan.new),
    });
    if let Some((from, to)) = &talk {
        if let Err(e) = rename_transcript(from, to) {
            return Err(undo_room(format!("{seat}'s transcript folder {} did not move ({e})", from.display())));
        }
    }
    let mut after = rec.clone();
    after.extend(fields);
    after.remove(PENDING_MOVE);
    after.insert(MOVED_AT.into(), json!({"at": record::now_epoch(), "from": plan.old, "to": plan.new}));
    if carried_rehome { after.remove("rehomed_from"); }
    if let Err(e) = record::put_map(&duty.register(), seat, &mut after) {
        let mut why = format!("{seat}'s record did not write ({e})");
        // Only here did the transcript move. A failure to restore it must not prevent the Git rollback.
        if let Some((from, to)) = &talk {
            if let Err(e) = rename_transcript(to, from) {
                why.push_str(&format!("; restoring its transcript folder from {} failed ({e})", to.display()));
            }
        }
        return Err(undo_room(why));
    }
    let linked = if !crate::duty::claude_harness(&rec) { link_old_room(&plan.old, &plan.new) } else { String::new() };
    let nested = if plan.nested.is_empty() { String::new() } else { format!(", its nested worktrees {} repaired there", plan.nested.join(", ")) };
    let talked = talk.map(|(from, to)| format!(", its transcript folder {} moved to {}", from.display(), to.display())).unwrap_or_default();
    Ok(format!("fleet seat set: {seat}'s room moved from {} to {} (git worktree move in {}){nested}{talked}{linked}; its cwd is {}, \
moved in {}; every other field of its record is unchanged (the register stamps the write's own time)", plan.old, plan.new, plan.main.display(), plan.new, said.join(", ")))
}

fn pending_from(rec: &Map<String, Value>, old: &str) -> bool {
    rec.get(PENDING_MOVE).and_then(|p| p.get("from")).and_then(Value::as_str).is_some_and(|from| same_existing_room(from, old))
}

/// A gone room made fresh at NEW, the seat-room door.
fn room_make(duty: &SeatsDuty, seat: &str, rec: &Map<String, Value>, old: &str, new: &str, planned: Option<crate::seattree::RoomMake>) -> Result<String, CliAnswer> {
    let plan = match planned {
        Some(plan) => plan,
        None => crate::seattree::plan_room_make(new).map_err(|why| refuse(format!("{seat}'s room {old} does not come along, and none can be made at {new}: {why}")))?,
    };
    if let Some(conflict) = destination_claimed(duty, seat, &plan.new) {
        return Err(refuse(format!("{seat}'s room cannot be made: {conflict}")));
    }
    let same = same_target_path(old, &plan.new);
    let (fields, said) = if same { (Map::new(), Vec::new()) } else { cwd_fields(seat, rec, &plan.new)? };
    let mut talk = transcript_move(rec, old, &plan.new).map_err(|why| refuse(format!("{seat}'s room cannot be made: {why}")))?;
    // A rehomed seat whose transcript has not been carried yet must carry from OLD_HOME under OLD's slug BEFORE
    // binding worktree to NEW, then move that carried transcript folder along with the room (as room_move does).
    let mut carried_rehome = false;
    if !same {
        if let (Some(from), Some(home), Some(sid)) = (
            rec.get("rehomed_from").and_then(Value::as_str).filter(|s| !s.is_empty()),
            rec.get("config_home").and_then(Value::as_str).filter(|h| is_abs_path(h)),
            rec.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()),
        ) {
            super::rehome::carry_session(rec, Some(from), Path::new(home), sid)
                .map_err(|why| refuse(format!("{seat}'s session did not reach its new home{why}")))?;
            carried_rehome = true;
            talk = transcript_move(rec, old, &plan.new).map_err(|why| refuse(format!("{seat}'s room cannot be made: {why}")))?;
        }
    }
    crate::seattree::make_room(&plan).map_err(|why| refuse(format!("{seat}'s room was not made, and its record was not written: {why}")))?;
    let undo = |why: String| refuse(match crate::seattree::unmake_room(&plan) {
        Ok(()) => format!("{why}; the fresh room {} was taken away again", plan.new),
        Err(b) => format!("{why}; taking the fresh room {} away failed too ({b}); check it before starting {seat}", plan.new),
    });
    if let Some((from, to)) = &talk {
        if let Err(e) = rename_transcript(from, to) {
            return Err(undo(format!("{seat}'s transcript folder {} did not move ({e})", from.display())));
        }
    }
    if !fields.is_empty() || carried_rehome || rec.contains_key(PENDING_MOVE) {
        let mut after = rec.clone();
        after.extend(fields);
        after.remove(PENDING_MOVE);
        if !same {
            after.insert(MOVED_AT.into(), json!({"at": record::now_epoch(), "from": old, "to": plan.new}));
        }
        if carried_rehome { after.remove("rehomed_from"); }
        if let Err(e) = record::put_map(&duty.register(), seat, &mut after) {
            let mut why = format!("{seat}'s record did not write ({e})");
            if let Some((from, to)) = &talk {
                if let Err(e) = rename_transcript(to, from) {
                    why.push_str(&format!("; restoring its transcript folder from {} failed ({e})", to.display()));
                }
            }
            return Err(undo(why));
        }
    }
    let linked = if !same && !crate::duty::claude_harness(rec) { link_old_room(old, &plan.new) } else { String::new() };
    let talked = talk.map(|(from, to)| format!(", its transcript folder {} moved to {}", from.display(), to.display())).unwrap_or_default();
    let gone = if Path::new(old).is_dir() { "belongs to another repository and stays as it is" } else { "was not there" };
    let made = format!("fleet seat set: {seat}'s room {old} {gone}, so it was made fresh at {}: a detached worktree of {} at {} ({}){talked}{linked}",
        plan.new, plan.main.display(), plan.base, &plan.sha[..plan.sha.len().min(12)]);
    Ok(if same {
        format!("{made}; its record already names it, and is unchanged")
    } else {
        format!("{made}; its cwd is {}, moved in {}; every other field of its record is unchanged (the register stamps the write's own time)", plan.new, said.join(", "))
    })
}

/// A running seat's move, checked whole by [`room_move`], recorded on its record for its next start to apply.
fn pend(duty: &SeatsDuty, seat: &str, rec: &Map<String, Value>, plan: &crate::seattree::RoomMove, by: &str, reads: &str) -> Result<String, CliAnswer> {
    let was = pending_to(rec);
    if pending_from(rec, &plan.old) && was.as_deref().is_some_and(|w| same_target_path(w, &plan.new)) {
        return Err(unchanged(&format!("fleet seat set {seat}"), &format!("waiting to move to {} at its next relaunch or start", plan.new)));
    }
    let mut after = rec.clone();
    after.insert(PENDING_MOVE.into(), json!({"from": plan.old, "to": plan.new, "asked_at": record::now_ts(), "by": by}));
    record::put_map(&duty.register(), seat, &mut after).map_err(refuse)?;
    let replaced = was.map(|w| format!(" (it replaces the move to {w} that waited)")).unwrap_or_default();
    Ok(format!("fleet seat set: {seat} reads {reads}, and a room is never moved under a running seat, so its move from {} to {} \
waits on its record ({PENDING_MOVE}){replaced}: its next relaunch or start applies it after its old process has ended and before the new \
one starts, and a move that fails there starts it in {} with the move still pending and the integrator told. Nothing moved now; \
`fleet seat relaunch {seat}` asks a relaunch at its turn end, and `fleet seat set {seat} --cwd {} --move` withdraws the move",
        plan.old, plan.new, plan.old, plan.old))
}

/// A pending move applied by a start that proved `seat`'s process gone (its stop ended it, or none ran). Ok(None): none
/// pending. Ok(Some((line, moved))): the field is gone, and `moved` says whether the room moved (else it already stood
/// there). Err(line): it did not move, so the seat starts in its old room; the field stays, carrying why, and the
/// integrator gets one row for each new why.
pub(super) fn apply_pending_move(duty: &SeatsDuty, seat: &str) -> Result<Option<(String, bool)>, String> {
    let Ok(Some(rec)) = duty.register().get_map(seat) else { return Ok(None) };
    let Some(to) = pending_to(&rec) else { return Ok(None) };
    let old_room = rec.get("worktree").and_then(Value::as_str).unwrap_or("").to_owned();
    let repo_hint = crate::seattree::repo_of_new_room(&to);
    if let Some(why) = move_untrusted(duty, &rec, &old_room, &to, repo_hint.as_deref()) {
        let p = &rec[PENDING_MOVE];
        let (by, asked) = (p.get("by").and_then(Value::as_str).unwrap_or("").to_owned(), p.get("asked_at").and_then(Value::as_str).unwrap_or("").to_owned());
        tell_move_waits(duty, seat, &to, &by, &asked, &why);
        return Err(format!("its pending move to {to} waits: {why}"));
    }
    if rec.get("worktree").and_then(Value::as_str).is_some_and(|w| same_existing_room(w, &to)) {
        // Another hand already put the room there: the field is withdrawn through the verb's own path, and nothing moves.
        let line = room_move(duty, seat, &to, None).unwrap_or_else(|a| a.lines.join(" "));
        return Ok(Some((line, false)));
    }
    match room_move(duty, seat, &to, None) {
        Ok(line) => Ok(Some((format!("its pending move applied: {}", line.trim_start_matches("fleet seat set: ")), true))),
        Err(answer) => {
            let why = answer.lines.iter().chain(&answer.notes).cloned().collect::<Vec<_>>().join(" ");
            let why = why.trim_start_matches("fleet seat set: ").to_owned();
            note_failed_move(duty, seat, &to, &why);
            Err(format!("its pending move to {to} did not apply ({why}), so it starts in its old room and the move stays pending"))
        }
    }
}

/// The pending move's failure kept on its field, and the integrator told once for each new why.
fn note_failed_move(duty: &SeatsDuty, seat: &str, to: &str, why: &str) {
    let Ok(_fence) = duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose() else { return };
    let Ok(Some(mut rec)) = duty.register().get_map(seat) else { return };
    let Some(Value::Object(mut p)) = rec.get(PENDING_MOVE).cloned() else { return };
    if p.get("to").and_then(Value::as_str) != Some(to) || p.get("failed").and_then(Value::as_str) == Some(why) { return; }
    let tries = p.get("tries").and_then(Value::as_u64).unwrap_or(0) + 1;
    p.insert("failed".into(), json!(why));
    p.insert("tries".into(), json!(tries));
    let asked = p.get("asked_at").and_then(Value::as_str).unwrap_or("").to_owned();
    rec.insert(PENDING_MOVE.into(), Value::Object(p));
    let _ = record::put_map(&duty.register(), seat, &mut rec);
    let settings = super::read_settings_map(&duty.global_dir).unwrap_or_default();
    let from_project = rec
        .get("project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .and_then(|p| crate::standin::lead_now(&duty.global_dir, p, record::now_epoch()).ok().flatten())
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case(seat));
    let lead = crate::realms::keeper_of(duty.global(), None, &[crate::here!()])
        .filter(|k| !k.eq_ignore_ascii_case(seat))
        .or(from_project)
        .or_else(|| {
            duty.lead_candidates(&rec, &|k| settings.get(k).cloned())
                .into_iter()
                .find(|l| !l.eq_ignore_ascii_case(seat))
        })
        .or_else(|| {
            ["seats.integrator_seat", "tasks.trunk_keeper.escalation_seat"].iter()
                .find_map(|k| settings.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
        });
    if let (Some(tell), Some(lead)) = (&duty.seat_tell, lead) {
        let body = format!("[ACT] @{lead} {seat}'s pending room move to {to} did not apply at its start ({why}); it started in its old room \
and the move stays pending for its next relaunch or start. `fleet seat status {seat}` shows it; `fleet seat set {seat} --cwd OLD --move` withdraws it");
        let _ = tell(&lead, &body, &format!("seats/pending-move/{seat}@{asked}/{tries}"));
    }
}

/// A start's look at a pending move, before it reads its cwd: when the record names one and the seat's process reads
/// gone, the move is applied now and the record re-read, so the start runs in NEW. -> the record to start from and the
/// line that says what the move came to (None when nothing was pending, or the seat still runs and it waits).
pub(super) fn pending_at_start(duty: &SeatsDuty, seat: &str, rec: Map<String, Value>) -> (Map<String, Value>, Option<String>) {
    if pending_to(&rec).is_none() || crate::census::remote_node(&Value::Object(rec.clone())).is_some() { return (rec, None); }
    if duty.process_gone(seat, &rec, &duty.walk_census()).0 != crate::wake::relaunch::ProcessGone::Gone { return (rec, None); }
    match apply_pending_move(duty, seat) {
        Ok(Some((line, _))) => match duty.register().get_map(seat) {
            Ok(Some(after)) => (after, Some(line)),
            _ => (rec, Some(line)),
        },
        Ok(None) => (rec, None),
        Err(line) => (rec, Some(line)),
    }
}

/// `--resume` looks under the cwd's slug. Distinct paths can share a slug, but two distinct
/// transcript folders cannot be merged by a move. Refuse before touching the room in that case.
fn transcript_move(rec: &Map<String, Value>, old: &str, new: &str) -> Result<Option<(std::path::PathBuf, std::path::PathBuf)>, String> {
    let Some(home) = rec.get("config_home").and_then(Value::as_str).filter(|h| is_abs_path(h)) else { return Ok(None) };
    let from = std::path::PathBuf::from(crate::census::claude_project(home, old));
    let to = std::path::PathBuf::from(crate::census::claude_project(home, new));
    if from == to { return Ok(None); }
    match std::fs::symlink_metadata(&from) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("transcript folder {} does not read ({e})", from.display())),
        Ok(m) if !m.is_dir() => return Err(format!("transcript folder {} is not a plain directory", from.display())),
        Ok(_) => {}
    }
    match std::fs::symlink_metadata(&to) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some((from, to))),
        Err(e) => Err(format!("transcript destination {} does not read ({e})", to.display())),
        Ok(_) => Err(format!("transcript destination {} already exists", to.display())),
    }
}

/// A destination that appeared since planning must not be replaced, in either direction.
fn rename_transcript(from: &Path, to: &Path) -> std::io::Result<()> {
    let (name, target) = (from.file_name().ok_or(std::io::ErrorKind::InvalidInput)?, to.file_name().ok_or(std::io::ErrorKind::InvalidInput)?);
    let parent = from.parent().filter(|p| !p.as_os_str().is_empty()).ok_or(std::io::ErrorKind::InvalidInput)?;
    let projects = fleetd_infra::fs::HeldDirectory::open(&std::fs::canonicalize(parent)?)?;
    projects.rename_child_noreplace(name, &projects, target)
}

fn config_port(record: &Map<String, Value>) -> Result<Option<u64>, String> {
    let Some(dir) = record.get("proxy_dir").or_else(|| record.get("directory")).and_then(Value::as_str).filter(|d| !d.is_empty()) else { return Ok(None) };
    let path = Path::new(dir).join("config.yaml");
    let (bytes, cut) = match fleetd_infra::fs::read_no_follow(&path, CONFIG_YAML_MAX_BYTES, false) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if cut { return Err(format!("{}: exceeds 1 MiB cap", path.display())); }
    Ok(String::from_utf8_lossy(&bytes).lines().find_map(|l| l.strip_prefix("port:").map(str::trim).filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok())))
}

fn launcher_conflict(record: &Map<String, Value>) -> Vec<String> {
    if record.get("launcher").is_none_or(Value::is_null) { return Vec::new(); }
    let mut said: Vec<String> = ["front_route", "proxy_port", "proxy_external", "proxy_exe"].iter().filter(|k| crate::pytext::py_truthy(record.get(**k))).map(|k| (*k).to_owned()).collect();
    if !crate::pytext::py_truthy(record.get("proxy_port")) {
        match config_port(record) {
            Ok(Some(_)) => said.push("a proxy config.yaml port".into()),
            Ok(None) => {}
            Err(why) => said.push(format!("a proxy config.yaml that does not read ({why})")),
        }
    }
    said
}

fn set_external_proxy(duty: &SeatsDuty, call: &Call<'_>, seat: &str, want: &str, unit: Option<String>) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let Some(port) = crate::recipe::parse_py_int(want) else {
        return refuse(format!("--external-proxy-port {} is not a port", crate::pytext::py_repr(want)));
    };
    if !(1024..=65535).contains(&port) { return refuse(format!("--external-proxy-port {port} is not a port a proxy may hold")); }
    let mut also = Map::from_iter([("proxy_external".to_owned(), json!(true))]);
    if let Some(unit) = unit {
        if !crate::proxy::unit_name(&unit) {
            return refuse(format!("--unit {} is not a unit name", crate::pytext::py_repr(&unit)));
        }
        also.insert(crate::proxy::EXTERNAL_UNIT.to_owned(), json!(unit));
    }
    put_one_checked(duty, seat, "proxy_port", "external proxy port", json!(port), also, |rec| {
        if rec.get("launcher").is_some_and(|l| !l.is_null()) {
            return Err(refuse(format!("{seat} names its own launcher, which reads no proxy; `fleet seat set {seat} --launcher none` first")));
        }
        Ok(())
    })
}

fn set_pane_host(duty: &SeatsDuty, call: &Call<'_>, seat: &str, name: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let (adapter, node) = crate::host::split(name);
    let known = crate::host::valid_name(adapter) && crate::host::registry().contains_key(adapter);
    let refusal = if !known {
        Some(format!("no pane host named {} (registered: orca, tmux, headless, herdr)", crate::pytext::py_repr(adapter)))
    } else if node.is_some_and(|n| !node_alias(n)) {
        Some(format!("{} is not a host alias", crate::pytext::py_repr(node.unwrap_or_default())))
    } else if node.is_some() && !crate::host::node_reach(adapter) {
        Some(format!("{adapter} reaches no node's panes (only an adapter with NODE_REACH does)"))
    } else { None };
    if let Some(why) = refusal { return refuse(format!("--pane-host {}: {why}", crate::pytext::py_repr(name))); }
    let also = if node.is_some() {
        Map::from_iter([("handle".to_owned(), json!(format!("{}{seat}", crate::host::tmux::TMUX_SESSION_PREFIX)))])
    } else { Map::new() };
    put_one(duty, seat, "pane_host", "pane host", json!(name), also)
}

fn set_launcher(duty: &SeatsDuty, call: &Call<'_>, seat: &str, path: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    if path == "none" {
        return put_one_checked(duty, seat, "launcher", "launcher", Value::Null, Map::new(), |rec| {
            if !rec.contains_key("launcher") {
                return Err(CliAnswer::out(0, vec![format!("fleet seat set {seat}: unchanged; it names no launcher")]));
            }
            Ok(())
        });
    }
    if !is_abs_path(path) { return refuse(format!("--launcher {} is not an absolute path", crate::pytext::py_repr(path))); }
    let executable = std::fs::metadata(path).is_ok_and(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0);
    if !executable { return refuse(format!("--launcher {} is not an executable file on this host", crate::pytext::py_repr(path))); }
    put_one_checked(duty, seat, "launcher", "launcher", json!(path), Map::new(), |rec| {
        let mut with = rec.clone();
        with.insert("launcher".into(), json!(path));
        let both = launcher_conflict(&with);
        if !both.is_empty() {
            return Err(refuse(format!("{seat} runs through a fleet proxy ({}), and a launched seat reads no proxy, wall hold or freeze", both.join(", "))));
        }
        Ok(())
    })
}

fn set_proxy_exe(duty: &SeatsDuty, call: &Call<'_>, seat: &str, path: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    if path == "none" {
        return put_one_checked(duty, seat, "proxy_exe", "proxy_exe", Value::Null, Map::new(), |rec| {
            if rec.get("proxy_exe").is_none_or(Value::is_null) {
                return Err(CliAnswer::out(0, vec![format!("fleet seat set {seat}: unchanged; it names no proxy_exe")]));
            }
            Ok(())
        });
    }
    if !is_abs_path(path) { return refuse(format!("--proxy-exe {} is not an absolute path", crate::pytext::py_repr(path))); }
    let executable = std::fs::metadata(path).is_ok_and(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0);
    if !executable { return refuse(format!("--proxy-exe {} is not an executable file on this host", crate::pytext::py_repr(path))); }
    put_one_checked(duty, seat, "proxy_exe", "proxy_exe", json!(path), Map::new(), |rec| {
        let mut check_rec = rec.clone();
        if check_rec.get("seat").and_then(Value::as_str).is_none_or(str::is_empty) {
            check_rec.insert("seat".to_owned(), json!(seat));
        }
        if let Some(why) = crate::proxy::own(&check_rec) {
            return Err(refuse(why));
        }
        if rec.get("launcher").is_some_and(|l| !l.is_null()) {
            return Err(refuse(format!("{seat} names its own launcher, which reads no proxy; `fleet seat set {seat} --launcher none` first")));
        }
        Ok(())
    })
}

fn record_family(duty: &SeatsDuty, seat: &str) -> Result<String, String> {
    let unknown = || format!("family UNKNOWN for {seat}: no verified runtime or canonical seat record; no name inference");
    let rec = duty.register().get_map(seat).map_err(|_| unknown())?.ok_or_else(unknown)?;
    let settings = super::read_settings_map(&duty.global_dir).unwrap_or_default();
    let native_harness = settings.get("seats.native_harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    let family = rec.get("family").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned).or_else(|| {
        (rec.get("harness").and_then(Value::as_str) == Some(native_harness))
            .then(|| settings.get("seats.native_family").and_then(Value::as_str).unwrap_or("claude").to_owned())
    });
    family.filter(|f| f.len() <= 64 && !f.is_empty() && f.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))).ok_or_else(unknown)
}

fn set_qualified(duty: &SeatsDuty, call: &Call<'_>, seat: &str, flags: &BTreeMap<String, Option<String>>) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let raw = flags.get("--qualified").cloned().flatten().unwrap_or_default();
    let Some(count) = crate::recipe::parse_py_int(&raw).filter(|n| *n >= 0) else {
        return refuse(format!("--qualified {} is not a lane count (0 or more)", crate::pytext::py_repr(&raw)));
    };
    let why = flags.get("--why").cloned().flatten().unwrap_or_default().trim().to_owned();
    if why.is_empty() { return refuse("--qualified needs --why TEXT naming the plan or the owner's words it comes from"); }
    let until = match flags.get("--until").cloned().flatten().filter(|u| !u.is_empty()) {
        None => Value::Null,
        Some(raw) => match crate::recipe::until_epoch(&json!(raw)) {
            (Some(epoch), None) => json!(epoch),
            _ => return refuse(format!("--until {} is not an instant (epoch seconds or YYYY-MM-DDTHH:MM:SSZ)", crate::pytext::py_repr(&raw))),
        },
    };
    let family = match record_family(duty, seat) {
        Ok(f) => f,
        Err(e) => return refuse(format!("{seat}'s family does not read ({e})")),
    };
    let by = call.caller_text("name").unwrap_or("");
    let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let mut old_count = "(none)".to_owned();
    let mut pool_said = String::new();
    let pool_flag = flags.get("--pool").cloned().flatten().filter(|p| !p.is_empty());
    let done = fenced_put(duty, seat, |rec| {
        let pool = pool_flag.clone().or_else(|| rec.get("pool").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_owned)).unwrap_or_else(|| family.clone());
        let q = json!({"basis": "plan", "count": count, "seat": seat, "family": family, "pool_id": pool,
                       "source": format!("fleet seat set --qualified by {by}"), "why": why, "notes_checked": true, "until": until, "at": now});
        let old = rec.get("qualification").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(c) = old.get("count") { old_count = crate::pytext::py_str(Some(c)); }
        pool_said = pool;
        let same = q.as_object().into_iter().flatten().filter(|(k, _)| !matches!(k.as_str(), "at" | "source"))
            .all(|(k, v)| old.get(k).unwrap_or(&Value::Null) == v);
        if same { return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its qualification, {count}"))); }
        Ok(Map::from_iter([("qualification".to_owned(), q)]))
    });
    match done {
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat} is qualified {count} (plan, pool {pool_said}, was {old_count}); every other field of its record is unchanged")]),
        Err(answer) => answer,
    }
}

/// `--engine-held TEXT [--until T]` | `--engine-held none`: the seat's statement that its model engine holds its turn
/// ([`crate::gather::ENGINE_HELD`], read by the line instrument [`crate::gather::engine_held`]). The seat may say it of
/// itself (its harness's engine gate calls it on pause and on resume), as `may_act` lets a seat act on its own record.
fn set_engine_held(duty: &SeatsDuty, call: &Call<'_>, seat: &str, flags: &BTreeMap<String, Option<String>>) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let because = flags.get("--engine-held").cloned().flatten().unwrap_or_default().trim().to_owned();
    if because.is_empty() { return refuse("--engine-held needs TEXT naming what holds the engine (or none to end it)"); }
    let key = crate::gather::ENGINE_HELD;
    if NEVER.contains(&because.to_lowercase().as_str()) {
        if flags.contains_key("--until") { return refuse("--engine-held none ends the hold and takes no --until"); }
        let done = fenced_put(duty, seat, |rec| {
            if rec.get(key).is_none_or(Value::is_null) { return Err(unchanged(&format!("fleet seat set {seat}"), "its engine, not held")); }
            Ok(Map::from_iter([(key.to_owned(), Value::Null)]))
        });
        return match done {
            Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s engine is no longer held: a turn that is not moving reads Stuck and pages again; every other field of its record is unchanged")]),
            Err(answer) => answer,
        };
    }
    let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let until = match flags.get("--until").cloned().flatten().filter(|u| !u.is_empty()) {
        None => Value::Null,
        Some(raw) => match crate::recipe::until_epoch(&json!(raw)) {
            (Some(epoch), None) if epoch.is_finite() && epoch > now => json!(epoch),
            (Some(epoch), None) if !epoch.is_finite() => return refuse(format!("--until {} is not an instant", crate::pytext::py_repr(&raw))),
            (Some(_), None) => return refuse(format!("--until {} has passed", crate::pytext::py_repr(&raw))),
            _ => return refuse(format!("--until {} is not an instant (epoch seconds or YYYY-MM-DDTHH:MM:SSZ)", crate::pytext::py_repr(&raw))),
        },
    };
    let by = call.caller_text("name").unwrap_or("").to_owned();
    let held = json!({"because": because, "at": now, "until": until, "by": by});
    let done = fenced_put(duty, seat, |rec| {
        let old = rec.get(key).and_then(Value::as_object);
        // A restatement of a live hold keeps the instant it began, so the line's "since" is the wall's.
        if old.is_some_and(|o| o.get("because") == held.get("because") && o.get("until") == held.get("until")) && crate::gather::engine_held(rec, now).is_some() {
            return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its engine held, {because}")));
        }
        Ok(Map::from_iter([(key.to_owned(), held.clone())]))
    });
    match done {
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s engine holds its turn ({because}{}): it reads Cut off naming this, never Stuck, and pages no seat-stall; \
nothing is stopped; `fleet seat set {seat} --engine-held none` ends it", until.as_f64().map(|u| format!(", until {}", fleetd_infra::time::epoch_ts(u as i64))).unwrap_or_default())]),
        Err(answer) => answer,
    }
}

/// `--test none --because WHY`: the agent proved itself and stays, so its test mark comes off. A new end is a start's to
/// set (`fleet seat start --test`). The reason is kept in the seat's relaunch log.
fn end_test(duty: &SeatsDuty, call: &Call<'_>, seat: &str, value: &str, because: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    if value != "none" { return refuse(format!("--test takes none; `fleet seat start {seat} --test --test-until T` sets a new end")); }
    if because.trim().is_empty() { return refuse("--test none needs --because WHY"); }
    let done = fenced_put(duty, seat, |rec| {
        if rec.get("test").is_none_or(Value::is_null) { return Err(unchanged(&format!("fleet seat set {seat}"), "no test")); }
        Ok(Map::from_iter([("test".to_owned(), Value::Null)]))
    });
    if let Err(answer) = done { return answer; }
    let by = call.caller_text("name").unwrap_or("caller");
    crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("test mark taken off by {by}: {}", because.trim()));
    CliAnswer::out(0, vec![format!("fleet seat set: {seat} is no test any more: no end refuses its starts, and its next start says no TEST")])
}

fn set_chats_to_training(duty: &SeatsDuty, call: &Call<'_>, seat: &str, raw: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let trimmed = raw.trim();
    if trimmed.is_empty() { return refuse("--chats-to-training wants TEXT, true, false or none"); }
    let low = trimmed.to_lowercase();
    let key = record::CHATS_TO_TRAINING_FIELD;
    let value = if low == "false" || NEVER.contains(&low.as_str()) {
        Value::Null
    } else if low == "true" {
        Value::Bool(true)
    } else {
        Value::String(trimmed.to_owned())
    };
    let done = fenced_put(duty, seat, |rec| {
        if rec.get(key).unwrap_or(&Value::Null) == &value {
            let state = if value.is_null() { "not marked chats_to_training".to_owned() } else { format!("marked chats_to_training ({trimmed})") };
            return Err(unchanged(&format!("fleet seat set {seat}"), &state));
        }
        Ok(Map::from_iter([(key.to_owned(), value.clone())]))
    });
    match done {
        Ok(_) if value.is_null() => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s chats_to_training cleared; every other field of its record is unchanged")]),
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat} marked chats_to_training ({trimmed}): it will never take another project's row; every other field of its record is unchanged")]),
        Err(answer) => answer,
    }
}

const NEVER: [&str; 3] = ["none", "never", "-"];

fn set_driver(duty: &SeatsDuty, call: &Call<'_>, seat: &str, flags: &BTreeMap<String, Option<String>>) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let get = |k: &str| flags.get(k).cloned().flatten();
    let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let rsettings = super::DutyRecipeSettings { global: &duty.global_dir };
    let mut said: Vec<String> = Vec::new();
    let done = fenced_put(duty, seat, |rec| {
        if !crate::pytext::py_truthy(rec.get("driver_state")) {
            return Err(refuse(format!("{seat} is not a driven seat (its record names no driver_state), so it has no `until`, `repo` or coordinator model to set")));
        }
        let mut fields = Map::new();
        if let Some(raw) = get("--until") {
            if NEVER.contains(&raw.trim().to_lowercase().as_str()) {
                fields.insert("until".into(), Value::Null);
                said.push("until cleared".into());
            } else {
                let (Some(epoch), None) = crate::recipe::until_epoch(&json!(raw)) else {
                    return Err(refuse(format!("--until {} is not an instant (YYYY-MM-DDTHH:MM:SSZ or epoch seconds), or `none` to clear it", crate::pytext::py_repr(&raw))));
                };
                let stamp = crate::pytext::epoch_ts(epoch);
                said.push(format!("until {stamp}"));
                if epoch <= now { said.push("that instant is already past, so a spawn refuses it and the coordinator stops after its current row".into()); }
                fields.insert("until".into(), json!(stamp));
            }
        }
        if let Some(repo) = get("--repo") {
            if !is_abs_path(&repo) { return Err(refuse(format!("--repo {} is not an absolute path", crate::pytext::py_repr(&repo)))); }
            if !Path::new(&repo).is_dir() {
                return Err(CliAnswer::refuse(1, format!("fleet seat set: --repo {} is not a directory on this host; nothing was written. `git worktree add {repo}` makes one", crate::pytext::py_repr(&repo))));
            }
            match crate::recipe::with_cwd(rec, &repo) {
                (Some(more), None) => fields.extend(more),
                (_, why) => return Err(refuse(why.unwrap_or_default())),
            }
            said.push(format!("repo {repo}"));
        }
        if let Some(model) = get("--model") {
            if !crate::recipe::model_shape(&model) { return Err(refuse(format!("--model {} is no model id", crate::pytext::py_repr(&model)))); }
            match crate::recipe::refusal(&rsettings, rec, &model) {
                Ok(Some(outside)) => return Err(refuse(format!("refused - {outside}"))),
                Ok(None) => {}
                Err(e) => return Err(refuse(format!("refused - the seat-name model table did not read ({e})"))),
            }
            match crate::recipe::with_model(rec, &model) {
                (Some(more), None) => fields.extend(more),
                (_, why) => return Err(refuse(why.unwrap_or_default())),
            }
            said.push(format!("model {model} (agent_cmd and require_cmd aimed with it)"));
        }
        if fields.iter().all(|(k, want)| rec.get(k).unwrap_or(&Value::Null) == want) {
            return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its {}", said.join(", "))));
        }
        Ok(fields)
    });
    match done {
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s {}; every other field of its record is unchanged (the register stamps the write's own time)", said.join("; "))]),
        Err(answer) => answer,
    }
}

/// One `--env KEY=VALUE` (value Some) or `--unset-env KEY` (value None) ask, in the order given.
struct EnvAsk {
    key: String,
    value: Option<String>,
}

/// The words of a key whose value is a credential: its values print as `<redacted>` in every answer this verb gives.
/// A const, not a setting: no setting holds such a word list (the judge.secret_* settings name files and value shapes, not
/// variable names), and the list only decides what an answer shows, never what is written.
const SECRET_KEY_WORDS: [&str; 5] = ["KEY", "TOKEN", "SECRET", "PASS", "AUTH"];

/// An environment KEY this verb writes: `[A-Z_][A-Z0-9_]*`.
fn env_key(key: &str) -> bool {
    let b = key.as_bytes();
    !b.is_empty() && (b[0].is_ascii_uppercase() || b[0] == b'_') && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// A value as an answer may show it: `<redacted>` for a key whose name looks secret.
fn shown(key: &str, value: &str) -> String {
    if SECRET_KEY_WORDS.iter().any(|w| key.contains(w)) { "<redacted>".into() } else { value.to_owned() }
}

/// `rest` without its `--env KEY=VALUE` and `--unset-env KEY` words, and the asks they made, each judged: the shared
/// [`parse`] binds a flag once, and these repeat. A refusal never echoes a value, which may be a credential.
fn env_asks(rest: &[String]) -> Result<(Vec<String>, Vec<EnvAsk>), CliAnswer> {
    let (mut kept, mut asks, mut i) = (Vec::new(), Vec::<EnvAsk>::new(), 0);
    while i < rest.len() {
        let word = rest[i].as_str();
        if word != "--env" && word != "--unset-env" {
            kept.push(rest[i].clone());
            i += 1;
            continue;
        }
        let Some(arg) = rest.get(i + 1) else { return Err(CliAnswer::refuse(2, format!("fleet seat set: {word} wants one value\n{USAGE}"))) };
        let ask = if word == "--env" {
            let Some((key, value)) = arg.split_once('=') else { return Err(refuse("--env wants KEY=VALUE (the word given has no =)")) };
            if value.contains(['\0', '\n', '\r']) { return Err(refuse(format!("--env {key}: a value holding a NUL or a line break is not taken"))); }
            EnvAsk { key: key.to_owned(), value: Some(value.to_owned()) }
        } else {
            EnvAsk { key: arg.clone(), value: None }
        };
        if !env_key(&ask.key) { return Err(refuse(format!("{word} {} is not an environment key ([A-Z_][A-Z0-9_]*)", crate::pytext::py_repr(&ask.key)))); }
        if asks.iter().any(|a| a.key == ask.key) { return Err(refuse(format!("{} is asked more than once", ask.key))); }
        asks.push(ask);
        i += 2;
    }
    Ok((kept, asks))
}

/// One leading `NAME=VALUE` word of a shell line: its name, its value as the shell reads it, its byte span, and the
/// span an unset cuts (the word and the blank after it).
struct Assign {
    name: String,
    value: String,
    start: usize,
    end: usize,
    cut: (usize, usize),
}

/// The name of an assignment word as written (`NAME=` unquoted at its start), else None.
fn assign_name(raw: &str) -> Option<&str> {
    let b = raw.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') { return None; }
    let n = 1 + b[1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
    (b.get(n) == Some(&b'=')).then(|| &raw[..n])
}

/// The leading assignments of a shell line's program and the byte a new one goes at. A line that opens with `cd DIR &&`
/// (the shape [`crate::recipe::with_cwd`] aims) holds them after it, since an assignment before the `cd` reaches only
/// the `cd`; an `env` word before them is read through, as [`crate::recipe::antigravity_model`] reads it.
fn assignments(line: &str) -> Result<(usize, Vec<Assign>), String> {
    let toks = crate::recipe::tokens(line)?;
    let mut i = if toks.len() >= 3 && toks[0].0 == "cd" && toks[2].0 == "&&" { 3 } else { 0 };
    let Some(first) = toks.get(i) else { return Err("it names no program to give an environment to".into()) };
    let at = first.1;
    let mut out = Vec::new();
    while let Some((word, start, end)) = toks.get(i) {
        // A previous edit may have prepended assignments before `env`. Keep reading through it:
        // its own assignments win over those before it, so prepending a replacement would not work.
        if word == "env" {
            i += 1;
            continue;
        }
        let Some(name) = assign_name(&line[*start..*end]) else { break };
        let cut = (*start, toks.get(i + 1).map_or(*end, |next| next.1));
        out.push(Assign { name: name.to_owned(), value: word[name.len() + 1..].to_owned(), start: *start, end: *end, cut });
        i += 1;
    }
    if i >= toks.len() { return Err("it names no program after its assignments".into()); }
    Ok((at, out))
}

/// `line` with each ask applied to its leading assignments: a key it spells is replaced (or cut) in place, a key it does
/// not spell is added at the front in the order asked when `add`, and every other byte stays the byte it was.
/// -> the line and each ask's old value (None: the line did not spell it).
fn with_env(line: &str, asks: &[&EnvAsk], add: bool) -> Result<(String, Vec<Option<String>>), String> {
    let (mut out, mut olds, mut fresh) = (line.to_owned(), Vec::new(), String::new());
    for ask in asks {
        let (_, run) = assignments(&out)?;
        let hits: Vec<&Assign> = run.iter().filter(|a| a.name == ask.key).collect();
        if hits.len() > 1 { return Err(format!("it spells {} more than once among its leading assignments", ask.key)); }
        match (hits.first(), &ask.value) {
            (Some(a), Some(v)) if a.value != *v => out = format!("{}{}={}{}", &out[..a.start], ask.key, crate::recipe::quote(v), &out[a.end..]),
            (Some(a), None) => out = format!("{}{}", &out[..a.cut.0], &out[a.cut.1..]),
            (None, Some(v)) if add => fresh.push_str(&format!("{}={} ", ask.key, crate::recipe::quote(v))),
            _ => {}
        }
        olds.push(hits.first().map(|a| a.value.clone()));
    }
    if !fresh.is_empty() {
        let (at, _) = assignments(&out)?;
        out.insert_str(at, &fresh);
    }
    Ok((out, olds))
}

/// `--env KEY=VALUE` / `--unset-env KEY`, repeatable: the record's `agent_cmd` environment, and the same assignment in its
/// `require_cmd` (KEY with the old value the command spelled), moved together as `--model` moves the model token and the
/// login check's pattern. A `require_cmd` that spells KEY otherwise, or no new KEY, is left as written.
fn set_env(duty: &SeatsDuty, call: &Call<'_>, seat: &str, asks: &[EnvAsk]) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat) { return no; }
    let mut said: Vec<String> = Vec::new();
    let done = fenced_put(duty, seat, |rec| {
        let Some(line) = rec.get("agent_cmd").and_then(Value::as_str).filter(|c| !c.trim().is_empty()) else {
            return Err(refuse(format!("{seat}'s record carries no agent_cmd whose environment could be set")));
        };
        let all: Vec<&EnvAsk> = asks.iter().collect();
        let (agent_cmd, olds) = with_env(line, &all, true).map_err(|why| refuse(format!("{seat}'s agent_cmd cannot be edited: {why}")))?;
        let require = rec.get("require_cmd").and_then(Value::as_str);
        let twins: Vec<&EnvAsk> = match require.map(assignments) {
            Some(Ok((_, run))) => asks.iter().zip(&olds)
                .filter(|(a, old)| old.as_ref().is_some_and(|o| run.iter().any(|r| r.name == a.key && r.value == *o)))
                .map(|(a, _)| a).collect(),
            _ => Vec::new(),
        };
        let require_cmd = match require {
            Some(req) if !twins.is_empty() => with_env(req, &twins, false).map_err(|why| refuse(format!("{seat}'s require_cmd cannot be edited: {why}")))?.0,
            _ => require.unwrap_or_default().to_owned(),
        };
        let mut moved = Vec::new();
        for (ask, old) in asks.iter().zip(&olds) {
            let key = ask.key.as_str();
            let twin = if twins.iter().any(|t| t.key == key) { ", and in its require_cmd" } else { "" };
            match (&ask.value, old) {
                (Some(v), Some(o)) if v == o => said.push(format!("{key}={}", shown(key, v))),
                (Some(v), Some(o)) => moved.push(format!("{key}={} (was {}){twin}", shown(key, v), shown(key, o))),
                (Some(v), None) => moved.push(format!("{key}={} (was unset)", shown(key, v))),
                (None, Some(o)) => moved.push(format!("{key} unset (was {}){twin}", shown(key, o))),
                (None, None) => said.push(format!("{key} unset")),
            }
        }
        if moved.is_empty() {
            return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its agent_cmd env, {}", said.join(", "))));
        }
        said = moved;
        let mut fields = Map::from_iter([("agent_cmd".to_owned(), json!(agent_cmd))]);
        if require.is_some_and(|r| r != require_cmd) { fields.insert("require_cmd".into(), json!(require_cmd)); }
        Ok(fields)
    });
    match done {
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s agent_cmd env: {}; every other byte of its agent_cmd and require_cmd \
and every other field of its record is unchanged (the register stamps the write's own time)", said.join("; "))]),
        Err(answer) => answer,
    }
}

#[cfg(test)]
mod hardening_audit_tests {
    use super::*;

    #[test]
    fn config_port_refuses_oversized_config_yaml() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("seatset-hardening-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut body = "#".repeat(1_100_000);
        body.push_str("\nport: 9999\n");
        std::fs::write(dir.join("config.yaml"), body).unwrap();
        let mut rec = Map::new();
        rec.insert("directory".to_owned(), json!(dir.to_string_lossy()));
        assert!(config_port(&rec).is_err(), "oversized config.yaml must fail closed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
