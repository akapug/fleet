use super::*;

const TEAM_NOT_SUPPORTED: [&str; 6] = ["migration", "copy", "rollback", "team mutation", "roster", "allocation"];

struct TeamBinding { project_id: String, repo_id: String, key: String, path: String, pinned: Option<(String, u64, u64)> }

fn team_unknown() -> Refusal { Refusal::with("project_state_unknown", "UNKNOWN: bound project input unavailable") }

fn team_py_or_empty(v: Option<&Value>) -> Value { if crate::pytext::py_truthy(v) { v.cloned().unwrap_or(Value::Null) } else { json!("") } }

fn team_read_strict_obj(path: &Path) -> Result<Option<Map<String, Value>>, Refusal> {
    crate::team::read_obj(path).map_err(|_| team_unknown())
}

fn team_load_bindings(state_root: &Path) -> Result<Vec<TeamBinding>, Refusal> {
    let Some(doc) = team_read_strict_obj(&state_root.join("registry-bindings.json"))? else { return Ok(Vec::new()); };
    let rows = doc.get("bindings").and_then(Value::as_array).ok_or_else(team_unknown)?;
    rows.iter().map(|row| {
        let obj = row.as_object().ok_or_else(team_unknown)?;
        let req = |k: &str| obj.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(team_unknown);
        let (project_id, repo_id, key, path) = (req("project_id")?, req("repo_id")?, req("key")?, req("path")?);
        if !Path::new(&path).is_absolute() { return Err(team_unknown()); }
        let pinned = match (obj.get("resolved"), obj.get("dev"), obj.get("ino")) {
            (None, None, None) => None,
            (Some(r), Some(d), Some(i)) => Some((r.as_str().filter(|s| Path::new(s).is_absolute()).ok_or_else(team_unknown)?.to_owned(), d.as_u64().ok_or_else(team_unknown)?, i.as_u64().ok_or_else(team_unknown)?)),
            _ => return Err(team_unknown()),
        };
        Ok(TeamBinding { project_id, repo_id, key, path, pinned })
    }).collect()
}

pub fn project_lead(global_dir: &Path, project: &str) -> Result<Option<String>, String> {
    crate::team::lead(global_dir, project, &crate::team::home_policy(global_dir)?)
}

/// The authored team of the project an agent's own `record` names; Ok(None) where it names none, or none stands for it.
pub fn team_of_record(global: &Path, record: &Map<String, Value>) -> Result<Option<crate::team::Team>, String> {
    let Some(named) = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) else { return Ok(None) };
    let projects = crate::team::registered(global)?;
    let Some((key, _)) = crate::team::registered_as(&projects, named) else { return Ok(None) };
    crate::team::team_of(global, key, &crate::team::home_policy(global)?)
}

/// The team's wish line ([`crate::team::wish_line`]) for the agent whose `record` this is: its own project's, else None.
pub(crate) fn wish_of_record(global: &Path, record: &Map<String, Value>) -> Option<String> {
    crate::team::wish_line(global, &team_of_record(global, record).ok().flatten()?)
}

/// [`wish_of_record`] for the seat named, over its record as it stands, where the seats duty keeps it.
pub fn wish_of_seat(global: &Path, seat: &str) -> Option<String> {
    wish_of_record(global, &crate::carryoptin::record_of(None, global, seat)?)
}

/// [`wish_of_seat`], only where the wish was written after `since` (the owner's standing notice).
pub fn wish_of_seat_after(global: &Path, seat: &str, since: i64) -> Option<String> {
    let team = team_of_record(global, &crate::carryoptin::record_of(None, global, seat)?).ok().flatten()?;
    team.wish().filter(|(_, _, at)| *at > since)?;
    crate::team::wish_line(global, &team)
}

fn led_by(team: &crate::team::Team, seat: &str) -> bool {
    team.lead().is_some_and(|lead| lead.eq_ignore_ascii_case(seat))
}

/// Whether `seat` leads the project its `record` names, as the project's team says. The record's own role answers where
/// there is no team, and where the team does not read: it is the last word there is.
pub fn leads(global: &Path, seat: &str, record: &Map<String, Value>) -> bool {
    match team_of_record(global, record) {
        Ok(Some(team)) => led_by(&team, seat),
        _ => crate::keycheck::role_word(record).as_deref() == Some("lead"),
    }
}

/// Pass-scoped batch evaluator for [`leads`]: loads `registry.json` and `registry-authored.json` once
/// (reusing a caller-supplied [`crate::team::Policy`] when settings are already loaded) and memoizes
/// validated teams per project key. Identical answers to [`leads`] with zero per-seat file I/O.
pub struct LeadLookup {
    projects: Result<Map<String, Value>, String>,
    authored_doc: Result<Option<std::sync::Arc<Map<String, Value>>>, String>,
    policy: Result<crate::team::Policy, String>,
    teams: std::collections::HashMap<String, Result<Option<crate::team::Team>, String>>,
}

impl LeadLookup {
    /// Build a pass-scoped lookup using a policy resolved from caller-held settings (0 `settings.json` reads).
    pub fn with_policy(global: &Path, policy: Result<crate::team::Policy, String>) -> Self {
        Self {
            projects: crate::team::registered(global),
            authored_doc: crate::team::authored_doc_shared(global),
            policy,
            teams: std::collections::HashMap::new(),
        }
    }

    fn team_of_record(&mut self, record: &Map<String, Value>) -> Result<Option<&crate::team::Team>, String> {
        let Some(named) = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let projects = self.projects.as_ref().map_err(String::clone)?;
        let Some((key, rec)) = crate::team::registered_as(projects, named) else {
            return Ok(None);
        };
        let key = key.clone();
        if !self.teams.contains_key(&key) {
            let rec_path = rec.get("path").and_then(Value::as_str).unwrap_or("");
            let loaded = match (&self.policy, &self.authored_doc) {
                (Err(why), _) => Err(why.clone()),
                (_, Err(why)) => Err(why.clone()),
                (_, Ok(None)) => Ok(None),
                (Ok(policy), Ok(Some(authored))) => crate::team::team_in(authored, &key, rec_path, policy),
            };
            self.teams.insert(key.clone(), loaded);
        }
        match self.teams.get(&key) {
            Some(Ok(opt)) => Ok(opt.as_ref()),
            Some(Err(why)) => Err(why.clone()),
            None => Ok(None),
        }
    }

    /// Same verdict as [`leads`] for `(seat, record)`.
    pub fn leads(&mut self, seat: &str, record: &Map<String, Value>) -> bool {
        match self.team_of_record(record) {
            Ok(Some(team)) => led_by(team, seat),
            _ => crate::keycheck::role_word(record).as_deref() == Some("lead"),
        }
    }
}

/// The role `seat` is told it has: its record's word, but the team says whether that is `lead`. A word that says how a
/// seat leads (a front door's) stays. Err for a record's `lead` whose team does not read: nobody is told that it leads.
pub(crate) fn role_told(global: &Path, seat: &str, record: &Map<String, Value>) -> Result<Option<String>, String> {
    let word = crate::keycheck::role_word(record);
    let team = match team_of_record(global, record) {
        Err(why) if word.as_deref() == Some("lead") => return Err(why),
        Ok(Some(team)) => team,
        _ => return Ok(word),
    };
    Ok(match (led_by(&team, seat), word.as_deref()) {
        (true, None | Some("worker" | "expert")) => Some("lead".into()),
        (false, Some("lead")) => Some("worker".into()),
        _ => word,
    })
}

/// The acts (`fleet seat ACT`) a project's lead may do on its project's agents; an empty list leaves them to seats.manage.
const LEAD_ACTS_KEY: &str = "seats.lead_acts";

/// The hands of fleet's own passes on a rest: what one of them set, the lead of the agent's project may end.
const PASSES: [&str; 4] = [crate::walldoor::BY, crate::reservepark::BY, crate::nothingleft::BY, crate::restlive::BY];

/// The person, where no lead is the one to ask.
const WHO_RUNS_IT: &str = "the person who runs this fleet";

/// What a call asks beyond its agent's own record. Of all this a lead's right covers a folder of its own project alone.
#[derive(Default)]
pub(super) struct Beyond<'a> {
    /// The folder the call chose, None where the record's own is taken.
    pub(super) cwd: Option<PathBuf>,
    /// The session the call names.
    pub(super) session: Option<&'a str>,
    /// Anything else, as the refusal names it.
    pub(super) more: Option<&'static str>,
}

/// The one registered project an agent's own record names, and its checkout.
pub(super) fn project_of(duty: &SeatsDuty, record: &Map<String, Value>) -> Result<Option<(String, String)>, String> {
    let Some(named) = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) else { return Ok(None) };
    let projects = crate::team::registered(&duty.global_dir)?;
    Ok(crate::team::registered_as(&projects, named)
        .map(|(key, project)| (key.clone(), project.get("path").and_then(Value::as_str).unwrap_or_default().to_owned())))
}

/// Whom a refusal sends `actor` to: the lead of the project `target`'s own record names, unless that is `actor` itself,
/// else the person. Never a name from a setting: whoever that is may lead another project.
pub(super) fn whom_to_ask(duty: &SeatsDuty, actor: Option<&str>, target: Option<&str>) -> String {
    target.and_then(|seat| duty.register().get_map(seat).ok().flatten())
        .and_then(|record| project_of(duty, &record).ok().flatten())
        .and_then(|(project, _)| project_lead(&duty.global_dir, &project).ok().flatten())
        .filter(|lead| !actor.is_some_and(|actor| actor.eq_ignore_ascii_case(lead)))
        .map_or_else(|| WHO_RUNS_IT.to_owned(), |lead| format!("the lead, {lead}"))
}

/// WHO MAY START, STOP AND RESTART AN AGENT: whoever [`require_manage`] lets, and the lead of the project the agent's own
/// record names, for the acts of [`LEAD_ACTS_KEY`]. Both facts come from the records, never from the call. A record, a team
/// or a policy that does not read gives nothing, and neither does a `seats.denied_capabilities` that strikes seats.manage.
/// An agent that is frozen, or that somebody of another project or the owner set to rest or stopped, stays as it is ([`other_hand`]).
pub(super) fn require_act(duty: &SeatsDuty, call: &Call<'_>, label: &str, act: &str, seat: &str, record: &Map<String, Value>, beyond: &Beyond<'_>) -> Result<(), CliAnswer> {
    let Err(denied) = require_manage(duty, call, label, Some(seat)) else { return Ok(()) };
    let Some(actor) = call.caller_text("name").filter(|name| !name.is_empty()) else { return Err(denied) };
    if duty.may_manage(&BTreeSet::from(["seats.manage".to_owned()])) != Ok(true) || crate::guest::is_guest(&duty.global_dir, actor) { return Err(denied); }
    let Ok(Some((project, checkout))) = project_of(duty, record) else { return Err(denied) };
    if project_lead(&duty.global_dir, &project).ok().flatten().as_deref() != Some(actor) { return Err(denied); }
    let acts = start_settings_map(&duty.global_dir).map(|settings| setting_words(&settings, LEAD_ACTS_KEY)).unwrap_or_default();
    if !acts.iter().any(|word| word.trim() == act) { return Err(denied); }
    let why = if let Some(more) = beyond.more {
        format!("{more} is not a lead's to give")
    } else if let Some(session) = beyond.session.filter(|session| record.get("session").and_then(Value::as_str) != Some(session.trim())) {
        format!("session {session} is not the one {seat}'s record names")
    } else if let Some(cwd) = beyond.cwd.as_deref().filter(|cwd| !in_project(Path::new(&checkout), cwd)) {
        format!("{} is neither the checkout of {project} nor a room of it", cwd.display())
    } else if let Some(held) = other_hand(duty, actor, &project, seat, record) {
        held
    } else { return Ok(()) };
    Err(CliAnswer::refuse(2, format!("{label}: refused - {actor} leads {project}, but {why}; ask {WHO_RUNS_IT}")))
}

impl SeatsDuty {
    /// [`require_act`] for `fleet stop` and `fleet start` (crate::fleet), its refusal as words.
    pub(crate) fn may_run(&self, call: &Call<'_>, label: &str, act: &str, seat: &str) -> Result<(), String> {
        let record = self.register().get_map(seat).map_err(|e| format!("its record did not read ({e})"))?.ok_or("it has no seat record")?;
        require_act(self, call, label, act, seat, &record, &Beyond::default()).map_err(|refused| refused.lines.into_iter().chain(refused.notes).collect::<Vec<_>>().join(" "))
    }

    /// [`super::relaunch::answer_by_deadline`] for those two verbs.
    pub(crate) fn answer_in_time<W>(&self, deadline: std::time::Instant, seat: &str, verb: &str, pending: CliAnswer, work: W) -> CliAnswer
    where
        W: FnOnce(&SeatsDuty) -> CliAnswer + Send + 'static,
    {
        super::relaunch::answer_by_deadline(self, deadline, seat, verb, pending, work)
    }
}

/// Why `seat` is held by a hand its project's lead does not undo, or None: any freeze that stands, and a rest that stands or
/// a stop on purpose, set neither by the lead nor by an agent of the project nor by one of fleet's own passes.
fn other_hand(duty: &SeatsDuty, actor: &str, project: &str, seat: &str, record: &Map<String, Value>) -> Option<String> {
    use crate::wake::{rest, Reader};
    let rested = match crate::wake::read::rest_record(&duty.global_dir, seat) {
        Reader::Unknown(why) => return Some(format!("whether {seat} rests, and by whose word, is UNKNOWN ({why})")),
        Reader::Read(standing) if !rest::over(&standing, crate::record::now_epoch()) => Some(standing),
        _ => None,
    };
    let knobs = crate::freezer::Knobs::read(&duty.global_dir);
    match crate::lifecycle::read_freeze(&knobs.global, &knobs.freeze_dir, seat) {
        (_, Some(why)) => return Some(format!("whether {seat} is frozen is UNKNOWN ({why})")),
        (Some(freeze), _) if freeze.until.is_some_and(|until| until > crate::record::now_epoch()) => return Some(format!("{seat} is frozen, which only a holder of seats.manage ends")),
        _ => {}
    }
    let stopped = rest::stop_words(record).map(|_| record[rest::STOPPED].get("by").and_then(Value::as_str).unwrap_or("nobody it names"));
    let owners = rest::owner_names(&duty.global_dir);
    let ours = |by: &str| by == actor || (!rest::is_owner_name(by, &owners) && match duty.register().get_map(by) {
        Ok(Some(hand)) => matches!(project_of(duty, &hand), Ok(Some((of, _))) if of == project),
        Ok(None) => PASSES.contains(&by),
        Err(_) => false,
    });
    rested.iter().flat_map(rest::hands).find(|by| !ours(by)).map(|by| format!("{seat} rests by the word of {by}"))
        .or_else(|| stopped.filter(|by| !ours(by)).map(|by| format!("{seat} was stopped by {by}")))
}

/// Whether `folder` lies in `checkout` or in one of its rooms, the work trees the checkout's own Git folder lists. The
/// nearest checkout above `folder` decides, so another project's that stands inside this one is not this one's, and what a
/// folder says of itself is not asked.
fn in_project(checkout: &Path, folder: &Path) -> bool {
    let (Ok(home), Some(folder)) = (checkout.canonicalize(), folder.is_absolute().then(|| folder.canonicalize().ok()).flatten()) else { return false };
    let Some(top) = folder.ancestors().find(|dir| **dir == home || dir.join(".git").symlink_metadata().is_ok()) else { return false };
    top == home || fleetd_infra::routeread::common_gitdir(&home).and_then(|git| std::fs::read_dir(git.join("worktrees")).ok())
        .into_iter().flatten().flatten().any(|entry| {
            // An entry that does not read is no room, so nothing starts there.
            let Ok(said) = fleetd_infra::fs::read_regular(&entry.path().join("gitdir")) else { return false };
            entry.path().join(String::from_utf8_lossy(&said).trim()).parent().and_then(|room| room.canonicalize().ok()).is_some_and(|room| room == top)
        })
}

/// `team.read`: the caller's own bound project's authored team, read through the one team reader (`crate::team`) under
/// the policy this home's settings file holds.
pub(super) fn team_read(duty: &SeatsDuty, call: &Call<'_>) -> Result<Value, Refusal> {
    if call.caller.is_none() { return Err(Refusal::new("authentication_required")); }
    let Some(key) = call.request.get("key").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Err(Refusal::with("invalid_request", "an explicit project key is required")); };
    let bindings = team_load_bindings(&duty.state_root)?;
    let (pid, rid) = (call.caller_text("project_id").filter(|s| !s.is_empty()), call.caller_text("repo_id").filter(|s| !s.is_empty()));
    let Some(binding) = bindings.iter().find(|b| pid == Some(b.project_id.as_str()) && rid == Some(b.repo_id.as_str()) && b.key == key) else {
        return Err(Refusal::with("AUTH_DENIED", "registry.read: the requested project is outside this identity's binding; use your own already-authorized session for that project"));
    };
    let projects = crate::team::registered(&duty.global_dir).map_err(|_| team_unknown())?;
    let rec_path = projects.get(key).and_then(Value::as_object).and_then(|r| r.get("path")).and_then(Value::as_str).filter(|p| Path::new(p).is_absolute()).ok_or_else(team_unknown)?;
    let bound_loc = crate::team::dir_location(&binding.path).ok_or_else(team_unknown)?;
    if binding.pinned.as_ref().is_some_and(|p| p != &bound_loc) || crate::team::dir_location(rec_path).as_ref() != Some(&bound_loc) { return Err(team_unknown()); }
    let settings = team_read_strict_obj(&duty.global_dir.join("settings.json"))?.unwrap_or_default();
    let policy = crate::team::Policy::of(|k| settings.get(k).cloned()).map_err(|_| team_unknown())?;
    let team = crate::team::team_at(&duty.global_dir, key, rec_path, &policy).map_err(|_| team_unknown())?.ok_or_else(team_unknown)?;
    Ok(json!({"state": "KNOWN", "project": key, "authored": true, "v": team.v, "by": team_py_or_empty(team.said.get("by")), "ts": team.said.get("ts").cloned().unwrap_or(Value::Null), "reason": team_py_or_empty(team.said.get("reason")), "members": team.members, "shares": team.shares, "problem": Value::Null, "basic": true, "not_supported": TEAM_NOT_SUPPORTED}))
}

/// The registry is read through the front's file link (fleetd_infra::fs::shared_target). An absent one names no project;
/// one that is THERE and does not read (a link loop, a link to a directory, bytes that are no JSON object) is Err naming
/// it, which the enrolment refuses on: an unread registry is never an empty roster that silently drops a lead's grant.
pub(crate) fn authored_teams(global_dir: &Path, fab_global: &Path) -> Result<Vec<(String, Vec<Value>)>, String> {
    let unread = |why: String| format!("the project registry does not read ({why}), so no authored team is known");
    let projects = crate::team::registered(global_dir).map_err(unread)?;
    let Some(auth) = crate::team::read_obj(&fab_global.join("registry-authored.json")).ok().flatten() else {
        return Ok(Vec::new());
    };
    let Ok(settings) = crate::team::read_obj(&global_dir.join("settings.json")) else {
        return Ok(Vec::new());
    };
    let settings = settings.unwrap_or_default();
    let Ok(policy) = crate::team::Policy::of(|k| settings.get(k).cloned()) else {
        return Ok(Vec::new());
    };
    Ok(projects.iter().filter_map(|(key, record)| {
        let path = record.get("path")?.as_str()?;
        let team = crate::team::team_in_doc(&auth, key, path, &policy).ok().flatten()?;
        Some((key.clone(), team.members))
    }).collect())
}

impl SeatsDuty {
    pub fn lead_for(&self, record: &serde_json::Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Option<String> {
        self.lead_candidates(record, setting).into_iter().next()
    }

    pub fn lead_candidates(&self, record: &serde_json::Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        crate::lead::candidates(&self.global_dir, self.chat_dir.as_deref(), record, setting, now)
    }

    /// [`Self::lead_candidates`] without the seats that stand in for a lead: who may do what a lead may (crate::lead::authority).
    pub fn lead_authority(&self, record: &serde_json::Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
        crate::lead::authority(&self.global_dir, self.chat_dir.as_deref(), record, setting, crate::record::now_epoch())
    }
}
