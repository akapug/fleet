//! `fleet seat set <seat> --<leg> VALUE` (gen3 fleetd/seats/verbs.py `set_project` 1530-1621 and its legs
//! 1622-1940 at 44710a080e): ONE bounded field of a seat's record, written through the register's one writer.
//!
//! THE CLASS (gen3 task/12038). Editing the register file by hand skips the custody fence `record::put_map` takes, and
//! `fleet seat add --replace` rebuilds the record from flags, dropping a live seat's session, handle, launch words and
//! identity. This verb reads the record whole, changes the one leg it was asked for, and puts it back whole through
//! [`record::put_map`], all inside one hold of the seat's custody fence ([`record::enter_custody`], reentrant, so
//! `put_map`'s own fence nests in it). A read outside that hold could see a record a launch or a park replaced, and the
//! write would revert every field that moved.
//!
//! Every leg refuses rather than inventing: an unknown seat (nothing is created), a record that does not read (writing
//! over it would drop what it holds), a value its grammar rejects, and a project the registry does not hold. A value the
//! record already carries is gen3's `Unchanged` line, exit 0, nothing written.

use super::{may_act, registry_json, SeatsDuty};
use crate::record;
use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// gen3 `SeatVerbs.SET_USAGE` (verbs.py:1494-1508).
pub(super) const USAGE: &str = "usage: fleet seat set <seat> --project NAME | --node ALIAS | --family WORD | --cwd PATH | --directory PATH \
| --external-proxy-port PORT [--unit UNIT] | --pane-host NAME | --qualified N --why TEXT [--until T] [--pool ID] \
| --until T|none | --repo PATH | --model M | --launcher PATH|none | --engine-held TEXT|none [--until T]\n\
--cwd PATH moves the seat's working folder everywhere its record spells it: worktree, the cwd and\n\
room_worktree it carries, minted_home.cwd, and a wall park's binding, re-bound so a parked seat still wakes.\n\
--launcher PATH records the seat's own launcher, an executable on the host this verb runs on: a start\n\
runs `PATH --fleet SEAT CWD -- [--resume SESSION] [FIRST TURN]` in the seat's pane, and that script is its\n\
recipe (a direct-vendor node seat: its node kit's launch script). `none` clears it.\n\
--until T|none, --repo PATH and --model M are a DRIVEN vendor-cli seat's driver fields (11-18, rows\n\
50d2e029/7b5e31d2): the coordinator's stop instant, the clone it confirms a claimed sha in, and the model\n\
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
harness runs) may say it; `none` ends it, and a passed --until ends it by itself.";

/// The legs, one of which a call names (verbs.py:1555-1556). `--until` is a leg only without `--qualified`.
const LEGS: [&str; 12] = ["--project", "--node", "--family", "--cwd", "--directory", "--external-proxy-port", "--pane-host",
    "--qualified", "--repo", "--model", "--launcher", "--engine-held"];

/// gen3 `unchanged.TAIL`: every no-op answer ends with it, word for word.
pub(super) fn unchanged(subject: &str, state: &str) -> CliAnswer {
    CliAnswer::out(0, vec![format!("{subject}: already {state}: nothing was written and nobody was told")])
}

/// What a gen3 `parse(args, valued, flags)` (verbs.py:129-155) came to.
pub(super) enum Parsed {
    /// Positionals, and each flag seen: a valued flag's value, a bare flag's None.
    Words(Vec<String>, BTreeMap<String, Option<String>>),
    /// A help ask or a malformed flag: the verb answers its usage (exit 2).
    Usage(String),
    /// A flag this verb does not take: gen3 `NotMoved` (exit 2, the note names it).
    NotServed(String),
}

/// gen3 `verbs.parse`: a valued flag binds the next word once, a bare flag is seen, a help word stops the parse, and
/// an unknown `--flag` refuses before anything happens.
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

/// The answer for a [`Parsed::NotServed`] flag: gen3's `reply_raised(NotMoved)` (ops.py:394-396), exit 2, no lines.
pub(super) fn not_served(note: String) -> CliAnswer { CliAnswer { lines: Vec::new(), notes: vec![note], rc: 2 } }

/// `fleet seat set` (verbs.py:1530-1621): the legs dispatched as gen3 orders them.
pub(super) fn serve(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let mut valued: Vec<&str> = LEGS.to_vec();
    valued.extend(["--until", "--why", "--pool", "--unit"]);
    let (words, flags) = match parse(rest, &valued, &[]) {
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
    let extras = has("--why") || has("--pool");
    if words.len() != 1 || !record::valid_name(&words[0]) || legs.len() != 1 || (extras && !has("--qualified")) || (has("--unit") && !has("--external-proxy-port")) {
        return CliAnswer::refuse(2, format!("fleet seat set: one seat and one of --project NAME, --node ALIAS, --family WORD, --cwd PATH, \
--directory PATH, --external-proxy-port PORT [--unit UNIT], --pane-host NAME, --qualified N --why TEXT, --until T|none, --repo PATH, --model M, \
--launcher PATH|none or --engine-held TEXT|none\n{USAGE}"));
    }
    let seat = words[0].as_str();
    if !until_companion && (has("--until") || has("--repo") || has("--model")) { return set_driver(duty, call, seat, &flags); }
    match legs[0] {
        "--node" => set_node(duty, call, seat, &val("--node")),
        "--family" => set_family(duty, call, seat, &val("--family")),
        "--cwd" => set_cwd(duty, call, seat, &val("--cwd")),
        "--directory" => set_directory(duty, call, seat, &val("--directory")),
        "--external-proxy-port" => set_external_proxy(duty, call, seat, &val("--external-proxy-port"), flags.get("--unit").cloned().flatten()),
        "--qualified" => set_qualified(duty, call, seat, &flags),
        "--pane-host" => set_pane_host(duty, call, seat, &val("--pane-host")),
        "--launcher" => set_launcher(duty, call, seat, &val("--launcher")),
        "--engine-held" => set_engine_held(duty, call, seat, &flags),
        _ => set_project(duty, call, seat, &val("--project")),
    }
}

fn denied(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> Option<CliAnswer> { may_act(duty, call, "set", seat) }

const CONFIG_YAML_MAX_BYTES: u64 = 1 << 20;

fn refuse(why: impl std::fmt::Display) -> CliAnswer { CliAnswer::refuse(1, format!("fleet seat set: {why}; nothing was written")) }

fn is_abs_path(path: &str) -> bool { !path.is_empty() && !path.contains('\0') && Path::new(path).is_absolute() }

/// A record that would be written over: gen3's two refusals for an absent or unreadable one (verbs.py:1606-1612).
fn read_record(duty: &SeatsDuty, seat: &str) -> Result<Map<String, Value>, CliAnswer> {
    match duty.register().get_map(seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => Ok(rec),
        Ok(Some(rec)) => Err(refuse(format!("{seat}'s record does not read ({}), and writing over it would drop every field it holds", crate::pytext::py_str(rec.get("error"))))),
        Ok(None) => Err(CliAnswer::refuse(1, format!("fleet seat set: unknown seat '{seat}': `fleet seat add` records one, and this verb creates none"))),
        Err(err) => Err(refuse(format!("{seat}'s record does not read ({err}), and writing over it would drop every field it holds"))),
    }
}

/// The record read, judged and put back whole with `fields` changed, inside one hold of the seat's custody fence
/// (gen3 `_put_one` and the `with fence` block every leg shares). `judge` sees the record read inside the hold and
/// answers the fields to write (a JSON null is written as null, as gen3's `dict(record, key=None)` writes it), or the
/// answer to give instead (an Unchanged line or a refusal). -> the record as it was before the write, or the answer.
fn fenced_put(duty: &SeatsDuty, seat: &str, judge: impl FnOnce(&Map<String, Value>) -> Result<Map<String, Value>, CliAnswer>) -> Result<Map<String, Value>, CliAnswer> {
    let _fence = duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose().map_err(refuse)?;
    let before = read_record(duty, seat)?;
    let fields = judge(&before)?;
    let mut after = before.clone();
    after.extend(fields);
    record::put_map(&duty.register(), seat, &mut after).map_err(refuse)?;
    Ok(before)
}

/// Python's `%s` of a record value, `(none)` for a falsy one (gen3 `record.get(key) or "(none)"`).
fn was(value: Option<&Value>) -> String {
    if crate::pytext::py_truthy(value) { crate::pytext::py_str(value) } else { "(none)".into() }
}

/// gen3 `_put_one` (verbs.py:1910-1935): one field (and `also`'s companions) put back whole under the custody fence,
/// with an optional fenced pre-check; equal everywhere is Unchanged.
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

/// The project names the registry holds: each projection record's `name`, else its key (gen3 `project_names`,
/// verbs.py:173-206; the authored layer adds declarations to the projection's records, never a project of its own).
fn project_names(global: &Path) -> Result<Vec<String>, String> {
    let path = registry_json(global).map_err(|e| format!("the project registry is unreadable ({e})"))?;
    let bytes = crate::wake::read::read_regular(&path).map_err(|e| format!("the project registry {} is unreadable ({e})", path.display()))?
        .ok_or_else(|| format!("the project registry {} is absent", path.display()))?;
    let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("the project registry {} is unreadable ({e})", path.display()))?;
    let Some(doc) = doc.as_object() else { return Err(format!("the project registry {} is absent", path.display())); };
    let Some(projects) = doc.get("projects").and_then(Value::as_object) else { return Err("the project registry holds no projects mapping".into()); };
    Ok(projects.iter().filter_map(|(key, rec)| rec.as_object().map(|r| r.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key).to_owned())).collect())
}

/// gen3 `registryread.name_is_malformed` (registryread.py:70-88): empty, a dot name, or a path separator.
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
    put_one(duty, seat, "project", "project", json!(project), Map::new())
}

/// gen3 `NODE_ALIAS` (verbs.py:67): an ssh host alias, never a user, port, path or space.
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

/// gen3 `tokensource.valid_family` (`_WORD`, tokensource.py:16): a family word the census can carry.
fn family_word(word: &str) -> bool {
    let b = word.as_bytes();
    !b.is_empty() && b.len() <= 32 && b[0].is_ascii_lowercase() && b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}

/// `--family` is the seat's custody (verbs.py:1702-1720): seats.manage only, never the seat's own word, since a seat that
/// names its own family could choose one no budget caps.
fn set_family(duty: &SeatsDuty, call: &Call<'_>, seat: &str, family: &str) -> CliAnswer {
    let held: std::collections::BTreeSet<String> = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    match duty.may_manage(&held) {
        Ok(true) => {}
        Ok(false) => return CliAnswer::refuse(2, format!("fleet seat set: refused - --family is the seat's custody and needs seats.manage; {} may not name {seat}'s family; nothing was written",
            call.caller_text("name").filter(|n| !n.is_empty()).unwrap_or("this caller"))),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat set: refused - {}", err.detail.unwrap_or_else(|| err.reason.to_owned()))),
    }
    if !family_word(family) {
        return refuse(format!("--family {} is not a family word (lowercase letters, digits, - and _, up to 32)", crate::pytext::py_repr(family)));
    }
    put_one(duty, seat, "family", "family", json!(family), Map::new())
}

/// A path leg's value: absolute, no NUL, and an existing directory on the host this verb runs on.
fn path_refused(path: &str, flag: &str) -> Option<CliAnswer> {
    if !is_abs_path(path) { return Some(refuse(format!("{flag} {} is not an absolute path", crate::pytext::py_repr(path)))); }
    if !Path::new(path).is_dir() { return Some(refuse(format!("{flag} {} is not a directory on this host", crate::pytext::py_repr(path)))); }
    None
}

/// `--directory` (verbs.py:1736-1759): the record's `directory`.
fn set_directory(duty: &SeatsDuty, call: &Call<'_>, seat: &str, path: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat).or_else(|| path_refused(path, "--directory")) { return no; }
    put_one(duty, seat, "directory", "directory", json!(path), Map::new())
}

/// The record fields beside `worktree` that spell the seat's working folder: each moves with it when the record holds it,
/// and none is created where the record has none.
const CWD_TWINS: [&str; 2] = ["cwd", "room_worktree"];

/// `--cwd` (verbs.py:1721-1735): the seat's ONE working folder, moved everywhere the record spells it, in one write under
/// the custody fence: `worktree`, the `cwd` and `room_worktree` twins a record carries, `minted_home.cwd` (the folder
/// its first-run trust is seeded for), and the wall episode's binding, re-bound through the park's own
/// [`crate::wallpark::rebind_worktree`] so a parked seat that moves still wakes. Moving `worktree` alone left every other
/// spelling on the old tree, and a parked seat's wake refusing "parked seat identity changed" (fleet-rebuild-neon, 12-12).
fn set_cwd(duty: &SeatsDuty, call: &Call<'_>, seat: &str, path: &str) -> CliAnswer {
    if let Some(no) = denied(duty, call, seat).or_else(|| path_refused(path, "--cwd")) { return no; }
    let to = json!(path);
    let mut said: Vec<String> = Vec::new();
    let done = fenced_put(duty, seat, |rec| {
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
        match crate::wallpark::rebind_worktree(rec, path) {
            Ok(Some(held)) => { fields.insert(crate::lifecycle::PARK_FIELD.into(), Value::Object(held)); }
            Ok(None) => {}
            Err(why) => return Err(refuse(format!("{seat} cannot move: {why}"))),
        }
        let moved: Vec<&String> = fields.iter().filter(|(k, want)| rec.get(*k) != Some(*want)).map(|(k, _)| k).collect();
        if moved.is_empty() {
            return Err(unchanged(&format!("fleet seat set {seat}"), &format!("its cwd, {path}, everywhere its record spells it")));
        }
        for key in moved {
            said.push(match key.as_str() {
                "minted_home" => format!("minted_home.cwd (was {})", was(rec.get("minted_home").and_then(|s| s.get("cwd")))),
                k if k == crate::lifecycle::PARK_FIELD => {
                    let old = rec.get(k).and_then(|p| p.get("binding")).and_then(|b| b.get("worktree"));
                    format!("wall_park.binding.worktree (was {}; its {} episode re-bound as {})", was(old),
                        crate::pytext::py_str(fields[k].get("phase")), crate::pytext::py_str(fields[k].get("id")))
                }
                k => format!("{k} (was {})", was(rec.get(k))),
            });
        }
        Ok(fields)
    });
    match done {
        Ok(_) => CliAnswer::out(0, vec![format!("fleet seat set: {seat}'s cwd is {path}, moved in {}; every other field of its record is unchanged \
(the register stamps the write's own time)", said.join(", "))]),
        Err(answer) => answer,
    }
}

/// gen3 `harnesses.proxy_port` (harnesses.py:1788-1800): whether the seat's proxy `config.yaml` (its `proxy_dir`, else its
/// `directory`) names a `port:` line; only that line is looked at, since the file also holds keys. Ok(None) is no file or
/// no port line; a file that is there and does not read is Err, which `--launcher` refuses on (gen3 read it as no port, so
/// a launcher could be written beside a proxy it could not see).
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

/// gen3 `harnesses.launcher_conflict` (harnesses.py:1774-1785): the proxy fields a record names beside its own launcher.
fn launcher_conflict(record: &Map<String, Value>) -> Vec<String> {
    if record.get("launcher").is_none_or(Value::is_null) { return Vec::new(); }
    let mut said: Vec<String> = ["front_route", "proxy_port", "proxy_external"].iter().filter(|k| crate::pytext::py_truthy(record.get(**k))).map(|k| (*k).to_owned()).collect();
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

/// `--pane-host NAME` (verbs.py:1780-1798): NAME must be an adapter registered here (`crate::host::registry`), and a
/// node's host (`tmux@<node>`) needs an adapter that reaches nodes. gen3 also writes a node host's seat handle; gen5's tmux
/// adapter names a seat's session `<seats.tmux_session_prefix><seat>`, so that is the handle written beside it.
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
        let prefix = super::read_settings_map(&duty.global_dir).ok().and_then(|s| s.get("seats.tmux_session_prefix").and_then(Value::as_str).map(str::to_owned)).unwrap_or_else(|| "fleet-".into());
        Map::from_iter([("handle".to_owned(), json!(format!("{prefix}{seat}")))])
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

/// The family the subagent-cap rung reads for a seat (gen3 hooks/rungs/subagent_cap.py `_family`, 119-158), from the
/// register's record: its `family` word, else `seats.native_family` for a native harness. No name inference.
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

/// `--qualified N --why TEXT [--until T] [--pool ID]` (verbs.py:1622-1688): the seat's declared plan qualification.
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

/// gen3 `driver.NEVER` (driver.py:22): the words that clear a driven seat's `until`.
const NEVER: [&str; 3] = ["none", "never", "-"];

/// `--until T|none | --repo PATH | --model M` on a DRIVEN vendor-cli seat (verbs.py:1823-1908): its driver fields, through the
/// driver's own aimers ([`crate::recipe::with_cwd`], [`crate::recipe::with_model`]).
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
