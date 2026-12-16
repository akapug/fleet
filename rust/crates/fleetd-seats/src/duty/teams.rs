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

/// A project's authored lead (gen3 seats/ops.py `project_lead` over projectstate.py `lead_of`): the one member of its
/// authored team whose role is `lead`, read through the one team reader (`crate::team`). Ok(None) when the project has
/// no authored team or its team names other than one lead; Err when the authority does not read or the team is
/// malformed (UNKNOWN, never permission to route around a team we cannot read).
pub fn project_lead(global_dir: &Path, project: &str) -> Result<Option<String>, String> {
    crate::team::lead(global_dir, project, &crate::team::home_policy(global_dir)?)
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

/// Every project's authored team members, as gen3 scopedsettings `_teams` reads them for a fresh enrolment's scoped
/// grant (keycheck.rs): each registry.json project's authored row in `<fab global>/registry-authored.json` (no file is
/// no rows), its team checked as team.read checks it. A project whose team does not read contributes nothing.
///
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
    /// gen3 `ops.lead_for`: the lead a page about `record`'s seat reaches now, in the shared paging order (crate::lead),
    /// the settings read through `setting` (the fleet settings fold).
    pub fn lead_for(&self, record: &serde_json::Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Option<String> {
        self.lead_candidates(record, setting).into_iter().next()
    }

    /// gen3 `ops.lead_candidates`: every live name in the paging order for `record`'s seat, best first, each already
    /// resolved through its rest or rename stand-in (crate::lead::candidates).
    pub fn lead_candidates(&self, record: &serde_json::Map<String, Value>, setting: &dyn Fn(&str) -> Option<Value>) -> Vec<String> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        crate::lead::candidates(&self.global_dir, self.chat_dir.as_deref(), record, setting, now)
    }
}
