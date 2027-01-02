use super::*;

const REVOKE_NOTE: &str = "  `fleet seat set <seat> --drop-right <capability> --why TEXT` takes one right back and leaves the others.\n  Ending every grant ends the key: `fleetc identity-revoke --name <seat> --dry-run` (then --confirm), and\n  `fleetd tick seat_keys --enrol-missing --apply` enrols a new key with its declared role.";

fn role_usage() -> String {
    format!(
        "usage: fleet seat role <seat> <role> [--apply | --dry-run] [--json]\n  Gives an enrolled seat every capability of a declared role (integrator, seat). A preview until --apply.\n  The caller holds {} (default identity.add).\n{REVOKE_NOTE}",
        crate::identity::PROMOTE_BY
    )
}

fn grant_usage() -> String {
    let allowed: Vec<_> = crate::identity::store::promote::promotable_capabilities().collect();
    format!(
        "usage: fleet seat grant <seat> <capability>[,<capability>...] [--dry-run] [--json]\n  Gives an enrolled seat the named capabilities now ({}).\n  The caller holds {} (default identity.add).\n{REVOKE_NOTE}",
        allowed.join(", "),
        crate::identity::PROMOTE_BY
    )
}

/// `seats.promote_by` through duty 11's authority read, bound by the front. A display fallback,
/// an unbound fold, or a value that is not a catalogue capability cannot authorize promotion.
fn promotion_policy(duty: &SeatsDuty) -> Result<&'static str, crate::Error> {
    use crate::identity::SettingRead;
    crate::identity::promotion_policy(&mut |key| {
        duty.fact_settings.as_ref()
            .and_then(|fold| fold.get_authority(key).ok())
            .map_or(SettingRead::Absent, SettingRead::Value)
    })
}

fn promotion_preview(seat: &str, plan: &Value, then: &str) -> Vec<String> {
    let enrolled = plan.get("enrolled_role").and_then(Value::as_str).filter(|s| !s.is_empty());
    let held = plan.get("held").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>()).unwrap_or_default();
    let added = plan.get("added").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>()).unwrap_or_default();
    let joined = |items: &[&str]| if items.is_empty() { "nothing".to_owned() } else { items.join(", ") };
    let mut lines = vec![
        "preview, nothing written".to_owned(),
        format!("  {seat} enrolled as {}; holds {}", enrolled.unwrap_or("no recorded role"), joined(&held)),
        format!("  would add {}", joined(&added)),
    ];
    if !added.is_empty() {
        lines.push(format!("  {then} does it"));
    }
    lines
}

pub(super) fn seat_promote(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], which: &str) -> CliAnswer {
    use crate::identity::store::{promote, promote::Promoted, shared, Context};
    let role_verb = which == "role";
    let usage = if role_verb { role_usage() } else { grant_usage() };
    let (words, flags) = match parse(rest, &["--apply", "--dry-run", "--json"]) {
        Scan::Help => return CliAnswer::refuse(2, usage),
        Scan::Unknown(flag) => return CliAnswer::refuse(2, format!("fleet seat {which}: {flag} is not a flag it takes")),
        Scan::Words(words, flags) => (words, flags),
    };
    if words.len() != 2 {
        return CliAnswer::refuse(2, usage);
    }
    let context = call.caller.and_then(|caller| Context::from_caller(caller).ok());
    let Some(context) = context else {
        return CliAnswer::refuse(1, format!("fleet seat {which}: this caller has no proved identity"));
    };
    let by = match promotion_policy(duty) {
        Ok(by) => by,
        Err(why) => {
            let text = match why {
                crate::Error::Refused(text) => text,
                other => other.to_string(),
            };
            return CliAnswer::refuse(1, format!("fleet seat {which}: {}", text.strip_prefix("INVALID_CONFIGURATION: ").unwrap_or(&text)));
        }
    };
    let (seat, what) = (words[0].as_str(), words[1].as_str());
    let dry_run = flags.contains("--dry-run") || (role_verb && !flags.contains("--apply"));
    let key = match crate::identity::store::model::fresh_id() {
        Ok(id) => format!("{which}:{id}"),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat {which}: {err}")),
    };
    // A seats.role_grants role (expert) is no identity role: `fleet seat set --role` records it and grants its key.
    if role_verb && crate::identity::role_capabilities(what).is_err() {
        let gives = start_settings_map(&duty.global_dir).ok()
            .and_then(|map| crate::identity::role_grants(map.get(crate::identity::ROLE_GRANTS), what).ok())
            .filter(|gives| !gives.is_empty());
        if let Some(gives) = gives {
            return CliAnswer::refuse(2, format!(
                "fleet seat role: {what} is a {} role, not an identity role (integrator, seat): {} records it and grants {seat}'s key {}",
                crate::identity::ROLE_GRANTS, crate::keycheck::with_rights_command(seat, what), gives.join(", ")));
        }
    }
    let mut request = Map::new();
    request.insert("name".to_owned(), Value::String(seat.to_owned()));
    request.insert("by".to_owned(), Value::String(by.to_owned()));
    let wanted: Vec<&str> = if role_verb {
        crate::identity::role_capabilities(what).unwrap_or_default()
    } else {
        what.split(',').filter(|cap| !cap.is_empty()).collect()
    };
    if let Some(delegate) = delegate_words(duty, call, &context, by, &wanted) {
        request.insert("delegate".to_owned(), delegate);
    }
    request.insert("key".to_owned(), Value::String(key));
    request.insert("dry_run".to_owned(), Value::Bool(dry_run));
    if role_verb {
        request.insert("role".to_owned(), Value::String(what.to_owned()));
    } else {
        let caps: Vec<Value> = what.split(',').filter(|cap| !cap.is_empty()).map(|cap| Value::String(cap.to_owned())).collect();
        request.insert("capabilities".to_owned(), Value::Array(caps));
    }
    let Some(store) = shared::at(&duty.state_root).ok() else {
        return CliAnswer::refuse(1, format!("fleet seat {which}: the identity store would not open"));
    };
    let limits = *store.limits();
    let answer = if dry_run {
        store.read(|opened| promote::promote(opened, &context, &request, &limits))
    } else {
        store.write(|opened| promote::promote(opened, &context, &request, &limits))
    };
    let as_json = flags.contains("--json");
    match answer {
        Err(err) => {
            let why = err.detail.clone().unwrap_or_else(|| err.code.to_owned());
            CliAnswer::refuse(1, format!("fleet seat {which}: refused - {why}"))
        }
        Ok(Promoted::Unchanged(line)) => CliAnswer::out(0, vec![line]),
        Ok(Promoted::Preview(plan)) => {
            if as_json {
                return CliAnswer::out(0, pretty_lines(&plan));
            }
            let then = if role_verb {
                format!("`fleet seat role {seat} {what} --apply`")
            } else {
                "the same words without --dry-run".to_owned()
            };
            CliAnswer::out(0, promotion_preview(seat, &plan, &then))
        }
        Ok(Promoted::Committed(receipt)) => {
            let data = receipt.result;
            if as_json {
                return CliAnswer::out(0, pretty_lines(&data));
            }
            let added = data
                .get("added")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            let line = if role_verb {
                format!("fleet seat role: {seat} promoted to {what}; added {added}")
            } else {
                format!("fleet seat grant: {seat} granted {added}")
            };
            CliAnswer::out(0, vec![line])
        }
    }
}

fn delegate_words(duty: &SeatsDuty, call: &Call<'_>, context: &crate::identity::store::Context, by: &str, wanted: &[&str]) -> Option<Value> {
    if context.capabilities.iter().any(|cap| cap == by) { return None; }
    let Ok((_, true)) = may_promote(&duty.global_dir, call.caller, wanted) else { return None };
    let words = start_settings_map(&duty.global_dir).ok().and_then(|map| map.get(crate::identity::ROLE_GRANTS).cloned());
    let grantable = crate::identity::role_grantable(words.as_ref()).ok()?;
    Some(Value::Array(grantable.into_iter().map(|cap| Value::String(cap.to_owned())).collect()))
}

/// Take the one right `cap` from `seat`'s key (`fleet seat set --drop-right`), by whoever could give it
/// (store/promote.rs `take`), or with `dry_run` only judge the caller and read the plan. -> the plan or the receipt's
/// result (`Value::Null` when the key holds no such right), or why not.
pub(super) fn take_right(duty: &SeatsDuty, call: &Call<'_>, seat: &str, cap: &str, why: &str, dry_run: bool) -> Result<Value, String> {
    use crate::identity::store::{promote, promote::Promoted, shared, Context};
    let context = call.caller.and_then(|caller| Context::from_caller(caller).ok()).ok_or("this caller has no proved identity")?;
    let by = promotion_policy(duty).map_err(|err| match err { crate::Error::Refused(text) => text, other => other.to_string() })?;
    let id = crate::identity::store::model::fresh_id().map_err(|err| err.to_string())?;
    let mut request = Map::from_iter([
        ("name".to_owned(), json!(seat)), ("by".to_owned(), json!(by)), ("capabilities".to_owned(), json!([cap])),
        ("take".to_owned(), json!(why)), ("dry_run".to_owned(), json!(dry_run)), ("key".to_owned(), json!(format!("take:{id}"))),
    ]);
    if let Some(delegate) = delegate_words(duty, call, &context, by, &[cap]) {
        request.insert("delegate".to_owned(), delegate);
    }
    let store = shared::at(&duty.state_root).map_err(|_| "the identity store would not open".to_owned())?;
    let limits = *store.limits();
    let answer = if dry_run {
        store.read(|opened| promote::promote(opened, &context, &request, &limits))
    } else {
        store.write(|opened| promote::promote(opened, &context, &request, &limits))
    };
    match answer {
        Ok(Promoted::Preview(plan)) => Ok(plan),
        Ok(Promoted::Committed(receipt)) => Ok(receipt.result),
        Ok(Promoted::Unchanged(_)) => Ok(Value::Null),
        Err(err) => Err(err.detail.unwrap_or_else(|| err.code.to_owned())),
    }
}

pub(crate) fn require_manage(duty: &SeatsDuty, call: &Call<'_>, label: &str, target: Option<&str>) -> Result<(), CliAnswer> {
    let actor = call.caller_text("name");
    if target.is_some() && actor == target { return Ok(()); }
    let held: BTreeSet<String> = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    match duty.may_manage(&held) {
        Ok(true) => Ok(()),
        Ok(false) => Err(CliAnswer::refuse(2, format!("{label}: refused - {} holds no seats.manage; ask {}", actor.unwrap_or("caller"), super::teams::whom_to_ask(duty, actor, target)))),
        Err(err) => Err(CliAnswer::refuse(1, format!("{label}: refused - {}", err.detail.unwrap_or_else(|| err.reason.to_owned())))),
    }
}

fn verify_handoff_target(duty: &SeatsDuty, call: &Call<'_>, target: &str) -> Result<(), String> {
    let registered = match duty.register().peek_map(target) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(e) => {
            return Err(format!(
                "target seat {target:?} could not be checked (seat register unreadable: {e}); nothing was written"
            ));
        }
    };
    if registered {
        return Ok(());
    }
    match call.roster.seat_label(target) {
        Some(Some(label)) if label == target => Ok(()),
        Some(Some(label)) => Err(format!(
            "target seat {target:?} is enrolled as {label:?}; pass the exact seat name — nothing was written"
        )),
        Some(None) => Err(format!(
            "target seat {target:?} is not a registered or enrolled seat on the roster; nothing was written"
        )),
        None => Err(format!(
            "target seat {target:?} is not registered and the seat roster is unknown; nothing was written"
        )),
    }
}

pub(super) fn seat_lead_handoff(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    if rest.is_empty() || rest.iter().any(|w| w == "--help" || w == "-h") {
        return CliAnswer::out(0, crate::standin::USAGE.lines().map(str::to_owned).collect());
    }
    let managed = require_manage(duty, call, "fleet seat lead-handoff", None);
    // The settings of the whole house move only when the call says so.
    if !rest.iter().any(|w| w == "--house") {
        return crate::standin::serve(duty, call, rest, managed.is_ok());
    }
    if let Err(denied) = managed {
        return denied;
    }
    let rest: Vec<String> = rest.iter().filter(|w| *w != "--house").cloned().collect();
    let deny = match duty.deny_gate() {
        Ok(d) => d,
        Err(err) => {
            return CliAnswer::refuse(
                1,
                format!(
                    "fleet seat lead-handoff: refused - {}",
                    err.detail.unwrap_or_else(|| err.reason.to_owned())
                ),
            );
        }
    };
    let actor = call.caller_text("name").filter(|s| !s.is_empty()).unwrap_or("caller");
    let held: BTreeSet<String> = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let effective = identity::effective(&held, &deny);
    let check_target = |target: &str| verify_handoff_target(duty, call, target);
    match &duty.lead_handoff {
        Some(run) => run(&effective, actor, &rest, &check_target),
        None => CliAnswer::refuse(1, "fleet seat lead-handoff: no settings writer is bound to this front's duty 2".into()),
    }
}

pub(super) fn add_may_act(duty: &SeatsDuty, call: &Call<'_>, seat: &str, dry: bool) -> Option<CliAnswer> { may_act(duty, call, "add", seat, dry) }

fn deny_gate(global_dir: &Path) -> Result<identity::Deny, Refusal> {
    match identity::deny_policy(identity::flat_deny_read(global_dir)) {
        identity::Deny::All => Err(Refusal::with("AUTH_DENIED", "capability policy failed closed; cli.run is refused until seats.denied_capabilities is valid")),
        deny => Ok(deny),
    }
}

fn may_manage(global_dir: &Path, held: &BTreeSet<String>) -> Result<bool, Refusal> {
    Ok(identity::effective(held, &deny_gate(global_dir)?).contains("seats.manage"))
}

pub(crate) fn may_drain_node(global_dir: &Path, held: &BTreeSet<String>) -> Result<bool, Refusal> {
    Ok(identity::effective(held, &deny_gate(global_dir)?).contains(identity::DRAIN_NODE))
}

pub fn may_act_on_seat(global_dir: &Path, caller: Option<&Value>, seat: &str) -> Result<bool, Refusal> {
    if caller.and_then(|c| c.get("name")).and_then(Value::as_str) == Some(seat) { return Ok(true); }
    let held: BTreeSet<String> = caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    may_manage(global_dir, &held)
}

pub(crate) fn may_promote(global_dir: &Path, caller: Option<&Value>, gives: &[&str]) -> Result<(&'static str, bool), String> {
    let settings = start_settings_map(global_dir).map_err(|err| format!("the settings did not read ({err})"))?;
    let by = identity::promotion_policy(&mut |key| settings.get(key).cloned().map_or(identity::SettingRead::Absent, identity::SettingRead::Value))
        .map_err(|err| match err { crate::Error::Refused(text) => text.strip_prefix("INVALID_CONFIGURATION: ").unwrap_or(&text).to_owned(), other => other.to_string() })?;
    let held: BTreeSet<String> = caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let deny = deny_gate(global_dir).map_err(|err| err.detail.unwrap_or_else(|| err.reason.to_owned()))?;
    let held = identity::effective(&held, &deny);
    Ok((by, held.contains(by) || identity::role_grants_held_by(settings.get(identity::ROLE_GRANTS), &held, gives)))
}

/// What the name `new` earns a seat's key that `old` does not ([`crate::keycheck::name_grants`]), in `new`'s order: what a
/// rename from `old` to `new` gives the seat at the seat-key check's next pass.
pub(crate) fn name_gain(global_dir: &Path, old: &str, new: &str) -> Result<Vec<String>, String> {
    let settings = start_settings_map(global_dir).map_err(|err| format!("the settings did not read ({err})"))?;
    let setting = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
    let fab_global = fab_home(global_dir.parent().unwrap_or(global_dir)).join("_global");
    let was = crate::keycheck::name_grants(&setting, global_dir, &fab_global, old)?;
    let now = crate::keycheck::name_grants(&setting, global_dir, &fab_global, new)?;
    let was = was.earned();
    Ok(now.earned().into_iter().filter(|cap| !was.contains(cap)).map(str::to_owned).collect())
}

/// Check before teams grants either the self exemption in require_manage or the project-lead fallback.
/// A recipe read and cancelling a queue are not relaunches.
pub(super) fn require_act(duty: &SeatsDuty, call: &Call<'_>, label: &str, act: &str, seat: &str, record: &Map<String, Value>, beyond: &Beyond<'_>) -> Result<(), CliAnswer> {
    if act == "relaunch" && call.caller_text("name") == Some(seat) {
        super::legacy_projects::allow_self_change(duty, seat).map_err(|why| {
            CliAnswer::refuse(2, format!("{label}: refused - {why}; ask the project lead to relaunch this seat"))
        })?;
    }
    super::teams::require_act(duty, call, label, act, seat, record, beyond)
}

pub(super) fn may_act(duty: &SeatsDuty, call: &Call<'_>, verb: &str, seat: &str, dry: bool) -> Option<CliAnswer> {
    if call.caller_text("name") == Some(seat) {
        if let Err(why) = super::legacy_projects::allow_self_change(duty, seat) {
            return Some(CliAnswer::refuse(2, format!("fleet seat {verb}: refused - {why}; ask the project lead to change the record")));
        }
    }
    match may_act_on_seat(&duty.global_dir, call.caller, seat) {
        Ok(true) => None,
        Ok(false) if dry && dry_run_of_own_project(duty, call, seat) => None,
        Ok(false) => Some(CliAnswer::refuse(2, format!(
            "fleet seat {verb}: refused - {} may not act on {seat}: it holds no seats.manage",
            call.caller_text("name").filter(|s| !s.is_empty()).unwrap_or("caller"),
        ))),
        Err(err) => Some(CliAnswer::refuse(1, format!("fleet seat {verb}: refused - {}", err.detail.unwrap_or_else(|| err.reason.to_owned())))),
    }
}

pub(super) fn dry_run_of_own_project(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> bool {
    let Some(actor) = call.caller_text("name").filter(|s| !s.is_empty()) else { return false };
    match duty.register().peek_map(seat) {
        // The seat does not exist yet: a dry run of its add needs no right (its own add refuses the same door).
        Ok(None) => true,
        // The seat exists: the caller must be an agent whose own record names the seat's project.
        Ok(Some(record)) => {
            let Some(seat_project) = super::teams::project_of(duty, &record).ok().flatten().map(|(project, _)| project) else { return false };
            duty.register().peek_map(actor).ok().flatten()
                .and_then(|own| super::teams::project_of(duty, &own).ok().flatten())
                .is_some_and(|(caller_project, _)| caller_project.eq_ignore_ascii_case(&seat_project))
        }
        // A record that does not read says nothing about the project, so the right stands.
        Err(_) => false,
    }
}

pub(super) fn dry_run_plan_note(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> Option<String> {
    // The caller holds the right or acts on itself: no note needed.
    if may_act_on_seat(&duty.global_dir, call.caller, seat).unwrap_or(false) { return None; }
    // The dry-run bypass does not apply: no note (the verb would refuse anyway).
    if !dry_run_of_own_project(duty, call, seat) { return None; }
    let actor = call.caller_text("name").filter(|s| !s.is_empty());
    Some(format!("plan only: to do it you need seats.manage, ask {}", super::teams::whom_to_ask(duty, actor, Some(seat))))
}

fn key_usage() -> String {
    let names = key_names("|");
    format!("usage: fleet seat key <seat> [{names}] [--json]\n       fleet seat key <seat> {names} - type one named key into its pane")
}

pub(super) fn key_names(between: &str) -> String {
    crate::host::keys::KEYS.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(between)
}
fn key_apply() -> String {
    let word = super::fleetd_word();
    format!("fleet seat key --apply: not in 0.1 as its own verb; `{word} tick seat_keys --enrol-missing --apply` mints and enrols a key for every catalog seat with no enrolled key, and `{word} tick seat_keys --seat <seat> --enrol-only --public-half FILE --apply` enrols an existing public key file; `fleet seat key-renew <seat>` gives an enrolled seat a new key")
}
const IDENTITY_STATUS_USAGE: &str = "usage: fleet seat identity-status [--json]";

pub(super) fn seat_key_dir(global_dir: &Path) -> Result<Option<PathBuf>, String> {
    let doc = read_settings_map(global_dir)?;
    let dir = match doc.get("seats.key_dir") {
        Some(Value::String(raw)) if raw.is_empty() => return Ok(None),
        Some(Value::String(raw)) => raw.clone(),
        _ => "keys".to_owned(),
    };
    let dir = Path::new(&dir);
    Ok(Some(if dir.is_absolute() { dir.to_path_buf() } else { global_dir.join(dir) }))
}

pub(super) fn seat_identity_status(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> Result<CliAnswer, Refusal> {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return Ok(CliAnswer::refuse(2, IDENTITY_STATUS_USAGE.into())),
        Scan::Unknown(flag) => return Ok(not_served_flag(&flag)),
        Scan::Words(words, flags) => (words, flags),
    };
    if !words.is_empty() { return Ok(CliAnswer::refuse(2, IDENTITY_STATUS_USAGE.into())); }
    let Some(caller) = call.caller else { return Err(Refusal::new("authentication_required")) };
    let name = caller.get("name").cloned().unwrap_or(Value::Null);
    let held: BTreeSet<String> = caller.get("capabilities").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(str::to_owned).collect();
    let mode = identity::flat_enforcement_mode(&duty.global_dir);
    if flags.contains("--json") {
        return Ok(json_answer(&json!({"mode": mode, "this_process": {"enrolled_as": name, "capabilities": held}})));
    }
    let shown = name.as_str().map_or_else(|| "None".to_owned(), str::to_owned);
    let caps = if held.is_empty() { "no capabilities".to_owned() } else { held.into_iter().collect::<Vec<_>>().join(", ") };
    Ok(CliAnswer::out(0, vec![format!("identity enforcement: {mode}"), format!("this process: enrolled as {shown} ({caps})")]))
}

fn seat_key_presence(duty: &SeatsDuty, seat: &str, as_json: bool) -> CliAnswer {
    let dir = match seat_key_dir(&duty.global_dir) {
        Ok(dir) => dir,
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat key {seat}: settings did not read: {e}")),
    };
    let present = record::valid_name(seat)
        && dir.is_some_and(|dir| {
            std::fs::symlink_metadata(dir.join(format!("{seat}.json")))
                .is_ok_and(|meta| meta.file_type().is_file())
        });
    if as_json { return json_answer(&json!({"seat": seat, "has_key": present, "basic": true})); }
    CliAnswer::out(0, vec![format!("fleet seat key: {seat} {} (basic: existence only; nothing read or minted)",
        if present { "already has a key file" } else { "has no key file" })])
}

type Looked = Result<Option<crate::cliprompt::Asked>, String>;

/// Where the typed key left the cursor of its CLI's question, so the next key is chosen from what is there; UNKNOWN, with why,
/// when that does not read. None: no question shows, and the key was no arrow.
fn cursor_line(name: &str, before: &Looked, now: &Looked) -> Option<String> {
    let arrow = matches!(crate::host::keys::name_of(name).as_str(), "up" | "down");
    Some(match now {
        Ok(Some((page, _))) if crate::cliprompt::HELPER_PAGES.contains(&page.as_str()) => format!("it stands in a helper's page now (last line {page:?}); `esc` goes back one page"),
        Ok(Some((question, Ok(row)))) => format!("its page asks {question:?}; the cursor is on {row:?}{}", if now == before { ", the row it was on before the key" } else { "" }),
        Ok(Some((question, Err(why)))) => format!("its page asks {question:?}; the cursor's row is UNKNOWN ({why})"),
        Ok(None) if arrow => "the cursor's row is UNKNOWN: no seats.blocking_prompts question shows on its screen".to_owned(),
        Ok(None) => return None,
        Err(why) => format!("the cursor's row is UNKNOWN: its screen did not read ({why})"),
    })
}

pub(super) fn seat_key(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> Result<CliAnswer, Refusal> {
    seat_key_as(duty, call, rest, false)
}

/// [`seat_key`], `person`: the key is pressed by a person on their own signed-in device (crate::duty `press_in_pane`), who may
/// end a turn as they may in the pane itself. No verb and no agent sets it.
pub(super) fn seat_key_as(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], person: bool) -> Result<CliAnswer, Refusal> {
    if asks_help(rest) { return Ok(refuse_lines(2, &key_usage())); }
    if rest.iter().any(|w| w == "--apply") { return Ok(CliAnswer::refuse(2, key_apply())); }
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return Ok(refuse_lines(2, &key_usage())),
        Scan::Unknown(flag) => return Ok(not_served_flag(&flag)),
        Scan::Words(words, flags) => (words, flags),
    };
    if let [seat] = &words[..] { return Ok(seat_key_presence(duty, seat, flags.contains("--json"))); }
    let [seat, name] = &words[..] else { return Ok(refuse_lines(2, &key_usage())) };
    let (seat, name) = (seat.as_str(), name.as_str());
    let Some(data) = crate::host::keys::key_bytes(name) else {
        return Ok(CliAnswer::refuse(2, format!("fleet seat key {seat}: '{name}' is not a key this verb types ({})", key_names(", "))));
    };
    let record = match duty.register().get_map(seat) {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(CliAnswer::refuse(1, format!("fleet seat key {seat}: no seat record names it, so its pane is unknown"))),
        Err(e) => return Ok(CliAnswer::refuse(1, format!("fleet seat key {seat}: the register did not read: {e}"))),
    };
    if let Err(ans) = require_manage(duty, call, "fleet seat key", Some(seat)) { return Ok(ans); }
    let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Ok(CliAnswer::refuse(1, format!("fleet seat key {seat}: no live pane is its; nothing was typed")));
    };
    let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "key") { Ok(h) => h, Err(e) => return Ok(CliAnswer::refuse(1, e)) };
    // A key a person names is their own answer to whatever the pane shows, its CLI's question among them.
    let hs = TimedHostSettings {
        inner: DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root },
        pane_tail_ttl_s: duty.timings.pane_tail_ttl_s,
        submit_settle_s: duty.timings.submit_settle_s,
    };
    let questions = crate::cliprompt::guarding(&hs);
    let screen_now = host.tail(handle, crate::host::SUBMIT_TAIL_LINES).map_err(|e| e.to_string());
    if let Ok(Some(page)) = screen_now.as_deref().map(crate::cliprompt::no_key_page) {
        return Ok(CliAnswer::refuse(1, format!(
            "fleet seat key {seat} {name}: its pane shows {page:?} (whose first line buys credits); no key is ever pressed on this page; stop and start the seat instead (`fleet seat relaunch {seat} --no-drain`), or answer in the pane"
        )));
    }
    let read = || if questions.is_empty() { Ok(String::new()) } else { host.tail(handle, crate::host::SUBMIT_TAIL_LINES).map_err(|e| e.to_string()) };
    let before = if questions.is_empty() { Ok(None) } else { screen_now.map(|screen| crate::cliprompt::cursor(&screen, &questions)) };
    if !person && crate::host::keys::refused_here(name, matches!(before, Ok(Some(_)))) {
        return Ok(CliAnswer::refuse(1, format!("fleet seat key {seat} {name}: the key that ends a turn is typed only through the interrupt note door, so the seat knows fleet typed it rather than the user; that door serves `fleet seat rest` and `fleet seat relaunch --now`. `esc` goes in only while its pane waits on its CLI's own question (seats.blocking_prompts), which it dismisses, or stands in a helper's page, where it goes back one page; {}. Ctrl+B backgrounds the subagent and keeps its work: `fleet seat key {seat} ctrl+b`",
            match &before { Ok(Some((question, _))) => format!("its page asks {question:?}, where one `esc` dismisses it and `{name}` is more than that"), Ok(None) => "no such question shows on its screen".to_owned(), Err(why) => format!("its screen did not read ({why})") })));
    }
    // An Enter takes the row the cursor is on, and grok's limit page, whose first row buys credits, marks none.
    if let ("enter", Ok(Some((question, Err(why))))) = (crate::host::keys::name_of(name).as_str(), &before) {
        return Ok(CliAnswer::refuse(1, format!("fleet seat key {seat} enter: its page asks {question:?} and the cursor's row is UNKNOWN ({why}), so what Enter would choose is unknown; nothing was typed. `up` or `down` moves the cursor and names its row; else a person answers in the pane")));
    }
    // An Enter on the account question's copy joins two accounts whoever presses it, so it asks the rule fleet's own answer asks.
    if data == b"\r" && crate::healthtick::own_login(&record) {
        use crate::host::Settings as _;
        let at = before.as_ref().ok().and_then(|b| b.as_ref()).and_then(|(_, at)| at.as_ref().ok()).map(String::as_str);
        let rule = crate::accountpage::Closed::of(|key| Some(hs.get(key).unwrap_or(Value::Null)));
        let last_rows = hs.number("autoswitch.dialog_last_rows").unwrap_or(6.0).max(1.0) as usize;
        let may = host.tail(handle, crate::host::SUBMIT_TAIL_LINES).map_err(|e| format!("its screen did not read ({e})"))
            .and_then(|screen| crate::accountpage::enter_may_go(seat, &record, rule, &screen, at, last_rows, &crate::accountpage::Pages::from_settings(&hs).0));
        if let Err(why) = may {
            return Ok(CliAnswer::refuse(1, format!("fleet seat key {seat} enter: it may copy this conversation into another account, and {why}; nothing was typed. A copy cannot be taken back: the owner names an account of his in {}, or a person answers in the pane", crate::accountpage::SHARED_KEY)));
        }
    }
    Ok(match host.answer(handle, &crate::host::keys::text_of(data)) {
        Ok(()) => {
            let mut lines = vec![format!("fleet seat key: typed {name} ({} byte{}) into {handle} ({seat})", data.len(), if data.len() == 1 { "" } else { "s" })];
            let settle_s = if questions.is_empty() { 0.0 } else { duty.timings.submit_settle_s.unwrap_or(crate::host::SUBMIT_SETTLE_S_DEFAULT) };
            let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
            let now = crate::cliprompt::after_key(&questions, &before, settle_s, &read, &mut sleep);
            lines.extend(cursor_line(name, &before, &now));
            CliAnswer::out(0, lines)
        }
        Err(e) => CliAnswer::refuse(1, format!("fleet seat key {seat}: the pane host refused {name} ({e}); nothing was typed")),
    })
}

/// Said when the pane no longer shows what the page showed him.
const CHANGED: &str = "The question has changed. Nothing was chosen.";

impl SeatsDuty {
    pub fn choose_in_pane(&self, call: &Call<'_>, seat: &str, id: &str, choice: &str) -> Result<String, String> {
        use crate::cliprompt::{answer, asking, asks, choices, guarding, stands_on, Answer, DOWN, UP};
        if let Err(ans) = require_manage(self, call, "fleet seat key", Some(seat)) {
            return Err([ans.lines, ans.notes].concat().join(" "));
        }
        let held = self.health.get().ok_or(CHANGED)?;
        let _one = held.choosing();
        if held.chosen(id) { return Err("This was answered already. Nothing more was typed.".to_owned()); }
        let shown = held.pane_questions()?.waiting.into_iter().find(|q| q.seat == seat && q.id() == id)
            .filter(|q| q.choices.iter().any(|c| c.offered && c.label == choice)).ok_or(CHANGED)?;
        let record = self.register().get_map(seat).ok().flatten().ok_or(CHANGED)?;
        let handle = record.get("handle").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or(CHANGED)?.to_owned();
        let pane_host = record.get("pane_host").and_then(Value::as_str).map(str::to_owned);
        let host = resolve_host(self, pane_host.as_deref(), "key")?;
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        let rows = guarding(&hs);
        let stands = |screen: &str| asking(screen, &rows).filter(|p| asks(screen, p) == shown.words && choices(screen, p) == shown.choices).cloned();
        let bound = || {
            self.register().get_map(seat).ok().flatten().is_some_and(|r| {
                r.get("handle").and_then(Value::as_str) == Some(handle.as_str())
                    && r.get("pane_host").and_then(Value::as_str) == pane_host.as_deref()
            })
        };
        let read = || {
            if !bound() { return Err(CHANGED.to_owned()); }
            let screen = host.tail(&handle, self.pane_tail_lines()).map_err(|_| "Its window did not read. Nothing was chosen.".to_owned())?;
            if stands(&screen).is_some() { Ok(screen) } else { Err(CHANGED.to_owned()) }
        };
        let mut prompt = stands(&read()?).ok_or(CHANGED)?;
        prompt.answer = Some(Answer::Option(choice.to_owned()));
        let entered = std::cell::Cell::new(false);
        let send = |key: &str| {
            let name = match key { DOWN => "down", UP => "up", _ => "enter" };
            if name == "enter" {
                if !stands_on(&read()?, &prompt, choice) { return Err(CHANGED.to_owned()); }
                held.note_chosen(id);
                entered.set(true);
            }
            let said = seat_key(self, call, &[seat.to_owned(), name.to_owned()]).map_err(|r| r.detail.unwrap_or_else(|| r.reason.to_owned()))?;
            if said.rc == 0 { Ok(()) } else { Err([said.lines, said.notes].concat().join(" ")) }
        };
        let mut sleep = |s: f64| { if s > 0.0 { std::thread::sleep(fleetd_infra::time::safe_duration_secs(s)); } };
        match answer(&prompt, self.timings.pane_busy_s.unwrap_or(crate::gather::PANE_BUSY_DEFAULT_S), &read, &send, &mut sleep) {
            Ok(()) if read().is_ok() => Ok(format!("{choice:?} was sent, and the window of {seat} still shows the question. Look there.")),
            Ok(()) => Ok(format!("{seat} has your answer: {choice}.")),
            Err(why) if entered.get() => Err(format!("It is not known whether {seat} took {choice:?}. Look in its window. ({why})")),
            Err(why) if why.contains(CHANGED) => Err(CHANGED.to_owned()),
            Err(why) => Err(format!("Nothing was chosen: {why}")),
        }
    }
}

#[cfg(test)]
#[path = "seat_key_tests.rs"]
mod seat_key_tests;

impl SeatsDuty {
    fn check_enrolled_public_half(&self, name: &str, request: &Map<String, Value>) -> Result<Option<(PathBuf, String)>, Refusal> {
        if request.get("kind").and_then(Value::as_str) != Some("seat") || !record::valid_name(name) {
            return Ok(None);
        }
        let Some(pk) = request.get("public_key").and_then(Value::as_str).filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) else {
            return Ok(None);
        };
        let Ok(Some(key_dir)) = seat_key_dir(&self.global_dir) else { return Ok(None); };
        if std::fs::symlink_metadata(key_dir.join(format!("{name}.json"))).is_ok() {
            return Ok(None);
        }
        let kept = key_dir.join("public").join(format!("{name}.json"));
        match std::fs::symlink_metadata(&kept) {
            Ok(meta) if !meta.file_type().is_file() => {
                Err(Refusal::with("public_half_conflict", format!("{name}'s kept public half at {} is not a regular file", kept.display())))
            }
            Ok(_) => {
                let raw = fleetd_infra::fs::read_regular(&kept).map_err(|e| Refusal::with("public_half_conflict", format!("cannot read {}: {e}", kept.display())))?;
                let existing = fleetd_infra::json::decode::<Value>(&raw).ok().and_then(|v| v.get("public_key_hex").and_then(Value::as_str).map(str::to_owned));
                if existing.as_deref() == Some(pk) {
                    Ok(None)
                } else {
                    Err(Refusal::with("public_half_conflict", format!("{name} already keeps another public half at {}; refusing to overwrite", kept.display())))
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some((kept, pk.to_owned()))),
            Err(e) => Err(Refusal::with("public_half_conflict", format!("cannot stat {}: {e}", kept.display()))),
        }
    }

    pub(super) fn write_enrolled_public_half(&self, kept: &Path, name: &str, pk: &str) -> Result<(), Refusal> {
        use std::os::unix::fs::DirBuilderExt;
        let Some(pub_dir) = kept.parent() else { return Ok(()); };
        if let Some(key_dir) = pub_dir.parent() {
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(key_dir);
        }
        match std::fs::DirBuilder::new().mode(0o700).create(pub_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Refusal::with("storage_io", format!("cannot create {}: {e}", pub_dir.display()))),
        }
        let body = format!("{}\n", json!({"public_key_hex": pk, "seat": name}));
        fleetd_infra::fs::replace_unsynced(kept, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| Refusal::with("storage_io", format!("cannot write {}: {e}", kept.display())))
    }

    fn identity_grant(
        &self,
        store: &crate::identity::store::shared::Shared,
        context: &crate::identity::store::Context,
        request: &Map<String, Value>,
        name: &str,
        limits: &crate::identity::store::Limits,
    ) -> Result<Value, crate::identity::store::StoreError> {
        use crate::identity::store::grant;
        let admin_public = fleetd_infra::fs::read_regular(&self.state_root.join("admin-key.json"))
            .ok()
            .and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())
            .and_then(|v| v.get("public_key_hex").and_then(Value::as_str).map(str::to_owned));
        let members_ok = match read_setting(&self.global_dir, "seats.project_member_scoped_settings") {
            None => true,
            Some(Value::Bool(b)) => b,
            Some(_) => false,
        };
        let fab_global = (self.global_dir.file_name().and_then(|n| n.to_str()) == Some("_global"))
            .then(|| self.global_dir.parent().and_then(Path::parent).map(|p| p.join(".fab/_global")))
            .flatten()
            .unwrap_or_else(|| self.global_dir.clone());
        let want = name.to_lowercase();
        let eligible_projects = authored_teams(&self.global_dir, &fab_global)
            .map_err(|why| crate::identity::store::StoreError::new(crate::identity::store::code::STORAGE_IO, why))?
            .into_iter()
            .filter(|(_, team)| {
                team.iter().any(|m| {
                    m["seat"].as_str().is_some_and(|s| s.to_lowercase() == want)
                        && (members_ok || m["role"] == json!("lead"))
                })
            })
            .map(|(proj, _)| proj)
            .collect();
        let autoswitch_unit = if request.get("capabilities").and_then(Value::as_array).is_some_and(|caps| {
            matches!(caps.as_slice(), [cap] if cap.as_str() == Some(crate::identity::AUTOSWITCH_RUN))
        }) && request.get("revoke").and_then(Value::as_bool) != Some(true) {
            grant::autoswitch_unit(&self.global_dir)
        } else {
            Err("the request does not bestow autoswitch.run".into())
        };
        let seams = grant::GrantSeams { admin_public, eligible_projects, autoswitch_unit };
        match store.write(|s| grant::grant(s, context, request, &seams, limits))? {
            grant::Granted::Committed(receipt) => Ok(receipt.result),
            grant::Granted::Unchanged(line) => Ok(json!({"name": name, "added": [], "unchanged": line})),
        }
    }
}

impl SeatsDuty {
    pub(super) fn identity_stats(&self) -> Result<Value, Refusal> {
        use crate::identity::store::{shared, Sql};
        let refused = |e: crate::identity::store::StoreError| e.detail.map_or_else(|| Refusal::new(e.code), |d| Refusal::with(e.code, d));
        let store = shared::at(&self.state_root).map_err(refused)?;
        let seats_enrolled = store.read(|s| s.identities()).map_err(refused)?.iter().filter(|r| r.get(6).and_then(Sql::as_text).is_some()).count();
        let (proved, would_deny, refused_counts) = store.gate_stats();
        Ok(json!({"mode": identity::flat_enforcement_mode(&self.global_dir), "proved": proved, "would_deny": would_deny, "refused": refused_counts, "seats_enrolled": seats_enrolled}))
    }

    /// One `identity.*` op (`add`, `grant`, `reconcile`, `revoke`) on this front's store as the proved caller.
    pub(super) fn identity_op(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        use crate::identity::store::{add, reconcile, revoke, shared};
        let caller = call.caller.ok_or_else(|| Refusal::new("authentication_required"))?;
        let refused = |err: crate::identity::store::StoreError| match err.detail {
            Some(detail) => Refusal::with(err.code, detail),
            None => Refusal::new(err.code),
        };
        let context = crate::identity::store::Context::from_caller(caller).map_err(refused)?;
        // The owner's own key stands in the front's file and is never enrolled here, so a name of his is refused for either kind.
        let named = if matches!(call.op, "identity.add" | scope::ISSUE) { &["name", "revoker_name"][..] } else { &[] };
        if let Some(why) = named.iter().filter_map(|key| call.request.get(*key).and_then(Value::as_str)).find_map(|name| crate::record::owner_name_refusal(&self.global_dir, name)) {
            return Err(Refusal::with(crate::identity::store::code::INVALID_NAME, why));
        }
        let store = shared::at(&self.state_root).map_err(refused)?;
        let limits = *store.limits();
        let name = call.request.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
        match call.op {
            scope::ISSUE | scope::RETIRE => {
                let admin = self.scope_admin.as_ref().and_then(|read| read());
                let admin = admin.as_deref().filter(|key| Some(*key) == context.public_key_hex.as_deref())
                    .ok_or_else(|| Refusal::new("AUTH_DENIED"))?;
                let result = if call.op == scope::ISSUE {
                    store.write(|s| scope::issue(s, &context, Some(admin), call.request, &limits))
                } else {
                    let lease = store.hold().map_err(refused)?;
                    let mut done = Err(crate::identity::store::StoreError::bare("session_busy"));
                    for _ in 0..8 {
                        let target = store.read_under(&lease, |s| scope::plan_retire(s, &context, Some(admin), call.request, &limits)).map_err(refused)?;
                        let _gates = fleetd_infra::session_gate::enter_write_many(store.root(), &target.sessions);
                        match store.write_under(&lease, |s| scope::retire_gated(s, &context, Some(admin), call.request, &limits, &target)) {
                            Err(err) if err.code == revoke::REVALIDATE_RETRY => continue,
                            result => { done = result; break; }
                        }
                    }
                    done
                };
                result.map(|receipt| json!({"op_id": receipt.op_id, "operation_project": receipt.project_id, "result": receipt.result})).map_err(refused)
            }
            "identity.add" => {
                let defaults = match self.default_grants.as_ref().map(|read| identity::enrolment_grants(read())) {
                    Some(Ok(set)) => Some(set.into_iter().collect::<Vec<String>>()),
                    _ => None,
                };
                let added = store.write(|s| {
                    add::add_with(s, &context, call.request, defaults.as_deref(), &limits, || {
                        let public_half = self.check_enrolled_public_half(&name, call.request).map_err(|r| {
                            match r.detail {
                                Some(detail) => crate::identity::store::StoreError::new(r.reason, detail),
                                None => crate::identity::store::StoreError::bare(r.reason),
                            }
                        })?;
                        if let Some((path, public_key)) = public_half {
                            self.write_enrolled_public_half(&path, &name, &public_key).map_err(|r| {
                                match r.detail {
                                    Some(detail) => crate::identity::store::StoreError::new(r.reason, detail),
                                    None => crate::identity::store::StoreError::bare(r.reason),
                                }
                            })?;
                        }
                        Ok(())
                    })
                });
                added.map(|added| added.data(&name)).map_err(refused)
            }
            "identity.grant" => self.identity_grant(&store, &context, call.request, &name, &limits).map_err(refused),
            "identity.reconcile" => match store.write(|s| reconcile::reconcile(s, &context, call.request, &limits)) {
                Ok(reconcile::Reconciled::Committed(receipt)) => Ok(receipt.result),
                Ok(reconcile::Reconciled::Unchanged(line)) => {
                    Ok(json!({"name": name, "role": call.request.get("role"), "added": [], "unchanged": line}))
                }
                Err(err) => Err(refused(err)),
            },
            _ if call.request.get("dry_run") == Some(&Value::Bool(true)) => {
                let seen = store.read(|s| revoke::preview(s, &context, call.request)).map_err(refused)?;
                Ok(match seen.revoked {
                    Some(line) => json!({"name": seen.name, "dry_run": true, "revoked": true, "unchanged": line}),
                    None => json!({"name": seen.name, "dry_run": true, "revoked": false, "public_key_hex": seen.public_key_hex,
                                   "principal_id": seen.principal_id, "seat_id": seen.seat_id}),
                })
            }
            _ => {
                let lease = store.hold().map_err(refused)?;
                for _ in 0..8 {
                    let Some(target) = store.read_under(&lease, |s| revoke::target_sessions(s, &context, call.request)).map_err(refused)? else {
                        return Ok(json!({"name": name, "unchanged": revoke::unchanged_line(&name)}));
                    };
                    let outcome = {
                        let _gate = fleetd_infra::session_gate::enter_write_many(store.root(), &target.sessions);
                        store.write_under(&lease, |s| revoke::revoke_gated(s, &context, call.request, &limits, &target))
                    };
                    match outcome {
                        Ok(revoke::Revoked::Committed(receipt)) => return Ok(receipt.result),
                        Ok(revoke::Revoked::Unchanged(line)) => return Ok(json!({"name": name, "unchanged": line})),
                        Err(err) if err.code == revoke::REVALIDATE_RETRY => continue,
                        Err(err) => return Err(refused(err)),
                    }
                }
                Err(Refusal::with("session_busy", "identity.revoke: target session set changed concurrently; retry"))
            }
        }
    }

    pub(super) fn deny_gate(&self) -> Result<identity::Deny, Refusal> {
        deny_gate(&self.global_dir)
    }

    pub fn may_manage(&self, held: &BTreeSet<String>) -> Result<bool, Refusal> {
        may_manage(&self.global_dir, held)
    }

    pub(crate) fn may_drain_node(&self, held: &BTreeSet<String>) -> Result<bool, Refusal> {
        may_drain_node(&self.global_dir, held)
    }

    /// The first of `caps` the caller holds once the deny policy has struck its grants (the reading [`Self::may_manage`]
    /// makes for `seats.manage` alone), or None.
    pub fn holds_any(&self, held: &BTreeSet<String>, caps: &[String]) -> Result<Option<String>, Refusal> {
        let effective = identity::effective(held, &deny_gate(&self.global_dir)?);
        Ok(caps.iter().find(|cap| effective.contains(cap.as_str())).cloned())
    }
}
