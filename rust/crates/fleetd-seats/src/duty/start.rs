use super::*;
use fleetd_infra::roomstatus::{Kept, CLEAN_HOLD};
use super::relaunch::start_release;

const START_USAGE: &str = "usage: fleet seat start <seat> [--model M] [--effort LEVEL] [--cwd DIR] [--room R] [--test [--test-until T] [--test-for TEXT]] [--print] [--dry-run] [-- claude args]\n  Opens a window with a new talk: it mints a new session id and carries the restart first turn.\nexample: fleet seat start my-agent";
const LAUNCH_USAGE: &str = "usage: fleet seat launch <seat> [-i N] [--model M] [--effort LEVEL] [--cwd DIR] [--room R] [--print] [--dry-run] [-- claude args]\n  Runs the seat in THIS shell: its process takes the caller's place. `fleet seat resume <seat>` or `fleet seat start <seat>` opens it in a pane of its own.";
/// What every refused `fleet seat launch` adds.
const LAUNCH_PANE_NOTE: &str = "fleet seat launch runs the seat in this shell; `fleet seat resume <seat>` or `fleet seat start <seat>` opens it in a pane";
fn takeover_note(seat: &str) -> String {
    format!("fleet seat launch: {seat} takes over this terminal - this shell becomes its own until it exits; `fleet seat start {seat}` or `fleet seat resume {seat}` opens it in a pane of its own instead")
}
const LAUNCH_SPEC_USAGE: &str = "usage: fleet launch --seat S [--cwd DIR] [--model M] [--effort LEVEL] [--room R] [--print] [--dry-run] [--] [claude args]";
const SPAWN_USAGE: &str = "usage: fleet seat spawn <seat> [--model M] [--effort LEVEL] [--cwd DIR] [--room R] [--first-turn TEXT | --no-first-turn] [--print] [--dry-run] [-- claude args]\n  Opens a window with a new talk: it mints a new session id and carries the fresh-start first turn.\nexample: fleet seat spawn my-agent --print";
const RESUME_USAGE: &str = "usage: fleet seat resume <seat> [--model M] [--effort LEVEL] [--cwd DIR] [--room R] [--first-turn TEXT | --no-first-turn] [--print] [--dry-run] [-- claude args]\n  Opens a window that goes on with the agent's last talk: it resumes the session the record names.\nexample: fleet seat resume my-agent";
pub const SPAWN_FIRST_TURN_DEFAULT: &str = "You are starting fresh as seat {seat}. {beacon} Then run `fleet seat boot-brief --rearm` (your brief) and `fleet chat read`. {purpose} {tree}`fab task list --mine` names any rows your seat holds: take them up, or say you hold none.";
pub const RESTART_FIRST_TURN_DEFAULT: &str = "Back after a restart of your process. {beacon} {waiting}Then run `fleet seat boot-brief --rearm` (your brief) and `fleet chat read`. {purpose} {tree}You hold {held} open rows at width {width}: reopen them (`fab task list --mine`), or say you hold none.";
/// The fixed words a start refuses with when its next page would be Claude Code's folder-trust page: a page that offers the
/// step left to the owner tells this refusal by them.
pub const TRUST_STOP: &str = "REFUSED - its folder trust: ";
/// Fixed first-turn templates (`first_turn_of` composes from them): fleet's own words, which the owner-words readers
/// (fleetd-hooks `settle::owner_provenance::upkeep_prompt`) recognise from these templates, never from a copy of their text.
pub const FIRST_TURN_LINES: [&str; 2] = [RESTART_FIRST_TURN_DEFAULT, SPAWN_FIRST_TURN_DEFAULT];
const PURPOSE_LINES_DEFAULT: [&str; 5] = [
    "expert=You are the standing expert on {topic} for project {project}: hold its knowledge, answer peers' questions on it from your fold, and keep your handoff current.",
    "worker=You are a worker for project {project}: complete the assigned task and report its result; an empty queue is healthy.",
    "lead=You are the lead of project {project}: you command your own team, keep its rows moving and report to the owner.",
    "representative=You are the representative of one person on project {project}: take only that person's work, speak for them to the other seats and report to them.",
    "front-door=You are the front door of project {project}: answer the owner quickly and in plain words, give each piece of work to the seat that owns it, and tell him when it is done. Money, logins, public releases and deleting what cannot be brought back are the owner's: say so and ask, never do or promise them.",
];

const TREE_ORDER: &str = " Run `git fetch origin` and say your tree as <sha> @ <time> versus origin/main (`fleet seat refresh` moves a stale one). ";

/// What `{waiting}` of the restart line says: the message the seat had read last and not answered, which its end
/// cut, then the oldest one that came since. An answer waited about a minute behind the brief.
fn waiting_words(asks: &[crate::duty::WaitingAsk]) -> String {
    let named = |a: &crate::duty::WaitingAsk| format!("message {} from {}{}", a.id, a.from, a.room.as_ref().map(|r| format!(" in room {r}")).unwrap_or_default());
    // An answer given outside chat (a bridge's own command) is not seen here: "you did not answer" made an agent answer twice.
    let open = |a: &crate::duty::WaitingAsk| format!("In Fleet {} stands open. Look first whether you answered it already, here or by another way: if so, close it with `fleet chat ack {} done`; if not, finish it first", named(a), a.id);
    let cut = asks.iter().filter(|a| a.seen).max_by_key(|a| a.at);
    let new = asks.iter().filter(|a| !a.seen).min_by_key(|a| a.at);
    let said = match (cut, new) {
        (None, None) => return String::new(),
        (Some(cut), None) => format!("{}.", open(cut)),
        (None, Some(new)) => format!("Answer {} first.", named(new)),
        (Some(cut), Some(new)) => format!("{}. After it answer {}.", open(cut), named(new)),
    };
    format!("{said} `fleet chat read --id ID --full` shows one whole. ")
}

/// Whether `cwd` is a git checkout: git itself answers, so a plain repo, a worktree and a submodule alike say yes.
fn git_checkout(cwd: &Path) -> bool {
    std::process::Command::new("git").arg("-C").arg(cwd).args(["rev-parse", "--git-dir"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

#[derive(Clone, Copy, PartialEq, Eq)]
/// What a start is: `Launch` runs in the caller's shell with no first turn; `Relaunch` is `fleet seat relaunch`'s start,
/// a launch that carries the restart first turn.
pub(super) enum StartMode { Start, Launch, Spawn, Resume, Relaunch }

pub(super) fn standing_card(card: Option<&GrantsCardFn>, global_dir: &Path, settings: &Map<String, Value>, seat: &str) -> String {
    let Some(card) = card.filter(|_| !seat.trim().is_empty()) else {
        return String::new();
    };
    let map: BTreeMap<String, Value> = settings.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    card(global_dir, &map, seat)
}

/// A start's settings as a recipe reader asks them: the fleet settings file over the shipped catalog's defaults
/// ([`start_settings_map`]), so a key left at its default (`agentmint.key_file`) reads as that default, never as absent.
impl crate::recipe::Settings for Map<String, Value> {
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        self.get(key).cloned().map_or(crate::recipe::Lookup::Absent, crate::recipe::Lookup::Value)
    }
}

/// THE MCP LAUNCH PROJECTION at a start's effect boundary.
pub(crate) fn project_mcp(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, start: crate::recipe::Start, write: bool) -> Result<crate::recipe::Start, String> {
    project_mcp_for(duty, seat, record, start, write, false).map(|p| p.start)
}

/// [`project_mcp`] with what it selected; `helper`: a headless helper's start ([`crate::projection::prepare_helper`]).
fn project_mcp_for(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, start: crate::recipe::Start, write: bool, helper: bool) -> Result<crate::projection::Projected, String> {
    let mut rec = record.clone();
    rec.insert("seat".into(), json!(seat));
    // The harness the start was BUILT for (`build_start`: none named is native, and the legacy `claude` word is native).
    if matches!(rec.get("harness").and_then(Value::as_str), None | Some("claude")) {
        rec.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
    }
    let named = |k: &str| rec.get(k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    if !named("config_home") && !named("mcp_inventory") {
        return Ok(crate::projection::Projected { start, said: Vec::new(), config: None });
    }
    let settings = start_settings_map(&duty.global_dir)?;
    let cwd = PathBuf::from(&start.cwd);
    if helper {
        return crate::projection::prepare_helper(&rec, start, &cwd, &settings, &duty.global_dir);
    }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).ok_or("the wall clock did not read")?;
    let mut usage = crate::mcpuse::Usage::new(&duty.global_dir);
    crate::projection::prepare(&rec, start, &cwd, &settings, &duty.global_dir, &mut usage, now, write)
}

/// The session a start publishes when its process proves none: the one it was started on, else, for a launcher that keeps
/// its own session file (a pi seat), the one that file names (`recipe::own_session`). A fresh start of any other harness
/// names none until its process is proven.
pub(super) fn published_session(record: &Map<String, Value>, start: &crate::recipe::Start) -> Option<String> {
    start.session.clone().or_else(|| crate::recipe::own_session(record).0)
}

/// The role a start publishes for a seat whose record names none: its member row in its project's authored team (the
/// catalog `fleet team` reads, `crate::team`). None when the record already names one (it stands) or no team names it.
pub(super) fn start_role(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Option<String> {
    if record.get("role").and_then(Value::as_str).is_some_and(|r| !r.trim().is_empty()) { return None; }
    let team = super::team_of_record(&duty.global_dir, record).ok()??;
    team.members.iter().find(|m| m["seat"] == seat).and_then(|m| m["role"].as_str()).filter(|r| !r.is_empty()).map(str::to_owned)
}

/// The caller that OPENS a seat, as a name the record may carry: None unless the caller is a seat with a record of its own.
pub(super) fn seat_caller<'a>(duty: &SeatsDuty, caller: Option<&'a str>) -> Option<&'a str> {
    let name = caller.map(str::trim).filter(|n| !n.is_empty() && crate::record::valid_name(n))?;
    // A register that does not read proves nothing, so no opener is named rather than guessed.
    duty.register().get_map(name).ok().flatten().map(|_| name)
}

/// The folder a start works in and, for a person who typed it in another checkout of the same repository, the lines that have
/// it work there. The record's folder wins ([`start_cwd`]) and the answer did not say so: a reader of public 0.1.14 took the
/// lane after `fleet seat add`, started the agent standing in it, and the agent committed on main.
fn works_in(seat: &str, folder: &str, typed_in: Option<&str>, words: &[String]) -> Vec<String> {
    let mut said = vec![format!("  it works in {folder}")];
    let top = |at: &str| fleetd_infra::revlist_cache::show_toplevel_no_spawn(Path::new(at));
    let repo = |at: &Path| fleetd_infra::routeread::common_gitdir(at);
    if let (Some(here), Some(there)) = (typed_in.and_then(top), top(folder)) {
        if here != there && repo(&here).is_some() && repo(&here) == repo(&there) {
            let here = here.display().to_string();
            said.push(format!("  you are in another folder of this repository: {here}. To have {seat} work there: fleet seat stop {seat} && fleet seat set {seat} --cwd {} && fleet {}",
                crate::recipe::quote(&here), crate::recipe::join(words)));
        }
    }
    said
}

pub(super) const START_CONFIRM_POLL_S: f64 = 0.5;
pub(super) const START_CONFIRM_DEFAULT_S: f64 = 20.0;

fn confirm_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, launch: &crate::wake::rebind::Launch<'_>) -> Option<crate::wake::rebind::Proven> {
    // A vendor seat whose launcher keeps its own session (a pi seat) or whose CLI reports its session via
    // hooks/open-rollout (codex) is held to the claude confirmation bar so a fresh spawn binds its session id.
    let confirms = matches!(record.get("harness").and_then(Value::as_str), None | Some("claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY))
        || crate::recipe::program_row(record).is_some_and(|f| f.own_session.is_some() || f.name == "codex");
    let local = crate::census::remote_node(&Value::Object(record.clone())).is_none();
    let window = if confirms && local { duty.timings.start_confirm_s.unwrap_or(START_CONFIRM_DEFAULT_S) } else { 0.0 };
    let poll = START_CONFIRM_POLL_S;
    let began = std::time::Instant::now();
    loop {
        let census = duty.walk_census();
        let mut proven = crate::wake::rebind::harness_in_pane(&census, &duty.proc_root, seat, launch.session, launch.handle);
        if let Some(p) = proven.as_mut().filter(|p| p.session.is_none()) {
            if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
                p.session = crate::wake::boot::held_sessions(record, &duty.proc_root, p.pid)
                    .filter(|held| held.len() == 1)
                    .and_then(|mut held| held.pop());
            }
        }
        if proven.as_ref().is_some_and(|p| launch.session.is_some() || p.session.is_some()) { return proven; }
        if began.elapsed().as_secs_f64() + poll > window { return proven; }
        std::thread::sleep(fleetd_infra::time::safe_duration_secs(poll));
    }
}

/// Confirm a start and write it on its record -> the process the record names now, and whether the record took it.
pub(super) fn confirm_and_record(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, launch: &crate::wake::rebind::Launch<'_>, release_commit: Option<&str>) -> (Option<crate::wake::rebind::Proven>, Result<(), String>) {
    let proven = confirm_start(duty, seat, record, launch);
    match crate::wake::rebind::record_start_with_release(&duty.register(), seat, record, launch, proven.clone(), release_commit) {
        Ok(stands) => (stands, Ok(())),
        Err(why) => (proven, Err(why)),
    }
}

fn purpose_line(global: &Path, settings: &Map<String, Value>, seat: &str, record: &Map<String, Value>) -> String {
    let mut line = role_line(global, settings, seat, record);
    if let Some(wish) = super::wish_of_record(global, record) { line = format!("{line} {wish}"); }
    match crate::record::test_mark(record) {
        Some(mark) => {
            let until = crate::record::epoch_ts(mark.until).unwrap_or_else(|| mark.until.to_string());
            let for_what = mark.for_what.as_deref().unwrap_or("a test");
            let end = test_end_words(settings, mark.until, crate::record::now_epoch());
            format!("You are a TEST seat for {for_what}, ending {until} ({end}). At {until} run `fleet seat stop {seat}`; a test seat stops itself at its end. {line}")
        }
        None => line,
    }
}

/// A test's end as a person reads his own clock: `Sunday 7:36 PM PST, 28 h from now` (a past end reads `N h ago`).
pub(super) fn test_end_words(settings: &Map<String, Value>, until: f64, now: f64) -> String {
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    let (_, zone) = fleetd_infra::stepins::owner_zone(settings.get("clock.zone").and_then(Value::as_str));
    let (t, today) = (until.floor() as i64, zone.date_at(now.floor() as i64));
    let (year, month, day) = zone.date_at(t);
    let weekday = DAYS[(fleetd_infra::time::days_from_civil(year, month, day) + 4).rem_euclid(7) as usize];
    let hours = (until - now) / 3600.0;
    let left = if hours >= 0.0 { format!("{hours:.0} h from now") } else { format!("{:.0} h ago", -hours) };
    format!("{weekday} {}, {}, {left}", zone.day_clock(t, today), zone.abbr_at(t))
}

fn role_line(global: &Path, settings: &Map<String, Value>, seat: &str, record: &Map<String, Value>) -> String {
    let told = match super::role_told(global, seat, record) {
        Ok(told) => told,
        Err(why) => return format!("Whether you lead your project is UNKNOWN: its team did not read ({why}). Do not act as its lead before `fleet team` names you."),
    };
    // The role it behaves by (seats.role_traits): the one it is told, unless its own row there borrows another.
    let traits = fleetd_infra::role_traits::Traits::new(&setting_words(settings, fleetd_infra::role_traits::KEY), seat, told.as_deref());
    let mut role = traits.role.unwrap_or_default();
    let recipe = record.get("fold_recipe").and_then(Value::as_object);
    let topic = recipe.and_then(|r| r.get("topic")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .or_else(|| crate::keycheck::area_word(record))
        .unwrap_or("UNKNOWN (no fold topic is recorded)");
    let project = record.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("UNKNOWN (no project is recorded)");
    if recipe.and_then(|r| r.get("recipe")).and_then(Value::as_str) == Some("expert") && matches!(role.as_str(), "" | "worker" | "lead") && !super::leads(global, seat, record) { role = "expert".into(); }
    let list_or = |key: &str, def: &[&str]| -> Option<Vec<String>> { match settings.get(key) {
        None => Some(def.iter().map(|s| (*s).to_owned()).collect()),
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => Some(a.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
        Some(_) => None,
    }};
    let Some(words) = list_or("seats.purpose_lines", &PURPOSE_LINES_DEFAULT) else {
        return "Your purpose UNKNOWN: its settings did not read; ask your lead.".into();
    };
    if let Some((_, line)) = words.iter().filter_map(|w| w.split_once('=')).find(|(k, _)| *k == role) { return line.replace("{topic}", topic).replace("{project}", project); }
    let who = if role.is_empty() { "a seat with no recorded role".into() } else { format!("'{role}'") };
    format!("No role line for {who}: the generic worker brief applies. Complete the assigned task and report its result. An empty queue is healthy.")
}

pub(super) fn catalog_record(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, model: Option<&str>) -> Result<Map<String, Value>, String> {
    catalog_record_for(duty, seat, record, model, false)
}

fn catalog_record_for(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, model: Option<&str>, is_helper: bool) -> Result<Map<String, Value>, String> {
    if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::VENDOR_CLI) { return Ok(record.clone()); }
    let mut rec = record.clone();
    rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    let seats_root = duty.global_dir.join("seats");
    let home = crate::recipe::CatalogHome { seats_root: &seats_root, global_dir: &duty.global_dir, user_home: fleet_home.parent().unwrap_or(fleet_home) };
    let explicit = model.map(str::trim).filter(|m| !m.is_empty());
    // An agy helper started with an explicit --model (e.g. claude-sonnet-5-5-high on the 3p allowance)
    // fills its catalog slots without the main agy seat's gemini-only regex refusing the override.
    let agy_helper_override = is_helper
        && explicit.is_some()
        && rec.get("cli").and_then(Value::as_str) == Some("agy");
    let catalog_model = if agy_helper_override { None } else { explicit };
    let mut rec = crate::recipe::catalog(&rec, &DutyRecipeSettings { global: &duty.global_dir }, &home, catalog_model).map_err(|e| e.to_string())?;
    // Records without a catalog `cli` field (or an agy helper with an explicit 3p model override) still
    // honor the caller's `--model` before aiming `agent_cmd`.
    if let Some(m) = explicit {
        rec.insert("model".into(), json!(m));
    }
    if let Some(chosen) = rec.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned) {
        match crate::recipe::aim_at_model(&rec, &chosen) {
            Ok(fields) => rec.extend(fields),
            Err(why) => return Err(format!("{seat}: its launch model is {chosen}, but {why}; nothing was started. `fleet seat set {seat} --agent-cmd ...` records a line that names one model")),
        }
    }
    Ok(rec)
}

pub(super) struct DutyRecipeSettings<'a> { pub(super) global: &'a Path }
impl crate::recipe::Settings for DutyRecipeSettings<'_> {
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        use crate::recipe::Lookup as L;
        let map = match read_settings_cached(self.global) {
            Ok(m) => m,
            Err(e) => return L::Unreadable(e),
        };
        // The shipped word, never a copy: a copy here lacked devin's limit words, so no Devin wall was ever read. A key
        // not named here is absent until the settings file sets it.
        let shipped = matches!(key,
            "seats.vendor_cli_cmd" | "seats.vendor_cli_login_check" | "seats.vendor_cli_bin" | "seats.vendor_cli_model"
            | "seats.vendor_cli_model_regex" | "seats.vendor_cli_limit_regex"
            | "seats.vendor_reset_zone" | "seats.vendor_cli_trust_file"
            | "owner_web.config_backups_dir" | "seat.models_by_name"
            | "seats.pane_cpu_quota_pct" | "seat_availability.cgroup_root");
        map.get(key).or_else(|| super::settings::shipped_defaults().get(key).filter(|_| shipped))
            .cloned().map_or(L::Absent, L::Value)
    }
}

fn room_project<'a>(room: &str, names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    names.into_iter().filter(|n| room == *n || room.strip_prefix(n).is_some_and(|r| r.starts_with('-'))).max_by_key(|n| n.len()).map(str::to_owned)
}

fn slug_label(s: &str) -> String {
    let (mut out, mut dash) = (String::new(), false);
    for c in s.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() { out.push(c); dash = false; } else if !out.is_empty() && !dash { out.push('-'); dash = true; }
    }
    out.trim_matches('-').to_owned()
}

fn project_key(label: &str, projects: &Map<String, Value>) -> Option<String> {
    fn name_of<'a>(k: &'a str, rec: &'a Value) -> &'a str { rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(k) }
    let names: BTreeSet<&str> = projects.iter().map(|(k, rec)| name_of(k, rec)).collect();
    if let Some(hit) = room_project(label, names.iter().copied()) { return Some(hit); }
    let mut owners: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (k, rec) in projects {
        let Some(path) = rec.get("path").and_then(Value::as_str).filter(|p| Path::new(p).is_absolute()) else { continue; };
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
        let real_s = real.to_string_lossy().trim_end_matches('/').to_owned();
        let Some(base) = Path::new(&real_s).file_name().and_then(|s| s.to_str()) else { continue; };
        let (base_slug, stamp) = (slug_label(base), fleetd_infra::crypto::blake2b_hex(real_s.as_bytes(), 8));
        let fp = format!("{}-{stamp}", &base_slug[..base_slug.len().min(60 - stamp.len() - 1)]);
        for r in [base_slug, fp] { if !r.is_empty() && r != "main" { owners.entry(r).or_default().insert(name_of(k, rec).to_owned()); } }
    }
    let set = &owners[&room_project(label, owners.keys().map(String::as_str))?];
    (set.len() == 1).then(|| set.iter().next().cloned()).flatten()
}

pub(super) fn registry_json(global: &Path) -> Result<PathBuf, String> {
    let path = global.join("registry.json");
    fleetd_infra::fs::shared_target(&path).map_err(|e| format!("{} unreadable ({e})", path.display()))
}

/// The registry's `projects` mapping under `global`; None when there is no registry, or it holds none.
fn registered_projects(global: &Path) -> Result<Option<Map<String, Value>>, String> {
    let registry = registry_json(global).map_err(|e| format!("registry unread: {e}"))?;
    let Some(bytes) = crate::wake::read::read_regular(&registry).map_err(|e| format!("registry unread: {e}"))? else { return Ok(None); };
    let val: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("registry unread: {e}"))?;
    let obj = val.as_object().ok_or_else(|| "registry unread: registry.json is not a JSON object".to_owned())?;
    match obj.get("projects") { None | Some(Value::Null) => Ok(None), Some(Value::Object(p)) => Ok(Some(p.clone())), Some(_) => Err("registry unread: the registry holds no projects mapping".into()) }
}

pub fn project_key_from_global(global: &Path, label: &str) -> Result<Option<String>, String> {
    // A name a project had before (`aliases`) asks for that project: a room keeps its old key when its project moves on.
    let projects = crate::team::registered(global)?;
    Ok(project_key(&crate::team::led_on(&projects, label), &projects))
}

pub fn project_repo_from_global(global: &Path, project: &str) -> Result<Option<PathBuf>, String> {
    let trimmed = project.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let projects = crate::team::registered(global)?;
    let trimmed = &*crate::team::led_on(&projects, trimmed);
    let key = project_key(trimmed, &projects).unwrap_or_else(|| trimmed.to_owned());
    let rec = projects.get(&key).or_else(|| {
        projects.iter().find_map(|(k, v)| {
            let name = v.get("name").and_then(Value::as_str).unwrap_or(k);
            (k.eq_ignore_ascii_case(trimmed) || name.eq_ignore_ascii_case(trimmed)).then_some(v)
        })
    });
    Ok(rec.and_then(|v| v.get("path")).and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from))
}

pub(super) fn start_folder(global: &Path, seat: &str, record: &Map<String, Value>, settings: &Map<String, Value>) -> Result<Option<String>, String> {
    let key = crate::identity::PANE_PROJECT_FOLDERS;
    let words = setting_words(settings, key);
    let folders = crate::identity::MapSettings::from_pairs(&[(key, settings.get(key).cloned().unwrap_or_else(|| json!([])))]);
    let pairs = crate::identity::pairs(Some(&folders), key);
    let named = record.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let project = if let Some(p) = named { Some(p.to_owned()) } else if pairs.is_empty() && !words.iter().any(|w| w.trim() == "*") {
        record.get("room").and_then(Value::as_str).and_then(|room| project_key_from_global(global, room.trim()).ok().flatten())
    } else {
        let (room, fix) = (record.get("room").and_then(Value::as_str).map(str::trim).unwrap_or(""), format!("`fleet seat set {seat} --project <project>` names it"));
        if room.is_empty() { return Err(format!("{seat}'s record names no project and no room, so its pane would be filed by its cwd outside its project's pane folder (seats.pane_project_folders); {fix}")); }
        match project_key_from_global(global, room) {
            Ok(Some(p)) => Some(p),
            Ok(None) => return Err(format!("{seat}'s record names no project, and its room {room} names no registered project, so its pane would be filed by its cwd outside its project's pane folder (seats.pane_project_folders); {fix}")),
            Err(exc) => return Err(format!("{seat}'s record names no project, and the project of its room {room} is unreadable ({exc}); {fix}")),
        }
    };
    Ok(project.and_then(|project| project_folder(global, &project, settings)))
}

/// The folder the panes of `project` are filed under: its word in `seats.pane_project_folders`, else its registered
/// checkout or a folder of its own.
pub(super) fn project_folder(global: &Path, project: &str, settings: &Map<String, Value>) -> Option<String> {
    let key = crate::identity::PANE_PROJECT_FOLDERS;
    let folders = crate::identity::MapSettings::from_pairs(&[(key, settings.get(key).cloned().unwrap_or_else(|| json!([])))]);
    if let Some(folder) = crate::identity::pane_folder(&json!({"project": project}), Some(&folders)) { return Some(folder); }
    // A registry that does not read is no proof the project has no checkout: the host's own rules file this one start.
    let projects = registered_projects(global).ok()?;
    let small = super::settings::fleet_setting(settings, "seats.orca_pane_folder", global).ok();
    crate::identity::default_pane_folder(project, &projects.unwrap_or_default(), small.as_ref().and_then(Value::as_str).unwrap_or(""))
}

pub(super) fn placed(host: &dyn crate::host::PaneHost, seat: &str, record: &Map<String, Value>, start: &crate::recipe::Start, replace: bool) -> Result<crate::host::Start, crate::host::HostError> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let line = start.line();
    let mut placed = crate::host::Start { cwd: start.cwd.clone(), place: None, title: start.title.clone(), line, folder: start.folder.clone(), seat: seat.to_owned(), had: None };
    // A list that did not answer is no proof the pane is gone, so a replace refuses on it.
    let prior = match text("handle").filter(|_| replace) {
        Some(handle) => host.list(None)?.into_iter().find(|p| p.handle == handle),
        None => None,
    };
    placed.place = host.place(&placed, prior.as_ref().and_then(|p| p.cwd.as_deref()), text("worktree_id"))?;
    // The pane the seat is in now, else the one its record keeps ([`into_its_pane`] completes it at the start).
    let live = prior.filter(crate::host::Pane::live).and_then(|p| p.pane_key);
    placed.had = live.or_else(|| text(record::PANE_KEY).map(str::to_owned)).map(|key| {
        // Only a seat whose tab was put in a group before has a place a hand can have changed.
        let stood = record.get(record::TAB_GROUP).and_then(|_| host.tab_groups(&key).ok().flatten());
        crate::host::HadPane { key, stood, ..Default::default() }
    });
    Ok(placed)
}

/// What `seat`'s own key file reads as: no key folder in use, no key file, or the seat's own key file.
enum OwnKey {
    /// `seats.key_dir` is empty: the operator chose to start seats with no key.
    NoDir,
    /// Nothing stands where the seat's key file would be.
    Absent,
    /// The seat's own key file.
    File(String),
}

/// What the pane host must know before it starts `seat` in the pane it had ([`crate::host::HadPane`]), read right before the
/// start: the titles of the seat's own old tabs, and the panes live harness processes run in (`census`, less what has ended
/// since it was walked). A pane another seat was started in later is that seat's, so this one gets a new tab.
pub(super) fn into_its_pane(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, start: &mut crate::host::Start) {
    let Some(had) = start.had.as_mut() else { return };
    let started = |r: &Map<String, Value>| r.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
    let register = duty.register();
    let others = register.names().unwrap_or_default().into_iter().filter(|s| s != seat);
    if others.filter_map(|s| register.get_map(&s).ok().flatten()).any(|r| r.get(record::PANE_KEY).and_then(Value::as_str) == Some(had.key.as_str()) && started(&r) >= started(record)) {
        start.had = None;
        return;
    }
    had.titles = own_titles(duty, seat, record, start.title.clone());
    let mut own_runs = false;
    for row in census.rows.iter().filter(|r| !crate::relaunchstop::ended(&duty.proc_root, r.pid, Some(r.starttime))) {
        had.held_handles.extend(row.pane.clone());
        had.held_leaders.extend(row.leader.map(i64::from));
        // A recorded handle a stranger holds has not ended: its tab is the stranger's.
        own_runs |= row.seat.as_deref() == Some(seat) || (census.stranger(row.pid) && row.pane.as_deref() == record.get("handle").and_then(Value::as_str));
    }
    had.ended = record.get("handle").and_then(Value::as_str).filter(|h| !own_runs && !h.is_empty()).map(str::to_owned);
}

/// The titles fleet gives the panes of `seat`: `title`, the one its starts carry now, its bare name, and its name with its
/// face; a test seat's lead with TEST too, and its tab may have been titled before it wore a face.
fn own_titles(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, title: String) -> Vec<String> {
    let state = crate::identity::state_dir_of(&duty.global_dir);
    let face = crate::identity::worn_for_display(crate::identity::faces_read(&crate::identity::path_for(&state)), seat)
        .or_else(|| record.get("face").and_then(Value::as_str).map(str::to_owned)).filter(|f| !f.is_empty());
    let test = crate::record::test_mark(record).map(|_| format!("TEST {seat}"));
    [Some(title), Some(seat.to_owned()), face.map(|f| format!("{seat} {f}")), test].into_iter().flatten().collect()
}

impl SeatsDuty {
    /// Close the old dead tabs of each seat of `runs` (its name, and the handle and lasting key of the live pane its process is proven to
    /// run in), as a start in its old tab does (`seats.orca_dead_tabs`). `panes` is the pass's own list: with no other pane
    /// in it that carries a title of such a seat, the host is not asked. What was done, a line a seat.
    pub(super) fn close_dead_tabs(&self, panes: &[crate::wake::rebind::PaneInfo], runs: &[(&str, &str, &str)]) -> Vec<String> {
        let mut host = None;
        let mut lines = Vec::new();
        for (seat, handle, key) in runs {
            let others: BTreeSet<&str> = panes.iter().filter(|p| p.handle != *handle).filter_map(|p| p.title.as_deref()).filter(|t| t.strip_prefix("TEST ").unwrap_or(t).starts_with(seat)).collect();
            if others.is_empty() { continue; }
            let Ok(Some(record)) = self.register().get_map(seat) else { continue };
            let settings = read_settings_map(&self.global_dir).unwrap_or_default();
            let titles = own_titles(self, seat, &record, pane_title(seat, &record, &self.global_dir, &settings));
            if !titles.iter().any(|t| others.contains(t.as_str())) { continue; }
            if host.is_none() {
                host = crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten().map(|(_, h)| h);
            }
            let Some(host) = host.as_ref() else { return lines };
            let said = host.close_dead_tabs(&titles, key, false);
            if !said.is_empty() { lines.push(format!("{seat}: {}", said.trim_start_matches("; "))); }
        }
        lines
    }

    /// Close the empty tabs of a seat that `fleet seat close` ended, the one its record keeps first: `stop` keeps that tab
    /// to come back to, and after `close` nobody does. Nothing when another seat's record names that tab since.
    pub(super) fn close_ended_tabs(&self, seat: &str, record: &Map<String, Value>) -> String {
        let Some(key) = record.get(record::PANE_KEY).and_then(Value::as_str).filter(|k| !k.is_empty()) else { return String::new() };
        let started = |r: &Map<String, Value>| r.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
        let register = self.register();
        let others = register.names().unwrap_or_default().into_iter().filter(|s| s != seat);
        if others.filter_map(|s| register.get_map(&s).ok().flatten()).any(|r| r.get(record::PANE_KEY).and_then(Value::as_str) == Some(key) && started(&r) >= started(record)) {
            return String::new();
        }
        let settings = read_settings_map(&self.global_dir).unwrap_or_default();
        let titles = own_titles(self, seat, record, pane_title(seat, record, &self.global_dir, &settings));
        match super::resolve_host(self, record.get("pane_host").and_then(Value::as_str), "close") {
            Ok(host) => host.close_dead_tabs(&titles, key, true).trim_start_matches("; ").to_owned(),
            Err(why) => format!("its empty tab was not looked for: {why}"),
        }
    }

    /// The folder a start of `seat` would file its pane under ([`start_folder`]), when `stands`, the folder its pane is in,
    /// is another one. None too when its record names no project.
    pub(crate) fn pane_belongs_elsewhere(&self, seat: &str, record: &Map<String, Value>, stands: &str) -> Option<String> {
        let settings = super::settings::read_settings_cached(&self.global_dir).ok()?;
        let belongs = start_folder(&self.global_dir, seat, record, &settings).ok().flatten()?;
        let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| Path::new(p).components().collect());
        (real(&belongs) != real(stands)).then_some(belongs)
    }

    /// Pass-shared [`Self::pane_belongs_elsewhere`]: resolves `settings.json`, `registry.json` (`projects`),
    /// per-project folder, and `canonicalize` once per pass instead of once per live seat.
    pub(crate) fn pane_belongs_elsewhere_pass(
        &self,
        seat: &str,
        record: &Map<String, Value>,
        stands: &str,
        cache: &mut FolderPassCache,
    ) -> Option<String> {
        let settings = cache.settings.get_or_insert_with(|| super::settings::read_settings_cached(&self.global_dir).ok()).as_ref()?;
        let key = crate::identity::PANE_PROJECT_FOLDERS;
        let (has_star, pairs_empty) = *cache.folder_rules.get_or_insert_with(|| {
            let words = setting_words(settings, key);
            let folders = crate::identity::MapSettings::from_pairs(&[(key, settings.get(key).cloned().unwrap_or_else(|| json!([])))]);
            let pairs = crate::identity::pairs(Some(&folders), key);
            (words.iter().any(|w| w.trim() == "*"), pairs.is_empty())
        });
        let named = record.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let project = if let Some(p) = named {
            Some(p.to_owned())
        } else {
            let room = record.get("room").and_then(Value::as_str).map(str::trim).unwrap_or("");
            if room.is_empty() {
                return None;
            }
            let projects = cache.projects.get_or_insert_with(|| registered_projects(&self.global_dir));
            match projects {
                Ok(Some(p)) => project_key(room, p),
                Ok(None) => None,
                Err(_) if pairs_empty && !has_star => None,
                Err(_) => return None,
            }
        }?;
        let belongs = if let Some(hit) = cache.project_folders.get(&project) {
            hit.clone()?
        } else {
            let folders = cache.map_settings.get_or_insert_with(|| {
                crate::identity::MapSettings::from_pairs(&[(key, settings.get(key).cloned().unwrap_or_else(|| json!([])))])
            });
            let resolved = if let Some(folder) = crate::identity::pane_folder(&json!({"project": project}), Some(folders)) {
                Some(folder)
            } else {
                let projects = cache.projects.get_or_insert_with(|| registered_projects(&self.global_dir));
                let Ok(projects) = projects.as_ref() else { return None };
                let small = cache.small_folder.get_or_insert_with(|| {
                    super::settings::fleet_setting(settings, "seats.orca_pane_folder", &self.global_dir)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default()
                });
                let empty = Map::new();
                crate::identity::default_pane_folder(&project, projects.as_ref().unwrap_or(&empty), small)
            };
            cache.project_folders.insert(project, resolved.clone());
            resolved?
        };
        let real_belongs = cache
            .canonical
            .entry(belongs.clone())
            .or_insert_with(|| std::fs::canonicalize(&belongs).unwrap_or_else(|_| Path::new(&belongs).components().collect()))
            .clone();
        let real_stands = cache
            .canonical
            .entry(stands.to_owned())
            .or_insert_with(|| std::fs::canonicalize(stands).unwrap_or_else(|_| Path::new(stands).components().collect()))
            .clone();
        let _ = seat;
        (real_belongs != real_stands).then_some(belongs)
    }

    /// Fit the live pane of each seat of `runs` whose screen reads too narrow to read (`seats.orca_pane_min_cols`,
    /// [`crate::host::PaneHost::fit_pane`]): a window resizes a running pane it does not show to a few columns. What was
    /// done or stood in the way, a line a seat, when it is not what the pass before found: to fleetd's log too, since the
    /// pass's own reading is held in memory only until the next one.
    pub(super) fn fit_panes(&self, runs: &[(&str, &str, &str)]) -> Vec<String> {
        if runs.is_empty() { return Vec::new(); }
        let hs = TimedHostSettings {
            inner: DutyHostSettings { global: &self.global_dir, state_root: &self.state_root },
            pane_tail_ttl_s: self.timings.pane_tail_ttl_s,
            submit_settle_s: self.timings.submit_settle_s,
        };
        let Some(host) = crate::host::detect(&hs).ok().flatten().map(|(_, h)| h) else { return Vec::new() };
        let lines: Vec<String> = runs.iter().filter_map(|(seat, handle, _)| Some(host.fit_pane(handle)).filter(|said| !said.is_empty()).map(|said| format!("{seat}: {said}"))).collect();
        for line in &lines { eprintln!("fleet: pane fit: {line}"); }
        lines
    }
}

/// Pass-scoped cache for [`SeatsDuty::pane_belongs_elsewhere_pass`]: dropped when the pass ends.
#[derive(Default)]
pub(crate) struct FolderPassCache {
    settings: Option<Option<std::sync::Arc<Map<String, Value>>>>,
    projects: Option<Result<Option<Map<String, Value>>, String>>,
    folder_rules: Option<(bool, bool)>,
    map_settings: Option<crate::identity::MapSettings>,
    small_folder: Option<String>,
    project_folders: std::collections::BTreeMap<String, Option<String>>,
    canonical: std::collections::BTreeMap<String, PathBuf>,
}

fn key_dir_from_settings(global_dir: &Path, settings: &Map<String, Value>) -> Option<PathBuf> {
    let raw = match settings.get("seats.key_dir") {
        Some(Value::String(s)) if s.is_empty() => return None,
        Some(Value::String(s)) => s.as_str(),
        _ => "keys",
    };
    Some(if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { global_dir.join(raw) })
}

/// Where `seat`'s own key file is or would be (`harnesses.py` `_identity`, `seats.key_dir` default `keys`); None when the
/// setting is empty.
fn key_place(global_dir: &Path, settings: &Map<String, Value>, seat: &str) -> Option<PathBuf> {
    let dir = key_dir_from_settings(global_dir, settings)?;
    Some(dir.join(format!("{seat}.json")))
}

/// Only after the pane and its record both landed. A failed join is not a failed
/// launch: retrying the latter would open a second pane. Never use a local key for a remote start.
pub(super) fn join_started(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, start: &crate::recipe::Start) -> Option<String> {
    let join = duty.start_join.get()?;
    if super::observations::is_remote_node(record) { return None; }
    let attempt = || {
        if !matches!(record::archive_live(&duty.global_dir, seat), Ok((None, None))) {
            return Err("seat archive is active or unreadable".into());
        }
        let settings = start_settings_map(&duty.global_dir)?;
        let key = key_place(&duty.global_dir, &settings, seat).ok_or("no key directory")?;
        if start.env.get("FLEETD_KEY_FILE").map(Path::new) != Some(key.as_path()) { return Err("no matching launch key".into()); }
        join(seat, start, key.parent().ok_or("no key directory")?)
    };
    attempt().err().map(|why| format!("{seat} started, but its chat join failed: {why}"))
}

/// The launch runtime label pair `(agent_harness, backend)` shared by [`build_start`] and [`join_opened`].
fn runtime_backend<'a>(harness: &str, record: &'a Map<String, Value>) -> (&'a str, &'static str) {
    match harness {
        "claude-proxy" => ("claude", "proxy"),
        "claude" | "claude-native" => ("claude", "native"),
        _ => (record.get("cli").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("vendor-cli"), "vendor-cli"),
    }
}

/// A recovered window is already running. Reconstruct only its local identity, never
/// a recipe (which could mint another session) or a first turn.
pub(super) fn join_opened(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, session: Option<&str>, cwd: Option<&str>) -> Option<String> {
    duty.start_join.get()?;
    if super::observations::is_remote_node(record) { return None; }
    let (settings, mut env) = match start_settings_map(&duty.global_dir)
        .and_then(|settings| helper_claim_env(duty, seat, &settings).map(|env| (settings, env)))
    {
        Ok(pair) => pair,
        Err(why) => return Some(format!("{seat} started, but its chat join failed: {why}")),
    };
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    let (agent_h, backend) = runtime_backend(harness, record);
    env.insert("FLEET_SEAT_HARNESS".into(), harness.to_owned());
    env.insert("FLEET_AGENT_HARNESS".into(), agent_h.into());
    env.insert("FLEET_MODEL_BACKEND".into(), backend.into());
    let native_family = matches!(harness, "claude" | "claude-native")
        .then(|| settings.get("seats.native_family").and_then(Value::as_str))
        .flatten();
    if let Some(family) = record.get("family").and_then(Value::as_str).or(native_family).filter(|s| !s.is_empty()) {
        env.insert(crate::recipe::FAMILY_ENV.into(), family.to_owned());
    }
    if !claude_harness(record) {
        if let Some(model) = record.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            env.insert(start_env::MODEL_LABEL.into(), model.to_owned());
        }
    }
    if let Some(room) = record.get("room").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        env.insert("FLEET_CHAT_ROOM".into(), room.to_owned());
    }
    let cwd = cwd.filter(|s| !s.is_empty())
        .or_else(|| record.get("worktree").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or_default();
    join_started(duty, seat, record, &crate::recipe::Start {
        env, cwd: cwd.to_owned(), session: session.map(str::to_owned), ..Default::default()
    })
}

impl SeatsDuty {
    /// Where the streams of `seat`'s own browser sessions stand (crate::agentbrowser), or why its web page cannot be shown.
    pub fn browser_folders(&self, seat: &str) -> Result<Vec<std::path::PathBuf>, &'static str> {
        const NOT_YET: &str = "Its web page is not shown before its next start.";
        let record = self.register().get_map(seat).ok().flatten().ok_or("There is no such agent.")?;
        if self.guest_sessions(seat).is_some() || super::observations::is_remote_node(&record) { return Err("It runs on another computer, so its web page cannot be shown here."); }
        let settings = read_settings_map(&self.global_dir).unwrap_or_default();
        let word = match own_key_file(&self.global_dir, &settings, seat) { Ok(OwnKey::File(key)) => crate::agentbrowser::word(Path::new(&key)), _ => None };
        let named = record.get("agent_cmd").and_then(Value::as_str).and_then(|c| crate::devinstore::launch_env(c).remove("HOME"));
        let home = named.or_else(|| std::env::var("HOME").ok()).filter(|h| h.starts_with('/'));
        word.zip(home).and_then(|(word, home)| crate::agentbrowser::folders(Path::new(&home), &word)).ok_or(NOT_YET)
    }
}

/// The key words of a start's environment: FLEETD_KEY_FILE when the seat has a key file, and [`crate::recipe::KEY_PLACE_ENV`]
/// always, so a seat keyed after its start is found, and a shell of another seat never lends its own.
fn key_env(global_dir: &Path, settings: &Map<String, Value>, seat: &str) -> Result<Vec<(String, String)>, String> {
    let place = key_place(global_dir, settings, seat).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let mut words = vec![(crate::recipe::KEY_PLACE_ENV.to_owned(), place)];
    if let OwnKey::File(key) = own_key_file(global_dir, settings, seat)? { words.push(("FLEETD_KEY_FILE".to_owned(), key)); }
    Ok(words)
}

/// What stands at `seat`'s key place.
/// Custody invariant: metadata-only (`symlink_metadata`) — never reads, creates, mints, copies, chmods or relinks.
/// A path that cannot be read is an error, never "absent": only a missing file means the seat has no key file.
fn own_key_file(global_dir: &Path, settings: &Map<String, Value>, seat: &str) -> Result<OwnKey, String> {
    use std::os::unix::fs::MetadataExt;
    if !crate::record::valid_name(seat) { return Ok(OwnKey::Absent); }
    let Some(path) = key_place(global_dir, settings, seat) else { return Ok(OwnKey::NoDir) };
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(OwnKey::Absent),
        Err(e) => return Err(format!("{} unreadable ({e})", path.display())),
    };
    Ok(if meta.file_type().is_file() && meta.uid() == fleetd_infra::peer::effective_uid() { OwnKey::File(path.to_string_lossy().into_owned()) } else { OwnKey::Absent })
}

/// How a seat with no key file here gets one, or None when its key lives on another machine and this front keeps its public half.
/// The seat_keys check makes the key of a seat on this box; a seat on another node has its key made there (crate::keycheck).
fn key_wait(global_dir: &Path, settings: &Map<String, Value>, proc_root: &Path, seat: &str, record: &Map<String, Value>) -> Result<Option<String>, String> {
    let setting = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
    let Some(node) = crate::keycheck::other_node(seat, record, &setting, proc_root)? else {
        let within = format!("within {}", crate::keycheck::CHECK_EVERY);
        return Ok(Some(format!("The seat_keys check makes and enrols its key {within}; to make it now run `{}`", crate::keycheck::check_command(global_dir.parent().unwrap_or(global_dir)))));
    };
    let key_dir = settings.get("seats.key_dir").and_then(Value::as_str).unwrap_or("keys");
    if crate::keycheck::half_kept(&global_dir.join(key_dir), seat)? { return Ok(None); }
    Ok(Some(format!("Its record puts it on node {node}, so its key is made there: enrol that key's public half with {}", crate::keycheck::half_command(seat))))
}

pub(super) fn fab_home(fleet_home: &Path) -> PathBuf {
    #[cfg(test)]
    if let Some(home) = start_env::fixture_fab_home(fleet_home) { return home; }
    fleetd_infra::fabhome::composed(fleet_home)
}

/// Resolve `FLEETD_SOCK` from `state_root` (`front.py` `resolve`: pilot alias, shared alias, else `fleetd.sock`).
pub(super) fn socket_for(state_root: &Path, settings: &Map<String, Value>, seat: &str) -> String {
    let run = state_root.join("run");
    let pilot = run.join("fleetd-seat-pilot.sock");
    if setting_words(settings, "seats.front_pilots").iter().any(|p| p == seat) && pilot.symlink_metadata().is_ok() { return pilot.to_string_lossy().into_owned(); }
    let shared = run.join("fleetd-seat.sock");
    if shared.symlink_metadata().is_ok() { return shared.to_string_lossy().into_owned(); }
    run.join("fleetd.sock").to_string_lossy().into_owned()
}

/// One start's request: its flags and tail words, its verb, the launching shell's env as the caller sent it, whether the
/// start execs in that shell (`exec`: an in-place launch, so the shell's own lists are known and set, never prepended), and
/// whether it only prints (`dry`: a plan writes nothing, so a family that mints a session mints none for it).
pub(super) struct StartReq<'a> { pub(super) flags: &'a BTreeMap<&'a str, &'a str>, pub(super) tail: &'a [String], pub(super) mode: StartMode, pub(super) inherited: Option<&'a Map<String, Value>>, pub(super) exec: bool, pub(super) dry: bool,
    /// Whether a relaunch reads the session timers and the cut helpers its first turn names (duty/relaunch.rs
    /// `stopped_timers`, `cut_helpers`): not for an ask that only queues, whose start is built again when the queue fires.
    pub(super) timers: bool,
    /// Whether THIS start is the headless helper's own ([`launch_headless_helper_with_fab`]): it alone stamps
    /// [`start_env::HELPER_AGENT_ENV`]. Every other start sheds an inherited one, so the mark names the helper and
    /// nothing else (see the shed in [`build_start`]).
    pub(super) helper: bool,
    pub(super) restores: bool }

/// Whether `record` runs Claude Code (its harness `claude`, `claude-native` or `claude-proxy`; a record naming none is a
/// native Claude seat): every start, relaunch and home preparation asks this one reading.
pub fn claude_harness(record: &Map<String, Value>) -> bool {
    matches!(record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE), "claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)
}

/// The env word a claude start carries when its endpoint class's agent progress summaries are off: the name Claude
/// Code 2.1.353 reads (its log says "No progress summaries ... is set").
const PROGRESS_SUMMARIES_ENV: &str = "CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES";
/// Endpoint class -> agent progress summaries state (`"local"`: `"off"`, `"hosted"`: `"on"`).
const PROGRESS_SUMMARIES_BY_ENDPOINT: &[(&str, &str)] = &[("local", "off"), ("hosted", "on")];

/// The harness of a Claude seat whose record names no config home of its own, else None: the one test the start's home
/// refusal (`prepare_home`) and `fleet seat add`'s home default (duty/enrolment.rs) both ask, so an add never records a
/// seat its start refuses. Only a record that NAMES claude-native or claude-proxy is judged, as the start always has.
pub(super) fn homeless_claude(record: &Map<String, Value>) -> Option<&str> {
    let harness = record.get("harness").and_then(Value::as_str).filter(|h| matches!(*h, crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY))?;
    (!record.get("config_home").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())).then_some(harness)
}

pub(super) const ISOLATED_SEATS_KEY: &str = "seats.isolated_seats";

/// Refuse starting `seat` when stored `seats.isolated_seats` still names it (or is malformed/unreadable).
pub(super) fn isolated_seat_refusal(duty: &SeatsDuty, seat: &str, verb: &str) -> Result<(), String> {
    isolated_seat_no(duty, seat, verb)?.map_or(Ok(()), Err)
}

/// Ok(Some): stored `seats.isolated_seats` names `seat` (or holds an unreadable value); Err: `settings.json` did not read.
fn isolated_seat_no(duty: &SeatsDuty, seat: &str, verb: &str) -> Result<Option<String>, String> {
    let file = read_settings_cached(&duty.global_dir)
        .map_err(|why| format!("{verb}: REFUSED - {why}; no session was started"))?;
    let Some(raw) = file.get(ISOLATED_SEATS_KEY).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let words = match raw {
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or("must contain strings only"),
        other => fleetd_infra::settings_keyed::resolve_delta(&[], other)
            .ok_or("must be a list of seat names"),
    };
    let words = match words {
        Ok(words) => words,
        Err(why) => {
            return Ok(Some(format!(
                "{verb}: REFUSED - {ISOLATED_SEATS_KEY} holds an unreadable value ({why}), so {seat} will not start as the owner's user (per-OS-user isolation was removed in 0.1.12); `fleet settings revert {ISOLATED_SEATS_KEY} --because TEXT` ends it; no session was started"
            )));
        }
    };
    let listed = words
        .iter()
        .map(|w| w.trim())
        .any(|w| !w.is_empty() && (w == "*" || w.eq_ignore_ascii_case(seat)));
    Ok(listed.then(|| {
        format!(
            "{verb}: REFUSED - {seat} is still listed in {ISOLATED_SEATS_KEY} (per-OS-user isolation was removed in 0.1.12, so it will not start as the owner's user); `fleet settings revert {ISOLATED_SEATS_KEY} --because TEXT` ends it; no session was started"
        )
    }))
}

/// Enforce the paid-family money gate (`recipe::paid_refusal`) before any seat start side effects.
/// Reads settings fail-closed over shipped defaults (`start_settings_map`, including `seats.native_family`),
/// normalizing omitted or legacy `"claude"` harness to `CLAUDE_NATIVE` so native seats cannot skip the gate.
pub(super) fn paid_start_refusal(duty: &SeatsDuty, record: &Map<String, Value>, verb: &str) -> Result<(), String> {
    paid_no(duty, record, verb)?.map_or(Ok(()), Err)
}

/// Ok(Some): the paid gate says no; Err: it did not read.
fn paid_no(duty: &SeatsDuty, record: &Map<String, Value>, verb: &str) -> Result<Option<String>, String> {
    let settings_map = start_settings_map(&duty.global_dir)
        .map_err(|why| format!("{verb}: REFUSED - {why}; no session was started"))?;
    let mut rec = record.clone();
    if matches!(rec.get("harness").and_then(Value::as_str), None | Some("claude")) {
        rec.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
    }
    crate::recipe::paid_refusal(&settings_map, &rec, verb).map_err(|err| format!("{verb}: REFUSED - {err}; no session was started"))
}

fn is_agy_seat(record: &Map<String, Value>) -> bool {
    record.get("cli").and_then(Value::as_str) == Some("agy")
        || record.get("family").and_then(Value::as_str) == Some("gemini-agy")
        || record.get("provider").and_then(Value::as_str) == Some("antigravity")
        || record.get("agent_cmd").and_then(Value::as_str).is_some_and(|cmd| {
            cmd.split_whitespace().any(|w| Path::new(w).file_name().and_then(|n| n.to_str()) == Some("agy"))
        })
}

fn is_agy_3p_model(model: &str) -> bool {
    let m = model.trim();
    let bare = m
        .split_once('/')
        .filter(|(head, tail)| head.eq_ignore_ascii_case("antigravity") && !tail.is_empty())
        .map_or(m, |(_, tail)| tail)
        .to_ascii_lowercase();
    bare.starts_with("claude") || bare.starts_with("gpt") || bare.starts_with("o1") || bare.starts_with("o3") || bare.starts_with("o4")
}

fn expand_tilde_path(raw: &str, user_home: Option<&Path>) -> PathBuf {
    if let (Some(rest), Some(uh)) = (raw.strip_prefix("~/"), user_home) {
        return uh.join(rest);
    }
    PathBuf::from(raw)
}

fn agy_home_from_line(line: &str) -> Option<String> {
    if let Ok(toks) = crate::recipe::tokens(line) {
        for (word, _, _) in toks {
            if let Some(val) = word.strip_prefix("HOME=").filter(|v| !v.is_empty()) {
                return Some(val.to_owned());
            }
        }
    }
    line.split_whitespace().find_map(|w| w.strip_prefix("HOME=").filter(|v| !v.is_empty()).map(str::to_owned))
}

fn agy_pinned_account(duty: &SeatsDuty, record: &Map<String, Value>, settings: &Map<String, Value>) -> Option<String> {
    let user_home = duty.global_dir.parent().and_then(Path::parent);
    let raw_home = record
        .get("agent_cmd")
        .and_then(Value::as_str)
        .and_then(agy_home_from_line)
        .or_else(|| record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))?;
    let seat_home = expand_tilde_path(&raw_home, user_home);
    let seat_canon = std::fs::canonicalize(&seat_home).unwrap_or(seat_home);
    let entries = settings.get("autoswitch.agy_accounts").and_then(Value::as_array)?;
    for entry in entries.iter().filter_map(Value::as_str) {
        let Some((name, spec)) = entry.split_once('=') else { continue };
        let name = name.trim();
        if name.is_empty() { continue; }
        let Some(entry_home) = agy_home_from_line(spec) else { continue };
        let p = expand_tilde_path(&entry_home, user_home);
        let p_canon = std::fs::canonicalize(&p).unwrap_or(p);
        if p_canon == seat_canon {
            return Some(name.to_owned());
        }
    }
    None
}

pub(super) fn agy_3p_wall_refusal(
    duty: &SeatsDuty,
    seat: &str,
    record: &Map<String, Value>,
    model: Option<&str>,
    verb: &str,
) -> Result<(), String> {
    agy_3p_wall(duty, seat, record, model, verb)?.map_or(Ok(()), Err)
}

/// Ok(Some): the account is at a wall; Err: its meter did not read.
fn agy_3p_wall(
    duty: &SeatsDuty,
    seat: &str,
    record: &Map<String, Value>,
    model: Option<&str>,
    verb: &str,
) -> Result<Option<String>, String> {
    if !is_agy_seat(record) {
        return Ok(None);
    }
    let Some(chosen) = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or_else(|| record.get("model").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty()))
    else {
        return Ok(None);
    };
    if !is_agy_3p_model(chosen) {
        return Ok(None);
    }
    let Ok(settings) = start_settings_map(&duty.global_dir) else {
        return Ok(None);
    };
    let rec_name = settings
        .get("autoswitch.agy_usage_record")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("agy-usage.json");
    let path = duty.global_dir.join(".state").join(rec_name);
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(&path, 4 << 20, false) {
        Ok(got) => got,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "{verb}: REFUSED - {seat} 3p model {chosen} could not read agy usage meter {}: {err}; no session was started",
                path.display()
            ));
        }
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|err| {
        format!(
            "{verb}: REFUSED - {seat} 3p model {chosen} found malformed agy usage meter {}: {err}; no session was started",
            path.display()
        )
    })?;
    if doc["v"].as_u64() != Some(1) {
        return Ok(None);
    }
    let max_age = 1200.0;
    let weekly_floor = settings.get("autoswitch.agy_weekly_floor").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
    let now = crate::record::now_epoch();
    let pinned = agy_pinned_account(duty, record, &settings);

    for (bucket_id, wall_label, floor) in [
        ("3p-5h", "5-hour wall", 0.0),
        ("3p-weekly", "weekly wall", weekly_floor),
    ] {
        let Some(sub) = doc.get("buckets").and_then(|b| b.get(bucket_id)).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(rows) = sub.get("accounts").and_then(Value::as_array) else {
            continue;
        };
        let active_id = sub["active_account_id"].as_str().or_else(|| doc["active_account_id"].as_str());
        let row = pinned
            .as_deref()
            .and_then(|name| rows.iter().find(|r| r["name"].as_str() == Some(name)))
            .or_else(|| active_id.and_then(|id| rows.iter().find(|r| r["account_id"].as_str() == Some(id))))
            .or_else(|| rows.iter().find(|r| r["ambient"].as_bool() == Some(true)))
            .or_else(|| (rows.len() == 1).then(|| &rows[0]));
        let Some(row) = row else {
            continue;
        };
        let read_at = row["read_at"].as_f64().or_else(|| sub["at"].as_f64()).or_else(|| doc["at"].as_f64());
        if read_at.is_none_or(|t| !t.is_finite() || (now - t) > max_age) {
            continue;
        }
        let resets_at = row["resets_at"].as_f64().filter(|t| t.is_finite());
        if resets_at.is_some_and(|t| t <= now) {
            continue;
        }
        let Some(rem) = row["remaining"].as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f)) else {
            continue;
        };
        if rem <= floor + 1e-6 {
            let acct = row["name"].as_str().unwrap_or("unknown");
            let reset_note = resets_at
                .map(|t| format!("; resets in {}m", ((t - now).max(0.0) / 60.0).ceil() as i64))
                .unwrap_or_default();
            return Ok(Some(format!(
                "{verb}: REFUSED - {seat} 3p model {chosen} hit the {wall_label} on agy account {acct} ({bucket_id} {:.1}% left{reset_note}); no session was started",
                rem * 100.0
            )));
        }
    }
    Ok(None)
}

/// The seat record field a start leaves once it is let through (no proof that it ran: that is [`crate::rehome::RAN_FIELD`]) when its account is not plainly the seat's own or a shared one: `{home, account, at,
/// said}` (the account as its `m-` measured key, never an address), and `by` when the owner himself started it there.
const START_ACCOUNT: &str = "start_account";
/// The switch of [`account_at_start`]; an off with a date is `fleet settings set KEY false --until TIME --because TEXT`.
const START_ACCOUNT_KEY: &str = "seats.start_account_check";

/// Who asks a start, for [`account_at_start`]: the owner by the name he asked with; fleet bringing back what already ran (a pane
/// host's restore, the boot pass, a wake after a drain or a wall, the end of an ask whose stop is done); a relaunch, whose seat
/// may run now; or anybody else, whose start is a fresh one.
#[derive(Clone, Copy)]
pub(super) enum StartAsker<'a> { Owner(&'a str), Restore, Relaunch, Fresh }

impl<'a> StartAsker<'a> {
    pub(super) fn of(duty: &SeatsDuty, call: &'a Call<'_>) -> StartAsker<'a> {
        match call.caller_text("name") {
            Some(who) if super::relaunch::is_the_owner(duty, who) => StartAsker::Owner(who),
            Some(crate::waketick::SENDER | crate::walldoor::BY) => StartAsker::Restore,
            _ => StartAsker::Fresh,
        }
    }
}

/// Whether `seat`'s own process runs on `home` now. One whose home does not read proves nothing. What it finds is stamped on
/// the record (unless `dry`), so the start after this process's stop still knows where it ran.
fn runs_on(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, home: &str, dry: bool) -> bool {
    let census = duty.walk_census();
    let runs = crate::health_read::own_row(record, &census, seat).and_then(|row| row.home.clone()).is_some_and(|on| crate::rehome::same_dir(Path::new(&on), Path::new(home)));
    if runs && !dry {
        if let Err(err) = crate::wake::rebind::refresh_process(&duty.register(), seat, &census, &duty.proc_root) { eprintln!("fleet: {seat}: its record did not take where it runs: {err}"); }
    }
    runs
}

/// Where a Claude Code agent of a project with an account of its own stands: there; on a home somebody chose for it, which stays
/// his word; or, recorded before the project had its account, on the fleet home, on the fleet home's login, on another account the
/// owner shares with every project, or on the empty folder its own add made, which it leaves at its next start. Unclear: another
/// project has the name its record says, so its start is held.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stands { There, Chosen, Leaves, Unclear }

/// [`Stands`] of `seat`, whose project's account folder is `own`.
fn stands(global: &Path, seat: &str, record: &Map<String, Value>, own: &Path, settings: &Map<String, Value>) -> Stands {
    use crate::rehome::{account_of, fleet_home, same_dir};
    let Some(home) = record.get("config_home").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()).map(Path::new) else { return Stands::Leaves };
    if same_dir(home, own) { return Stands::There; }
    let fleet = fleet_home(settings.get("accounts.fleet_home_path"), global);
    let shared = match account_of(home) {
        None => same_dir(home, &global.join("seats").join(seat).join("claude")),
        Some(login) => fleet.as_deref().and_then(account_of).as_deref() == Some(login.as_str())
            || (account_of(own).as_deref() != Some(login.as_str()) && crate::accountpage::Closed::of(|key| settings.get(key).cloned()).is_ok_and(|rule| rule.shared(&login))),
    };
    if shared || fleet.as_deref().is_some_and(|f| same_dir(f, home)) { Stands::Leaves } else { Stands::Chosen }
}

/// The home of the account this Fleet is signed in on, as its settings name it.
pub fn signed_in_home(global: &Path) -> Result<Option<PathBuf>, String> {
    Ok(crate::rehome::fleet_home(start_settings_map(global)?.get("accounts.fleet_home_path"), global))
}

/// The Claude Code agents of the project at `path` that do not stand on its account folder `own`, and what each does at its next start.
pub fn off_own_account(state_root: &Path, global: &Path, path: &str, own: &Path) -> Result<Vec<(String, Stands)>, String> {
    let settings = start_settings_map(global).map_err(|why| why.to_string())?;
    let register = crate::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.to_path_buf());
    let meant = crate::ownaccount::meant(global, path);
    Ok(register.members_map().map_err(|err| err.to_string())?.into_iter().filter(|(_, record)| super::rehome::spends_home_login(record))
        .filter_map(|(seat, record)| {
            let alone = record.get("project").and_then(Value::as_str).and_then(&meant)?;
            let at = if alone { stands(global, &seat, &record, own, &settings) } else { Stands::Unclear };
            (at != Stands::There).then_some((seat, at))
        }).collect())
}

/// A PROJECT WITH AN ACCOUNT OF ITS OWN ([`crate::ownaccount`]): its agents start on that account's folder, whoever asks. An
/// account that does not read, a folder that is gone or leads to the fleet home, a key that does not read: the start is held with
/// one sentence, and nothing falls back to the shared account. An agent that [`Stands::Leaves`] is moved here and begins a new
/// conversation: no conversation is copied between that account and another ([`super::rehome::left_session`]).
/// -> None: no such project, or [`Stands::Chosen`] (the ordinary question follows); Some: it starts on its project's account,
/// with what the start should say.
fn own_account_at_start(duty: &SeatsDuty, seat: &str, record: &mut Map<String, Value>, verb: &str, dry: bool) -> Result<Option<Option<String>>, String> {
    use crate::rehome::{fleet_home, same_dir, HOMED_FIELD, PIN_FIELD};
    if !super::rehome::spends_home_login(record) { return Ok(None); }
    let held = |why: String| format!("{verb}: REFUSED - {seat}: {why}; no session was started");
    let Some(own) = crate::ownaccount::of(&duty.global_dir, record.get("project").and_then(Value::as_str).unwrap_or_default()).map_err(held)? else { return Ok(None) };
    let project = &own.project;
    let settings = start_settings_map(&duty.global_dir).map_err(|why| held(why.to_string()))?;
    let at = stands(&duty.global_dir, seat, record, &own.home, &settings);
    if at == Stands::Chosen { return Ok(None); }
    let door = if own.key.is_some() { "--api-key" } else { "--sign-in" };
    if !own.home.is_dir() {
        return Err(held(format!("project {project} has an account of its own, and its folder {} is gone: `fleet projects account {project} {door} --apply` makes it again", own.home.display())));
    }
    if fleet_home(settings.get("accounts.fleet_home_path"), &duty.global_dir).is_some_and(|f| same_dir(&f, &own.home)) {
        return Err(held(format!("project {project} has an account of its own, and its folder {} leads to the account this Fleet is signed in on: `fleet projects account {project}` says what stands", own.home.display())));
    }
    if let Some(key) = &own.key {
        let reads = duty.secret_reads.as_ref().map_or_else(|| Err("no reader of it is bound here".to_owned()), |read| read(key));
        reads.map_err(|why| held(format!("project {project} runs on an API key of its own, and the key does not read ({why}): `fleet projects account {project} --api-key --apply` takes it again")))?;
        if !dry { crate::ownaccount::keep_helper(&own).map_err(held)?; }
    }
    if at == Stands::There {
        if record.contains_key(START_ACCOUNT) && !dry { note_account(duty, seat, record, None); }
        return Ok(Some(None));
    }
    let was = record.get("config_home").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()).map(str::to_owned);
    let target = own.home.to_string_lossy().into_owned();
    let mut moved = record.clone();
    for gone in [PIN_FIELD, START_ACCOUNT, "rehomed_from"] { moved.remove(gone); }
    moved.insert("config_home".into(), json!(target));
    moved.insert(HOMED_FIELD.into(), crate::rehome::homed_mark(&target, record::now_epoch(), "fleet projects account"));
    if let Some(was) = &was { moved.insert(super::rehome::LEFT.into(), json!(was)); }
    // The yes an operator gave the old home for this folder, or the trust that home holds for it, goes along.
    if let Some(wt) = record.get("worktree").and_then(Value::as_str).filter(|w| Path::new(w).is_absolute()) {
        use crate::home::{minted_cwd, start_trust, StartTrust};
        let trusted = was.as_deref().is_some_and(|was| matches!(start_trust(Path::new(was), Path::new(wt), minted_cwd(record).as_deref()), Ok(StartTrust::Held | StartTrust::Owed)));
        if trusted { moved.insert("minted_home".into(), crate::home::approval_stamp(&target, wt)); }
    }
    let begins = super::rehome::left_session(&moved).map(|(sid, _)| format!(", in a new conversation; session {sid} stays where it is")).unwrap_or_default();
    let said = format!("{seat} starts on the account of its own project {project} ({target}), no longer on {}{begins}", was.as_deref().unwrap_or("no home at all"));
    if !dry {
        const FIELDS: [&str; 7] = ["config_home", HOMED_FIELD, PIN_FIELD, START_ACCOUNT, "minted_home", "rehomed_from", super::rehome::LEFT];
        duty.register().update_map(seat, |map| {
            for field in FIELDS { match moved.get(field) { Some(v) => { map.insert(field.into(), v.clone()); } None => { map.remove(field); } } }
            true
        }).map_err(|err| held(format!("project {project} has an account of its own, and the seat's record did not take it ({err})")))?;
        crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &said);
    }
    *record = moved;
    Ok(Some(Some(said)))
}

/// WHOSE ACCOUNT A START SPENDS, asked beside the paid gate by every door that starts a seat. A native Claude seat of this
/// host starts on its own project's account or a shared one ([`crate::accountpage::Closed::start_on`]); on anybody else's it is
/// refused before any side effect, unless the owner himself asks. ONLY A FRESH START IS REFUSED: a restore, and the relaunch of
/// a seat that runs on that home and account now, bring back what somebody already decided, and nobody may be there to ask
/// again, so they go on. A restore goes by what really RAN ([`crate::rehome::ran_on`]), never by a start that was only let through. An account whose project does not read never strands a seat either. Each of these leaves its line on
/// the record. A proxy or vendor seat spends no login of its home, and a node seat's home is
/// read on its own node. -> what the start should say, or the refusal. A `dry` ask writes nothing.
///
/// THE INCIDENT: a revived seat's old record still named a sibling project's Team home, the start asked only
/// whether it was paid, and the seat ran there until that account's weekly wall.
pub(super) fn account_at_start(duty: &SeatsDuty, seat: &str, record: &mut Map<String, Value>, verb: &str, asker: StartAsker<'_>, dry: bool) -> Result<Option<String>, String> {
    use crate::accountpage::{Closed, StartOn};
    use crate::rehome::Ran;
    if let Some(said) = own_account_at_start(duty, seat, record, verb, dry)? { return Ok(said); }
    if !claude_harness(record) || record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY)
        || crate::census::remote_node(&Value::Object(record.clone())).is_some() { return Ok(None); }
    let Some(home) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.trim().is_empty()).map(str::to_owned) else { return Ok(None) };
    let settings = start_settings_map(&duty.global_dir).map_err(|why| format!("{verb}: REFUSED - {why}; no session was started"))?;
    if settings.get(START_ACCOUNT_KEY) == Some(&Value::Bool(false)) { return Ok(None); }
    let account = crate::rehome::account_of(Path::new(&home));
    let project = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
    let whose = match (Closed::of(|key| settings.get(key).cloned()), &account) {
        (Err(why), _) => StartOn::NotKnown(why.trim_end_matches("; nothing copied").to_owned()),
        (Ok(rule), _) if rule.names_nobody() => StartOn::Open,
        (Ok(_), None) => StartOn::NotKnown(format!("the account its home {home} is on does not read")),
        (Ok(rule), Some(account)) => rule.start_on(project, account),
    };
    let key = account.as_deref().map(crate::rehome::measured_key);
    let left = record.get(START_ACCOUNT).cloned();
    let same = |field: &str, now: Option<&str>| left.as_ref().and_then(|l| l.get(field)).and_then(Value::as_str) == now;
    let here = same("home", Some(&home)) && same("account", key.as_deref());
    let ran = key.as_deref().and_then(|key| crate::rehome::ran_on(record, Path::new(&home), key));
    // The seat ran on this home under another login: that is not this account.
    let relogged = ran == Some(Ran::OtherAccount);
    // Where no list is set by hand, the only words are those of projects with an account of their own, which say nothing of anybody else's.
    let unset = || crate::duty::settings::read_settings_file(&duty.global_dir).is_ok_and(|raw| Closed::of(|key| raw.get(key).cloned()).is_ok_and(|rule| rule.names_nobody()));
    let whose = if matches!(whose, StartOn::NotKnown(_)) && unset() { StartOn::Open } else { whose };
    let (said, by) = match whose {
        StartOn::Open => {
            if left.is_some() && !dry { note_account(duty, seat, record, None); }
            return Ok(None);
        }
        StartOn::NotKnown(why) => (format!("whose account {seat} starts on is not known ({why}); it starts as before"), None),
        StartOn::Foreign(whose) => {
            let because = match asker {
                StartAsker::Owner(who) => Some(format!("the owner ({who}) started it there himself")),
                StartAsker::Restore if ran == Some(Ran::Here) => Some("this brings back what already ran there".to_owned()),
                StartAsker::Restore if ran == Some(Ran::AccountNotKnown) => Some("this brings back what already ran there, on an account that did not read as it started".to_owned()),
                StartAsker::Relaunch if !relogged && runs_on(duty, seat, record, &home, dry) => Some("it runs there now and this restarts it".to_owned()),
                _ => None,
            };
            let Some(because) = because else {
                let fleet = crate::rehome::fleet_home(settings.get("accounts.fleet_home_path"), &duty.global_dir);
                let cure = if fleet.as_deref().is_some_and(|f| crate::rehome::same_dir(f, Path::new(&home))) {
                    "`fleet seat account-select ACCOUNT` puts the fleet home's host on a shared one".to_owned()
                } else {
                    format!("`fleet seat rehome {seat} --config-home {}` moves it to the fleet home", fleet.map_or_else(|| "DIR".into(), |f| crate::recipe::quote(&f.to_string_lossy())))
                };
                return Err(format!("{verb}: REFUSED - {seat}'s home {home} is on {whose}, and the seat's own project is {}: {cure}; no session was started", project.unwrap_or("not recorded")));
            };
            let by = match asker {
                StartAsker::Owner(who) => Some(who.to_owned()),
                _ if here => left.as_ref().and_then(|l| l.get("by")).and_then(Value::as_str).map(str::to_owned),
                _ => None,
            };
            (format!("{seat} starts on {whose}, not its own project's or a shared one: {because}"), by)
        }
    };
    if !dry && (matches!(asker, StartAsker::Owner(_)) || !here || !same("said", Some(&said))) {
        let mut left = json!({"home": home, "account": key, "at": record::now_epoch(), "said": said});
        if let Some(by) = by { left["by"] = json!(by); }
        note_account(duty, seat, record, Some(left));
        crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &said);
    }
    Ok(Some(said))
}

/// [`START_ACCOUNT`] written on (None: taken off) the seat's own record and the copy this start reads. A record that does not
/// take it is said to fleetd's log and holds no start.
fn note_account(duty: &SeatsDuty, seat: &str, record: &mut Map<String, Value>, left: Option<Value>) {
    let put = |map: &mut Map<String, Value>| match &left { Some(v) => { map.insert(START_ACCOUNT.into(), v.clone()); } None => { map.remove(START_ACCOUNT); } };
    put(record);
    if let Err(err) = duty.register().update_map(seat, |map| { put(map); true }) { eprintln!("fleet: {seat}: its record did not take {START_ACCOUNT}: {err}"); }
}

fn note_test(duty: &SeatsDuty, seat: &str, mark: Option<&Value>, said: &mut Vec<String>) {
    let Some(mark) = mark else { return };
    if let Err(err) = duty.register().update_map(seat, |m| { m.insert("test".into(), mark.clone()); true }) {
        said.push(format!("{seat}: its record did not take the test mark: {err}"));
    }
}

/// What the pane host of `record`'s seat answers for a status plugin. A host that does not resolve answers none: the start
/// itself says what is wrong with it.
fn status_plugin(duty: &SeatsDuty, record: &Map<String, Value>) -> Option<&'static str> {
    let user_home = duty.global_dir.parent()?.parent()?;
    resolve_host(duty, record.get("pane_host").and_then(Value::as_str), "start").ok()?.status_plugin(user_home)
}

pub struct SeatEffort {
    pub said: fleetd_infra::role_traits::Said,
    pub pass_flag: bool,
}

pub fn resolve_seat_effort(
    global_dir: &Path,
    seat: &str,
    record: &Map<String, Value>,
    settings_map: &Map<String, Value>,
    fallback_role: Option<&str>,
) -> SeatEffort {
    use fleetd_infra::role_traits::{Said, Traits, EFFORT, KEY};
    if let Ok(seat_dir) = crate::record::seat_dir(&global_dir.join("seats"), seat) {
        if let Ok(flags) = launch_flags::resolve(settings_map, seat, &seat_dir.display().to_string()) {
            let words: Vec<String> = flags.into_iter().map(|f| f.word).collect();
            if let Some(level) = start_args::effort_word(&words) {
                return SeatEffort {
                    said: Said { value: level.to_lowercase(), why: "seat.launch_flags".into() },
                    pass_flag: false,
                };
            }
        }
    }
    let adopted: Vec<String> = record.get("launch_args").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    if let Some(level) = start_args::effort_word(&adopted) {
        return SeatEffort {
            said: Said { value: level.to_lowercase(), why: "its own record (launch_args)".into() },
            pass_flag: false,
        };
    }
    if let Some(level) = record.get("effort").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return SeatEffort {
            said: Said { value: level.to_lowercase(), why: "its own record".into() },
            pass_flag: true,
        };
    }
    if let Some(level) = crate::recipe::adopted_env(record)
        .get("CLAUDE_CODE_EFFORT_LEVEL")
        .map(|v| v.trim())
        .filter(|s| !s.is_empty())
    {
        return SeatEffort {
            said: Said { value: level.to_lowercase(), why: "its own record (launch_env)".into() },
            pass_flag: false,
        };
    }
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    let native_family = matches!(harness, "claude" | "claude-native")
        .then(|| settings_map.get("seats.native_family").and_then(Value::as_str).unwrap_or("claude"));
    let family = record.get("family").and_then(Value::as_str).or(native_family).filter(|s| !s.is_empty());
    if let Some(level) = crate::recipe::family_env(&setting_words(settings_map, crate::recipe::SEAT_ENV_KEY), family, Some(seat))
        .get("CLAUDE_CODE_EFFORT_LEVEL")
        .map(|v| v.trim())
        .filter(|s| !s.is_empty())
    {
        return SeatEffort {
            said: Said { value: level.to_lowercase(), why: "seat.env".into() },
            pass_flag: false,
        };
    }
    let rows = setting_words(settings_map, KEY);
    let role = crate::keycheck::role_word(record).or_else(|| fallback_role.map(str::to_owned));
    let said = Traits::new(&rows, seat, role.as_deref()).get(EFFORT);
    SeatEffort { said, pass_flag: true }
}

pub(super) fn seat_effort(
    duty: &SeatsDuty,
    seat: &str,
    record: &Map<String, Value>,
    settings_map: &Map<String, Value>,
) -> SeatEffort {
    let fallback = crate::keycheck::role_word(record).is_none().then(|| start_role(duty, seat, record)).flatten();
    resolve_seat_effort(&duty.global_dir, seat, record, settings_map, fallback.as_deref())
}

fn start_effort(
    duty: &SeatsDuty,
    seat: &str,
    record: &Map<String, Value>,
    settings_map: &Map<String, Value>,
    caller: Option<&str>,
    tail: &[String],
) -> Result<(Option<String>, bool), String> {
    let tail_level = start_args::effort_word(tail);
    if let Some(raw) = caller {
        let level = raw.trim().to_lowercase();
        if !fleetd_infra::role_traits::valid_effort(&level) {
            return Err(format!(
                "{seat}: --effort {} is none of {}",
                crate::pytext::py_repr(raw),
                fleetd_infra::role_traits::EFFORT_LEVELS.join(", ")
            ));
        }
        if let Some(other) = tail_level {
            if !other.eq_ignore_ascii_case(&level) {
                return Err(format!("{seat}: --effort {level} disagrees with passthrough --effort {other}; pass one"));
            }
            return Ok((None, false));
        }
        return Ok((Some(level), true));
    }
    if tail_level.is_some() {
        return Ok((None, false));
    }
    let eff = seat_effort(duty, seat, record, settings_map);
    Ok((eff.pass_flag.then_some(eff.said.value).filter(|s| !s.is_empty()), false))
}

pub(super) fn build_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, req: StartReq<'_>) -> Result<(crate::recipe::Start, bool), String> {
    let (flags, tail, mode, inherited) = (req.flags, req.tail, req.mode, req.inherited);
    if !req.dry {
        isolated_seat_refusal(duty, seat, "fleet seat start")?;
        paid_start_refusal(duty, record, "fleet seat start")?;
        agy_3p_wall_refusal(duty, seat, record, flags.get("--model").copied(), "fleet seat start")?;
    }
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    let is_claude = claude_harness(record);
    // A vendor line's {repo} with none recorded is the folder this start runs in, at every start (bash 5.3 ends `cd ''`).
    let mut placed = record.clone();
    if !is_claude && !placed.get("repo").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        placed.insert("repo".into(), json!(cwd.to_string_lossy()));
    }
    let filled = catalog_record_for(duty, seat, &placed, flags.get("--model").copied(), req.helper)?;
    // The release this start runs is resolved now, from the record's own program (start_release), never pinned by it.
    let (filled, _) = start_release(duty, &filled);
    let record = &filled;
    let session = resume_session(seat, record, flags, mode, is_claude, req.restores)?;
    // The conversation it had on the account it left is not opened on its project's own: a new one begins, and its first turn
    // names the old.
    let left = super::rehome::left_session(record);
    let session = session.filter(|s| left.as_ref().is_none_or(|(sid, _)| sid != s));
    let fresh_resume = req.restores && mode == StartMode::Resume && session.is_none();
    let minted = if req.dry || session.is_some() || (mode == StartMode::Resume && !fresh_resume) { None }
        else if is_claude {
            let adopted = record.get("launch_args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned);
            let words: Vec<String> = adopted.chain(tail.iter().cloned()).collect();
            (prints(record, flags) && !req.helper).then(crate::fold::uuid4).filter(|id| passthrough_resume(seat, Some(id), &words, false).is_ok())
        }
        else { mint_session(seat, record)? };
    let session = minted.clone().or(session);
    // A seat whose launcher resumes its own session file needs no resume words: its recorded line IS the resume.
    let launcher_owned = !is_claude && crate::recipe::program_row(record).is_some_and(|f| f.own_session.is_some());
    let vendor_resume = match (&session, is_claude) {
        (Some(_), false) if launcher_owned => None,
        // Where the turn is one run with no terminal, a CLI may name the session in that run's own words.
        (Some(_), false) if printed_resume(record, flags).is_some() => None,
        (Some(sess), false) => match crate::recipe::resume_port(record).and_then(|p| p.resume_argv) {
            Some(tpl) => Some(tpl.replace("{session}", &crate::recipe::quote(sess))),
            None => return Err(format!("{seat}: the vendor CLI has no native resume contract on its record, so it cannot resume session {sess}; `fleet seat spawn {seat}` starts a fresh one. No session was started")),
        },
        _ => None,
    };
    // One session per start, a minted one too: a caller's own session word beside the id fleet chose refuses unless
    // it names the same id (passthrough_resume's rule for the claude words; `--session` is a vendor word).
    if minted.is_some() { passthrough_resume(seat, session.as_deref(), tail, true)?; }
    let mut settings_map = start_settings_map(&duty.global_dir)?;
    // The seat's memory profile, over the keys its start hands on (the carry's share); seat.env still wins below.
    let profile = crate::profiles::used(|k| settings_map.get(k)).then(|| {
        let named = crate::profiles::Named::of(&duty.global_dir, seat, record, settings_map.get("seats.native_family").and_then(Value::as_str));
        let window = crate::profiles::value(|k| settings_map.get(k), named.who(), crate::recipe::SEAT_WINDOWS_KEY).and_then(|(_, v)| v.parse::<i64>().ok());
        (crate::profiles::over(|k| settings_map.get(k), named.who()), window)
    });
    let profile_window = profile.as_ref().and_then(|(_, window)| *window);
    settings_map.extend(profile.into_iter().flat_map(|(over, _)| over));
    let settings_map = settings_map;
    let seat_dir = crate::record::seat_dir(&duty.global_dir.join("seats"), seat).map_err(|e| e.to_string())?;
    let launch = launch_flags::resolve(&settings_map, seat, &seat_dir.display().to_string())?;
    let launch_words: Vec<String> = launch.iter().map(|f| f.word.clone()).collect();
    // A flag whose value is a shell line splices its words quoted, as the resume words are.
    let launch_shell = launch_words.iter().map(|w| crate::recipe::quote(w)).collect::<Vec<_>>().join(" ");
    let folder = start_folder(&duty.global_dir, seat, record, &settings_map)?;
    // A vendor line that runs as `sh -c LINE` takes every later word inside LINE: one after it is the shell's $0.
    let shell_line = !is_claude && record.get("agent_cmd").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    // One name for the pane and for the session in it.
    let title = pane_title(seat, record, &duty.global_dir, &settings_map);
    let (mut mode_said, mut own_rules) = (None, false);
    let mut dont_ask_turn = false;
    let mut argv = if is_claude {
        let exe = record.get("claude_exe").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| settings_map.get("seats.claude_exe").and_then(Value::as_str).filter(|s| !s.is_empty())).unwrap_or("claude").to_owned();
        let mut adopted: Vec<String> = record.get("launch_args").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
        // The home of a seat on another node is not readable by the front directly.
        let home = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty() && !super::observations::is_remote_node(record)).map(Path::new);
        let role = crate::keycheck::role_word(record).or_else(|| start_role(duty, seat, record));
        let mode = start_permission::resolve(seat, record, role.as_deref(), &settings_map, home, &mut adopted, tail)?;
        mode_said = mode.said;
        let permission = mode.permission;
        dont_ask_turn = permission == fleetd_infra::startmode::DONT_ASK;
        let chosen = start_args::chosen_model(flags.get("--model").copied(), record, &settings_map);
        // The seat's launch_flags ride ahead of the caller's own words, which still come last.
        let begins = minted.iter().flat_map(|id| ["--session-id".to_owned(), id.clone()]);
        let extra: Vec<String> = begins.chain(launch_words.iter().cloned()).chain(tail.iter().cloned()).collect();
        let (effort, replace_effort) = start_effort(duty, seat, record, &settings_map, flags.get("--effort").copied(), &extra)?;
        let resume = passthrough_resume(seat, session.as_deref().filter(|_| minted.is_none()), tail, false)?;
        // `claude --resume` finds a session by its plain transcript alone, so one a cold-file cleaner packed is put back
        // first; the packed copy stays, so nothing is lost when the start then fails.
        if let (false, Some(home), Some(sess)) = (req.dry, record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()), session.as_deref()) {
            fleetd_infra::transcript::restore(home, sess)
                .map_err(|why| format!("{seat}: the packed transcript of session {sess} could not be put back ({why}), and Claude Code cannot resume it packed. No session was started"))?;
        }
        own_rules = mode.allowed.is_some() && start_args::own_rules(&adopted, &extra);
        let allowed = mode.allowed.unwrap_or_default();
        start_args::claude_args(start_args::Args { exe, adopted, permission, allowed, chosen, effort, replace_effort, name: title.clone(), resume, extra })
    } else if let Some(cmd) = record.get("agent_cmd").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        // A `sh -c LINE` takes every later word inside LINE: the resume words, any explicit --model not already in
        // `agent_cmd`, and the seat's launch_flags splice in after the program word, each flag shell-quoted.
        let carried: Vec<String> = [cmd.to_owned()].into_iter().chain(launch_words.iter().cloned()).collect();
        let more = vendor_args(&settings_map, record, &carried)?.iter().map(|w| crate::recipe::quote(w)).collect::<Vec<_>>().join(" ");
        let mut spliced = vendor_resume.clone().unwrap_or_default();
        if let Some(m) = flags.get("--model").copied().map(str::trim).filter(|m| !m.is_empty()) {
            let model_file_cli = record.get("cli").and_then(Value::as_str) == Some("opencode");
            let has_model_flag = crate::recipe::tokens(cmd)
                .is_ok_and(|toks| toks.iter().any(|(w, _, _)| w == "--model" || w.starts_with("--model=")));
            if !model_file_cli && !has_model_flag {
                if !spliced.is_empty() { spliced.push(' '); }
                spliced.push_str("--model ");
                spliced.push_str(&crate::recipe::quote(m));
            }
        }
        if !launch_shell.is_empty() {
            if !spliced.is_empty() { spliced.push(' '); }
            spliced.push_str(&launch_shell);
        }
        let cli_word = record.get("cli").and_then(Value::as_str).or_else(|| crate::recipe::program_row(record).and_then(|f| f.cli));
        let mut line = if spliced.is_empty() { cmd.to_owned() } else { with_resume(cmd, cli_word, &spliced) };
        // Last, so it stands first beside the program; a start with no `seats.vendor_cli_args` word keeps its line.
        if !more.is_empty() {
            line = beside_program(&line, program_word(record), &more, true).unwrap_or_else(|| format!("{line} {more}"));
        }
        vec!["/bin/sh".to_owned(), "-c".to_owned(), line]
    } else {
        let cli = record.get("cli").and_then(Value::as_str).unwrap_or("claude");
        let resume_words = match &vendor_resume { Some(words) => crate::recipe::split_words(words)?, None => Vec::new() };
        let model_words: Vec<String> = match flags.get("--model").copied().map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) if cli != "opencode"
                && !launch_words.iter().chain(tail.iter()).any(|w| w == "--model" || w.starts_with("--model=")) =>
            {
                vec!["--model".to_owned(), m.to_owned()]
            }
            _ => Vec::new(),
        };
        let carried: Vec<String> = launch_words.iter().chain(tail.iter()).cloned().collect();
        std::iter::once(cli.to_owned()).chain(vendor_args(&settings_map, record, &carried)?).chain(resume_words).chain(model_words).chain(launch_words.iter().cloned()).chain(tail.iter().cloned()).collect()
    };
    if is_claude {
        let rsettings = DutyRecipeSettings { global: &duty.global_dir };
        crate::recipe::named_model_guard(&rsettings, record, &argv, &[]).map_err(|e| e.to_string())?;
    }
    let reopened = !is_claude && !launcher_owned && session.is_some() && minted.is_none();
    let goes_on = session.as_deref().filter(|_| minted.is_none());
    let begins = (mode == StartMode::Relaunch && !launcher_owned && !reopened && (!is_claude || goes_on.is_none())) || (left.is_some() && goes_on.is_none()) || fresh_resume;
    let turn_mode = if begins && mode != StartMode::Launch { StartMode::Spawn } else { mode };
    let open_rows = duty.open_rows.get().cloned();
    // A start of a Claude Code seat that resumes a session names the timers and watches its last process held
    // (duty/relaunch.rs `stopped_timers`).
    let resumes = mode == StartMode::Relaunch || goes_on.is_some();
    let timers = if req.timers && resumes && is_claude { goes_on.and_then(|s| super::relaunch::stopped_timers(record, s, Some((&duty.state_root.join("seats").join(format!("{seat}.relaunch.timers")), req.dry)))) } else { None };
    // A start that resumes a session names the helpers its last process cut, with the calls that continue each
    // (crate::helperdoor); a `--fresh` relaunch opens another conversation, so its list is that of the session it leaves.
    let helpers = if req.timers && resumes { super::relaunch::cut_helpers(duty, seat, record, goes_on) } else { None };
    let timers = match (timers, &helpers) { (Some(t), Some(h)) => Some(format!("{h}\n\n{t}")), (t, h) => h.clone().or(t) };
    let (first_turn, ride) = first_turn_of(&waiting_words(&duty.waiting_asks.get().and_then(|asks| asks(seat).ok()).unwrap_or_default()), &duty.global_dir, seat, harness, record, flags, turn_mode, &settings_map, &|s| standing_card(duty.grants_card.as_ref(), &duty.global_dir, &settings_map, s), open_rows.as_ref(), timers.as_deref(), cwd)?;
    // A family whose argv carries no first turn has it typed into its new pane (TurnRide::Typed); it never rides argv too.
    let (mut first_turn, mut typed_turn) = if ride == TurnRide::Typed { (None, first_turn) } else { (first_turn, None) };
    if let (Some(ft), TurnRide::Argv(tmpl)) = (&first_turn, ride) {
        let tmpl = session.as_ref().and(printed_resume(record, flags)).unwrap_or(tmpl);
        // A program whose one-run form is a subcommand takes it before the flags of its recorded line.
        let (head, tmpl) = tmpl.split_once("{flags}").map_or((None, tmpl), |(head, rest)| (Some(head.trim()), rest));
        if let Some(head) = head {
            match argv.last_mut().filter(|_| shell_line) {
                Some(line) => *line = beside_program(line, program_word(record), head, true).unwrap_or_else(|| format!("{line} {head}")),
                None => { argv.splice(1..1, head.split_whitespace().map(str::to_owned)); }
            }
        }
        let words = tmpl.split_whitespace().map(|w| match w { "{prompt}" => ft.clone(), "{session}" => session.clone().unwrap_or_default(), w => w.to_owned() });
        match argv.last_mut().filter(|_| shell_line) {
            Some(line) => for w in words { line.push(' '); line.push_str(&crate::recipe::quote(&w)); },
            None => argv.extend(words),
        }
    }
    let (agent_h, backend) = runtime_backend(harness, record);
    let mut env = BTreeMap::from([("FLEET_CHAT_NAME".into(), seat.to_owned()), ("FLEET_SEAT_HARNESS".into(), harness.to_owned()), ("FLEET_CELL_PROFILE".into(), seat.to_owned()), ("FLEET_STATE_ROOT".into(), duty.state_root.to_string_lossy().into_owned()), ("FLEETD_SOCK".into(), socket_for(&duty.state_root, &settings_map, seat)), ("FLEET_AGENT_HARNESS".into(), agent_h.into()), ("FLEET_MODEL_BACKEND".into(), backend.into())]);
    if let Some(m) = flags.get("--model").copied().map(str::trim).filter(|m| !m.is_empty()) {
        env.insert("FLEET_LAUNCH_MODEL".into(), m.to_owned());
    }
    if let Some(home) = duty.global_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        env.insert("FLEET_HOME".into(), home.to_string_lossy().into_owned());
        env.insert("FAB_HOME".into(), fab_home(home).to_string_lossy().into_owned());
    }
    env.extend(key_env(&duty.global_dir, &settings_map, seat)?);
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    env.extend(start_env::lsp_env(seat, &duty.global_dir, super::settings::lsp_cap(fleet_home)?, &duty.proc_root, &start_env::sys_root(&duty.proc_root))?);
    let native_family = matches!(harness, "claude" | "claude-native").then(|| settings_map.get("seats.native_family").and_then(Value::as_str)).flatten();
    if let Some(family) = record.get("family").and_then(Value::as_str).or(native_family).filter(|s| !s.is_empty()) { env.insert(crate::recipe::FAMILY_ENV.into(), family.to_owned()); }
    let (mut pre_shed, mut shed_names) = (Vec::<String>::new(), Vec::<String>::new());
    let mut prepend: Vec<(String, String)> = Vec::new();
    let mut proxy: Option<crate::proxytriple::Triple> = None;
    match start_env::role(record) { Some(role) => { env.insert(start_env::ROLE_ENV.into(), role.into()); } None => shed_names.push(start_env::ROLE_ENV.into()) }
    // The helper mark (start_env::HELPER_AGENT_ENV) is a marker OF [`launch_headless_helper_with_fab`]'s own start, and
    // nothing but that start sets it. This build stamps none, so an inherited one is shed: the census reads a process
    // that carries it as its seat's CHILD (census.rs `child: helper`), and a seat's own main that inherited the mark
    // from a shell inside a helper would read as gone, which [`crate::wake::relaunch::process_gone`] calls Gone, not
    // Unknown. The marker's owner stamps it, every other start sheds it, as the role above does.
    // pre_shed, not shed_names: shed_names keeps FLEET_SEAT_ROLE and FLEET_CARRY_DIR adjacent (start.rs `pre_shed` note
    // and start_sheds_the_carry_dir case_0/case_2 pin `-u FLEET_SEAT_ROLE -u FLEET_CARRY_DIR `), and pre_shed is chained
    // ahead of shed_names, so shedding the mark here keeps it ahead of the role rather than between the role and carry.
    if !req.helper { pre_shed.push(start_env::HELPER_AGENT_ENV.into()); }
    if is_claude {
        let mark = inherited.and_then(|m| m.get("FLEET_RESTORE_LAUNCH")).and_then(Value::as_str).filter(|v| v.starts_with('/')).unwrap_or("1");
        env.insert("FLEET_RESTORE_LAUNCH".into(), mark.to_owned());
        env.extend(crate::recipe::FEEDBACK_PAIR.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
        if let Some(ch) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            env.insert("CLAUDE_CONFIG_DIR".into(), ch.to_owned());
            if harness != crate::recipe::CLAUDE_PROXY { env.insert(crate::recipe::SECURE_STORE_ENV.into(), ch.to_owned()); }
        }
        let carries = carries_power_compact_for(&duty.global_dir, seat, crate::carryoptin::harness_of(record).as_deref());
        let shell = inherited.filter(|_| req.exec).map(|m| m.get(start_env::PLUGIN_DIRS_ENV).and_then(Value::as_str).unwrap_or("").to_owned());
        let saved = record.get("launch_env").and_then(|e| e.get(start_env::PLUGIN_DIRS_ENV)).and_then(Value::as_str);
        let status = match start_env::wants_status_plugin(seat, record, &settings_map, &[shell.as_deref(), saved]) {
            Ok(wanted) => wanted.then(|| status_plugin(duty, record)).flatten(),
            Err(why) => { eprintln!("{seat}: {why}"); None }
        };
        let loads = plugin_copy::loads(&duty.global_dir, start_env::decided_sources(seat, &duty.global_dir, &settings_map, carries, status));
        for (_, why) in &loads.left_out { eprintln!("{seat}: {why}"); }
        let plugins = start_env::plugin_dirs(&duty.global_dir, &settings_map, &loads.dirs, shell.as_deref());
        // An exec spec cannot carry a prepend. An unread in-place shell keeps its list, and a plugin this start
        // cannot deliver must not activate carry. A pane line can deliver the prepend without reading its shell.
        let can_deliver_plugins = !req.exec || shell.is_some();
        let carry_planned = start_env::carry_selected(&plugins, &duty.global_dir, &settings_map);
        match plugins {
            start_env::PluginDirs::Set(dirs) if shell.is_some() => { env.insert(start_env::PLUGIN_DIRS_ENV.into(), dirs); }
            start_env::PluginDirs::Set(dirs) if can_deliver_plugins => prepend.push((start_env::PLUGIN_DIRS_ENV.into(), dirs)),
            start_env::PluginDirs::Set(_) => {},
            start_env::PluginDirs::Unset => shed_names.push(start_env::PLUGIN_DIRS_ENV.into()),
            start_env::PluginDirs::Leave => {}
        }
        env.extend([("PLAYWRIGHT_MCP_HEADLESS".into(), "1".into()), ("PLAYWRIGHT_MCP_ISOLATED".into(), "1".into())]);
        let mut adopted = crate::recipe::adopted_env(record);
        pre_shed.extend(start_env::shed_home_windows(record, &mut adopted));
        // A CLAUDE_CODE_PLUGIN_DIRS the record saved is not a refused name, so the adopted word replaced the list computed
        // above and dropped the folders this start decided: the seat then carried FLEET_CARRY_DIR and the function hooks
        // with no plugin folder loading them. Take it out of the adopted words and MERGE it — the decided folders lead,
        // the saved ones ride behind. Settled here, before the carry env below reads the list that was delivered.
        if let Some(saved) = adopted.remove(start_env::PLUGIN_DIRS_ENV) {
            let merged = start_env::merge_saved_plugin_dirs(&loads.dirs, &start_env::without_carry(&settings_map, &loads.without_left_out(&saved)));
            env.remove(start_env::PLUGIN_DIRS_ENV);
            if merged.is_empty() { shed_names.push(start_env::PLUGIN_DIRS_ENV.into()); } else { env.insert(start_env::PLUGIN_DIRS_ENV.into(), merged); }
        }
        env.extend(adopted);
        let mut base: BTreeMap<String, String> = inherited.filter(|_| req.exec).into_iter().flatten().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned()))).collect();
        base.extend(env.iter().map(|(k, v)| (k.clone(), v.clone())));
        let (mountinfo, by_uuid) = start_env::real_host(&duty.proc_root);
        let fab = |key: &str| fab_setting(fleet_home, key);
        let host = start_env::Host {
            mountinfo: &mountinfo,
            by_uuid: &by_uuid,
            uid: fleetd_infra::peer::effective_uid(),
        };
        env.extend(start_env::workspace_env(&base, &start_env::Reads { fleet: &settings_map, fab: &fab }, &host).map_err(|e| format!("{seat}: {e}"))?);
        if harness != crate::recipe::CLAUDE_PROXY {
            /// Shipped MCP tool execution timeout exported as `MCP_TOOL_TIMEOUT` (300,000 ms = 5 min).
            const MCP_TOOL_TIMEOUT_MS: i64 = 300_000;
            env.insert("MCP_TOOL_TIMEOUT".into(), MCP_TOOL_TIMEOUT_MS.to_string());
        }
        if harness == crate::recipe::CLAUDE_PROXY && env.remove(crate::recipe::PCT_ENV).is_some() { pre_shed.push(crate::recipe::PCT_ENV.into()); }
        let mut is_direct = false;
        if harness == crate::recipe::CLAUDE_PROXY {
            let triple = duty.proxy_triple(seat, record, &settings_map)?;
            env.insert("ANTHROPIC_BASE_URL".into(), triple.base_url.clone());
            proxy = Some(triple);
        } else if let Some(direct) = crate::proxytriple::direct_triple(seat, record)? {
            is_direct = true;
            env.insert("ANTHROPIC_BASE_URL".into(), direct.base_url.clone());
            if let Some(token_file) = direct.token_file {
                proxy = Some(crate::proxytriple::Triple { base_url: direct.base_url, token_file });
            }
        }
        if precompute_opted_in(seat, record.get("family").and_then(Value::as_str), harness == crate::recipe::CLAUDE_PROXY, &settings_map) {
            env.extend([("DISABLE_TELEMETRY".into(), "1".into()), ("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF".into(), "1".into())]);
        } else {
            for k in ["DISABLE_TELEMETRY", "CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF"] { if !env.contains_key(k) { pre_shed.push(k.into()); } }
        }
        let picking = crate::nodedrain::Picking {
            here: Vec::new(),
            endpoint_families: crate::nodedrain::endpoint_families(&setting_words(&settings_map, crate::nodedrain::KEY_ENDPOINT_FAMILIES)),
        };
        let class = if crate::nodedrain::serving_nodes(record, &picking).is_empty() { "hosted" } else { "local" };
        let state = PROGRESS_SUMMARIES_BY_ENDPOINT.iter().rev()
            .find(|(c, _)| *c == class)
            .map(|(_, s)| *s);
        match state {
            Some("off") => { env.insert(PROGRESS_SUMMARIES_ENV.into(), "1".into()); }
            // pre_shed, not shed_names: the unset list keeps FLEET_SEAT_ROLE and FLEET_CARRY_DIR adjacent
            // (start_sheds_the_carry_dir pins `-u FLEET_SEAT_ROLE -u FLEET_CARRY_DIR `).
            Some("on") => { env.remove(PROGRESS_SUMMARIES_ENV); pre_shed.push(PROGRESS_SUMMARIES_ENV.into()); }
            _ => {}
        }
        if let Some(children) = start_env::family_model(record, &settings_map) { env.insert(start_env::SUBAGENT_MODEL_ENV.into(), children); }
        // The model words a native seat's helpers are asked for by, each pinned to its exact id over an adopted word; a proxy
        // or direct-endpoint seat's words are its vendor/proxy's to route.
        if harness != crate::recipe::CLAUDE_PROXY && !is_direct { env.extend(start_env::tier_pins(&settings_map)); }
        let family = env.get(crate::recipe::FAMILY_ENV).cloned();
        let seat_env_words = setting_words(&settings_map, crate::recipe::SEAT_ENV_KEY);
        if proxy.is_some() && crate::recipe::seat_env_names_key(&seat_env_words, family.as_deref(), Some(seat), "ANTHROPIC_BASE_URL") {
            return Err(format!(
                "{seat}: refused - seat.env sets ANTHROPIC_BASE_URL, which may not override the endpoint of a seat with a token file"
            ));
        }
        env.extend(crate::recipe::family_env(&seat_env_words, family.as_deref(), Some(seat)));
        // The pane line applies its managed prepend after env assignments. An exec spec delivers only the final env;
        // an adopted or seat.env list can replace the computed list, even when the caller's list was unreadable.
        let carry_delivered = !req.exec
            || env
                .get(start_env::PLUGIN_DIRS_ENV)
                .is_some_and(|dirs| start_env::carry_in_dirs(dirs, &duty.global_dir, &settings_map));
        if carry_planned && carry_delivered {
            for (key, value) in crate::carry::carry_env(&duty.global_dir, &settings_map) {
                env.entry(key).or_insert(value); // The adopted words and seat.env still win over generated defaults.
            }
        } else {
            env.remove("FLEET_CARRY_DIR");
            shed_names.push("FLEET_CARRY_DIR".into());
            let scope = match settings_map.get(crate::carry::FACTS_SCOPE_KEY) {
                None => Some("team"),
                Some(Value::String(s)) if matches!(s.as_str(), "team" | "all") => Some(s.as_str()),
                Some(_) => None,
            };
            if let Some(scope) = scope { env.entry(crate::carry::FACTS_SCOPE_ENV.into()).or_insert_with(|| scope.into()); }
        }
    }
    if !is_claude {
        if let Some(model) = record.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) { env.insert(start_env::MODEL_LABEL.into(), model.to_owned()); }
        // The family's own launch env (cursor-agent stays dumpable so the census can read it).
        if let Some(fam) = crate::recipe::program_row(record) {
            for (name, value) in crate::recipe::family_launch_env(fam) {
                env.insert((*name).to_owned(), (*value).to_owned());
            }
            let model = record.get("model").and_then(Value::as_str).unwrap_or("");
            if crate::vendor_trust::own_model_server(record, &DutyRecipeSettings { global: &duty.global_dir }, model).map_err(|e| e.to_string())? {
                env.insert(crate::vendor_trust::NO_HOSTED_MODELS.into(), "1".into());
            }
            // Devin's seat-scoped XDG config otherwise hides the user's gh login from git's credential
            // helper and the push hooks. Carry that one config home explicitly; a launch line's own
            // GH_CONFIG_DIR or HOME scopes the cure instead of being overwritten.
            if fam.name == "devin" && !env.contains_key("GH_CONFIG_DIR") {
                let home = env.get("HOME").cloned().or_else(|| std::env::var("HOME").ok());
                let cmd = record.get("agent_cmd").and_then(Value::as_str);
                if let Some(dir) = crate::recipe::devin_gh_config_dir(cmd, home.as_deref()) {
                    env.insert("GH_CONFIG_DIR".into(), dir);
                }
            }
        }
    }
    if let Some(room) = flags.get("--room").copied().or_else(|| record.get("room").and_then(Value::as_str)).filter(|s| !s.is_empty()) { env.insert("FLEET_CHAT_ROOM".into(), room.to_owned()); }
    let mut order_second = false;
    if is_claude {
        let cap = crate::recipe::WINDOW_CAP_TOKENS;
        let window = crate::recipe::seat_window_override(&setting_words(&settings_map, crate::recipe::SEAT_WINDOWS_KEY), seat, cap)
            .or(profile_window.filter(|n| *n <= cap && !env.contains_key(crate::recipe::WINDOW_ENV)));
        order_second = req.helper && window.is_some_and(|w| w >= crate::recipe::SUMMARY_AHEAD_WINDOW)
            && env.get("ANTHROPIC_BASE_URL").is_some_and(|url| crate::proxytriple::on_loopback(url));
        if req.helper && !order_second {
            let bound = window.map(|w| ((w - 33_000).max(1_000) / 1_000) * 1_000).unwrap_or(183_000);
            if let Some(turn) = first_turn.as_mut().or(typed_turn.as_mut()) {
                let old = turn.clone();
                let noted = format!("{old}\n\nStay under {bound} tokens of context: this start cannot make its summary ahead, so a compaction would wait for the whole one — read what the row needs rather than whole files or logs, and if the work would pass the bound, do the part that fits and report the rest back.");
                if let Some(at) = argv.iter().rposition(|w| w == &old) { argv[at] = noted.clone(); }
                *turn = noted;
            }
        }
        argv = crate::recipe::apply_seat_window(seat, window, &mut env, argv, first_turn.is_some())?;
    }
    if let Some(triple) = &proxy { argv = triple.wrap(argv); }
    if harness == crate::recipe::CLAUDE_PROXY {
        let extra = setting_words(&settings_map, crate::recipe::PROXY_EXTRA_MODELS_KEY);
        if !extra.is_empty() {
            let named: Vec<String> = record.get("family").and_then(Value::as_str).map(|f| vec![f.to_owned()]).unwrap_or_default();
            let _ = crate::recipe::extra_model_rows(&extra, &named, &[]);
        }
    }
    if !env.contains_key(crate::agentbrowser::ENV) {
        let word = if super::observations::is_remote_node(record) { None } else {
            match own_key_file(&duty.global_dir, &settings_map, seat)? { OwnKey::File(key) => crate::agentbrowser::word(Path::new(&key)), _ => None }
        };
        let home = env.get("HOME").cloned().or_else(|| std::env::var("HOME").ok()).filter(|h| h.starts_with('/'));
        let word = word.filter(|w| req.dry || home.as_deref().is_some_and(|h| {
            crate::agentbrowser::keep_logins(Path::new(h), w, crate::recipe::which_on_path("agent-browser").is_some()).map_err(|e| eprintln!("{seat}: its saved browser logins were not linked ({e}), so it starts with no browser word of its own")).is_ok()
        }));
        match word {
            Some(word) => {
                env.insert(crate::agentbrowser::ENV.into(), word);
                env.entry("AGENT_BROWSER_STREAM_QUALITY".into()).or_insert_with(|| "40".into());
            }
            None if std::env::var_os(crate::agentbrowser::ENV).is_some() || inherited.is_some_and(|m| m.contains_key(crate::agentbrowser::ENV)) => pre_shed.push(crate::agentbrowser::ENV.into()),
            None => {}
        }
    }
    // After every word is set, for the box is made of them.
    let boxed = projectbox::of(duty, seat, record, cwd, &settings_map, &mut env, &crate::recipe::which_on_path).map_err(|why| format!("{seat}: {why}"))?;
    if let Some(boxed) = boxed.as_ref().filter(|_| !req.dry) { boxed.prepare().map_err(|why| format!("{seat}: {why}"))?; }
    let mut unset = start_env::unset_names(&settings_map, record);
    for n in pre_shed.into_iter().chain(shed_names) { if !unset.iter().any(|u| u == &n) { unset.push(n); } }
    // A name the start sets is never also unset (a proxy's ANTHROPIC_BASE_URL): the line's `env -u` would be a no-op, and an
    // in-place exec that applied its unset list after its env would drop it.
    unset.retain(|n| !env.contains_key(n));
    let mut argv = sandboxed(duty, seat, record, cwd, argv, &env, boxed.as_ref().map(|b| b.mounts.clone()))?;
    if let Some(boxed) = &boxed { argv = boxed.bare(argv, env.keys().chain(prepend.iter().map(|(name, _)| name)))?; }
    if let Some(sid) = session.as_deref().filter(|_| mode == StartMode::Resume && shell_line && reopened) {
        // Use the relaunch store proof on the actual command. A wrapped or remote start cannot prove its local HOME.
        let probe = crate::recipe::Start { argv: argv.clone(), session: Some(sid.to_owned()),
            node: record.get("node").and_then(Value::as_str).map(str::to_owned), ..Default::default() };
        if crate::recipe::stored_session(record, &probe) == Some(false) {
            return Err(format!("refused - {seat}'s store holds no conversation {sid}, and its CLI opens a fresh one instead; `fleet seat spawn {seat}` starts a fresh one. No session was started"));
        }
    }
    if !req.dry {
        launch_flags::sweep(seat, &seat_dir, &launch, fleetd_infra::launchflags::KEEP_DAYS);
    }
    let mut start = crate::recipe::Start { argv, env, cwd: cwd.to_string_lossy().into_owned(), title, unset, folder, prepend, first_turn, typed_turn, helpers, mode_said, own_rules, session, minted, order_second, ..Default::default() };
    // A `dontAsk` start's agent hears the forms that pass in its own first words, wherever they ride (a launch carries no
    // first turn, so [`Start::add_to_turn`] leaves it as it is and the mode still rides the notes).
    if dont_ask_turn { start.append_line_to_turn(start_permission::DONT_ASK_TURN_LINE); }
    if let Some((sid, _)) = left { start.append_line_to_turn(&format!("Your project now has a Claude account of its own, so this is a new conversation; the one before it is session {sid}, and `cv show {sid}` reads it.")); }
    if let Some(path) = duty.program_path.as_deref().filter(|_| mode != StartMode::Launch && !super::observations::is_remote_node(record)) {
        let pinned = start.pin_pane_program(Some(path));
        if mode == StartMode::Spawn && !req.helper { pinned.map_err(|why| format!("REFUSED - {why}"))?; }
    }
    Ok((start, is_claude))
}

fn pane_title(seat: &str, record: &Map<String, Value>, global_dir: &Path, settings_map: &Map<String, Value>) -> String {
    let settings = crate::identity::MapSettings::from_map(settings_map);
    let name = if crate::record::test_mark(record).is_some() { format!("TEST {seat}") } else { seat.to_owned() };
    crate::identity::with_face(&name, seat, global_dir, &settings)
}

pub(super) fn session_title(global_dir: &Path, seat: &str, record: &Map<String, Value>) -> Result<Option<String>, String> {
    if !claude_harness(record) { return Ok(None); }
    let settings = start_settings_map(global_dir)?;
    let adopted: Vec<String> = record.get("launch_args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let own = start_args::named(&adopted).filter(|name| !name.is_empty()).map(str::to_owned);
    Ok(Some(own.unwrap_or_else(|| pane_title(seat, record, global_dir, &settings))).filter(|title| !title.chars().any(char::is_control)))
}

/// `seat` is asked only for those two, and may itself be the former name the process's environ froze: it is read under its
/// current name from the rename lineage ([`crate::record::current_names`]), unless a record of its own still holds it.
/// Any other title is a person's, and a title already owed is left as it is.
pub fn owed_session_title(global_dir: &Path, state_root: &Path, title: &str, by_carry: bool, seat: impl FnOnce() -> Option<String>) -> Result<Option<String>, String> {
    let current = crate::record::current_names(global_dir);
    let opens = title.split_whitespace().next().unwrap_or_default().to_lowercase();
    let former = current.get(&opens);
    if !by_carry && former.is_none() { return Ok(None); }
    let Some(asked) = seat() else { return Ok(None) };
    let register = super::register_at(global_dir, state_root);
    let read = |name: &str| register.get_map(name).map_err(|e| format!("the register did not read: {e}"));
    let (seat, record) = match (read(&asked)?, current.get(&asked.to_lowercase())) {
        (Some(record), _) => (asked, record),
        (None, Some(now)) => match read(now)? { Some(record) => (now.clone(), record), None => return Ok(None) },
        (None, None) => return Ok(None),
    };
    if !by_carry && !former.is_some_and(|now| now.eq_ignore_ascii_case(&seat)) { return Ok(None); }
    Ok(session_title(global_dir, &seat, &record)?.filter(|owed| owed != title))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TurnRide { Argv(&'static str), Typed, Untaken }

#[allow(clippy::too_many_arguments)]
fn first_turn_of(waiting: &str, global: &Path, seat: &str, harness: &str, record: &Map<String, Value>, flags: &BTreeMap<&str, &str>, mode: StartMode, settings_map: &Map<String, Value>, card_for: &dyn Fn(&str) -> String, open_rows: Option<&crate::duty::OpenRowsFn>, timers: Option<&str>, cwd: &Path) -> Result<(Option<String>, TurnRide), String> {
    if mode == StartMode::Launch { return Ok((None, TurnRide::Untaken)); }
    let ride = match crate::recipe::program_row(record).and_then(|f| f.print_argv.filter(|_| prints(record, flags)).or(f.first_turn_argv)) {
        Some(tmpl) => TurnRide::Argv(tmpl),
        None if prints(record, flags) && !flags.contains_key(PRINT_TURN) && !flags.contains_key("--no-first-turn") => return Err(format!("{seat} has no window (its pane host is headless), and fleet knows no way to give {} a turn without one: `fleet seat set {seat} --pane-host tmux` gives it a window. No session was started", program_word(record).unwrap_or(harness))),
        None if crate::recipe::live_state(record, &crate::recipe::RealFs).is_some() => TurnRide::Untaken,
        None => TurnRide::Typed,
    };
    if let Some(explicit) = flags.get("--first-turn").copied() {
        if ride == TurnRide::Untaken { return Err(format!("--first-turn needs a family whose first turn rides its argv or its pane; {seat} runs {harness}, whose coordinator delivers its own")); }
        return Ok((Some(timers.map_or_else(|| explicit.to_owned(), |t| format!("{explicit}\n\n{t}"))), ride));
    }
    if flags.contains_key("--no-first-turn") || ride == TurnRide::Untaken { return Ok((None, ride)); }
    let d = FIRST_TURN_LINES[usize::from(mode == StartMode::Spawn)];
    let tree = if git_checkout(cwd) { TREE_ORDER } else { "" };
    // the first turn by title and next act. An unbound reader, or one that did not read, leaves {held} "?" and names no rows.
    let rows = open_rows.and_then(|f| f(seat).ok());
    let held = rows.as_ref().map_or_else(|| "?".to_string(), |r| crate::openrows::open_count_for(r, seat).to_string());
    let s = d.replace("{seat}", seat)
        .replace("{beacon}", &crate::seatwords::beacon_step(seat, record, &|k| settings_map.get(k).cloned()))
        .replace("{waiting}", waiting).replace("{purpose}", &purpose_line(global, settings_map, seat, record)).replace("{tree}", tree).replace("{held}", &held).replace("{width}", "UNKNOWN")
        .split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() { return Ok((None, ride)); }
    let s = match timers { Some(t) => format!("{s}\n\n{t}"), None => s };
    // An agent `fleet start` brings back hears it first.
    let s = crate::fleetdrain::stopped_line(global, seat).map_or_else(|| s.clone(), |line| format!("{line}{s}"));
    let rows_block = rows
        .as_deref()
        .map(|r| crate::openrows::p0_p1_block_within(r, seat, crate::openrows::DEFAULT_CARRY_MAX_BYTES))
        .unwrap_or_default();
    let lined = if rows_block.is_empty() { s } else { format!("{s}\n\n{rows_block}") };
    let turn = match card_for(seat) {
        card if card.is_empty() => lined,
        card => format!("{lined}\n\n{card}"),
    };
    Ok((Some(turn), ride))
}

fn prints(record: &Map<String, Value>, flags: &BTreeMap<&str, &str>) -> bool {
    flags.contains_key(PRINT_TURN) || (crate::recipe::headless(record) && !flags.contains_key(IN_A_WINDOW))
}

/// The words of such a run that goes on in a session it had, for a CLI that has its own ([`crate::recipe::Family::print_resume_argv`]).
fn printed_resume(record: &Map<String, Value>, flags: &BTreeMap<&str, &str>) -> Option<&'static str> {
    crate::recipe::program_row(record).and_then(|f| f.print_resume_argv).filter(|_| prints(record, flags))
}

/// The program a vendor line runs: the record's `cli`, else its program row's, as `seats.vendor_cli_idle_marker` is keyed.
fn program_word(record: &Map<String, Value>) -> Option<&str> {
    record.get("cli").and_then(Value::as_str).filter(|s| !s.is_empty())
        .or_else(|| crate::recipe::program_row(record).map(|f| f.cli.unwrap_or(f.name)))
}

/// The words `seats.vendor_cli_args` adds to every start of a vendor seat's program (`<cli>=<arguments>`, keyed by
/// [`program_word`]), less each flag (with its values) that
/// `carried`, the start's own words, already names: the record's line wins, and no flag rides twice.
fn vendor_args(settings: &Map<String, Value>, record: &Map<String, Value>, carried: &[String]) -> Result<Vec<String>, String> {
    const KEY: &str = "seats.vendor_cli_args";
    let Some(cli) = program_word(record) else { return Ok(Vec::new()) };
    let Some(value) = crate::recipe::keyed(settings, KEY, cli).map_err(|e| e.to_string())? else { return Ok(Vec::new()) };
    let words = crate::recipe::split_words(&value)
        .map_err(|why| format!("{KEY}'s {cli:?} word is no shell words ({why}); no session was started"))?;
    let mut keep = true;
    Ok(words.into_iter().filter(|word| {
        if word.starts_with('-') { keep = !names_flag(carried, word.split('=').next().unwrap_or(word)); }
        keep
    }).collect())
}

/// Whether `words`, or a shell line one of them holds (`sh -c LINE`), name `flag`.
fn names_flag(words: &[String], flag: &str) -> bool {
    words.iter().any(|word| word.strip_prefix(flag).is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
        || crate::recipe::split_words(word).is_ok_and(|inner| inner.len() > 1 && names_flag(&inner, flag)))
}

fn with_resume(cmd: &str, cli: Option<&str>, words: &str) -> String {
    beside_program(cmd, cli, words, false).unwrap_or_else(|| format!("{cmd} {words}"))
}

/// `words` right after the program word, or None where the line does not name it there. `deep` also reads a line with no
/// `exec` from its first word, and inside the LINE of a `sh -c LINE` (a word after LINE is the shell's $0).
fn beside_program(cmd: &str, cli: Option<&str>, words: &str, deep: bool) -> Option<String> {
    // The line's shell words with their byte spans, quotes kept inside a word (`HOME='/a/agy account'` is one word).
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let (mut start, mut quote) = (None::<usize>, None::<char>);
    for (i, c) in cmd.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => { quote = Some(c); start.get_or_insert(i); }
            (None, c) if c.is_whitespace() => { if let Some(s) = start.take() { spans.push((s, i)); } }
            (None, _) => { start.get_or_insert(i); }
        }
    }
    if let Some(s) = start { spans.push((s, cmd.len())); }
    let word = |&(s, e): &(usize, usize)| &cmd[s..e];
    // The program: after `exec` when the line has one, past `env` and its NAME=VALUE words, a bare word whose file name is
    // the CLI's.
    let cli = cli.filter(|c| !c.is_empty())?;
    let from = match spans.iter().position(|s| word(s) == "exec") { Some(at) => at + 1, None if deep => 0, None => return None };
    let mut rest = spans[from..].iter().skip_while(|s| word(s) == "env" || (word(s).contains('=') && !word(s).starts_with('-')));
    let program = rest.next()?;
    let name = word(program);
    // A path the start wrote quoted (a home with a space in it) is that program still.
    let path = crate::recipe::split_words(name).ok().and_then(|mut w| w.pop()).filter(|p| p.starts_with('/') && crate::recipe::quote(p) == name);
    let base = path.as_deref().unwrap_or(name).rsplit('/').next();
    if base == Some(cli) && (path.is_some() || !name.contains(['\'', '"', '='])) {
        return Some(format!("{} {words}{}", &cmd[..program.1], &cmd[program.1..]));
    }
    if !deep || !matches!(base, Some("sh" | "bash")) || rest.next().map(word) != Some("-c") { return None; }
    let body = rest.next()?;
    let line = crate::recipe::split_words(word(body)).ok()?.pop()?;
    let line = beside_program(&line, Some(cli), words, true)?;
    Some(format!("{}{}{}", &cmd[..body.0], crate::recipe::quote(&line), &cmd[body.1..]))
}

/// The id fleet mints for a fresh start of a family that cannot report its own (opencode2): the family row's shape with
/// `{id}` filled by 16 random bytes as hex (32 characters, past the 24 the CLI takes). None for every family that names
/// no shape, so their launch line is unchanged. An unreadable urandom refuses the start.
fn mint_session(seat: &str, record: &Map<String, Value>) -> Result<Option<String>, String> {
    let Some(port) = crate::recipe::program_row(record).and_then(|f| f.port).filter(|p| p.mint_session.is_some()) else { return Ok(None) };
    let bytes = fleetd_infra::crypto::random_bytes::<16>()
        .map_err(|e| format!("{seat}: its session id could not be minted (urandom: {e}); no session was started"))?;
    Ok(port.minted(&fleetd_infra::crypto::hex_encode(&bytes)))
}

fn resume_session(seat: &str, record: &Map<String, Value>, flags: &BTreeMap<&str, &str>, mode: StartMode, is_claude: bool, restore: bool) -> Result<Option<String>, String> {
    let verb = match mode { StartMode::Start => "start", StartMode::Launch => "launch", StartMode::Spawn => "spawn", StartMode::Resume => "resume", StartMode::Relaunch => "relaunch" };
    let named = match flags.get("--resume").map(|n| n.trim()) {
        Some("") => return Err(format!("{seat}: --resume names an empty session; no session was started")),
        named => named,
    };
    if !is_claude && crate::recipe::program_row(record).is_some_and(|f| f.own_session.is_some()) {
        if named.is_none() && mode != StartMode::Resume { return Ok(None); }
        return match (crate::recipe::own_session(record), named) {
            ((_, Some(why)), _) => Err(format!("refusing to {verb} {seat} — seat session UNKNOWN: {seat} resumes the session its launcher keeps, and {why}. No session was started")),
            ((Some(own), None), Some(n)) if n != own => Err(format!("{seat}'s launcher resumes its own session {own}, not {n}; nothing was started. A fold moves another session into its run dir")),
            ((own, None), _) => Ok(own),
        };
    }
    if let Some(n) = named { return Ok(Some(n.to_owned())); }
    if mode != StartMode::Resume { return Ok(None); }
    let recorded = record.get("session").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if !recorded.is_empty() && (!is_claude || recorded.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))) {
        return Ok(Some(recorded.to_owned()));
    }
    let absent = match record.get("session") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        _ => false,
    };
    if restore && absent { return Ok(None); }
    Err(format!("refusing to resume {seat} — seat session UNKNOWN: its record names no session to resume, and a resume never starts a fresh conversation in its place; `fleet seat spawn {seat}` starts a fresh one. No session was started"))
}

fn passthrough_resume(seat: &str, picked: Option<&str>, tail: &[String], vendor: bool) -> Result<Option<String>, String> {
    let Some(picked) = picked else { return Ok(None) };
    let (mut carried, mut i) = (false, 0);
    while i < tail.len() {
        let word = tail[i].as_str();
        let (flag, id) = match word {
            "--continue" | "-c" => (word, None),
            "--resume" | "-r" | "--session-id" => { i += 1; (word, Some(tail.get(i).map_or("", String::as_str))) }
            "--session" if vendor => { i += 1; (word, Some(tail.get(i).map_or("", String::as_str))) }
            _ => match word.split_once('=') {
                Some((flag @ ("--resume" | "--session-id"), id)) => (flag, Some(id)),
                Some(("--session", id)) if vendor => ("--session", Some(id)),
                _ => { i += 1; continue; }
            },
        };
        i += 1;
        match id {
            Some(id) if id == picked => carried |= flag != "--session-id",
            _ => return Err(format!("{seat}: this start resumes session {picked}, and its passthrough words carry {flag}{}; one session per start, so nothing was started", id.map(|v| format!(" {v}")).unwrap_or_default())),
        }
    }
    Ok((!carried).then(|| picked.to_owned()))
}

/// Stand a seat's record where the register reads it, which is how `launch_headless_helper_with_fab` finds the
/// seat it is asked to launch.
#[cfg(test)]
fn put_seat_rec(duty: &SeatsDuty, seat: &str, rec: &Value) {
    let rec_path = duty.register().own_path(seat);
    std::fs::create_dir_all(rec_path.parent().unwrap()).unwrap();
    std::fs::write(&rec_path, rec.to_string()).unwrap();
}

/// A start request as the tests of [`build_start`] ask it: dry, nothing inherited, no timers. A check that reads
/// the timers or runs the start for real sets those fields itself and stands its own `StartReq`.
#[cfg(test)]
fn dry_start_req<'a>(flags: &'a BTreeMap<&'a str, &'a str>, mode: StartMode, helper: bool) -> StartReq<'a> {
    StartReq { flags, tail: &[], mode, inherited: None, exec: false, dry: true, timers: false, helper, restores: false }
}

fn sandboxed(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, argv: Vec<String>, env: &BTreeMap<String, String>, boxed: Option<crate::recipe::Listed>) -> Result<Vec<String>, String> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let req = crate::recipe::BwrapRequest {
        seat: seat.to_owned(),
        worktree: Some(cwd.to_string_lossy().into_owned()),
        config_home: text("config_home"),
        env: env.clone(),
        home: crate::recipe::SandboxHome {
            global_dir: Some(duty.global_dir.to_string_lossy().into_owned()),
            state_root: Some(duty.state_root.to_string_lossy().into_owned()),
            release_dir: None,
        },
        user_home: std::env::var("HOME").ok().filter(|s| !s.is_empty()),
        boxed,
        ..Default::default()
    };
    let harness = record.get("harness").and_then(Value::as_str);
    let socket_for = |name: &str| Some(socket_for(&duty.state_root, &start_settings_map(&duty.global_dir).unwrap_or_default(), name));
    crate::recipe::wrap_start_argv(
        &crate::recipe::RealFs,
        &DutyRecipeSettings { global: &duty.global_dir },
        &argv,
        harness,
        text("proxy_dir").or_else(|| text("directory")),
        std::env::consts::OS,
        &crate::recipe::which_on_path,
        &req,
        &socket_for,
    )
    .map_err(|e| format!("{seat}: {}", e.0))
}

/// A lead can start another project from anywhere. Only an explicit --cwd overrides the seat's own checkout.
fn start_cwd(explicit: Option<&str>, record: &Map<String, Value>, call: &Call<'_>) -> Option<PathBuf> {
    [explicit, record.get("worktree").and_then(Value::as_str), call.request.get("cwd").and_then(Value::as_str)]
        .into_iter().flatten().find(|s| !s.is_empty()).map(PathBuf::from)
}

/// Why no door here starts `seat`, dry or not: it is a guest (`seats.guest_sessions`).
pub(super) fn elsewhere(duty: &SeatsDuty, seat: &str) -> Option<String> {
    duty.guest_sessions(seat).map(|_| format!("{seat} runs on another computer; its sessions are started there"))
}

pub(crate) fn folder_gone(seat: &str, cwd: &Path) -> Option<String> {
    let why = match std::fs::metadata(cwd) {
        Ok(meta) if meta.is_dir() => return None,
        Ok(_) => "is no folder",
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "is not there",
        Err(_) => return None,
    };
    // `--move` makes a folder only where none is, under a repository's room directory; anywhere else it is refused.
    let owned = why == "is not there" && crate::seattree::repo_of_new_room(&cwd.to_string_lossy()).is_some();
    let make = if owned { format!("Make it again with `fleet seat set {seat} --cwd {} --move` (a detached worktree of its repository at origin/main), or name another", cwd.display()) } else { format!("Name a folder that is there with `fleet seat set {seat} --cwd DIR`, or once") };
    Some(format!("its folder {} {why}, and nothing can start in it. {make} with --cwd DIR", cwd.display()))
}

pub(super) fn seat_recipe(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    const USAGE: &str = "usage: fleet seat recipe <seat> [--json]";
    if asks_help(rest) { return CliAnswer::refuse(2, USAGE.into()); }
    let (mut words, mut as_json, mut cwd_flag, mut i) = (Vec::new(), false, None::<&str>, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--json" => { as_json = true; i += 1; }
            "--cwd" => { let Some(v) = rest.get(i + 1) else { return CliAnswer::refuse(2, USAGE.into()); }; cwd_flag = Some(v.as_str()); i += 2; }
            o if o.starts_with("--") => return CliAnswer::refuse(2, USAGE.into()),
            o => { words.push(o); i += 1; }
        }
    }
    let [seat] = words.as_slice() else { return CliAnswer::refuse(2, USAGE.into()); };
    if seat.is_empty() { return CliAnswer::refuse(2, USAGE.into()); }
    let record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat recipe: unknown seat '{seat}'")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat recipe: the register did not read: {err}")),
    };
    let cwd = start_cwd(cwd_flag, &record, call).unwrap_or_else(|| duty.global_dir.parent().unwrap_or(&duty.global_dir).to_path_buf());
    let (start, _) = match build_start(duty, seat, &record, &cwd, StartReq { flags: &BTreeMap::new(), tail: &[], mode: StartMode::Launch, inherited: None, exec: false, dry: true, timers: true, helper: false, restores: false }) { Ok(b) => b, Err(e) => return CliAnswer::refuse(1, format!("fleet seat recipe: {e}")) };
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    let smap = read_settings_map(&duty.global_dir).unwrap_or_default();
    let pane_host_owned = record
        .get("pane_host")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            smap.get("seats.pane_host")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.trim() != crate::host::AUTO_HOST)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| crate::duty::settings::pane_host_setting(&duty.global_dir));
    let pane_host = pane_host_owned.as_str();
    let turn_src = crate::recipe::turn_source(harness);
    if as_json { return CliAnswer::out(0, vec![json!({"seat": seat, "harness": harness, "pane_host": pane_host, "cwd": start.cwd, "title": start.title, "env": start.env, "argv": start.argv, "turn_source": turn_src, "proxy_config": Value::Null}).to_string()]); }
    let line = start.line();
    CliAnswer::out(0, vec![format!("{seat}: harness {harness} on {pane_host}; turn from {turn_src}"), format!("  cwd:  {}", start.cwd), format!("  line: {line}")])
}

/// The tools a runner on Claude Code starts without.
const RUNNER_REMOVED_TOOLS: &[&str] = &[
    "Agent", "Workflow", "AskUserQuestion", "EnterPlanMode", "ExitPlanMode",
    "ScheduleWakeup", "CronCreate", "CronDelete", "CronList",
    "PushNotification", "RemoteTrigger", "ReportFindings",
];

/// The start flag of a helper with no terminal: the first turn rides `Family::print_argv` ([`prints`]). No caller's words name it.
const PRINT_TURN: &str = "--print-turn";
/// The start flag of a start a window was opened for (restore-launch), whatever host the seat's record names. No caller's words name it.
pub(super) const IN_A_WINDOW: &str = "--in-a-window";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HelperTarget {
    /// The borrowed row's project (when different from the seat's own project).
    pub project: Option<String>,
    /// The borrowed project's lead who lands the finished work.
    pub lead: Option<String>,
    /// Optional explicit checkout path for the borrowed project; resolved from `<global>/registry.json` when `None`.
    pub repo: Option<PathBuf>,
    /// Optional explicit model override for this helper start (e.g. `claude-sonnet-5-5-high` on an agy 3p allowance).
    pub model: Option<String>,
    pub second: bool,
    pub may_land: bool,
}
/// The row word of a helper that reads landed changes and works no row: `unread/<project>`.
pub const READING_ROW: &str = "unread/";

/// The first turn of a reading helper.
fn reading_order(seat: &str, project: &str, land: &str) -> String {
    format!("You are a headless helper for seat {seat}. Changes of {project} landed on main that nobody of another model family has read. Fetch origin and merge origin/main first. Then, at most eight times: run `fleet land unread next`; read the whole diff it names and the code around it; try the one suspicion that would hurt most. Nothing found: `fleet land unread clean CHANGE`, and keep the FILE:LINE you looked at for your report. A fault: fab work claim read-CHANGE8-{seat} (the first 8 signs of the change, then your own seat name, so another reader of the same change never names this lane), go into the folder it prints, commit its cure there as a child of main, get it to main as said at the end, come back here, then `fleet land unread fix CHANGE COMMIT WHY`. Stop when next gives none, or gives a change whose line names nothing it touches. Never take out or undo a landing. {land}")
}

pub fn launch_headless_helper(
    duty: &SeatsDuty,
    seat: &str,
    row: &str,
    note: Option<&str>,
    target: Option<&HelperTarget>,
) -> Result<String, String> {
    launch_headless_helper_with_fab_for(duty, seat, row, note, target, std::ffi::OsStr::new("fab"))
}

#[cfg(test)]
fn launch_headless_helper_with_fab(duty: &SeatsDuty, seat: &str, row: &str, note: Option<&str>, fab_bin: &std::ffi::OsStr) -> Result<String, String> {
    launch_headless_helper_with_fab_for(duty, seat, row, note, None, fab_bin)
}

fn launch_headless_helper_with_fab_for(
    duty: &SeatsDuty,
    seat: &str,
    row: &str,
    note: Option<&str>,
    target: Option<&HelperTarget>,
    fab_bin: &std::ffi::OsStr,
) -> Result<String, String> {
    let mut record = match duty.register().get_map(seat) {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err(format!("unknown seat {seat}: no record")),
        Err(err) => return Err(format!("the register did not read: {err}")),
    };
    let seat_wt = record.get("worktree").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)
        .or_else(|| record.get("directory").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from))
        .ok_or_else(|| format!("{seat}'s record names no worktree or directory"))?;
    let canon_proj = |raw: &str| -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        project_key_from_global(&duty.global_dir, trimmed).ok().flatten().unwrap_or_else(|| trimmed.to_owned())
    };
    let seat_project = record.get("project").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let seat_proj_canon = canon_proj(&seat_project);
    let borrowed = target
        .and_then(|t| t.project.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(|p| (p, t)))
        .filter(|(p, _)| {
            let target_canon = canon_proj(p);
            !target_canon.is_empty() && target_canon != seat_proj_canon
        });
    let (room_base, borrowed_land) = if let Some((b_proj, tgt)) = borrowed {
        if let Some(why) = crate::record::chats_to_training_why_map(&record) {
            return Err(format!("{seat} cannot take {row} of {b_proj}: {why} (record marks chats_to_training){ROW_INELIGIBLE_NOT_STARTING}"));
        }
        let b_lead = tgt.lead.as_deref().map(str::trim).filter(|l| !l.is_empty())
            .ok_or_else(|| format!("project {b_proj} names no lead to land {row}"))?;
        let b_repo = match tgt.repo.clone() {
            Some(path) => path,
            None => project_repo_from_global(&duty.global_dir, b_proj)?
                .ok_or_else(|| format!("project {b_proj} has no registered repository checkout for {row}"))?,
        };
        if let Some(why) = folder_gone(seat, &b_repo) { return Err(why); }
        let land_note = format!(
            "This row belongs to project {b_proj}; {b_lead} (lead of {b_proj}) lands it. Push your own lane and hand the committed tip (full SHA and lane name) to {b_lead} to land; never push to main yourself."
        );
        (b_repo, Some((b_proj, land_note)))
    } else {
        if let Some(why) = folder_gone(seat, &seat_wt) { return Err(why); }
        (seat_wt, None)
    };
    // A rule that says no to this seat's starts is a decision, marked so; what did not read stays a failure.
    let no = match isolated_seat_no(duty, seat, "fleet seat helper")? {
        Some(why) => Some(why),
        None => match paid_no(duty, &record, "fleet seat helper")? {
            Some(why) => Some(why),
            None => agy_3p_wall(duty, seat, &record, target.and_then(|t| t.model.as_deref()), "fleet seat helper")?,
        },
    };
    if let Some(why) = no {
        return Err(format!("{why}{SEAT_HELD_NOT_STARTING}"));
    }
    account_at_start(duty, seat, &mut record, "fleet seat helper", StartAsker::Fresh, false)?;
    let smap = start_settings_map(&duty.global_dir)?;
    let claim_env = helper_claim_env(duty, seat, &smap)?;
    let second = target.is_some_and(|t| t.second);
    let own = if second { format!("{row}{}", fleetd_infra::taskid::SECOND_TRY) } else { row.to_owned() };
    let room = helper_room(fab_bin, &room_base, seat, &own, &claim_env, second)?;
    let origin = {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(&room).args(fleetd_infra::child::QUIET_GIT).args(["config", "--get", "remote.origin.url"]).stdin(std::process::Stdio::null());
        fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(10)).ok().filter(|got| got.ok()).map(|got| got.out_text())
    };
    let land = match borrowed_land {
        Some((b_proj, _)) if target.is_some_and(|t| t.may_land) || on_team(&duty.global_dir, &canon_proj(b_proj), seat) => {
            format!("This row belongs to project {b_proj}. {}", crate::roles::land_words(&smap, origin.as_deref(), b_proj))
        }
        Some((_, lead_lands)) => lead_lands,
        None => crate::roles::land_words(&smap, origin.as_deref(), &seat_project),
    };
    let extra = note.map(str::trim).filter(|n| !n.is_empty()).map_or_else(String::new, |n| format!(" {n}"));
    let draft_rule = "Build against a DRAFT ONLY test the row names; commit it unmarked only if it guards real harm.";
    let lessons = fleetd_infra::helperplaces::helper_lessons(Some(Path::new(&room)));
    let prompt = match row.strip_prefix(READING_ROW) {
        Some(project) => reading_order(seat, project, &land),
        None => format!("You are a headless helper for seat {seat}. Work row {row} now: read it (`fab task show {row}`), do it to done, and report or close it.{extra} {draft_rule} {land} {lessons} {}", fleetd_infra::helperplaces::HELPER_PASSING_FORMS),
    };
    let mut flags = BTreeMap::new();
    flags.insert("--first-turn", prompt.as_str());
    flags.insert(PRINT_TURN, "");
    if let Some(m) = target.and_then(|t| t.model.as_deref()).map(str::trim).filter(|m| !m.is_empty()) {
        flags.insert("--model", m);
    }
    let mut tail: Vec<String> = Vec::new();
    if claude_harness(&record) {
        tail.push("-p".to_owned());
        // One `=` word: the flag takes a list, so a separate value would take the order after it too.
        let mut removed: Vec<String> = RUNNER_REMOVED_TOOLS.iter().map(|t| (*t).to_owned()).collect();
        if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY) {
            removed.push("WebSearch".to_owned());
        }
        tail.push(format!("--disallowedTools={}", removed.join(",")));
    }
    let mut helper_rec = record.clone();
    helper_rec.insert("worktree".to_owned(), json!(room.to_string_lossy()));
    helper_rec.insert("pane_host".to_owned(), json!("headless"));
    let (mut start, _) = build_start(duty, seat, &helper_rec, &room, StartReq { flags: &flags, tail: &tail, mode: StartMode::Spawn, inherited: None, exec: false, dry: false, timers: true, helper: true, restores: false })?;
    start.env.insert(start_env::HELPER_AGENT_ENV.to_owned(), helper_agent_id(seat, &own));
    if claude_harness(&record) { start_env::mark_runner(&mut start.env, &own); }
    start.title = helper_title(seat, row);
    if let Some(said) = &start.mode_said { crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("its headless helper for {row}: {said}")); }
    if claude_harness(&record) {
        let mut lacks: Vec<&str> = smap.get(crate::projection::HELPER_SERVERS_KEY).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let why = match project_mcp_for(duty, seat, &helper_rec, start.clone(), true, true) {
            Ok(projected) => {
                lacks.retain(|name| !projected.config.as_ref().is_some_and(|c| c.contains_key(*name)));
                start = projected.start;
                "its seat's inventory has none of that name".to_owned()
            }
            Err(why) => why,
        };
        if !lacks.is_empty() { crate::wake::relaunch::append_log(&duty.state_root.join("seats"), seat, &format!("its headless helper for {row} starts without the MCP server(s) {}: {why}", lacks.join(", "))); }
    }
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let host = crate::host::host_of(&hs, "headless").map_err(|e| format!("headless pane host: {e}"))?;
    let line = if start.order_second { start.order_second(&crate::fold::uuid4()) } else { start.line() };
    let host_start = crate::host::Start { cwd: start.cwd.clone(), place: None, title: start.title.clone(), line, folder: start.folder.clone(), seat: seat.to_owned(), had: None };
    let mut said = Vec::new();
    if start.order_second { said.push(crate::recipe::BEFORE_ORDER); }
    if let Some(turn) = start.first_turn.as_deref() { said.push(turn); }
    host.start_saying_all(&host_start, &said).map_err(|e| format!("headless start: {e}"))
}

/// Whether project `key`'s authored team names `seat`: the right `fleet land` asks of it. A team that does not read names nobody.
fn on_team(global: &Path, key: &str, seat: &str) -> bool {
    let team = crate::team::home_policy(global).and_then(|policy| crate::team::team_of(global, key, &policy));
    team.ok().flatten().is_some_and(|t| t.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(seat))))
}

/// The seat's own proved key and socket env for claiming a helper room before [`build_start`] runs.
fn helper_claim_env(duty: &SeatsDuty, seat: &str, smap: &Map<String, Value>) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::from([
        ("FLEET_CHAT_NAME".to_owned(), seat.to_owned()),
        ("FLEET_STATE_ROOT".to_owned(), duty.state_root.to_string_lossy().into_owned()),
        ("FLEETD_SOCK".to_owned(), socket_for(&duty.state_root, smap, seat)),
    ]);
    if let Some(home) = duty.global_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        env.insert("FLEET_HOME".to_owned(), home.to_string_lossy().into_owned());
        env.insert("FAB_HOME".to_owned(), fab_home(home).to_string_lossy().into_owned());
    }
    env.extend(key_env(&duty.global_dir, smap, seat)?);
    Ok(env)
}

/// A plain name for a seat or row in a branch/room/agent id: lowercase ASCII letters, digits, `-`, `_`, trimmed, at most
/// 48 characters.
fn helper_slug(text: &str) -> String {
    let out: String = text.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' }).collect();
    out.trim_matches('-').chars().take(48).collect()
}

/// The agent id a helper's start carries ([`start_env::HELPER_AGENT_ENV`]): `helper-<seat>-<row>`, one per seat and row.
pub fn helper_agent_id(seat: &str, row: &str) -> String {
    format!("helper-{}-{}", helper_slug(seat), helper_slug(row))
}

pub fn helper_row(agent: &str, seat: &str) -> Option<String> {
    let row = agent.strip_prefix(&format!("helper-{}-", helper_slug(seat)))?;
    if row.is_empty() { return None; }
    let row = fleetd_infra::taskid::first_try(row);
    Some(match row.rsplit_once('-') {
        Some((word, number)) if !word.is_empty() && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) => format!("{word}/{number}"),
        _ => row.to_owned(),
    })
}

/// The lane a helper for `(seat, row)` works on, without `lane/`; None: a name that makes no safe lane.
pub fn helper_lane(seat: &str, row: &str) -> Option<String> {
    let (seat, row) = (helper_slug(seat), helper_slug(row));
    (!seat.is_empty() && !row.is_empty()).then(|| format!("helper-{}-{}", &seat[..seat.len().min(24)], &row[..row.len().min(24)]))
}

/// The jobs of a checkout's project, newest first: those before the row id given, or the newest.
pub type JobsPage<'a> = &'a dyn Fn(&Path, Option<i64>) -> Result<Vec<Value>, String>;

/// The room `fab work claim` keeps for `lane` beside the repository `checkout` belongs to, when it stands.
fn standing_room(checkout: &Path, lane: &str) -> Option<PathBuf> {
    let common = PathBuf::from(git_at(checkout, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok()?.trim());
    let root = if common.file_name().is_some_and(|n| n == ".git") { common.parent().unwrap_or(&common).to_path_buf() } else { common };
    let path = PathBuf::from(format!("{}-wt", root.display())).join(lane);
    path.join(".git").exists().then_some(path)
}

/// When a file of `room` that no commit holds last changed (a removed one: its folder); None: the room is clean. Err: it did
/// not read.
pub fn room_changed_at(room: &Path) -> Result<Option<f64>, String> {
    changed_at(room, &room_said(room)?)
}

/// [`room_changed_at`] for a reader that asks every few seconds: git's list of the files is shared and kept
/// ([`fleetd_infra::roomstatus`]), their times are read now. A list that names none is not kept: a room no commit holds
/// nothing of goes to the next helper.
pub fn room_changed_at_kept(room: &Path) -> Result<Option<f64>, String> {
    static SAID: Kept<String> = Kept::new();
    let hold = |said: &String| if said.is_empty() { std::time::Duration::ZERO } else { CLEAN_HOLD };
    changed_at(room, &SAID.get(room, hold, || room_said(room))?)
}

fn room_said(room: &Path) -> Result<String, String> {
    git_at(room, &["--no-optional-locks", "status", "--porcelain", "-z", "--no-renames", "--untracked-files=all"])
}

fn changed_at(room: &Path, said: &str) -> Result<Option<f64>, String> {
    let mut last = None::<f64>;
    for name in said.split('\0').filter_map(|line| line.get(3..)) {
        let path = room.join(name);
        let meta = std::fs::symlink_metadata(&path).or_else(|_| {
            path.ancestors().skip(1).find_map(|dir| std::fs::symlink_metadata(dir).ok()).ok_or_else(|| std::io::Error::other("no folder of it stands"))
        });
        let at = meta.and_then(|m| m.modified()).map_err(|e| format!("{}: {e}", path.display()))?;
        let at = at.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        last = Some(last.map_or(at, |was| was.max(at)));
    }
    Ok(last)
}

pub fn helper_worked(duty: &SeatsDuty, seat: &str, row: &str, since: f64, repo: Option<&Path>, jobs: JobsPage<'_>) -> Result<bool, String> {
    /// fab answers 200 jobs a page: some hours of a busy project.
    const PAGES: usize = 20;
    let checkout = match repo {
        Some(path) => path.to_path_buf(),
        None => seat_checkout(duty, seat)?,
    };
    let lane = helper_lane(seat, row).ok_or_else(|| format!("seat {seat:?} or row {row:?} names no safe lane"))?;
    let git = |args: &[&str]| git_at(&checkout, args);
    // The lane, or one named after it (`<lane>-rebase`), never another row's whose number begins the same.
    let of_lane = |name: &str| name.strip_prefix(lane.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'));
    let made = git(&["log", "-g", &format!("--glob=refs/heads/lane/{lane}*"), "--date=unix", "--format=%gd%x09%gs"])?;
    if made.lines().any(|line| {
        let Some((at, act)) = line.split_once('\t') else { return false };
        let Some((name, at)) = at.trim_end_matches('}').rsplit_once("@{") else { return false };
        of_lane(name.strip_prefix("refs/heads/").unwrap_or(name).trim_start_matches("lane/")) && at.parse::<f64>().is_ok_and(|at| at >= since.floor())
            && act.starts_with("commit") && !act.starts_with("commit (merge)")
    }) {
        return Ok(true);
    }
    let named = git(&["log", "--branches", &format!("--since=@{}", since.floor()), "--fixed-strings", &format!("--grep={row}"), "--format=%B%x00"])?;
    let by_seat = |text: &str| text.lines().any(|l| l.strip_prefix("Fleet-Seat:").is_some_and(|by| by.trim().eq_ignore_ascii_case(seat)));
    if named.split('\0').any(|text| names_whole(text, row) && by_seat(text)) {
        return Ok(true);
    }
    if let Some(room) = standing_room(&checkout, &lane) {
        if room_changed_at(&room)?.is_some_and(|at| at >= since) {
            return Ok(true);
        }
    }
    let number = helper_slug(row.rsplit('/').next().unwrap_or(row));
    let own = |job: &Value| {
        let serves = |k: &str| job["serves"][k].as_str().unwrap_or_default();
        let on = serves("lane").trim_start_matches("lane/");
        serves("seat").eq_ignore_ascii_case(seat) && (of_lane(on) || on.split('-').any(|word| word == number))
    };
    let made_at = |job: &Value| job["created_ms"].as_f64().map(|ms| ms / 1000.0);
    let mut before = None;
    for _ in 0..PAGES {
        let page = jobs(&checkout, before)?;
        if page.iter().any(|job| own(job) && made_at(job).is_some_and(|at| at >= since)) {
            return Ok(true);
        }
        let Some(oldest) = page.last() else { return Ok(false) };
        if made_at(oldest).is_some_and(|at| at < since) {
            return Ok(false);
        }
        before = Some(oldest["rid"].as_i64().ok_or("a job of fab's list has no row id")?);
    }
    Err(format!("the newest {PAGES} pages of fab's jobs do not reach back to its start"))
}

pub fn helper_brought(duty: &SeatsDuty, seat: &str, row: &str, since: f64, repo: Option<&Path>, trunk_of: &dyn Fn(&Path) -> String) -> Result<Option<bool>, String> {
    let checkout = match repo {
        Some(path) => path.to_path_buf(),
        None => seat_checkout(duty, seat)?,
    };
    let lane = helper_lane(seat, row).ok_or_else(|| format!("seat {seat:?} or row {row:?} names no safe lane"))?;
    let (since, on_lane) = (format!("--since=@{}", since.floor()), format!("lane/{lane}"));
    let trunk = trunk_of(&checkout);
    let trunks = [format!("refs/remotes/origin/{trunk}"), format!("refs/heads/{trunk}")];
    let standing = git_at(&checkout, &["for-each-ref", "--format=%(refname)", &trunks[0], &trunks[1]])?;
    let Some(main) = trunks.iter().find(|name| standing.lines().any(|line| line == name.as_str())) else { return Ok(None) };
    let named = git_at(&checkout, &["log", main, &since, "--fixed-strings", &format!("--grep={row}"), &format!("--grep={on_lane}"), "--format=%B%x00"])?;
    Ok(Some(named.split('\0').any(|text| names_whole(text, row) || names_whole(text, &on_lane))))
}

/// Whether `text` names `word`, not a longer one that begins the same.
fn names_whole(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| !text[at + word.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()))
}

fn seat_checkout(duty: &SeatsDuty, seat: &str) -> Result<PathBuf, String> {
    let record = duty.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?.ok_or_else(|| format!("unknown seat {seat}: no record"))?;
    ["worktree", "directory"].iter().find_map(|k| record.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())).map(PathBuf::from)
        .ok_or_else(|| format!("{seat}'s record names no worktree or directory"))
}

fn git_at(checkout: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(checkout).args(fleetd_infra::child::QUIET_GIT).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").stdin(std::process::Stdio::null());
    let out = fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(60)).map_err(|e| format!("git log: {e}"))?;
    if out.ok() { Ok(out.out_text()) } else { Err(format!("git log: {}", out.err_text().trim())) }
}

/// Whether `fab work claim <lane>` refused because `seat` itself already holds the lane's live lease
/// (`fleetd-tasks/src/work.rs` `claim_lane`: `<res> stays held; renewal needs ... (held by <seat>; ...)`).
fn claim_held_by_self(text: &str, seat: &str) -> bool {
    text.contains("stays held") && text.contains(&format!("(held by {seat};"))
}

/// Suffix of a helper launch's refusal when this row is not this seat's to start: lane-fill skips it and goes on.
pub const ROW_INELIGIBLE_NOT_STARTING: &str = "; not starting a helper";
/// Suffix of a helper launch's refusal when a rule holds all of this seat's starts (a paid family, an account's wall):
/// lane-fill keeps the reason as its hold and counts no failure.
pub const SEAT_HELD_NOT_STARTING: &str = "; the seat is held";

/// The helper's own room for `(seat, row)`, claimed through `fab work claim <lane>` (lane `helper-<seat>-<row>`, exactly the path `fab work claim` and `fab work gc` manage: room `<repo>-wt/<lane>` on branch `lane/<lane>`, the lease's lock and later garbage collection standing on it as on any lane room; rooms made by hand are what gc never sees).
pub fn helper_claim_args(seat: &str, row: &str, second: bool) -> Result<Vec<String>, String> {
    let lane = helper_lane(seat, row).ok_or_else(|| format!("helper room: seat {seat:?} or row {row:?} names no safe lane"))?;
    let mut args = vec!["work".to_owned(), "claim".to_owned(), lane, "--ttl".to_owned(), "12h".to_owned()];
    if second {
        args.extend(["--because".to_owned(), "second try on the same row".to_owned()]);
    }
    Ok(args)
}

fn helper_room(
    fab_bin: &std::ffi::OsStr,
    seat_wt: &Path,
    seat: &str,
    row: &str,
    seat_env: &BTreeMap<String, String>,
    second: bool,
) -> Result<PathBuf, String> {
    let args = helper_claim_args(seat, row, second)?;
    let lane = args[2].clone();
    let mut cmd = std::process::Command::new(fab_bin);
    cmd.current_dir(seat_wt)
        .args(&args)
        .envs(seat_env)
        .stdin(std::process::Stdio::null());
    // Stay under the 120 s spawn reservation TTL with headroom for git-origin + pane start so a slow claim
    // fails cleanly before the lane-fill reservation expires rather than spawning after TTL expiry.
    let got = fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(90))
        .map_err(|e| format!("helper room: fab work claim {lane} did not run: {e}"))?;
    let stdout = got.out_text();
    let text = format!("{stdout}{}", got.err_text());
    if got.ok() {
        let path = stdout.lines().find_map(|l| l.split_once('\t').map(|(p, _)| p.trim())).filter(|p| !p.is_empty())
            .ok_or_else(|| format!("helper room: fab work claim {lane} named no room path: {}", text.trim()))?;
        return Ok(PathBuf::from(path));
    }
    // The claim refuses when the same seat already holds this lane's live lease (a helper that just died or was
    // replaced): the standing room is still this lane's, so reuse it; a dead grant is taken again by fab work claim.
    let standing = standing_room(seat_wt, &lane).filter(|_| claim_held_by_self(&text, seat));
    match standing {
        Some(path) => Ok(path),
        None => Err(format!("helper room: fab work claim {lane}: {}", text.trim())),
    }
}

/// A helper pane's title: whose helper it is, and on which row.
fn helper_title(seat: &str, row: &str) -> String {
    format!("{seat} helper {row}")
}

/// The alive headless panes titled for `seat`'s helpers (`{seat} helper ...`), the host's own records.
fn seat_helper_panes(duty: &SeatsDuty, seat: &str) -> Result<Vec<crate::host::Pane>, String> {
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let panes = crate::host::host_of(&hs, "headless").and_then(|host| host.list(None)).map_err(|e| format!("headless pane host: {e}"))?;
    let own = helper_title(seat, "");
    let of_seat = |title: &str| title.get(..own.len()).is_some_and(|head| head.eq_ignore_ascii_case(&own));
    Ok(panes.into_iter().filter(|p| p.alive && p.title.as_deref().is_some_and(of_seat)).collect())
}

/// How many of the helpers fleet started for `seat` ([`launch_headless_helper`]) still run, by the headless pane host's own
/// records. A seat's lane count adds them to its own subagents (duty 10 `Resident::helpers`, the one reader of this). One on
/// a row that is `starting` still holds the place reserved for its start and is counted there, so never twice; `starting` is
/// asked after the panes are listed, so one whose start ends in between is counted here.
pub fn headless_helpers_of(duty: &SeatsDuty, seat: &str, starting: &dyn Fn(&str) -> bool) -> Result<i64, String> {
    let row = |p: &crate::host::Pane| p.title.as_deref().and_then(|t| t.get(helper_title(seat, "").len()..)).unwrap_or_default().to_owned();
    Ok(seat_helper_panes(duty, seat)?.iter().filter(|p| !starting(&row(p))).count() as i64)
}

/// Whether a helper pane handle from [`launch_headless_helper`] is alive in the headless pane host right now.
pub fn headless_helper_alive(duty: &SeatsDuty, handle: &str) -> bool {
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    crate::host::headless::pane_alive(&hs, handle).unwrap_or(false)
}

#[derive(Clone, Debug)]
pub struct HeadlessSnapshot {
    panes: Vec<crate::host::Pane>,
}

impl HeadlessSnapshot {
    /// Read every living headless pane under `global`/`state_root` once. Err names what did not read.
    pub fn read(global: &Path, state_root: &Path) -> Result<Self, String> {
        let hs = DutyHostSettings { global, state_root };
        let panes = crate::host::host_of(&hs, "headless")
            .and_then(|host| host.list(None))
            .map_err(|e| format!("headless pane host: {e}"))?;
        Ok(Self { panes: panes.into_iter().filter(|p| p.alive).collect() })
    }

    /// Living headless helpers from this snapshot (optionally filtered to `seat`), oldest last output first.
    pub fn helpers(&self, seat: Option<&str>) -> Vec<HeadlessHelper> {
        let mut out: Vec<HeadlessHelper> = Vec::new();
        for pane in &self.panes {
            let Some(title) = pane.title.as_deref() else { continue };
            let Some((pane_seat, row)) = title.split_once(" helper ") else { continue };
            let (pane_seat, row) = (pane_seat.trim(), row.trim());
            if pane_seat.is_empty() || row.is_empty() {
                continue;
            }
            if let Some(want) = seat {
                if !pane_seat.eq_ignore_ascii_case(want) {
                    continue;
                }
            }
            out.push(HeadlessHelper {
                handle: pane.handle.clone(),
                seat: pane_seat.to_owned(),
                row: row.to_owned(),
                cwd: pane.cwd.clone(),
                pid: pane.leader,
                age_s: pane.last_output_s,
            });
        }
        // Oldest last output FIRST: a helper that has said nothing for an hour is the one a caller most needs to name, and
        // the one it can end. A helper the host stamped no age stands last, never ahead of one it measured.
        out.sort_by(|a, b| b.age_s.unwrap_or(f64::NEG_INFINITY)
            .partial_cmp(&a.age_s.unwrap_or(f64::NEG_INFINITY))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.handle.cmp(&b.handle)));
        out
    }

    /// Living headless helpers from this snapshot keyed by task row (`task/N` -> `headless helper <handle> of <seat>`).
    pub fn helper_owners(&self, seat: Option<&str>) -> BTreeMap<String, String> {
        let mut owners = BTreeMap::new();
        for helper in self.helpers(seat) {
            let words = helper.words();
            owners.entry(helper.row).or_insert(words);
        }
        owners
    }

    /// Rows (`task/N`) of `seat` worked by living headless helpers in this snapshot (pane title tail and room basename).
    pub fn helper_rows(&self, seat: &str) -> BTreeSet<String> {
        let own = helper_title(seat, "");
        let of_seat = |title: &str| title.get(..own.len()).is_some_and(|head| head.eq_ignore_ascii_case(&own));
        let mut rows = BTreeSet::new();
        for p in self.panes.iter().filter(|p| p.title.as_deref().is_some_and(of_seat)) {
            if let Some(title) = p.title.as_deref() {
                if let Some(tail) = title.get(own.len()..).map(str::trim).filter(|row| !row.is_empty()) {
                    rows.insert(tail.to_owned());
                    rows.extend(fleetd_infra::taskid::extract_task_ids(tail, true));
                }
            }
            if let Some(cwd) = p.cwd.as_deref() {
                if let Some(base) = Path::new(cwd).file_name().and_then(|n| n.to_str()) {
                    rows.extend(fleetd_infra::taskid::extract_task_ids(base, true));
                }
            }
        }
        rows
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HeadlessHelper {
    /// The pane host's handle (`pane_<hex>`), the id a refusal names.
    pub handle: String,
    /// Whose helper it is, as the pane title's own head.
    pub seat: String,
    /// The task row it works (`task/N`), as the pane title's own tail.
    pub row: String,
    /// The folder it runs in (its helper room), when the record names one.
    pub cwd: Option<String>,
    /// The pid leading it, when it is alive and the record names one.
    pub pid: Option<i64>,
    /// Seconds since it last printed, on the host's clock as its list returned; None when the host names no stamp.
    pub age_s: Option<f64>,
}

impl HeadlessHelper {
    pub fn words(&self) -> String {
        format!("headless helper {} of {}", self.handle, self.seat)
    }

    /// Its last output as a whole minute (`32 min`, or `48 s` under two minutes), or None when the host stamped none.
    pub fn age(&self) -> Option<String> {
        let secs = self.age_s?.max(0.0);
        Some(if secs < 120.0 { format!("{} s", secs.round() as i64) } else { format!("{} min", (secs / 60.0).round() as i64) })
    }
}

/// Every LIVING headless helper under `global`/`state_root` (optionally of `seat` only), oldest last output first: a helper that has said nothing is the one a caller most needs to name.
pub fn headless_helpers(global: &Path, state_root: &Path, seat: Option<&str>) -> Result<Vec<HeadlessHelper>, String> {
    Ok(HeadlessSnapshot::read(global, state_root)?.helpers(seat))
}

pub fn headless_helper_owners(global: &Path, state_root: &Path, seat: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    Ok(HeadlessSnapshot::read(global, state_root)?.helper_owners(seat))
}

pub(super) fn seat_start_verb(duty: &SeatsDuty, call: &Call<'_>, full_words: &[String], rest: &[String], mode: StartMode) -> Value {
    let (verb, usage) = match mode { StartMode::Start => ("start", START_USAGE), StartMode::Launch => ("launch", LAUNCH_USAGE), StartMode::Spawn => ("spawn", SPAWN_USAGE), StartMode::Resume => ("resume", RESUME_USAGE), StartMode::Relaunch => ("relaunch", RELAUNCH_USAGE) };
    let reply = |mut ans: CliAnswer| {
        if mode == StartMode::Launch && ans.rc == 1 { ans.notes.push(LAUNCH_PANE_NOTE.into()); }
        as_help(full_words, ans).to_value()
    };
    let (head, tail) = match rest.iter().position(|w| w == "--") { Some(at) => (&rest[..at], &rest[at + 1..]), None => (rest, &[][..]) };
    if asks_help(head) { return reply(CliAnswer::refuse(2, usage.into())); }
    let (mut words, mut flags, mut dry, mut i) = (Vec::new(), BTreeMap::<&str, &str>::new(), false, 0);
    while i < head.len() {
        match head[i].as_str() {
            f @ ("-i" | "--instance") if mode == StartMode::Launch => { let Some(v) = head.get(i + 1) else { return reply(CliAnswer::refuse(2, usage.into())); }; flags.insert(f, v.as_str()); i += 2; }
            f @ ("--model" | "--effort" | "--cwd" | "--room" | "--resume" | "--first-turn") => { let Some(v) = head.get(i + 1) else { return reply(CliAnswer::refuse(2, usage.into())); }; flags.insert(f, v.as_str()); i += 2; }
            "--test" if mode == StartMode::Start => { flags.insert("--test", ""); i += 1; }
            f @ ("--test-until" | "--test-for") if mode == StartMode::Start => { let Some(v) = head.get(i + 1) else { return reply(CliAnswer::refuse(2, usage.into())); }; flags.insert(f, v.as_str()); i += 2; }
            "--print" | "--dry-run" => { dry = true; i += 1; }
            "--no-first-turn" => { flags.insert("--no-first-turn", ""); i += 1; }
            o if o.starts_with("--") => return reply(CliAnswer::refuse(2, format!("fleet seat {verb}: {o} is not a flag it takes"))),
            o => { words.push(o); i += 1; }
        }
    }
    if words.len() != 1 || words[0].is_empty() || words[0].starts_with('-') { return reply(CliAnswer::refuse(2, usage.into())); }
    let mut seat = words[0].to_owned();
    if let Some(num) = flags.get("-i").or_else(|| flags.get("--instance")) {
        let Some(n) = num.parse::<usize>().ok().filter(|&n| n >= 1) else { return reply(CliAnswer::refuse(2, "fleet seat launch: -i wants a whole number from 1".into())); };
        if n > 1 { seat = format!("{seat}-{n}"); }
    }
    start_seat(duty, call, full_words, StartSpec { label: &format!("fleet seat {verb}"), verb, seat, flags: &flags, dry, no_install: false, allow_standing_rest: false, tail, mode, restores: false })
}

/// `fleet seat resume SEAT` as the boot pass asks it: its one start of a seat that ran before the boot.
pub(super) fn seat_resume_boot(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> Value {
    let full = ["seat", "resume", seat].map(str::to_owned);
    start_seat(duty, call, &full, StartSpec { label: "fleet seat resume", verb: "resume", seat: seat.to_owned(), flags: &BTreeMap::new(), dry: false, no_install: false, allow_standing_rest: false, tail: &[], mode: StartMode::Resume, restores: true })
}

/// [`seat_resume_boot`] with `line` as its first turn: the next turn of a seat with no window (duty/turndoor.rs).
pub(super) fn seat_next_turn(duty: &SeatsDuty, call: &Call<'_>, seat: &str, line: &str) -> Result<String, String> {
    let full = ["seat", "resume", seat, "--first-turn", line].map(str::to_owned);
    let flags = BTreeMap::from([("--first-turn", line)]);
    super::lifecycle::said(&start_seat(duty, call, &full, StartSpec { label: "fleet seat resume", verb: "resume", seat: seat.to_owned(), flags: &flags, dry: false, no_install: false, allow_standing_rest: false, tail: &[], mode: StartMode::Resume, restores: true }))
}

pub(super) fn seat_resume_idle(duty: &SeatsDuty, call: &Call<'_>, seat: &str) -> Value {
    let full = vec!["seat".to_owned(), "resume".to_owned(), seat.to_owned(), "--no-first-turn".to_owned()];
    let mut flags = BTreeMap::new();
    flags.insert("--no-first-turn", "");
    start_seat(duty, call, &full, StartSpec { label: "fleet seat resume", verb: "resume", seat: seat.to_owned(), flags: &flags, dry: false, no_install: false, allow_standing_rest: true, tail: &[], mode: StartMode::Resume, restores: true })
}

struct StartSpec<'a> { label: &'a str, verb: &'a str, seat: String, flags: &'a BTreeMap<&'a str, &'a str>, dry: bool, no_install: bool, allow_standing_rest: bool, tail: &'a [String], mode: StartMode,
    /// Whether it brings a seat back that ran before the box or the fleet went down ([`StartAsker::Restore`]), whoever runs the pass.
    restores: bool }

/// Whether a start's words write (its record, its home, a pane): unless they ask for help or only print (`--print`,
/// `--dry-run`) before any `--`. `fleet seat start|launch|spawn|wake|resume|relaunch` and duty 1's `fleet launch`.
pub fn start_writes<S: AsRef<str>>(rest: &[S]) -> bool {
    let head = rest.split(|w| w.as_ref() == "--").next().unwrap_or(&[]);
    !asks_help(head) && !head.iter().any(|w| matches!(w.as_ref(), "--print" | "--dry-run"))
}

/// A start's refusal beside the seat's own live process, after its name. The owner door reads it as "nothing to start".
pub const ALREADY_LIVE: &str = "is already live (its process runs)";

/// A start's refusal beside another start or relaunch of the seat.
pub(super) const STILL_STARTING: &str = "is still running";

/// How the one who asked a stop is named while it holds the seat: a stop under way is no start that runs.
pub(super) const STOPS: &str = "the stop by ";

/// Who holds `seat` ([`SeatsDuty::hold_start`]), for the refusal of whatever came meanwhile.
pub(super) fn held_by(seat: &str, holder: &str) -> String {
    match holder.strip_prefix(STOPS) {
        Some(who) => format!("{seat} is being stopped, asked by {who}, and its process has not ended yet; the same again once it has"),
        None => format!("a start or relaunch of {seat} that {holder} asked {STILL_STARTING}"),
    }
}

const LAUNCH_LABEL: &str = "fleet launch";

pub(crate) fn render_guide(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, apply: bool) -> Result<Option<PathBuf>, String> {
    render_guide_with(duty, &mut None, seat, record, apply)
}

/// [`render_guide`] reusing one lazily loaded [`GuideRender`] across multiple seats in a single pass
/// (e.g. `seatdots::Watch::look` remedying `rules` across every live seat).
pub(crate) fn render_guide_with(
    duty: &SeatsDuty,
    shared: &mut Option<GuideRender>,
    seat: &str,
    record: &Map<String, Value>,
    apply: bool,
) -> Result<Option<PathBuf>, String> {
    let mut record = record.clone();
    record.entry("seat".to_owned()).or_insert_with(|| json!(seat));
    let render = match shared {
        Some(existing) => existing,
        None => {
            let loaded = GuideRender::read(duty, &start_settings_map(&duty.global_dir)?, None, apply)?;
            shared.insert(loaded)
        }
    };
    render.render(&record, true)?;
    Ok(render.reads.target(&record)?.map(|t| t.path).filter(|p| p.is_file()))
}

/// What a guide render reads of the estate, for one start ([`render_guide`]) or for every record of a release's pass
/// (lifecycle `guides_sync_in`), and the config writer's backups dir.
pub(crate) struct GuideRender {
    pub(super) reads: crate::guide::Reads,
    /// None is a dry run: a render answers what it would write and touches nothing.
    backups: Option<PathBuf>,
}

impl GuideRender {
    /// `smap` is a start's settings map; `release_root` the release whose shipped cultures are read, None the running one.
    pub(super) fn read(duty: &SeatsDuty, smap: &Map<String, Value>, release_root: Option<&Path>, apply: bool) -> Result<GuideRender, String> {
        Ok(GuideRender {
            reads: crate::guide::Reads::read(smap, &duty.global_dir, release_root),
            backups: if apply { Some(super::lifecycle::config_backups(duty).map_err(|e| format!("seat guide: {e}"))?) } else { None },
        })
    }

    pub(super) fn render(&self, record: &Map<String, Value>, seeded: bool) -> Result<Option<PathBuf>, String> {
        self.reads.render(record, seeded, self.backups.as_deref())
    }

    pub(super) fn keep_tool_guide(&self, path: &Path, guide: &str, frame: &str) -> Result<crate::guide::ToolBlock, String> {
        crate::guide::keep_tool_guide(path, guide, frame, self.backups.as_deref())
    }
}

/// One start's preparation of the seat's own home, before its process runs: what a start writes there.
pub(super) struct HomePrep<'a> {
    /// The verb's name, heading each refusal.
    pub(super) label: &'a str,
    pub(super) seat: &'a str,
    pub(super) record: &'a Map<String, Value>,
    pub(super) cwd: &'a Path,
    pub(super) start: &'a crate::recipe::Start,
    /// A `fleet seat start` installs the prompt hook whatever the family; every other start installs its family's.
    pub(super) mode: StartMode,
    pub(super) no_install: bool,
    /// A start's `--model`, which a vendor seat's opencode config is rendered with.
    pub(super) model: Option<&'a str>,
    /// How long the folder-trust seed waits for Claude Code's config lock.
    pub(super) lock_wait: std::time::Duration,
    /// What is left of the caller's patience: a refusal after it is one nobody reads.
    pub(super) left: std::time::Duration,
    /// The folder a pending room move will put the seat in once its live process stops: `restart_moved` seeds and verifies
    /// trust there, so the OLD folder's is not checked, and an `ask` asks this one's.
    pub(super) moving_to: Option<&'a Path>,
    /// Write nothing and only say what this preparation would refuse, so a restart asks it before anyone is told and before
    /// the old process is ended. What a start only says and goes past, this goes past too.
    pub(super) ask: bool,
}

/// A home write that found its file held, still changing, too large or of a style the config writer leaves alone
/// ([`configwrite::left_alone`]) never stops a start: it is said, the file stands as it was, and the next start or release
/// writes it. Any other refusal is the start's.
fn said_and_on<T: Default>(label: &str, seat: &str, done: Result<T, String>) -> Result<T, String> {
    match done {
        Err(why) if fleetd_infra::fs::configwrite::left_alone(&why) => {
            eprintln!("{label}: {seat}'s home was left as it is ({why}); the start goes on");
            Ok(T::default())
        }
        done => done,
    }
}

/// The most a start waits to put fleet's hooks in a home that holds none, inside the 30 s a caller listens as shipped
/// (`fleetd.handler_timeout_s`); a caller with less left gets its answer sooner.
const HOOKS_WAIT: std::time::Duration = std::time::Duration::from_secs(25);

/// The seat's hook rows, before its start. The hooks are the guards, so [`said_and_on`] holds here only for a home that has
/// them already: it starts on the set it holds. A home with none waits out another writer for [`HOOKS_WAIT`] or what is `left` to its caller, and is then
/// refused before a try that could end later, as it is at once for a file no wait changes: the seat would run unguarded and nobody would see it.
fn hooks_or_refused(label: &str, seat: &str, record: &Map<String, Value>, global: &Path, settings: &Map<String, Value>, left: std::time::Duration, ask: bool) -> Result<(), String> {
    let fleet_home = global.parent().unwrap_or(global);
    use fleetd_infra::fs::configwrite::{left_alone, passing, LOCK_WAIT};
    const PAUSE: std::time::Duration = std::time::Duration::from_secs(1);
    let until = std::time::Instant::now() + HOOKS_WAIT.min(left);
    loop {
        let done = if ask {
            crate::seathooks::seat_hooks(seat, record, &global.join("seats"), fleet_home, settings, false).map(|_| ())
        } else {
            crate::seathooks::ensure_for_seat(seat, record, fleet_home, settings)
        };
        let Err(why) = &done else { return done };
        if !left_alone(why) { return done; }
        if crate::seathooks::holds_guard(record, settings) { return said_and_on(label, seat, done); }
        if !passing(why) || (!ask && std::time::Instant::now() + PAUSE + LOCK_WAIT > until) {
            return Err(format!("{why} Its home holds no fleet hooks, so it would run without a guard. Try again with `{label} {seat}`"));
        }
        // The start waits that writer out, so a question asked ahead of it refuses nothing.
        if ask { return Ok(()); }
        eprintln!("{label}: {seat} waits for its hooks ({why})");
        std::thread::sleep(PAUSE);
    }
}

/// What [`prepare_home`] refuses before it writes anything, so a restart can ask it before it ends the old process.
pub(super) fn home_refusal(duty: &SeatsDuty, label: &str, seat: &str, record: &Map<String, Value>, no_install: bool) -> Result<(), String> {
    let is_claude = claude_harness(record);
    if !no_install && homeless_claude(record).is_some() {
        return Err(format!("{label}: REFUSED - {seat}: record names no config home, so it would run on the owner's own Claude home; give it a home of its own with `{}`, then start it again. No session was started", super::rehome::rehome_line(duty, seat, record)));
    }
    // Before anything is written: a home whose entries lead out of fleet's folders is refused, in words that name the way on.
    if let Some(cdir) = record.get("config_home").and_then(Value::as_str).map(str::trim).filter(|s| is_claude && !s.is_empty()) {
        let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
        let user_home = fleet_home.parent().unwrap_or(fleet_home);
        let hub = skills_hub_dir(&duty.global_dir);
        let fleet: Vec<&Path> = [fleet_home, &duty.global_dir].into_iter().chain(hub.as_deref()).collect();
        crate::home::check_links(&crate::home::expand_tilde(cdir, user_home), user_home, &fleet)
            .map_err(|why| format!("{label}: REFUSED - {seat}'s home: {why}. No session was started"))?;
    }
    Ok(())
}

pub(super) fn prepare_home(duty: &SeatsDuty, p: HomePrep<'_>) -> Result<(), String> {
    let HomePrep { label, seat, record, cwd, start, mode, no_install, model, lock_wait, left, moving_to, ask } = p;
    let is_claude = claude_harness(record);
    home_refusal(duty, label, seat, record, no_install)?;
    if !no_install && (mode == StartMode::Start || crate::recipe::program_row(record).is_some_and(|f| f.hooks.is_some())) {
        let smap_for_hooks = hook_settings(&duty.global_dir);
        if let Err(why) = hooks_or_refused(label, seat, record, &duty.global_dir, &smap_for_hooks, left, ask) {
            return Err(format!("{label}: REFUSED - {why}; no session was started"));
        }
    }
    let guide = if no_install { None } else {
        said_and_on(label, seat, render_guide(duty, seat, record, !ask)).map_err(|why| format!("{label}: REFUSED - {why}; no session was started"))?
    };
    if is_claude {
        // A user's own agent file of a recipe's name keeps its home as it is: said, and the start goes on.
        if !no_install && !ask {
            if let Err(why) = super::lifecycle::roles_for_launch(duty, record) {
                eprintln!("{label}: {seat}'s helper recipes were not rendered ({why}); its helpers start with the ones its home holds");
            }
        }
        let trust = match (moving_to, ask) {
            (None, false) => duty.seed_for_start(seat, cwd, lock_wait).and_then(|_| duty.verify_start_trust(seat, cwd)),
            (None, true) => duty.start_trust_would_refuse(record, cwd),
            (Some(to), true) => duty.start_trust_would_refuse_pending(record, to),
            (Some(_), false) => Ok(()),
        };
        if let Err(err) = trust { return Err(format!("{label}: REFUSED - its folder trust: {err}; no session was started")); }
        if !no_install && record.get("config_home").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
            let mut rec = record.clone();
            rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
            let backups = super::lifecycle::config_backups(duty).map_err(|err| format!("{label}: the config writer's backups: {err}"))?;
            if let Err(err) = said_and_on(label, seat, super::settings::converge_seat_code_mode(&duty.global_dir, &duty.state_root, seat, &rec, !ask)) { return Err(format!("{label}: code-mode render failed: {err}")); }
            if ask { return Ok(()); }
            let roles: Vec<String> = crate::home::IDLE_COMPACTION_OFF_ROLES.iter().map(|r| (*r).to_owned()).collect();
            if let Err(err) = said_and_on(label, seat, crate::home::apply_idle_compaction(&duty.global_dir, &rec, &roles, Some(&backups)).map_err(|e| e.to_string())) { return Err(format!("{label}: idleCompaction render failed: {err}")); }
            // The other harness keys (compaction, subagent cache lifetime, skill listing; crate::harnesskeys) into this seat's
            // own home before its process starts, so a home the flip has not reached yet starts with them. A refusal is said
            // and the start goes on; the next flip renders the home.
            if let Some(cdir) = rec.get("config_home").and_then(Value::as_str) {
                if let Err(err) = super::lifecycle::harness_for_home(duty, Path::new(cdir), true) {
                    eprintln!("{label}: {seat}'s harness keys were not rendered ({err}); its home's own keys run until the next flip");
                }
            }
            if let Err(err) = said_and_on(label, seat, crate::home::retire_compaction_words(&rec, &start.env, Some(&backups)).map_err(|e| e.to_string())) { return Err(format!("{label}: compaction-word retire failed: {err}")); }
        }
        if ask { return Ok(()); }
    } else {
        if ask { return Ok(()); }
        let rsettings = DutyRecipeSettings { global: &duty.global_dir };
        let seats_root = duty.global_dir.join("seats");
        let opencode = if no_install { Ok(()) } else {
            crate::vendor_trust::ensure_opencode_config(record, &rsettings, &seats_root, model, guide.as_deref()).map_err(|err| err.to_string())
                .and_then(|_| crate::seathooks::ensure_opencode(record, &seats_root, &hook_settings(&duty.global_dir)))
        };
        if let Err(err) = opencode { return Err(format!("{label}: REFUSED - its opencode config: {err}; no session was started")); }
        let vhome = crate::vendor_trust::VendorHome { settings: &rsettings, fleet_home: duty.global_dir.parent().unwrap_or(&duty.global_dir), isolation_root: None };
        // agy's trust file is the one of the home its launch line names (an account's `HOME=`), never the fleet user's for it.
        let line_home = record.get("agent_cmd").and_then(Value::as_str).and_then(crate::foldcarry::launch_home);
        let agy_home = crate::vendor_trust::VendorHome { isolation_root: line_home.as_deref(), ..vhome };
        let trust = crate::vendor_trust::vendor_trust_at_launch(record, &vhome, start)
            .and_then(|_| if no_install { Ok(None) } else { crate::vendor_trust::ensure_agy_workspace(record, &agy_home) });
        let trust = said_and_on(label, seat, trust.map_err(|err| err.to_string()));
        if let Err(err) = trust { return Err(format!("{label}: REFUSED - its folder trust: {err}; no session was started")); }
    }
    {
        // The shipped catalog under the host's file: the raw file names no seats.vendor_cli_skills_home here, so a vendor
        // seat's skills folder never resolved and its link was never made or checked.
        let smap = start_settings_map(&duty.global_dir).unwrap_or_default();
        let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
        let user_home = fleet_home.parent().unwrap_or(fleet_home);
        let vwords = setting_words(&smap, crate::home::VENDOR_SKILLS_KEY);
        let hub = skills_hub_dir(&duty.global_dir);
        if !no_install {
            if let Some(acct_home) = crate::home::agy_launch_home(record, user_home) {
                let shared_cfg = crate::home::agy_shared_config_dir(&vwords, user_home);
                let hmap = hook_settings(&duty.global_dir);
                let shared_hooks = crate::seathooks::hooks_file_for(&hmap, "agy").map(PathBuf::from);
                let _ = crate::home::sync_agy_account_config(
                    seat,
                    &acct_home,
                    &shared_cfg,
                    shared_hooks.as_deref(),
                    hub.as_deref(),
                    fleet_home,
                    true,
                );
            }
        }
        if let Some(hub) = hub {
            let mut anchored = record.clone();
            if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::VENDOR_CLI) {
                if let Some(cdir) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    let estate = crate::home::estate_homes(&setting_words(&smap, crate::seathooks::HOOK_HOMES_KEY), fleet_home);
                    if let Ok(real) = crate::home::config_dir(Path::new(cdir), &estate, user_home) {
                        anchored.insert("config_home".to_owned(), json!(real.to_string_lossy()));
                    }
                }
            }
            let (st, detail) = crate::home::seat_skills_link(&anchored, &vwords, user_home, Some(&hub), true);
            let _ = crate::health::doctor_skills_link(&anchored, st, &detail);
        }
    }
    Ok(())
}

fn start_seat(duty: &SeatsDuty, call: &Call<'_>, full_words: &[String], spec: StartSpec<'_>) -> Value {
    let StartSpec { label, verb, seat, flags, dry, no_install, allow_standing_rest, tail, mode, restores } = spec;
    let reply = |mut ans: CliAnswer| {
        if mode == StartMode::Launch && label != LAUNCH_LABEL && ans.rc == 1 { ans.notes.push(LAUNCH_PANE_NOTE.into()); }
        as_help(full_words, ans).to_value()
    };
    if let Some(why) = crate::record::standing_owner_name_refusal(&duty.global_dir, &seat) { return reply(CliAnswer::refuse(1, format!("{label}: {why}. No session was started"))); }
    let mut record = match duty.register().get_map(&seat) {
        Ok(Some(rec)) => rec,
        Ok(None) if label == LAUNCH_LABEL => return reply(CliAnswer::refuse(1, format!("fleet launch: unknown seat {} or record UNKNOWN: `fleet seat add` records one", fleetd_infra::text::repr(&seat)))),
        Ok(None) => return reply(CliAnswer::refuse(1, format!("{label}: unknown seat '{seat}': `fleet seat add` records one"))),
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: the register did not read: {err}"))),
    };
    let mut test_value = None;
    if (flags.contains_key("--test-until") || flags.contains_key("--test-for")) && !flags.contains_key("--test") {
        return reply(CliAnswer::refuse(2, format!("{label}: --test-until and --test-for ride --test")));
    }
    if flags.contains_key("--test") {
        let Some(until_word) = flags.get("--test-until").copied() else {
            return reply(CliAnswer::refuse(2, format!("{label}: --test wants --test-until T (an ISO-8601 UTC instant or NNs/NNm/NNh/NNd)")));
        };
        let (until, why) = crate::lifecycle::parse_until(until_word, crate::record::now_epoch(), &crate::lifecycle::owner_zone(&duty.global_dir));
        let Some(until) = until else { return reply(CliAnswer::refuse(2, format!("{label}: {}", why.unwrap_or_default()))); };
        let mark = crate::record::test_mark_value(flags.get("--test-for").copied(), until);
        record.insert("test".into(), mark.clone());
        test_value = Some(mark);
    }
    if let Some(mark) = crate::record::test_mark(&record) {
        if mark.until <= crate::record::now_epoch() {
            let ended = crate::record::epoch_ts(mark.until).unwrap_or_else(|| mark.until.to_string());
            return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat}'s test ended at {ended}; a test seat does not start past its end. `fleet seat start {seat} --test --test-until T` runs it as a test again; `fleet seat set {seat} --test none --because WHY` takes the mark off an agent that stays. No session was started")));
        }
    }
    if let Ok((Some(rec), None)) = crate::record::archive_live(&duty.global_dir, &seat) {
        return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat} is archived ({}); a start of it refuses before it starts anything. `fleet seat archive {seat} --unarchive` brings it back, then `fleet seat start {seat}`. No session was started", crate::record::archive_phrase(&rec))));
    }
    if let Some(why) = elsewhere(duty, &seat) { return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}. No session was started"))); }
    if let Some(end) = super::expertwake::ended(&record, crate::record::now_epoch()) {
        if mode == StartMode::Resume && !dry && call.caller.is_some_and(fleetd_infra::duty::is_owner_press) {
            return super::expertwake::reopen(duty, call, &seat, &record);
        }
        return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat} is an expert whose goal's time ended at {end}; `fleet expert open TOPIC --goal TEXT --apply` wakes it again. No session was started")));
    }
    if mode == StartMode::Start {
        if let Err(why) = crate::seathooks::require_prompt_hook(&seat, &record) {
            return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}; no session was started")));
        }
    }
    let mut no_key = None;
    if mode == StartMode::Spawn && crate::recipe::hookless(record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE), Some(&record)) {
        // A harness that runs no fleet hook is reached only through its pane. With no key of its own every fleet command
        // in it is refused, and a seat that goes looking for one can read another seat's private key: refuse before a home
        // is written or a pane is placed, and name the pass that makes the key.
        let settings = match start_settings_map(&duty.global_dir) { Ok(s) => s, Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {err}; no session was started"))) };
        match own_key_file(&duty.global_dir, &settings, &seat) {
            Ok(OwnKey::File(_) | OwnKey::NoDir) => {}
            Ok(OwnKey::Absent) => match key_wait(&duty.global_dir, &settings, &duty.proc_root, &seat, &record) {
                Ok(None) => {}
                Ok(Some(how)) => {
                    let why = format!("{seat} runs no fleet hook and has no key file of its own, so every fleet command in it would be refused. {how}, then spawn again");
                    if !dry { return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}. No session was started"))); }
                    // A plan (--print) writes and starts nothing, so it is shown, with what a real spawn would meet now.
                    no_key = Some(why);
                }
                Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {err}; no session was started"))),
            },
            Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat}'s key file cannot be read: {err}; no session was started"))),
        }
    }
    let own_folder = record.get("worktree").and_then(Value::as_str).filter(|w| !w.is_empty()).map(Path::new);
    let beyond = Beyond {
        cwd: start_cwd(flags.get("--cwd").copied(), &record, call).filter(|cwd| Some(cwd.as_path()) != own_folder),
        session: flags.get("--resume").copied(),
        // A test mark ends in an archive, so it is no part of a start.
        more: if !tail.is_empty() { Some("a program argument after --") } else { flags.contains_key("--test").then_some("a test mark (--test)") },
    };
    if let Err(ans) = require_act(duty, call, label, verb, &seat, &record, &beyond) { return reply(ans); }
    if let Err(why) = isolated_seat_refusal(duty, &seat, label) { return reply(CliAnswer::refuse(1, why)); }
    if let Err(why) = paid_start_refusal(duty, &record, label) { return reply(CliAnswer::refuse(1, why)); }
    let asker = match StartAsker::of(duty, call) { StartAsker::Fresh if restores => StartAsker::Restore, asker => asker };
    let account = match account_at_start(duty, &seat, &mut record, label, asker, dry) {
        Ok(said) => said,
        Err(why) => return reply(CliAnswer::refuse(1, why)),
    };
    let reply = |mut ans: CliAnswer| { ans.notes.extend(account.clone()); reply(ans) };
    if let Some(why) = (mode != StartMode::Launch).then(|| crate::wake::policy::marked_down(&record, &seat)).flatten() {
        return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}; no session was started")));
    }
    // An ordinary rest suppresses the first turn's waiter. Refuse before preparing a home or starting a proxy;
    // only a seat close records a session for resume and authorizes the rest to end on success.
    let rest = (mode != StartMode::Launch).then(|| crate::wake::read::rest_record(&duty.global_dir, &seat));
    if let Some(rest) = &rest {
        // The process-gone proof also needs this session to check for a live transcript holder.
        if let crate::wake::Reader::Read(r) = rest {
            record = with_closed_session(r, record);
        }
        // A dry run is refused in the same words: a plan that passes where the real run refuses names a start that cannot be.
        // A restore is not a person's request to undo a close, even if it arrived after the boot pass picked this seat.
        let reopening = !restores && matches!(rest, crate::wake::Reader::Read(r) if r.rest.get(crate::wake::rest::CLOSED).is_some_and(Value::is_object));
        if !allow_standing_rest && !reopening {
            if let Some(why) = crate::wake::policy::standing_rest(rest, &seat, record::now_epoch(), false, &crate::wake::rest::owner_names(&duty.global_dir)) {
                return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}; no session was started")));
            }
        }
        // A close over the owner's own pause leaves that pause under it (`rest::BEFORE`): a start of the closed seat is not its end.
        if let crate::wake::Reader::Read(r) = rest {
            let by = call.caller_text("name").unwrap_or("a caller with no name");
            if let Some(why) = (!allow_standing_rest).then(|| crate::wake::rest::undo_refusal(&duty.global_dir, &seat, r, by, None, record::now_epoch())).flatten() {
                return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}; no session was started")));
            }
        }
    }
    // ONE START OR RELAUNCH OF A SEAT AT A TIME: a start asked while the seat's relaunch was between its stop and its
    // start, or beside another start, read no process and made the second one. Held to this start's record; a plan
    // holds none.
    let _held = if dry { None } else {
        match duty.hold_start(&seat, call.caller_text("name").unwrap_or("caller")) {
            Ok(held) => Some(held),
            Err(holder) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {}. No session was started", held_by(&seat, &holder)))),
        }
    };
    // A stop can finish after the waker picked this seat, even after our first record read. Check under
    // the same hold seat_stop keeps through publication. Only an explicit start may undo that stop.
    if restores {
        let current = match duty.register().get_map(&seat) {
            Ok(Some(current)) => current,
            Ok(None) => return reply(CliAnswer::refuse(1, format!("{label}: unknown seat '{seat}'"))),
            Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: the register did not read: {err}"))),
        };
        if let Some(why) = crate::wake::rest::stop_words(&current) {
            return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat} is {why}; no session was started")));
        }
    }
    // A PENDING ROOM MOVE (`fleet seat set --cwd NEW --move` asked while the seat ran) applies here, before the cwd is read,
    // when the seat runs nothing: its rest, or between a stop and this start (super::seatset::PENDING_MOVE). A plan moves nothing.
    let moved = if dry { None } else {
        let (rec, line) = super::seatset::pending_at_start(duty, &seat, record);
        record = rec;
        line
    };
    // The move can refresh the register. Apply the close's fallback to the record we actually start.
    if let Some(crate::wake::Reader::Read(r)) = &rest {
        record = with_closed_session(r, record);
    }
    let Some(cwd) = start_cwd(flags.get("--cwd").copied(), &record, call) else {
        return reply(CliAnswer::refuse(1, format!("{label}: {seat} has no cwd or worktree")));
    };
    if let Some(why) = (!super::observations::is_remote_node(&record)).then(|| folder_gone(&seat, &cwd)).flatten() {
        return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat}: {why}; no session was started")));
    }
    let renders = !no_install && crate::proxy::renders_config(&record);
    let pre_rendered = !dry && renders && crate::proxytriple::start_port(&record).is_none();
    if pre_rendered {
        if let Some(ensure) = &duty.proxy_ensure { if let Err(err) = ensure(&record) { return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - proxy config: {err}; no session was started"))); } }
    }
    let inherited = call.request.get("env").and_then(Value::as_object);
    // A host's pane handle is not proof of an agent: a spawn's program is looked up in the build, before a plan is
    // printed, a home prepared or a pane asked for.
    let (start, _) = match build_start(duty, &seat, &record, &cwd, StartReq { flags, tail, mode, inherited, exec: mode == StartMode::Launch && !dry, dry, timers: true, helper: false, restores }) {
        Ok(built) => built,
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: {err}"))),
    };
    // A start never runs beside the seat's own live process. `fleet seat relaunch` replaces a live seat; `fleet seat
    // close` sets it down first. A dry run of the seat is refused here too; `fleet launch --print` only prints a line.
    let census = duty.walk_census();
    if !dry || mode != StartMode::Launch {
        match crate::wake::relaunch::process_gone(&seat, &record, &census, &duty.proc_root) {
            crate::wake::relaunch::ProcessGone::Gone => {}
            crate::wake::relaunch::ProcessGone::Live => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat} {ALREADY_LIVE}; `fleet seat relaunch {seat}` replaces it, `fleet seat close {seat} --because TEXT` sets it down. No session was started"))),
            // A process set that did not read is no proof that nothing runs: held, as the relaunch holds it. What its old pane runs
            // is into_its_pane's to judge: a pane in use is left alone and the seat opens a new tab.
            crate::wake::relaunch::ProcessGone::Unknown => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat}: {}, so whether its process still runs is UNKNOWN. No session was started", crate::wake::relaunch::unknown_why(&seat, &record, &census, &duty.proc_root)))),
        }
    }
    if dry {
        let mut lines = vec![start.line()];
        if mode != StartMode::Launch {
            lines.push(first_turn_plan(&start));
        }
        // `fleet launch --print` is one line a script runs, so what is said beside it goes to the notes, as at a real launch.
        let mut notes = Vec::new();
        if mode == StartMode::Launch { notes.extend(start.mode_said.clone()); } else { lines.extend(start.mode_said.clone()); }
        lines.extend(duty.start_trust_warning(&seat, &record, &cwd, mode != StartMode::Launch));
        lines.extend(no_key.map(|why| format!("a real spawn now is refused: {why}")));
        return reply(CliAnswer { lines, notes, rc: 0 });
    }
    let prep = HomePrep { label, seat: &seat, record: &record, cwd: &cwd, start: &start, mode, no_install, model: flags.get("--model").copied(), lock_wait: crate::home::CLAUDE_LOCK_WAIT.min(call.left()), left: call.left(), moving_to: None, ask: false };
    if let Err(refused) = prepare_home(duty, prep) { return reply(CliAnswer::refuse(1, refused)); }
    if mode != StartMode::Launch {
        match duty.start_trust_refusal(&seat, &record, &cwd) {
            Ok(Some(why)) => return reply(CliAnswer::refuse(1, format!("{label}: {TRUST_STOP}{why}; no session was started"))),
            Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - its folder trust did not read: {err}; no session was started"))),
            Ok(None) => {}
        }
    }
    if renders && !pre_rendered {
        if let Some(ensure) = &duty.proxy_ensure { if let Err(err) = ensure(&record) { return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - proxy config: {err}; no session was started"))); } }
    }
    if mode != StartMode::Launch {
        if let Some(why) = duty.proxy_refusal(&seat, &record) {
            return reply(CliAnswer::refuse(1, format!("fleet seat: refusing to {verb} {seat}: {why}")));
        }
    }
    let mut start = match project_mcp(duty, &seat, &record, start, !no_install) {
        Ok(start) => start,
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - MCP preparation: {err}; no session was started"))),
    };
    let desk = super::desk::before_start(duty, &seat, &record, Path::new(&start.cwd), Some(call.left()));
    if let Some(line) = &desk { start.add_to_turn(line); }
    if mode == StartMode::Launch {
        if !no_install {
            let release_commit = super::settings::launch_release_commit(&duty.global_dir, &seat);
            if let Err(err) = duty.register().note_launch(&seat, start.minted.as_deref(), release_commit.as_deref()) {
                return reply(CliAnswer::refuse(1, format!("{label}: {seat}'s launch record did not update: {err}; no session was started")));
            }
        }
        let asked_by = call.caller_text("name").unwrap_or("caller");
        let sess_note = start.session.as_deref().map(|s| format!(" session={s}")).unwrap_or_default();
        crate::wake::relaunch::append_log(
            &duty.state_root.join("seats"),
            &seat,
            &format!("{label} by {asked_by}: launched{sess_note} in {}{}", start.cwd, start.mode_note()),
        );
        let inherited_path = call.request.get("env").and_then(|e| e.get("PATH")).and_then(Value::as_str);
        let notes: Vec<String> = std::iter::once(takeover_note(&seat)).chain(start.mode_said.clone()).chain(duty.start_trust_warning(&seat, &record, &cwd, false)).chain(crate::team::join_at_open(&duty.global_dir, &seat, &record, call.caller)).chain(desk).chain(account.clone()).collect();
        return json!({"lines": [], "notes": notes, "rc": 0, "exec": {"argv": start.argv, "env": start.exec_env(inherited_path), "cwd": start.cwd, "unset": start.exec_unset()}});
    }
    let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), verb) { Ok(h) => h, Err(e) => return reply(CliAnswer::refuse(1, e)) };
    let mut host_start = match placed(host.as_ref(), &seat, &record, &start, false) {
        Ok(s) => s,
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - the pane host cannot place the pane ({err}); no session was started"))),
    };
    let release_commit = super::settings::launch_release_commit(&duty.global_dir, &seat);
    // Read after the seed above and before the pane starts: what is still untrusted now is what this start meets.
    let trust_warning = duty.start_trust_warning(&seat, &record, &cwd, true);
    into_its_pane(duty, &seat, &record, &census, &mut host_start);
    // A resumed session's helpers were cut with its last process, whatever ended it: listed before this one starts any.
    let resumed = start.session.clone().filter(|_| start.minted.is_none());
    // A counted seat's list is said by a fresh conversation too: each helper in it can be started again from its brief.
    let records = duty.state_root.join("seats");
    let left = crate::helperdoor::read(&records, &seat).filter(|d| resumed.is_none() && d.counted && d.phase == crate::helperdoor::Phase::Stopped);
    if let Some(session) = &resumed {
        start.set_helpers(super::relaunch::final_helpers(duty, &seat, &record, Some(session)));
        host_start.line = start.line();
    } else if let Some(door) = &left {
        start.set_helpers(crate::helperdoor::first_turn(door, &records));
        host_start.line = start.line();
    }
    // Preparation can outlast a close. Check the whole intent again at the pane boundary, including an idle restore's.
    if rest.as_ref().is_some_and(|before| *before != crate::wake::read::rest_record(&duty.global_dir, &seat)) {
        return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat}'s rest changed during start; no session was started")));
    }
    let started = crate::rehome::Started::on(&record);
    let from = record::now_epoch();
    match host.start_saying(&host_start, start.first_turn.as_deref()) {
        Ok(handle) => {
            let helpers = (resumed.is_some() || left.is_some()).then(|| super::relaunch::door_started(duty, &seat, from)).flatten();
            let landed = host.landed(&handle);
            let (session, role) = (published_session(&record, &start), start_role(duty, &seat, &record));
            let asked_by = seat_caller(duty, call.caller_text("name"));
            let launch = crate::wake::rebind::Launch { handle: &handle, pane_key: landed.pane_key.as_deref(), by: verb, asked_by, session: session.as_deref(), role: role.as_deref(), started: started.as_ref() };
            if let (_, Err(why)) = confirm_and_record(duty, &seat, &record, &launch, release_commit.as_deref()) {
                return reply(CliAnswer::refuse(1, format!("{label}: {seat} IS RUNNING in {handle}: its start went in, but the record did not update: {why}; do not start again, that would put a second one beside it. Bind the record to the pane that runs with `fleet seat rebind {seat} --apply`, then read `fleet seat where {seat}` for its rest and its archive")));
            }
            if !super::observations::is_remote_node(&record) { crate::waketick::note_started(&duty.global_dir, &seat, session.as_deref(), record::now_epoch()); }
            let join_note = join_started(duty, &seat, &record, &start);
            let asked_by = call.caller_text("name").unwrap_or("caller");
            let sess_note = session.as_deref().map(|s| format!(" session={s}")).unwrap_or_default();
            crate::wake::relaunch::append_log(
                &duty.state_root.join("seats"),
                &seat,
                &format!("{label} by {asked_by}: started handle={handle}{sess_note} in {}{}", start.cwd, start.mode_note()),
            );
            let grouped = super::tiergroup::into_tier_group(duty, host.as_ref(), &seat, &record, host_start.had.as_ref(), landed.pane_key.as_deref());
            // Looked at once the start is confirmed and recorded: a CLI draws its page a second or so after its pane opens.
            // One drawn later still is the prompt watch's to say. The rc stays 0, as a relaunch's does: the start went in, and
            // the boot pass, the wall door and `fleet fleet wake` count any other rc as a failed start and ask again.
            let waits = waits_at_page(duty, host.as_ref(), &seat, &handle, &record);
            duty.live_set_due.store(true, std::sync::atomic::Ordering::Release);
            let mut lines = vec![format!("fleet seat {verb} {seat}: {}", waits.unwrap_or_else(|| format!("started handle={handle}")))];
            // A seat starts others from its own room, so only a person is told how to bring the agent to where they are.
            let typed_in = call.request.get("cwd").and_then(Value::as_str).filter(|_| !restores && !flags.contains_key("--cwd") && seat_caller(duty, call.caller_text("name")).is_none() && !super::observations::is_remote_node(&record));
            lines.extend(works_in(&seat, &start.cwd, typed_in, full_words));
            lines.extend(join_note);
            note_test(duty, &seat, test_value.as_ref(), &mut lines);
            lines.extend(start.mode_said.clone().into_iter().chain(moved).chain(desk).map(|line| format!("  {line}")));
            lines.extend(helpers.map(|line| format!("  {line}")));
            lines.extend(landed.said.into_iter().chain(grouped).map(|words| format!("  {words}")));
            lines.extend(trust_warning.map(|words| format!("  {words}")));
            lines.extend(crate::team::join_at_open(&duty.global_dir, &seat, &record, call.caller).into_iter().map(|words| format!("  {words}")));
            if let Some(turn) = start.typed_turn.as_deref() { lines.push(format!("  {}", arm_typed_turn(duty, &seat, &handle, turn))); }
            if let Some(watch) = arm_prompt_answer(duty, &seat, &handle, &record) { lines.push(format!("  {watch}")); }
            // Only a start somebody asked for ends the close it started from, never a restore. end_over checks writer and times, not
            // changed contents (including an owner's pause underneath) or permission. Check both before that guard.
            if let (false, Some(before @ crate::wake::Reader::Read(was))) = (restores, &rest) {
                use crate::wake::rest::{self, Unwritten};
                let now = record::now_epoch();
                let by = call.caller_text("name").unwrap_or("owner");
                if !rest::over(was, now) && was.rest.get(rest::CLOSED).is_some_and(Value::is_object) {
                    let because = Some(if mode == StartMode::Resume { "resumed" } else { "started" });
                    if let Some(why) = rest::undo_refusal(&duty.global_dir, &seat, was, by, because, now) {
                        lines.push(format!("  its rest did NOT end: {why}"));
                    } else if *before == crate::wake::read::rest_record(&duty.global_dir, &seat) {
                        match rest::end_over(&duty.global_dir, &seat, was, by, "owner", because, now) {
                            Ok(()) => lines.push(format!("  its rest ended: it was {}", rest::phrase_named(was, &rest::owner_names(&duty.global_dir)))),
                            Err(Unwritten::Replaced(_)) => {}
                            Err(Unwritten::Failed(err)) => lines.push(format!("  its rest did NOT end: {err}; `fleet seat rest {seat} --end` ends it")),
                        }
                    }
                }
            }
            if let Some(mounted) = host.mount_of(&handle).filter(|m| matches!(m.as_str(), "orphan" | "unknown")) {
                let why = if mounted == "orphan" { "still orphaned after the attach" } else { "the pane list did not read" };
                lines.push(format!("  {}: its pane {handle} has no proven tab ({why}); the live set's rebind tries again, and `fleet seat rebind {seat} --apply` does it now", mounted.to_uppercase()));
            }
            if let Some(line) = pane_quota_line(duty, &record, &seat, &handle) { lines.push(line); }
            reply(CliAnswer::out(0, lines))
        }
        Err(err) => reply(CliAnswer::refuse(1, format!("{label}: host start failed: {err}"))),
    }
}

/// The page the pane a start made waits at, in the words the start answers with ([`crate::cliprompt::waits`]). `record` is
/// the seat's record just written, read for the program whose own sign-in page the pane may be standing at.
pub(super) fn waits_at_page(duty: &SeatsDuty, host: &dyn crate::host::PaneHost, seat: &str, handle: &str, record: &Map<String, Value>) -> Option<String> {
    let rows = crate::cliprompt::guarding(&super::DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root });
    crate::cliprompt::waits(&host.tail(handle, 40).ok()?, &rows, seat, handle, record)
}

pub(super) fn pane_quota_line(duty: &SeatsDuty, record: &Map<String, Value>, seat: &str, handle: &str) -> Option<String> {
    let settings = DutyRecipeSettings { global: &duty.global_dir };
    let mut record = record.clone();
    record.remove("session_pid");
    record.remove("session_pid_identity");
    let handle = handle.to_owned();
    let pane = move || {
        duty
            .read_panes()
            .ok()?
            .into_iter()
            .find(|p| p.handle == handle)
            .map(|p| crate::panequota::PaneRef { handle: p.handle, leader: p.leader.map(i64::from) })
    };
    let run = duty.panequota_run.clone();
    let default_run: &dyn Fn(&[String]) -> Result<(), String> = &crate::panequota::systemctl;
    let run: &dyn Fn(&[String]) -> Result<(), String> = match run.as_deref() {
        Some(bound) => bound,
        None => default_run,
    };
    crate::panequota::after_start(&settings, seat, &record, &pane, &duty.proc_root, run, &std::thread::sleep)
}

/// The record a resume starts from: `record` itself, or, when it names no session, `record` with the session the
/// standing rest's close recorded (`wake::rest::CLOSED`).
fn with_closed_session(rest: &crate::wake::rest::RestRecord, mut record: Map<String, Value>) -> Map<String, Value> {
    if record.get("session").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
        return record;
    }
    if let Some(session) = rest.rest.get(crate::wake::rest::CLOSED).and_then(|c| c.get("session")).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        record.insert("session".into(), json!(session));
    }
    record
}


impl SeatsDuty {
    pub(super) fn proxy_refusal(&self, seat: &str, record: &Map<String, Value>) -> Option<String> {
        let units = self.proxy_units.as_ref()?;
        let raw = if self.fact_settings.is_some() { None } else { read_settings_map(&self.global_dir).ok() };
        let setting = |key: &str| self.start_setting(raw.as_ref(), key);
        crate::proxy::ensure_for_start(seat, record, &setting, &self.proc_root, units.as_ref())
    }

    /// One setting a start reads: through the bound fold when the front bound one, else the raw settings file `raw`.
    fn start_setting(&self, raw: Option<&Map<String, Value>>, key: &str) -> Option<Value> {
        match (&self.fact_settings, raw) { (Some(_), _) => self.fold_setting(key), (None, Some(map)) => map.get(key).cloned(), (None, None) => None }
    }

    /// The proxy triple a claude-proxy start of `seat` carries ([`crate::proxytriple::start_triple`]), the wall-hold front probed
    /// for real; Err refuses the start.
    fn proxy_triple(&self, seat: &str, record: &Map<String, Value>, raw: &Map<String, Value>) -> Result<crate::proxytriple::Triple, String> {
        let setting = |key: &str| self.start_setting(Some(raw), key);
        crate::proxytriple::start_triple(seat, record, &setting, &crate::proxytriple::front_health)
    }

    pub fn launch(&self, call: &Call<'_>, words: &[String]) -> Result<Value, Refusal> {
        let _ = self.deny_gate()?;
        let usage = || CliAnswer::refuse(2, LAUNCH_SPEC_USAGE.into()).as_help(words).to_value();
        let args = words.get(1..).unwrap_or_default();
        let (head, tail) = match args.iter().position(|w| w == "--") { Some(at) => (&args[..at], &args[at + 1..]), None => (args, &[][..]) };
        let valued = ["--seat", "--cwd", "--model", "--effort", "--room", "--role", "--resume"];
        let switches = ["--print", "--dry-run", "--no-install", "--from-launcher"];
        let flags = match fleetd_infra::argv::verb_parse(head, &valued, &switches) {
            Ok((positionals, flags)) if positionals.is_empty() => flags,
            Ok(_) | Err(fleetd_infra::argv::VerbStop::Usage(_)) => return Ok(usage()),
            Err(fleetd_infra::argv::VerbStop::NotServed(word)) => return Ok(not_served_flag(&word).to_value()),
        };
        let Some(Some(seat)) = flags.get("--seat") else { return Ok(usage()) };
        let start_flags: BTreeMap<&str, &str> = ["--cwd", "--model", "--effort", "--room", "--resume"].into_iter()
            .filter_map(|k| flags.get(k).and_then(Option::as_deref).map(|v| (k, v))).collect();
        let dry = flags.contains_key("--print") || flags.contains_key("--dry-run");
        let spec = StartSpec { label: LAUNCH_LABEL, verb: "launch", seat: seat.clone(), flags: &start_flags, dry, no_install: flags.contains_key("--no-install"), allow_standing_rest: false, tail, mode: StartMode::Launch, restores: false };
        Ok(start_seat(self, call, words, spec))
    }

    pub(super) fn seat_start_home(&self, seat: &str) -> Result<Option<(PathBuf, Option<PathBuf>)>, crate::Error> {
        let Some(record) = self.register().get_map(seat)? else { return Err(crate::Error::not_found(format!("no seat record for {seat}"))); };
        let Some(cdir) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Ok(None); };
        Ok(Some((PathBuf::from(cdir), crate::home::minted_cwd(&record))))
    }

    pub fn seed_for_start(&self, seat: &str, cwd: &Path, lock_wait: std::time::Duration) -> Result<Option<PathBuf>, crate::Error> {
        let Some((cdir, minted)) = self.seat_start_home(seat)? else { return Ok(None); };
        // Preferences go to a Claude home only (a vendor CLI's home is none of Claude Code's); permissions to an approved one.
        let claude = self.register().get_map(seat)?.is_some_and(|record| claude_harness(&record));
        let prefs = claude.then(|| self.claude_prefs());
        let seeded = crate::home::seed_claude_state(&cdir, cwd, minted.as_deref(), prefs.as_ref(), lock_wait, 3)?;
        self.fill_flags(seat, &cdir)?;
        Ok(seeded)
    }

    /// The preferences a Claude home's start seeds: the first-run theme and the PR status footer
    /// ([`crate::home::PR_STATUS_FOOTER_DEFAULT`], off).
    pub(crate) fn claude_prefs(&self) -> crate::home::ClaudePrefs {
        crate::home::ClaudePrefs { theme: self.first_run_theme(), pr_status_footer: crate::home::PR_STATUS_FOOTER_DEFAULT }
    }

    /// A proxy home made since the last flag fetch has none, and Claude Code reads its flags once, as it starts:
    /// without them the seat waits for the whole summary at every compaction.
    fn fill_flags(&self, seat: &str, home: &Path) -> Result<(), crate::Error> {
        let keys = ["bones.precompute.enabled", "precompute.force_flags", "precompute.seats",
            "precompute.arm_fractions", "compaction.profiles", "compaction.profile_of", "seats.native_family"];
        let settings: Map<String, Value> = keys.iter().filter_map(|k| Some(((*k).to_owned(), self.fold_setting(k)?))).collect();
        let record = self.register().get_map(seat)?.unwrap_or_default();
        let proxy = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY);
        if !proxy || settings.get(keys[0]) == Some(&Value::Bool(false))
            || !precompute_opted_in(seat, record.get("family").and_then(Value::as_str), true, &settings) { return Ok(()); }
        let force = settings.get(keys[1]).and_then(Value::as_array).map_or_else(|| vec!["tengu_sepia_moth".to_owned()],
            |all| all.iter().filter_map(Value::as_str).filter(|w| !w.is_empty() && *w != "none").map(str::to_owned).collect());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        if let Some((false, why)) = fleetd_bones::precompute::fill_empty_home(&self.global_dir, home, &force, now) {
            eprintln!("{seat}: its home has no precompute flags and did not take them ({why}); it waits for the whole summary at a compaction");
        }
        let named = crate::profiles::Named::of(&self.global_dir, seat, &record, settings.get("seats.native_family").and_then(Value::as_str));
        let arm = crate::profiles::arms(|k| settings.get(k), named.who());
        if let Some((false, why)) = fleetd_bones::precompute::apply_arm(&self.global_dir, home, arm) {
            eprintln!("{seat}: its home did not take precompute.arm_fractions ({why})");
        }
        Ok(())
    }

    /// The theme a fresh home's first-run page is answered with (prior default of seats.claude_first_run_theme).
    pub(crate) fn first_run_theme(&self) -> String {
        crate::home::FIRST_RUN_THEME_DEFAULT.to_owned()
    }

    pub(super) fn start_trust_warning(&self, seat: &str, record: &Map<String, Value>, cwd: &Path, watched: bool) -> Option<String> {
        if !claude_harness(record) { return None; }
        let (home, minted) = self.seat_start_home(seat).ok().flatten()?;
        match crate::home::start_trust(&home, cwd, minted.as_deref()) {
            Ok(trust) if watched => self.trust_words(&trust, cwd),
            Ok(trust) => trust.warning(cwd),
            Err(err) => Some(crate::home::trust_unread(&err)),
        }
    }

    /// WHETHER THE WATCH OF A PANE START ANSWERS THE FOLDER-TRUST PAGE in `cwd`.
    fn trust_page_answer(&self, trust: &crate::home::StartTrust, cwd: &Path) -> Option<Result<f64, String>> {
        matches!(trust, crate::home::StartTrust::Untrusted(_)).then(|| {
            let registered = match crate::home::proven_checkout(cwd) {
                Some((repo, linked)) => crate::team::registered_checkout(&self.global_dir, &repo)?.then_some(linked),
                None => None,
            };
            let linked = registered.ok_or_else(|| format!("{} is no checkout of a registered project, so no row of {} is asked", cwd.display(), crate::cliprompt::KEY))?;
            crate::cliprompt::answers_trust(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }, linked, self.timings.blocking_prompt_watch_s)
        })
    }

    /// What a pane start in `cwd` says of `trust`: that the page is answered, else [`crate::home::StartTrust::warning`].
    pub(super) fn trust_words(&self, trust: &crate::home::StartTrust, cwd: &Path) -> Option<String> {
        match self.trust_page_answer(trust, cwd) {
            Some(Ok(window_s)) => Some(format!("the target home does not trust {} yet: Claude Code's folder-trust page there is answered by {}, for {window_s:.0} s after the pane opens",
                cwd.display(), crate::cliprompt::KEY)),
            _ => trust.warning(cwd),
        }
    }

    /// [`crate::home::start_trust_refusal`] for a start whose pane is watched: None too when the watch answers the page.
    pub(super) fn pane_trust_refusal(&self, home: &Path, cwd: &Path, minted: Option<&Path>) -> Result<Option<String>, crate::Error> {
        let Some(why) = crate::home::start_trust_refusal(home, cwd, minted)? else { return Ok(None); };
        Ok(match self.trust_page_answer(&crate::home::start_trust(home, cwd, minted)?, cwd) {
            Some(Ok(_)) => None,
            Some(Err(unanswered)) => Some(format!("{why}; {unanswered}")),
            None => Some(why),
        })
    }

    /// Refusal for a plain pane start whose home does not trust `cwd` ([`Self::pane_trust_refusal`]).
    pub(super) fn start_trust_refusal(&self, seat: &str, record: &Map<String, Value>, cwd: &Path) -> Result<Option<String>, crate::Error> {
        if !claude_harness(record) { return Ok(None); }
        let Some((home, minted)) = self.seat_start_home(seat)? else { return Ok(None); };
        self.pane_trust_refusal(&home, cwd, minted.as_deref())
    }

    /// What the start's seed and re-read would refuse, asked with nothing written ([`crate::home::claude_trust_would_refuse`]).
    pub(super) fn start_trust_would_refuse(&self, record: &Map<String, Value>, cwd: &Path) -> Result<(), crate::Error> {
        let Some(home) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Ok(()); };
        match crate::home::claude_trust_would_refuse(Path::new(home), cwd, crate::home::minted_cwd(record).as_deref())? { Some(why) => Err(crate::Error::refused(why)), None => Ok(()) }
    }

    /// What a pending room move's destination `to` would refuse, asked with nothing written ([`crate::home::claude_trust_would_refuse_pending`]).
    pub(super) fn start_trust_would_refuse_pending(&self, record: &Map<String, Value>, to: &Path) -> Result<(), crate::Error> {
        let Some(home) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Ok(()); };
        match crate::home::claude_trust_would_refuse_pending(Path::new(home), to, crate::home::minted_cwd(record).is_some())? { Some(why) => Err(crate::Error::refused(why)), None => Ok(()) }
    }

    pub fn verify_start_trust(&self, seat: &str, cwd: &Path) -> Result<(), crate::Error> {
        let Some((cdir, minted)) = self.seat_start_home(seat)? else { return Ok(()); };
        match crate::home::claude_trust_held(&cdir, cwd, minted.as_deref())? { Some(why) => Err(crate::Error::refused(why)), None => Ok(()) }
    }
}

#[cfg(test)]
mod purpose_tests {
    use super::*;

    /// A role word a setting alone names has its purpose line, for the seat whose record names it and for one that only
    /// behaves by it; the recorded role stays what the record says.
    #[test]
    fn a_purpose_line_follows_the_role_a_seat_behaves_by() {
        let settings = json!({
            "seats.role_traits": ["seat:seat-a=as:front-door"],
            "seats.purpose_lines": ["lead=You lead {project}.", "front-door=You are the door of {project}."],
        });
        let settings = settings.as_object().unwrap();
        let line = |seat: &str, role: &str| purpose_line(Path::new("/nonexistent"), settings, seat, json!({"role": role, "project": "p"}).as_object().unwrap());
        assert_eq!(line("seat-a", "lead"), "You are the door of p.");
        assert_eq!(line("seat-b", "front-door"), "You are the door of p.");
        assert_eq!(line("seat-b", "lead"), "You lead p.");
    }

    #[test]
    fn a_test_seat_says_so_in_its_first_turn_and_pane_title() {
        let settings = json!({"seats.purpose_lines": ["worker=You work."], "clock.zone": "UTC"}).as_object().unwrap().clone();
        let until = 1767225600.0f64;
        let record = json!({"role": "worker", "test": {"for": "stand-in for task/24738", "until": until}}).as_object().unwrap().clone();
        let line = purpose_line(Path::new("/nonexistent"), &settings, "seat-a", &record);
        assert!(line.starts_with("You are a TEST seat for stand-in for task/24738, ending 2026-01-01T00:00:00Z ("), "{line}");
        // `day_clock` writes the year only when today is in another, so the date is asserted without it.
        assert!(line.contains("Thursday Jan 1") && line.contains("12:00 AM, UTC, ") && line.contains(" h ago)."), "{line}");
        // The same end read on the owner's own zone, and one still ahead: the weekday carries the other day.
        let pacific = json!({"seats.purpose_lines": ["worker=You work."], "clock.zone": "America/Los_Angeles"}).as_object().unwrap().clone();
        let ahead = crate::record::now_epoch() + 28.0 * 3600.0;
        let words = test_end_words(&pacific, ahead, crate::record::now_epoch());
        let (year, month, day) = fleetd_infra::time::Zone::load(std::path::Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap().date_at(ahead as i64);
        let names = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
        let weekday = names[(fleetd_infra::time::days_from_civil(year, month, day) + 4).rem_euclid(7) as usize];
        assert!(words.starts_with(weekday), "{words}");
        assert!(words.ends_with("28 h from now"), "{words}");
        assert!(test_end_words(&settings, ahead, crate::record::now_epoch()).ends_with("28 h from now"), "{words}");
        assert!(line.contains("run `fleet seat stop seat-a`"), "{line}");
        assert!(line.contains("You work."), "the role line still follows: {line}");

        let dir = std::env::temp_dir().join(format!("g5-test-title-{}", std::process::id()));
        let title = pane_title("seat-a", &record, &dir, &settings);
        assert!(title.starts_with("TEST seat-a"), "{title}");
        let plain = json!({"role": "worker"}).as_object().unwrap().clone();
        assert_eq!(pane_title("seat-a", &plain, &dir, &settings), "seat-a");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod sandboxed_socket_tests {
    use super::*;

    /// A confined start (`seats.sandbox_mode=bwrap`) whose env does NOT carry `FLEETD_SOCK` still bind-mounts
    /// the seat's resolved socket: `plan_bwrap_argv` falls back to the `socket_for` closure `sandboxed` passes
    /// (recipe.rs:1868-1870), so the closure is the socket's source. With the old `&|_| None` the argv would
    /// carry no socket mount at all (RED before the cure).
    #[test]
    fn a_confined_seat_sandbox_mounts_its_resolved_socket() {
        let root = std::env::temp_dir().join(format!("g5-sandboxed-socket-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        let state_root = root.join("state");
        let work = root.join("work");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(state_root.join("run")).unwrap();
        // The sandbox wraps (bwrap is on the test node's PATH); the env carries no FLEETD_SOCK, so the
        // closure `sandboxed` builds is the only place the socket can come from.
        std::fs::write(global.join("settings.json"), json!({"seats.sandbox_mode": "bwrap"}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state_root, None);
        let record = json!({"harness": "claude-native"}).as_object().unwrap().clone();
        let out = sandboxed(&duty, "seat-a", &record, &work, vec!["claude".to_owned()], &BTreeMap::new(), None)
            .expect("bwrap is on PATH, so the start wraps");
        let sock = state_root.join("run").join("fleetd.sock").to_string_lossy().into_owned();
        assert!(
            out.windows(3).any(|w| w[1] == sock && w[2] == sock),
            "the bwrap argv must bind-mount the resolved socket {sock}: {out:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Both asserts run wherever `bwrap` is on the node's PATH. The last arm — run the start inside the sandbox and
    /// read what the seat saw there — needs user namespaces, which most of the fleet's nodes do not give an
    /// unprivileged user; there the job's end names this test and what it needs.
    #[test]
    fn a_confined_seat_start_carries_its_socket_into_the_sandbox() {
        let root = std::env::temp_dir().join(format!("g5-sandboxed-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, state_root, work, config_home) =
            (root.join("global"), root.join("state"), root.join("work"), root.join("seat-home"));
        for dir in [&global, &state_root, &work, &config_home] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::create_dir_all(state_root.join("run")).unwrap();
        std::fs::write(global.join("settings.json"), json!({"seats.sandbox_mode": "bwrap"}).to_string()).unwrap();
        // The socket as a seat's front really leaves it: a file, so `plan_bwrap_argv` mounts it by its own path
        // (recipe.rs:1888-1890) rather than by its folder.
        let sock = state_root.join("run").join("fleetd.sock");
        std::fs::write(&sock, b"").unwrap();
        // The seat's own program: it writes what its `FLEETD_SOCK` names, and says whether the sandbox let it see the
        // socket there. `cli` is a catalog word so `catalog` fills the record; the line ends in a plain command.
        let cmd = format!(
            "printf '%s' \"$FLEETD_SOCK\" > {m}; [ -e \"$FLEETD_SOCK\" ] && echo socket-visible",
            // In the work folder: the rest of the test's /tmp is the sandbox's own, and a write there is never seen outside.
            m = crate::recipe::quote(&work.join("live-saw.sock").to_string_lossy())
        );
        let record = json!({
            "seat": "g5-sandboxed-live", "harness": "vendor-cli", "cli": "opencode", "model": "opencode-free",
            "config_home": config_home.to_string_lossy(), "agent_cmd": cmd,
        })
        .as_object()
        .unwrap()
        .clone();
        let duty = SeatsDuty::new(&global, &state_root, None);
        let (start, _) = build_start(&duty, "g5-sandboxed-live", &record, &work, StartReq {
            flags: &BTreeMap::new(), tail: &[], mode: StartMode::Launch, inherited: None, exec: false, dry: false, timers: false, helper: false, restores: false,
        })
        .expect("the confined start builds: bwrap is on this node's PATH");
        let want = sock.to_string_lossy().into_owned();
        assert_eq!(
            start.env.get("FLEETD_SOCK").map(String::as_str), Some(want.as_str()),
            "the start must carry the seat's resolved socket {want}: {:?}", start.env
        );
        assert!(
            start.argv.windows(3).any(|w| w[1] == want && w[2] == want),
            "the bwrap argv must bind-mount the resolved socket {want}: {:?}", start.argv
        );
        // The run arm: a kernel that gives an unprivileged user no namespaces cannot run a confined start.
        let runs = std::env::consts::OS == "linux"
            && crate::recipe::which_on_path("bwrap").is_some_and(|bwrap| {
                std::process::Command::new(&bwrap)
                    .args(["--unshare-pid", "--ro-bind", "/", "/", "/usr/bin/true"])
                    .output()
                    .is_ok_and(|probe| probe.status.success())
            });
        if !runs {
            fleetd_infra::not_run_here!("needs bwrap and a kernel that gives user namespaces to run the start; only its plan was read");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        // Run the argv as the seat's own start would, inside the sandbox it asked for.
        let out = std::process::Command::new(&start.argv[0])
            .args(&start.argv[1..])
            .envs(&start.env)
            .output()
            .unwrap_or_else(|err| panic!("the confined start must run: {err}"));
        let text = format!(
            "rc={} {}{}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let saw = std::fs::read_to_string(work.join("live-saw.sock")).unwrap_or_default();
        assert_eq!(saw, want, "the seat inside the sandbox must see its FLEETD_SOCK: {text}");
        assert!(text.contains("socket-visible"), "the seat inside the sandbox must see the socket {want}: {text}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod headless_helper_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_stub_fab(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn init_repo_with_standing_helper_wt(root: &Path, lane: &str) -> (PathBuf, PathBuf) {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C").arg(&repo)
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "init"]);
        let wt = root.join("repo-wt").join(lane);
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(&["worktree", "add", "-q", "-b", &format!("lane/{lane}"), wt.to_str().unwrap()]);
        (repo, wt)
    }

    #[test]
    fn helper_room_reuses_standing_worktree_on_own_stays_held_refusal() {
        let root = std::env::temp_dir().join(format!("g5-helper-room-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane = "helper-seat-a-task-1";
        let (repo, wt) = init_repo_with_standing_helper_wt(&root, lane);
        let fab = write_stub_fab(
            &root,
            "fab-held",
            "echo 'fab work: worktree:repo:helper-seat-a-task-1 stays held; renewal needs the granting lease id (held by seat-a; its holder releases it with `fab work release helper-seat-a-task-1 --lease ID`, or it lapses at its TTL)' >&2; exit 1",
        );
        let env = BTreeMap::new();
        let got = helper_room(fab.as_os_str(), &repo, "seat-a", "task/1", &env, false);
        assert_eq!(got.as_deref(), Ok(wt.as_path()), "own stays-held refusal must reuse standing worktree");

        let foreign_fab = write_stub_fab(
            &root,
            "fab-foreign",
            "echo 'fab work: worktree:repo:helper-seat-a-task-1 stays held; renewal needs the granting lease id (held by seat-b; its holder releases it with `fab work release helper-seat-a-task-1 --lease ID`, or it lapses at its TTL)' >&2; exit 1",
        );
        let foreign = helper_room(foreign_fab.as_os_str(), &repo, "seat-a", "task/1", &env, false);
        assert!(foreign.is_err(), "another seat's live lease must not be reused: {foreign:?}");

        let note_only_fab = write_stub_fab(
            &root,
            "fab-note-only",
            "echo 'fab work: NOTE room is occupied' >&2; exit 0",
        );
        let note_only = helper_room(note_only_fab.as_os_str(), &repo, "seat-a", "task/1", &env, false);
        assert!(note_only.is_err(), "stderr-only output with empty stdout must not parse as a room path: {note_only:?}");

        let ok_with_note_fab = write_stub_fab(
            &root,
            "fab-ok-note",
            &format!("echo 'fab work: NOTE room is occupied' >&2; printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()),
        );
        let ok_with_note = helper_room(ok_with_note_fab.as_os_str(), &repo, "seat-a", "task/1", &env, false);
        assert_eq!(ok_with_note.as_deref(), Ok(wt.as_path()), "stdout claim path must parse even with stderr NOTE");

        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: stuck: a row its helper is moving waits for somebody else, or money: one nobody moves is started for ever.
    /// A helper's work is a commit made on its lane or naming its row, or a job from its lane, since its start: never a
    /// merge of main, another seat's or row's, or what came before it. Jobs that do not read back to its start are unread.
    #[test]
    fn a_helpers_work_is_its_own_commit_or_job_since_its_start() {
        let root = std::env::temp_dir().join(format!("g5-helper-worked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (repo, wt) = init_repo_with_standing_helper_wt(&root, "helper-seat-w-task-1");
        let duty = SeatsDuty::new(&root.join("global"), &root.join("state"), None);
        put_seat_rec(&duty, "seat-w", &(json!({"seat": "seat-w", "worktree": repo.to_string_lossy()})));
        const START: i64 = 1_800_000_000;
        let git = |dir: &Path, at: i64, args: &[&str]| {
            let date = format!("@{at} +0000");
            let st = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=test", "-c", "user.email=test@example.com"]).args(args)
                .env("GIT_COMMITTER_DATE", &date).env("GIT_AUTHOR_DATE", &date).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        let job = |rid: i64, seat: &str, lane: &str, at: i64| json!({"rid": rid, "created_ms": at * 1000, "serves": {"seat": seat, "lane": lane}});
        let asked = |row: &str, pages: Vec<Vec<Value>>| helper_worked(&duty, "seat-w", row, START as f64, None, &|_, before| {
            Ok(pages.get(before.map_or(0, |rid| pages.iter().position(|p| p.last().is_some_and(|j| j["rid"] == rid)).unwrap() + 1)).cloned().unwrap_or_default())
        });
        let none = || vec![vec![job(9, "seat-x", "lane/helper-seat-w-task-1", START + 5), job(8, "seat-w", "lane/helper-seat-w-task-11", START + 4)],
            vec![job(7, "seat-w", "lane/helper-seat-w-task-1", START - 5)]];
        // Main moves and is merged into the lane; the seat's commit before the start, and one that names task/11, are no work of task/1.
        git(&wt, START - 50, &["commit", "-q", "--allow-empty", "-m", "before (task/1)\n\nFleet-Seat: seat-w"]);
        git(&repo, START + 10, &["commit", "-q", "--allow-empty", "-m", "main moves (task/1)\n\nFleet-Seat: seat-x"]);
        git(&repo, START + 10, &["commit", "-q", "--allow-empty", "-m", "main moves (task/11)\n\nFleet-Seat: seat-w"]);
        let main = std::process::Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap();
        git(&wt, START + 20, &["merge", "-q", "--no-ff", "-m", "merge main", String::from_utf8_lossy(&main.stdout).trim()]);
        assert_eq!(asked("task/1", none()), Ok(false), "a comment, a merge of main and others' work");
        assert_eq!(asked("task/1", vec![none()[0].clone(), vec![job(7, "Seat-W", "lane/helper-seat-w-task-1", START + 1)]]), Ok(true), "its job, a page back");
        assert_eq!(asked("task/11", none()), Ok(true), "the seat's commit names it");
        let endless = helper_worked(&duty, "seat-w", "task/1", START as f64, None, &|_, before| Ok(vec![job(before.unwrap_or(99) - 1, "seat-x", "lane/x", START + 9)]));
        assert!(endless.is_err_and(|why| why.contains("do not reach back")), "unread is no no");
        assert_eq!(helper_worked(&duty, "seat-w", "task/1", START as f64, None, &|_, _| Err("fab is down".into())), Err("fab is down".into()));
        let master = root.join("master-repo");
        std::fs::create_dir_all(&master).unwrap();
        git(&master, START, &["init", "-q", "-b", "master"]);
        git(&master, START + 10, &["commit", "-q", "--allow-empty", "-m", "landed (task/1)"]);
        for (trunk, row, brought) in [("master", "task/1", Some(true)), ("master", "task/2", Some(false)), ("main", "task/1", None)] {
            assert_eq!(helper_brought(&duty, "seat-w", row, START as f64, Some(&master), &|_| trunk.to_owned()), Ok(brought), "{trunk} {row}");
        }
        let changed = |at: i64| {
            std::fs::write(wt.join("half-done"), "x").unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(at as u64);
            std::fs::File::options().write(true).open(wt.join("half-done")).unwrap().set_modified(when).unwrap();
        };
        changed(START - 5);
        assert_eq!(asked("task/1", none()), Ok(false), "a file changed before its start is an earlier helper's");
        changed(START + 25);
        assert_eq!(asked("task/1", none()), Ok(true), "a file it changed and did not commit");
        std::fs::remove_file(wt.join("half-done")).unwrap();
        git(&wt, START + 30, &["commit", "-q", "--allow-empty", "-m", "its own work"]);
        assert_eq!(asked("task/1", none()), Ok(true), "its commit on its lane");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn launch_headless_helper_builds_start_against_claimed_room_not_seat_checkout() {
        let root = std::env::temp_dir().join(format!("g5-helper-launch-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane = "helper-seat-v-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&root, lane);
        let global = root.join("fleet/_global");
        let state = global.join("fleetd-front");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({
                "seats.headless_state_root": state.to_string_lossy(),
                "seats.vendor_cli_cmd": ["grok=cd {worktree} && pwd && printf 'HELPER=%s\\n' \"$FLEET_HELPER_AGENT\" && true"],
            }).to_string(),
        ).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let mut rec = Map::new();
        rec.insert("seat".into(), json!("seat-v"));
        rec.insert("harness".into(), json!(crate::recipe::VENDOR_CLI));
        rec.insert("cli".into(), json!("grok"));
        rec.insert("model".into(), json!("grok-4.7"));
        rec.insert("worktree".into(), json!(repo.to_string_lossy()));
        put_seat_rec(&duty, "seat-v", &(Value::Object(rec)));

        let fab = write_stub_fab(
            &root,
            "fab-claim",
            &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()),
        );
        let handle = launch_headless_helper_with_fab(&duty, "seat-v", "task/9", None, fab.as_os_str()).expect("launch succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        // `seen`, not `until`: a helper that never says HELPER= fails on the assert below, which shows its log.
        let log = crate::testwait::seen(|| {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            log.contains("HELPER=").then_some(log)
        })
        .unwrap_or_else(|| std::fs::read_to_string(&log_path).unwrap_or_default());
        assert!(
            log.lines().any(|l| l.trim() == wt.to_string_lossy()),
            "helper start must build with claimed room {}, not seat checkout {}; log was:\n{log}",
            wt.display(),
            repo.display()
        );
        assert!(
            log.lines().any(|l| l.trim() == "HELPER=helper-seat-v-task-9"),
            "helper must carry FLEET_HELPER_AGENT; log was:\n{log}"
        );
        let fab = write_stub_fab(&root, "fab-second", &format!("[ \"$3\" = {lane}-b ] && [ \"$6\" = --because ] && [ -n \"$7\" ] && printf '%s\\tlane/%s\\tdeadbeef\\t43200\\n' '{}' \"$3\"", wt.display()));
        let target = HelperTarget { second: true, ..Default::default() };
        let handle = launch_headless_helper_with_fab_for(&duty, "seat-v", "task/9", None, Some(&target), fab.as_os_str()).expect("the second try starts");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        crate::testwait::until("the second try's own agent id", || std::fs::read_to_string(&log_path).ok().filter(|log| log.contains("HELPER=helper-seat-v-task-9-b")));
        let pane = std::fs::read_to_string(state.join("panes").join(format!("{handle}.json"))).unwrap();
        assert!(pane.contains("\"seat-v helper task/9\""), "{pane}");
        assert_eq!(["task-9", "task-9-b", "goal-b"].map(|row| helper_row(&format!("helper-seat-v-{row}"), "seat-v").unwrap()), ["task/9", "task/9", "goal-b"]);
        // The count of a seat's helpers is of its own that still run: never a namesake's, never one that ended.
        let me = std::process::id();
        let born = fleetd_infra::proc::process_starttime(me).unwrap();
        for (n, (title, start)) in [("seat-w helper task/8", born), ("Seat-W helper task/7", born), ("seat-w-2 helper task/9", born), ("seat-w helper task/6", born - 1)].iter().enumerate() {
            let pane = json!({"handle": format!("pane_{n}"), "title": title, "cwd": "/", "pid": me, "start": start, "log": "/dev/null"});
            std::fs::write(state.join("panes").join(format!("pane_{n}.json")), pane.to_string()).unwrap();
        }
        let count = |seat: &str, starting: &str| headless_helpers_of(&duty, seat, &|row| row == starting);
        assert_eq!((count("seat-w", ""), count("seat-x", "")), (Ok(2), Ok(0)));
        assert_eq!(count("seat-w", "task/8"), Ok(1), "one whose start still holds its reservation is counted there, not twice");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A headless helper runs in no pane, so what a seat's start loads for the window its pane is in is not loaded for one.
    #[test]
    fn a_helper_of_a_seat_in_an_orca_pane_loads_no_status_plugin() {
        let user = std::env::temp_dir().join(format!("helper-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-s-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&user, lane);
        let (global, plugin) = (user.join(".fleet/_global"), user.join("estate/live/plugins").join(crate::host::orca::STATUS_PLUGIN));
        let (state, script) = (global.join("fleetd-front"), user.join(".orca/agent-hooks/claude-hook.sh"));
        for dir in [&global.join("seats"), &state, &user.join("cfg"), &plugin.join(".claude-plugin"), &script.parent().unwrap().to_path_buf()] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(plugin.join(".claude-plugin/plugin.json"), "{}").unwrap();
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "seats.orca_status_hooks": ["*"], "seats.orca_user_data": user.join("no-orca"),
            "release.follow.estate_root": user.join("estate"), "ram.work_tmp": ""}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let claude = write_stub_fab(&user, "claude", "printf 'PLUGINS=%s.\\n' \"$CLAUDE_CODE_PLUGIN_DIRS\"");
        let rec = json!({"seat": "seat-s", "harness": crate::recipe::CLAUDE_NATIVE, "family": "claude", "pane_host": "orca", "claude_exe": claude, "config_home": user.join("cfg"), "worktree": repo});
        put_seat_rec(&duty, "seat-s", &rec);
        let line = |rec: &Value| {
            let flags = BTreeMap::new();
            let req = dry_start_req(&flags, StartMode::Spawn, false);
            build_start(&duty, "seat-s", rec.as_object().unwrap(), &wt, req).unwrap().0.line()
        };
        assert!(line(&rec).contains(crate::host::orca::STATUS_PLUGIN), "the seat itself loads it: {}", line(&rec));
        let fab = write_stub_fab(&user, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let handle = launch_headless_helper_with_fab(&duty, "seat-s", "task/9", None, fab.as_os_str()).expect("launch succeeds");
        let log = crate::testwait::until("the helper's plugin list in its pane log", || {
            std::fs::read_to_string(state.join("panes").join(format!("{handle}.log"))).ok().filter(|log| log.contains("PLUGINS="))
        });
        assert!(!log.contains(crate::host::orca::STATUS_PLUGIN), "{log}");
        let _ = std::fs::remove_dir_all(&user);
    }

    // danger: stuck: a person's own chat waits behind the helpers fleet started, which their gate cannot tell from it.
    /// A Claude helper names its row to the local gate its requests go through, beside the headers its seat sets; a vendor's
    /// address gets none, and no row's id can bring a header of its own.
    #[test]
    fn a_claude_helper_names_its_row_to_a_local_gate_and_to_no_vendor() {
        let user = std::env::temp_dir().join(format!("helper-runner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-g-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&user, lane);
        let global = user.join(".fleet/_global");
        let state = global.join("fleetd-front");
        for dir in [&global.join("seats"), &state, &user.join("cfg")] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "ram.work_tmp": "",
            "seat.env": ["@seat-g:ANTHROPIC_CUSTOM_HEADERS=x-own: 1"]}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let claude = write_stub_fab(&user, "claude", "printf 'HEADERS=[%s]END' \"$ANTHROPIC_CUSTOM_HEADERS\"");
        let fab = write_stub_fab(&user, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let sent = |endpoint: &str| {
            let rec = json!({"seat": "seat-g", "harness": crate::recipe::CLAUDE_NATIVE, "family": "claude", "claude_exe": claude, "config_home": user.join("cfg"), "worktree": repo, "endpoint": endpoint});
            put_seat_rec(&duty, "seat-g", &rec);
            let handle = launch_headless_helper_with_fab(&duty, "seat-g", "task/9", None, fab.as_os_str()).expect("launch succeeds");
            let log = crate::testwait::until("the helper's headers in its pane log", || {
                std::fs::read_to_string(state.join("panes").join(format!("{handle}.log"))).ok().filter(|log| log.contains("]END"))
            });
            log.split_once("HEADERS=[").unwrap().1.split_once("]END").unwrap().0.replace('\r', "")
        };
        assert_eq!(sent("http://127.0.0.1:9"), "x-own: 1\nx-fleet-runner: task/9");
        assert_eq!(sent("https://vendor.example"), "x-own: 1");
        let mut env = BTreeMap::from([("ANTHROPIC_BASE_URL".to_owned(), "http://localhost:9/v1".to_owned())]);
        start_env::mark_runner(&mut env, "task/9\nx-api-key: k");
        assert_eq!(env[start_env::CUSTOM_HEADERS_ENV], "x-fleet-runner: task/9x-api-keyk");
        let _ = std::fs::remove_dir_all(&user);
    }

    /// A runner is refused every spawn and has no person: its Claude Code starts without those tools, an ordinary start with all.
    #[test]
    fn a_claude_runner_starts_without_the_tools_it_may_not_use() {
        let user = std::env::temp_dir().join(format!("helper-removed-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-g-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&user, lane);
        let global = user.join(".fleet/_global");
        let state = global.join("fleetd-front");
        for dir in [&global.join("seats"), &state, &user.join("cfg")] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "ram.work_tmp": "", "seats.project_pages": ["shop=http://localhost:3000"], "seats.role_traits": ["seat:seat-g=permission:dontAsk"]}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let claude = write_stub_fab(&user, "claude", "printf 'ARG=%s;\\n' \"$@\"; printf 'STUB-END'");
        let fab = write_stub_fab(&user, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let rec = json!({"seat": "seat-g", "project": "shop", "harness": crate::recipe::CLAUDE_NATIVE, "family": "claude", "claude_exe": claude, "config_home": user.join("cfg"), "worktree": repo});
        put_seat_rec(&duty, "seat-g", &rec);
        let handle = launch_headless_helper_with_fab(&duty, "seat-g", "task/9", None, fab.as_os_str()).expect("launch succeeds");
        let log = crate::testwait::until("the runner's arguments in its pane log", || {
            std::fs::read_to_string(state.join("panes").join(format!("{handle}.log"))).ok().filter(|log| log.contains("STUB-END"))
        });
        assert!(log.contains("ARG=--disallowedTools=Agent,Workflow,"), "{log}");
        assert!(log.contains("ARG=dontAsk;") && !log.contains("project-pages"), "a helper gets no browser server, so no rule for one: {log}");
        let rec = rec.as_object().unwrap();
        let flags = BTreeMap::new();
        let own = |rec: &Map<String, Value>| build_start(&duty, "seat-g", rec, &repo, dry_start_req(&flags, StartMode::Launch, false)).expect("an ordinary start builds").0;
        let line = own(rec).line();
        assert!(!line.contains("disallowedTools"), "{line}");
        // Nor has a start that names no config home, whose servers are not projected.
        let mut homeless = rec.clone();
        homeless.remove("config_home");
        let line = project_mcp(&duty, "seat-g", &homeless, own(&homeless), true).expect("it projects nothing").line();
        assert!(line.contains("dontAsk") && !line.contains("--mcp-config") && !line.contains("project-pages"), "{line}");
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn a_proxy_helper_starts_without_websearch_and_a_native_one_keeps_it() {
        let user = std::env::temp_dir().join(format!("helper-proxy-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-g-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&user, lane);
        let global = user.join(".fleet/_global");
        let state = global.join("fleetd-front");
        let proxy = user.join("proxy");
        for dir in [&global.join("seats"), &state, &user.join("cfg"), &proxy] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(proxy.join("token"), "tok\n").unwrap();
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "ram.work_tmp": ""}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let claude = write_stub_fab(&user, "claude", "printf 'ARG=%s\\n' \"$*\"; printf 'STUB-END'");
        let fab = write_stub_fab(&user, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let deny_for = |harness: &str| {
            let rec = json!({"seat": "seat-g", "harness": harness, "family": "claude", "claude_exe": claude, "config_home": user.join("cfg"), "proxy_dir": proxy, "proxy_port": 18347, "worktree": repo});
            put_seat_rec(&duty, "seat-g", &rec);
            let handle = launch_headless_helper_with_fab(&duty, "seat-g", "task/9", None, fab.as_os_str()).expect("launch succeeds");
            let log = crate::testwait::until("the runner's arguments in its pane log", || {
                std::fs::read_to_string(state.join("panes").join(format!("{handle}.log"))).ok().filter(|log| log.contains("STUB-END"))
            });
            let args = log.lines().find_map(|l| l.strip_prefix("ARG=")).expect("the stub named its arguments");
            args.split_whitespace().find(|w| w.starts_with("--disallowedTools=")).expect("the start carried a disallowedTools word").to_owned()
        };
        let proxy = deny_for(crate::recipe::CLAUDE_PROXY);
        assert!(proxy.split(',').any(|t| t == "WebSearch"), "a proxy helper must deny WebSearch: {proxy}");
        let native = deny_for(crate::recipe::CLAUDE_NATIVE);
        assert!(!native.split(',').any(|t| t == "WebSearch"), "a native helper keeps WebSearch: {native}");
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn a_helper_loads_its_listed_servers_from_a_file_of_its_own() {
        let user = std::env::temp_dir().join(format!("helper-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-g-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&user, lane);
        let global = user.join(".fleet/_global");
        let state = global.join("fleetd-front");
        let proxy = user.join("proxy");
        let published = global.join(crate::projection::LAUNCHES_DIR).join("seat-g");
        for dir in [&global.join("seats"), &state, &user.join("cfg"), &proxy, &published] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(published.join("servers.json"), "the seat's own\n").unwrap();
        std::fs::write(proxy.join("token"), "tok\n").unwrap();
        let inventory = user.join("inventory.json");
        std::fs::write(&inventory, json!({"mcpServers": {"exa": {"type": "http", "url": "https://mcp.example.invalid/mcp"}, "other": {"type": "http", "url": "https://other.example.invalid/mcp"}, "local": {"type": "stdio", "command": "false"}}}).to_string()).unwrap();
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "ram.work_tmp": ""}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let claude = write_stub_fab(&user, "claude", "printf 'ARG=%s\\n' \"$*\"; printf 'STUB-END'");
        let fab = write_stub_fab(&user, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        put_seat_rec(&duty, "seat-g", &json!({"seat": "seat-g", "harness": crate::recipe::CLAUDE_PROXY, "family": "claude", "claude_exe": claude, "config_home": user.join("cfg"),
            "mcp_inventory": inventory, "proxy_dir": proxy, "proxy_port": 18347, "worktree": repo}));
        let handle = launch_headless_helper_with_fab(&duty, "seat-g", "task/9", None, fab.as_os_str()).expect("launch succeeds");
        let log = crate::testwait::until("the runner's arguments in its pane log", || {
            std::fs::read_to_string(state.join("panes").join(format!("{handle}.log"))).ok().filter(|log| log.contains("STUB-END"))
        });
        let own = published.join("helper-servers.json");
        assert!(log.contains(&format!("--strict-mcp-config --mcp-config={} You are a headless helper", own.display())), "the file is named ahead of the order: {log}");
        let loaded: Value = serde_json::from_str(&std::fs::read_to_string(&own).unwrap()).unwrap();
        assert_eq!(loaded["mcpServers"].as_object().unwrap().keys().collect::<Vec<_>>(), ["exa"]);
        assert_eq!(std::fs::metadata(&own).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(published.join("servers.json")).unwrap(), "the seat's own\n");
        let _ = std::fs::remove_dir_all(&user);
    }

    /// Devin with a first prompt and no `-p` opens its interactive screen, which a helper with no terminal cannot use.
    #[test]
    fn a_devin_helper_is_started_in_print_mode() {
        let args = vendor_helper_args("devin", "devin", "swe-2-flash", &["--model", "swe-2-flash"]);
        assert_eq!(args[..args.len() - 1], ["devin", "--model", "swe-2-flash", "-p", "--"], "{args:?}");
        assert!(args.last().unwrap().contains("task/9"), "{args:?}");
    }

    /// Agy too, whose `-p` takes the prompt itself. The words before it are the seat's own: no flag its seat does not run with.
    #[test]
    fn an_agy_helper_is_started_in_print_mode_with_its_seats_own_flags() {
        let own = ["--dangerously-skip-permissions", "--model", "gemini-4-neon-high"];
        let args = vendor_helper_args("agy", "gemini-agy", "gemini-4-neon-high", &own);
        assert_eq!(args[..args.len() - 1], ["agy", own[0], own[1], own[2], "-p"], "{args:?}");
        assert!(args.last().unwrap().contains("task/9"), "{args:?}");
    }

    /// The words a helper of a `cli` seat that runs with `own` is started with, printed by a stand-in for that CLI.
    fn vendor_helper_args(cli: &str, family: &str, model: &str, own: &[&str]) -> Vec<String> {
        let root = std::env::temp_dir().join(format!("g5-helper-{cli}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane = "helper-seat-d-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&root, lane);
        let global = root.join("fleet/_global");
        let state = global.join("fleetd-front");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        // The project has one lander: the start says so, with its room, whatever a page the helper reads says.
        assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(["remote", "add", "origin", "git@example.com:Shop/shop.git"]).status().unwrap().success());
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state.to_string_lossy(),
            "land.next.projects": ["shop={\"url\":\"https://example.com/shop/shop\",\"trunk\":\"main\"}"]}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let rec = json!({"seat": "seat-d", "project": "shop-room", "harness": crate::recipe::VENDOR_CLI, "cli": cli, "family": family, "model": model,
            "agent_cmd": format!("printf 'ARGS=%s\\n' {cli} {}", own.join(" ")), "worktree": repo.to_string_lossy()});
        put_seat_rec(&duty, "seat-d", &rec);
        let fab = write_stub_fab(&root, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let handle = launch_headless_helper_with_fab(&duty, "seat-d", "task/9", None, fab.as_os_str()).expect("launch succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("the helper's first words in its pane log", || {
            std::fs::read_to_string(&log_path).ok().filter(|log| log.contains("You are a headless helper"))
        });
        let args: Vec<String> = log.lines().filter_map(|l| l.trim().strip_prefix("ARGS=")).map(str::to_owned).collect();
        let order = args.last().unwrap();
        for word in ["`fleet land enter`", "LAND <full sha> <lane>", "in room shop-room", "Never push to main", "never a recursive find or grep over ~/.fleet", "never make up a `user.email`", "Grep all callers, tests too"] {
            assert!(order.contains(word), "a started helper is not told {word:?}: {order}");
        }
        let smap = start_settings_map(&global).unwrap();
        let own = crate::roles::land_words(&smap, Some("https://example.com/other"), "other-room");
        assert!(own.contains("hooks on") && !own.contains("LAND <"), "a project with no lander: {own}");
        assert_eq!(crate::roles::land_words(&smap, None, ""), own, "nor one with no origin");
        let _ = std::fs::remove_dir_all(&root);
        args
    }

    #[test]
    fn a_claude_proxy_helper_is_told_the_bound_its_print_turn_cannot_summarize_past() {
        let user = std::env::temp_dir().join(format!("helper-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-p-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&user, lane);
        let global = user.join("fleet/_global");
        let state = global.join("fleetd-front");
        let (cfg, proxy) = (user.join("cfg"), user.join("proxy"));
        for dir in [&global.join("seats"), &state, &cfg, &proxy] { std::fs::create_dir_all(dir).unwrap(); }
        // A small window so the bound is checkable by name: seat-p's 100,000-token window swaps at 67,000.
        std::fs::write(global.join("settings.json"), json!({
            "seats.headless_state_root": state,
            "compaction.seat_windows": ["seat-p=100000"],
        }).to_string()).unwrap();
        std::fs::write(proxy.join("token"), "tok\n").unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let claude = write_stub_fab(&user, "claude", "printf 'ARGV=<%s>\\n' \"$@\"; printf 'TELEM=%s|%s\\n' \"$DISABLE_TELEMETRY\" \"$CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF\"");
        let rec = json!({"seat": "seat-p", "harness": crate::recipe::CLAUDE_PROXY, "family": "qwen4",
            "proxy_port": 18347, "proxy_dir": proxy, "config_home": cfg, "worktree": repo,
            "claude_exe": claude});
        put_seat_rec(&duty, "seat-p", &rec);
        // The seat's own spawn start carries the precompute pair (`precompute_opted_in`): the helper's line
        // must say the same words — that half was never the gap.
        let seat_start = build_start(&duty, "seat-p", rec.as_object().unwrap(), &wt,
            dry_start_req(&BTreeMap::new(), StartMode::Spawn, false))
            .expect("the seat's own start builds").0;
        for key in ["DISABLE_TELEMETRY", "CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF"] {
            assert_eq!(seat_start.env.get(key).map(String::as_str), Some("1"), "the seat's own start carries {key}=1");
        }
        let fab = write_stub_fab(&user, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let handle = launch_headless_helper_with_fab(&duty, "seat-p", "task/9", None, fab.as_os_str()).expect("launch succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("the helper's words in its pane log", || {
            std::fs::read_to_string(&log_path).ok().filter(|log| log.contains("TELEM="))
        });
        assert!(log.contains("ARGV=<-p>"), "the helper still runs claude -p, the gate itself: {log}");
        assert!(log.contains("under 67000 tokens"), "the helper's prompt names no token bound: {log}");
        assert!(log.contains("TELEM=1|1"), "the helper lacks its seat's precompute words: {log}");
        let _ = std::fs::remove_dir_all(&user);
    }

    // danger: stuck: a helper sits for minutes at every full window while its whole summary is written.
    /// A Claude helper behind a local gate gets its order as the second prompt of its session, for Claude Code makes a summary
    /// ahead only then; it is told no token bound. When the first prompt fails, its order starts a session alone.
    #[test]
    fn a_local_claude_helper_takes_its_order_as_the_second_prompt_of_its_session() {
        let user = std::env::temp_dir().join(format!("helper-second-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-t-task-9";
        let (repo, wt) = init_repo_with_standing_helper_wt(&user, lane);
        let global = user.join("fleet/_global");
        let state = global.join("fleetd-front");
        for dir in [&global.join("seats"), &state, &user.join("cfg")] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "ram.work_tmp": "",
            "compaction.seat_windows": ["seat-t=200000"]}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let fab = write_stub_fab(&user, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let runs = |first_end: &str| -> Vec<Vec<String>> {
            let claude = write_stub_fab(&user, "claude", &format!("echo RUN; for w in \"$@\"; do printf 'W=%s\\n' \"$w\"; done; case \"$*\" in *--session-id*) {first_end};; esac; echo OVER"));
            let rec = json!({"seat": "seat-t", "harness": crate::recipe::CLAUDE_NATIVE, "family": "claude", "claude_exe": claude, "config_home": user.join("cfg"), "worktree": repo, "endpoint": "http://127.0.0.1:9"});
            put_seat_rec(&duty, "seat-t", &rec);
            let handle = launch_headless_helper_with_fab(&duty, "seat-t", "task/9", None, fab.as_os_str()).expect("launch succeeds");
            let log = crate::testwait::until("the helper's last run in its pane log", || {
                std::fs::read_to_string(state.join("panes").join(format!("{handle}.log"))).ok().filter(|log| log.contains("OVER"))
            }).replace('\r', "");
            log.split("RUN\n").skip(1).map(|run| run.lines().filter_map(|l| l.strip_prefix("W=")).map(str::to_owned).collect()).collect()
        };
        let ends = |run: &[String], n: usize| run[run.len() - n..].to_vec();
        let both = runs("exit 0");
        assert_eq!(both.len(), 2, "{both:?}");
        let first = ends(&both[0], 5);
        assert_eq!((first[0].as_str(), &first[2..]), ("--session-id", &["--max-turns".to_owned(), "1".to_owned(), crate::recipe::BEFORE_ORDER.to_owned()][..]));
        let second = ends(&both[1], 3);
        assert_eq!((second[0].as_str(), &second[1]), ("--resume", &first[1]), "one session, its order second");
        assert!(second[2].starts_with("You are a headless helper") && !both[1].iter().any(|w| w.contains("Stay under")), "{second:?}");
        assert_eq!(both[0][..both[0].len() - 5], both[1][..both[1].len() - 3], "both prompts run with one set of words");
        // A Stop hook held the first answer and spent its turn: Claude Code exits 1, and the session stands.
        let held = runs("echo 'Error: Reached max turns (1)'; exit 1");
        assert_eq!((held.len(), ends(&held[1], 3)[0].as_str()), (2, "--resume"), "{held:?}");
        let alone = runs("exit 1");
        assert_eq!(alone.len(), 2, "{alone:?}");
        assert!(!alone[1].iter().any(|w| w == "--resume") && alone[1].last().unwrap().starts_with("You are a headless helper"), "the order alone: {alone:?}");
        let typed = std::fs::read_to_string(fleetd_infra::panetyped::path(&global)).unwrap_or_default();
        assert!(
            typed.contains(&fleetd_infra::panetyped::digest(crate::recipe::BEFORE_ORDER)),
            "order_second must record BEFORE_ORDER in panetyped.jsonl before starting: {typed}"
        );
        assert!(
            typed.contains(&fleetd_infra::panetyped::digest(&second[2])),
            "order_second must also record the helper order in panetyped.jsonl: {typed}"
        );
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn launch_headless_helper_with_note_includes_landed_sha_in_first_turn() {
        let root = std::env::temp_dir().join(format!("g5-helper-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane = "helper-seat-n-task-14771";
        let (repo, wt) = init_repo_with_standing_helper_wt(&root, lane);
        let global = root.join("fleet/_global");
        let state = global.join("fleetd-front");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state.to_string_lossy()}).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let rec = json!({"seat": "seat-n", "harness": crate::recipe::VENDOR_CLI, "cli": "agy", "family": "gemini-agy",
            "model": "gemini-4-neon-high", "agent_cmd": "printf 'ARG=%s\\n' agy", "worktree": repo.to_string_lossy()});
        put_seat_rec(&duty, "seat-n", &rec);
        let fab = write_stub_fab(&root, "fab-claim", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", wt.display()));
        let note = "Prior lane work for task/24771 already landed on main at 0dc72c7e2478 (lane old-lane): inspect the landed commit against task/24771's done criterion and either propose the close or do what is left.";
        let handle = launch_headless_helper_with_fab(&duty, "seat-n", "task/24771", Some(note), fab.as_os_str()).expect("launch succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("the helper's prompt in its pane log", || {
            std::fs::read_to_string(&log_path).ok().filter(|log| log.contains("0dc72c7e2478"))
        });
        assert!(log.contains("0dc72c7e2478") && log.contains("propose the close") && log.contains("what is left"), "{log}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn headless_helper_rows_are_the_title_s_and_room_s_never_what_a_brief_cites() {
        let root = std::env::temp_dir().join(format!("g5-helper-rows-match-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("fleet/_global");
        let state = global.join("fleetd-front");
        std::fs::create_dir_all(state.join("panes")).unwrap();
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state.to_string_lossy()}).to_string()).unwrap();

        let me = std::process::id();
        let my_born = fleetd_infra::proc::process_starttime(me).unwrap();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 60", "helper", "Work t14773 and task/24774 now; ignore 1224 and t12"])
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let child_born = fleetd_infra::proc::process_starttime(child_pid).unwrap();

        std::fs::write(
            state.join("panes/pane_a.json"),
            json!({"handle": "pane_a", "title": "seat-m helper t14771-slice", "cwd": "/tmp/clean", "pid": me, "start": my_born, "log": "/dev/null"}).to_string(),
        ).unwrap();
        std::fs::write(
            state.join("panes/pane_b.json"),
            json!({"handle": "pane_b", "title": "seat-m helper slice2", "cwd": "/tmp/repo-wt/t14772-follow", "pid": child_pid, "start": child_born, "log": "/dev/null"}).to_string(),
        ).unwrap();

        let got = HeadlessSnapshot::read(&global, &state).unwrap().helper_rows("seat-m");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);

        let rows: Vec<&str> = got.iter().map(String::as_str).filter(|row| row.starts_with("task/")).collect();
        assert_eq!(rows, ["task/24771", "task/24772"], "{got:?}");
    }

    #[test]
    fn cross_project_helper_uses_target_repo_names_target_lead_and_refuses_training_seat() {
        let user = std::env::temp_dir().join(format!("helper-xproj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let lane = "helper-seat-g-task-99";
        let (repo_a, _) = init_repo_with_standing_helper_wt(&user.join("proj-a"), "unused-a");
        let (repo_b, wt_b) = init_repo_with_standing_helper_wt(&user.join("proj-b"), lane);
        let global = user.join("fleet/_global");
        let state = global.join("fleetd-front");
        for dir in [&global.join("seats"), &state] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(
            global.join("registry.json"),
            json!({
                "version": 1,
                "projects": {
                    "alpha": {"name": "alpha", "path": repo_a},
                    "beta": {"name": "beta", "path": repo_b},
                }
            }).to_string(),
        ).unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({"seats.headless_state_root": state}).to_string(),
        ).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let agent = write_stub_fab(&user, "fake-agent", "printf 'CWD=%s\\n' \"$PWD\"; printf 'ARGV=<%s>\\n' \"$@\"");
        let rec = json!({
            "seat": "seat-g",
            "harness": crate::recipe::VENDOR_CLI,
            "cli": "agy",
            "family": "gemini-agy",
            "model": "gemini-4-neon-high",
            "project": "alpha",
            "worktree": repo_a,
            "agent_cmd": format!("{} --model test", agent.display()),
        });
        put_seat_rec(&duty, "seat-g", &rec);

        let fab_cwd_file = user.join("fab-claim-cwd.txt");
        let fab = write_stub_fab(
            &user,
            "fab-claim-xproj",
            &format!(
                "printf '%s' \"$PWD\" > '{}'; printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'",
                fab_cwd_file.display(),
                wt_b.display()
            ),
        );
        let target = HelperTarget { project: Some("beta".into()), lead: Some("beta-lead".into()), ..Default::default() };
        let handle = launch_headless_helper_with_fab_for(&duty, "seat-g", "task/99", None, Some(&target), fab.as_os_str())
            .expect("cross-project launch succeeds");
        let claimed_from = std::fs::read_to_string(&fab_cwd_file).unwrap();
        assert_eq!(PathBuf::from(&claimed_from), repo_b, "helper room must be claimed in beta's repo, not alpha's");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("cross-project helper prompt", || {
            std::fs::read_to_string(&log_path).ok().filter(|l| l.contains("beta-lead"))
        });
        assert!(log.contains(&format!("CWD={}", wt_b.display())), "helper cwd must be beta's claimed room: {log}");
        assert!(log.contains("beta-lead") && log.contains("never push to main"), "prompt must name beta-lead as lander: {log}");

        // Beta on our door, its team not naming the agent: `fleet land enter` would refuse it, so beta's lead lands.
        assert!(std::process::Command::new("git").arg("-C").arg(&repo_b).args(["remote", "add", "origin", "git@example.com:Shop/beta.git"]).status().unwrap().success());
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "land.words_by_lander": "`fleet land enter` lands it; room {room}",
            "land.next.projects": ["beta={\"url\":\"https://example.com/shop/beta\",\"trunk\":\"main\"}"]}).to_string()).unwrap();
        let handle = launch_headless_helper_with_fab_for(&duty, "seat-g", "task/99", None, Some(&target), fab.as_os_str()).expect("door launch succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("door helper prompt", || {
            std::fs::read_to_string(&log_path).ok().filter(|l| l.contains("This row belongs to project beta"))
        });
        assert!(log.contains("beta-lead (lead of beta) lands it"), "not on beta's team: {log}");

        let handed_target = HelperTarget { may_land: true, ..target.clone() };
        let handle = launch_headless_helper_with_fab_for(&duty, "seat-g", "task/99", None, Some(&handed_target), fab.as_os_str()).expect("handed launch succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("handed helper prompt", || {
            std::fs::read_to_string(&log_path).ok().filter(|l| l.contains("This row belongs to project beta"))
        });
        assert!(log.contains("fleet land enter") && !log.contains("beta-lead (lead of beta) lands it"), "handed words: {log}");

        // Beta's team names the agent: the borrowed helper is told to land itself, on our door or not.
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"beta": {"path": repo_b,
            "team": {"v": 1, "members": [{"seat": "seat-g", "family": "gemini-agy", "role": "builder"}]}}}}).to_string()).unwrap();
        let handle = launch_headless_helper_with_fab_for(&duty, "seat-g", "task/99", None, Some(&target), fab.as_os_str()).expect("member launch succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("member helper prompt", || {
            std::fs::read_to_string(&log_path).ok().filter(|l| l.contains("This row belongs to project beta"))
        });
        assert!(log.contains("fleet land enter") && !log.contains("beta-lead (lead of beta) lands it"), "member words: {log}");

        // Seat marked chats_to_training is refused with the reason.
        let mut train_rec = rec.clone();
        train_rec["seat"] = json!("seat-q");
        train_rec["chats_to_training"] = json!("Colab training");
        let train_path = duty.register().own_path("seat-q");
        std::fs::write(&train_path, train_rec.to_string()).unwrap();
        let err = launch_headless_helper_with_fab_for(&duty, "seat-q", "task/99", None, Some(&target), fab.as_os_str())
            .unwrap_err();
        assert!(err.contains("Colab training") && err.contains("chats_to_training"), "training seat refusal: {err}");
        assert!(err.ends_with(ROW_INELIGIBLE_NOT_STARTING), "a decision, marked as one: {err}");
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "seat.metered_families": ["gemini-agy"], "seat.paid_families_allowed": []}).to_string()).unwrap();
        let err = launch_headless_helper_with_fab_for(&duty, "seat-g", "task/99", None, Some(&target), fab.as_os_str()).unwrap_err();
        assert!(err.contains("METERED") && err.ends_with(SEAT_HELD_NOT_STARTING), "a decision, marked as one: {err}");

        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn agy_helper_start_honors_model_flag_on_agent_cmd_with_or_without_cli() {
        let user = std::env::temp_dir().join(format!("g5-agy-model-flag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let global = user.join("fleet/_global");
        let state = global.join("fleetd-front");
        let wt = user.join("wt");
        for d in [&global.join("seats"), &state, &wt] { std::fs::create_dir_all(d).unwrap(); }
        let duty = SeatsDuty::new(&global, &state, None);

        // Case 1: live fleet-demonc.json shape (no "cli" field, agent_cmd carries --model gemini-4-neon-high).
        let rec_no_cli = json!({
            "seat": "fleet-demonc",
            "harness": crate::recipe::VENDOR_CLI,
            "family": "gemini-agy",
            "model": "gemini-4-neon-high",
            "worktree": wt,
            "agent_cmd": "env HOME=/h/acct2 /usr/bin/agy --dangerously-skip-permissions --model gemini-4-neon-high",
        });
        let flags = BTreeMap::from([("--model", "claude-sonnet-5-5-high")]);
        let req = || dry_start_req(&flags, StartMode::Spawn, true);
        let (start, _) = build_start(&duty, "fleet-demonc", rec_no_cli.as_object().unwrap(), &wt, req()).expect("build_start succeeds");
        let line = start.argv.last().unwrap();
        assert!(line.contains("--model claude-sonnet-5-5-high"), "must rewrite --model in agent_cmd: {line}");
        assert!(!line.contains("gemini-4-neon-high"), "old model must not remain in agent_cmd: {line}");
        assert_eq!(start.env.get("FLEET_LAUNCH_MODEL").map(String::as_str), Some("claude-sonnet-5-5-high"), "env={:?}", start.env);

        // Case 2: agent_cmd carries no --model flag yet -> must splice --model claude-sonnet-5-5-high.
        let mut rec_bare = rec_no_cli.clone();
        rec_bare["agent_cmd"] = json!("env HOME=/h/acct2 /usr/bin/agy --dangerously-skip-permissions");
        let (start_bare, _) = build_start(&duty, "fleet-demonc", rec_bare.as_object().unwrap(), &wt, req()).expect("build_start bare succeeds");
        let line_bare = start_bare.argv.last().unwrap();
        assert!(line_bare.contains("--model claude-sonnet-5-5-high"), "must splice --model when absent: {line_bare}");

        // Case 3: catalog seat with "cli": "agy" launched as a helper with a 3p Claude model.
        let mut rec_cli = rec_no_cli.clone();
        rec_cli["cli"] = json!("agy");
        let (start_cli, _) = build_start(&duty, "fleet-demonc", rec_cli.as_object().unwrap(), &wt, req()).expect("agy helper accepts 3p model");
        let line_cli = start_cli.argv.last().unwrap();
        assert!(line_cli.contains("--model claude-sonnet-5-5-high"), "cli=agy helper must rewrite --model: {line_cli}");

        // Case 4: launch_headless_helper_with_fab_for passes HelperTarget.model through to argv + FLEET_LAUNCH_MODEL.
        let lane = "helper-fleet-demonc-task-14882";
        let (repo, hwt) = init_repo_with_standing_helper_wt(&user, lane);
        std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state}).to_string()).unwrap();
        let agy_stub = write_stub_fab(&user, "agy", "printf 'LAUNCH_MODEL=%s\\n' \"$FLEET_LAUNCH_MODEL\"; printf 'ARG=%s\\n' \"$@\"");
        let helper_rec = json!({
            "seat": "fleet-demonc",
            "harness": crate::recipe::VENDOR_CLI,
            "family": "gemini-agy",
            "model": "gemini-4-neon-high",
            "worktree": repo,
            "agent_cmd": format!("env HOME={} {} --dangerously-skip-permissions --model gemini-4-neon-high", user.display(), agy_stub.display()),
        });
        put_seat_rec(&duty, "fleet-demonc", &helper_rec);
        let fab = write_stub_fab(&user, "fab-claim-model", &format!("printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", hwt.display()));
        let target = HelperTarget { model: Some("claude-sonnet-5-5-high".into()), ..Default::default() };
        let handle = launch_headless_helper_with_fab_for(&duty, "fleet-demonc", "task/24882", None, Some(&target), fab.as_os_str())
            .expect("launch_headless_helper with model succeeds");
        let log_path = state.join("panes").join(format!("{handle}.log"));
        let log = crate::testwait::until("helper model launch output", || {
            std::fs::read_to_string(&log_path).ok().filter(|l| l.contains("LAUNCH_MODEL="))
        });
        assert!(log.contains("LAUNCH_MODEL=claude-sonnet-5-5-high"), "must stamp FLEET_LAUNCH_MODEL: {log}");
        assert!(log.contains("ARG=--model\nARG=claude-sonnet-5-5-high"), "must pass --model claude-sonnet-5-5-high to agy: {log}");
        assert!(!log.contains("ARG=gemini-4-neon-high"), "must not pass old gemini model: {log}");

        let _ = std::fs::remove_dir_all(&user);
    }

    /// danger: money: launching 3p agy helpers past the 5-hour or weekly wall wastes slots and loops on limit refusals.
    #[test]
    fn agy_3p_helper_stops_at_five_hour_wall_and_resumes_after_reset() {
        let user = std::env::temp_dir().join(format!("g5-agy-3p-5h-wall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&user);
        let (global, lane) = (user.join("fleet/_global"), "helper-fleet-demonc-task-14882");
        let (state, dot_state) = (global.join("fleetd-front"), global.join(".state"));
        let (repo, hwt) = init_repo_with_standing_helper_wt(&user, lane);
        let (a1h, a2h) = (user.join("agy-homes/acct1"), user.join("agy-homes/acct2"));
        for d in [&global.join("seats"), &state, &dot_state, &a1h, &a2h] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(global.join("settings.json"), json!({
            "seats.headless_state_root": state,
            "autoswitch.agy_accounts": [format!("acct1=HOME={}", a1h.display()), format!("acct2=HOME={}", a2h.display())]
        }).to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        let agy_stub = write_stub_fab(&user, "agy", "printf 'RAN=%s\\n' \"$FLEET_LAUNCH_MODEL\"");
        let fab_flag = user.join("fab-called.txt");
        let fab = write_stub_fab(&user, "fab-claim-3p", &format!("echo 1 >> '{}'; printf '%s\\tlane/{lane}\\tdeadbeef\\t43200\\n' '{}'", fab_flag.display(), hwt.display()));
        let rec_path = duty.register().own_path("fleet-demonc");
        std::fs::create_dir_all(rec_path.parent().unwrap()).unwrap();
        let write_seat = |home: &Path| std::fs::write(&rec_path, json!({
            "seat": "fleet-demonc", "harness": crate::recipe::VENDOR_CLI, "family": "gemini-agy",
            "model": "gemini-4-neon-high", "worktree": repo,
            "agent_cmd": format!("env HOME={} {} --dangerously-skip-permissions --model gemini-4-neon-high", home.display(), agy_stub.display())
        }).to_string()).unwrap();
        write_seat(&a2h);
        let now = crate::record::now_epoch();
        let write_meter = |a2_5h: f64, a2_5h_reset: f64, a2_w: f64, a1_5h: f64| {
            let b = |id: &str, r1: f64, r2: f64, rs2: f64| json!({
                "v": 1, "at": now - 10.0, "bucket": id, "source": "orca", "active_account_id": "id-2",
                "accounts": [
                    {"account_id": "id-1", "name": "acct1", "ambient": false, "remaining": r1, "resets_at": now + 10_000.0, "read_at": now - 10.0},
                    {"account_id": "id-2", "name": "acct2", "ambient": true, "remaining": r2, "resets_at": rs2, "read_at": now - 10.0}
                ]
            });
            std::fs::write(dot_state.join("agy-usage.json"), json!({
                "v": 1, "at": now - 10.0, "bucket": "gemini-weekly", "source": "orca", "active_account_id": "id-2",
                "accounts": b("gemini-weekly", 0.97, 0.53, now + 136_000.0)["accounts"],
                "buckets": {"3p-weekly": b("3p-weekly", 0.90, a2_w, now + 500_000.0), "3p-5h": b("3p-5h", a1_5h, a2_5h, a2_5h_reset)}
            }).to_string()).unwrap();
        };
        let t_3p = HelperTarget { model: Some("claude-sonnet-5-5-high".into()), ..Default::default() };
        write_meter(0.0, now + 3600.0, 0.95, 0.80);
        let err = launch_headless_helper_with_fab_for(&duty, "fleet-demonc", "task/24882", None, Some(&t_3p), fab.as_os_str()).unwrap_err();
        assert!(err.contains("3p-5h") && err.contains("acct2") && !fab_flag.exists(), "{err}");
        let rec_map = duty.register().get_map("fleet-demonc").unwrap().unwrap();
        let flags = BTreeMap::from([("--model", "claude-sonnet-5-5-high")]);
        let req_live = StartReq { flags: &flags, tail: &[], mode: StartMode::Spawn, inherited: None, exec: false, dry: false, timers: false, helper: true, restores: false };
        let err_s = build_start(&duty, "fleet-demonc", &rec_map, &repo, req_live).unwrap_err();
        assert!(err_s.contains("3p-5h") && err_s.contains("acct2"), "{err_s}");
        launch_headless_helper_with_fab_for(&duty, "fleet-demonc", "task/24882", None, None, fab.as_os_str()).expect("gemini unaffected");
        write_meter(0.0, now - 5.0, 0.95, 0.80);
        launch_headless_helper_with_fab_for(&duty, "fleet-demonc", "task/24882", None, Some(&t_3p), fab.as_os_str()).expect("resumes after reset");
        write_meter(0.50, now + 3600.0, 0.0, 0.80);
        let err_w = launch_headless_helper_with_fab_for(&duty, "fleet-demonc", "task/24882", None, Some(&t_3p), fab.as_os_str()).unwrap_err();
        assert!(err_w.contains("3p-weekly") && err_w.contains("acct2"), "{err_w}");
        write_meter(0.0, now + 3600.0, 0.95, 0.80);
        write_seat(&a1h);
        launch_headless_helper_with_fab_for(&duty, "fleet-demonc", "task/24882", None, Some(&t_3p), fab.as_os_str()).expect("pinned acct1 allowed");
        let _ = std::fs::remove_dir_all(&user);
    }

    /// The restart's words name both before the brief, the cut one first, and say nothing where none waits.
    #[test]
    fn a_restarted_seat_is_told_the_message_its_end_cut_and_the_oldest_that_waits_before_its_brief() {
        let ask = |id: &str, at: i64, seen: bool| crate::duty::WaitingAsk { id: id.into(), room: Some("box".into()), from: "admin".into(), at, seen };
        let global = std::env::temp_dir().join(format!("g5-waiting-words-{}", std::process::id()));
        std::fs::create_dir_all(&global).unwrap();
        let settings = start_settings_map(&global).unwrap();
        let record = json!({"seat": "seat-t", "harness": crate::recipe::CLAUDE_NATIVE, "family": "claude"}).as_object().unwrap().clone();
        let turn = |asks: &[crate::duty::WaitingAsk]| first_turn_of(&waiting_words(asks), &global, "seat-t", crate::recipe::CLAUDE_NATIVE, &record, &BTreeMap::new(), StartMode::Resume, &settings, &|_| String::new(), None, None, &global).unwrap().0.unwrap();
        let both = turn(&[ask("new-late", 50, false), ask("new-first", 40, false), ask("cut", 30, true), ask("old", 10, true)]);
        let at = |words: &str| both.find(words).unwrap_or_else(|| panic!("{words}: {both}"));
        assert!(both.starts_with("Back after a restart of your process.") && at("message cut from admin in room box") < at("message new-first from admin in room box") && at("message new-first") < at("boot-brief"), "{both}");
        assert!(!both.contains("new-late") && !both.contains("message old"), "{both}");
        assert!(turn(&[ask("cut", 30, true)]).contains("In Fleet message cut from admin in room box stands open. Look first whether you answered it already") && turn(&[ask("new", 40, false)]).contains("Answer message new from admin in room box first."));
        let none = turn(&[]);
        assert!(!none.contains("stands open") && !none.contains("Answer message") && !none.contains("{waiting}"), "{none}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_seat_in_a_non_git_folder_hears_no_tree_order() {
        let root = std::env::temp_dir().join(format!("g5-tree-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        std::fs::create_dir_all(&global).unwrap();
        let settings = start_settings_map(&global).unwrap();
        let record = json!({"seat": "seat-t", "harness": crate::recipe::CLAUDE_NATIVE, "family": "claude"}).as_object().unwrap().clone();
        let (_, wt) = init_repo_with_standing_helper_wt(&root, "seat-t-tree");
        let plain = root.join("plain-folder");
        std::fs::create_dir_all(&plain).unwrap();
        let turn = |cwd: &Path| {
            let (turn, _) = first_turn_of("", &global, "seat-t", crate::recipe::CLAUDE_NATIVE, &record, &BTreeMap::new(), StartMode::Spawn, &settings, &|_| String::new(), None, None, cwd).unwrap();
            turn.unwrap()
        };
        assert!(turn(&wt).contains("Run `git fetch origin`"), "a git checkout still hears the tree order");
        assert!(turn(&wt).contains("say your tree as <sha> @ <time> versus origin/main"));
        let bare = turn(&plain);
        assert!(!bare.contains("git fetch"), "a non-git folder hears no tree order: {bare}");
        assert!(!bare.contains("say your tree") && !bare.contains("fleet seat refresh"), "{bare}");
        assert!(bare.contains("You are starting fresh as seat seat-t."), "the rest of the first turn stays: {bare}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reading_helper_cures_each_change_in_a_lane_of_its_own() {
        let order = reading_order("seat-a", "toy", "LAND WORDS");
        assert!(order.contains("fab work claim read-"), "the order must name a per-change lane: {}", order);
        assert!(!order.contains("commit its cure here"), "the order must not tell the helper to cure into its one lane: {}", order);
        let lane = |o: &str| o.split("fab work claim ").nth(1).and_then(|t| t.split([' ', '(']).next()).unwrap_or("").to_string();
        assert_ne!(
            lane(&order),
            lane(&reading_order("seat-b", "toy", "LAND WORDS")),
            "two readers of one change must not name one cure lane, or the second's claim is refused while the first holds it"
        );
    }
}

#[cfg(test)]
mod help_pages {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_start_spawn_and_resume_says_how_they_differ() {
        for (page, first, example) in [
            (START_USAGE, "usage: fleet seat start <seat> [--model M] [--effort LEVEL] [--cwd DIR] [--room R] [--test [--test-until T] [--test-for TEXT]] [--print] [--dry-run] [-- claude args]", "example: fleet seat start "),
            (SPAWN_USAGE, "usage: fleet seat spawn <seat> [--model M] [--effort LEVEL] [--cwd DIR] [--room R] [--first-turn TEXT | --no-first-turn] [--print] [--dry-run] [-- claude args]", "example: fleet seat spawn "),
            (RESUME_USAGE, "usage: fleet seat resume <seat> [--model M] [--effort LEVEL] [--cwd DIR] [--room R] [--first-turn TEXT | --no-first-turn] [--print] [--dry-run] [-- claude args]", "example: fleet seat resume "),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
