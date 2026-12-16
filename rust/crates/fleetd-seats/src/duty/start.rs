use super::*;
use super::relaunch::start_release;

/// gen3 `verbs.py:3330` `fleet seat launch` usage.
const START_USAGE: &str = "usage: fleet seat start <seat> [--model M] [--cwd DIR] [--room R] [--print] [--dry-run] [-- claude args]";
const LAUNCH_USAGE: &str = "usage: fleet seat launch <seat> [-i N] [--model M] [--cwd DIR] [--room R] [--print] [--dry-run] [-- claude args]\n  Runs the seat in THIS shell: its process takes the caller's place. `fleet seat resume <seat>` or `fleet seat start <seat>` opens it in a pane of its own.";
/// What every refused `fleet seat launch` adds (12-08 duty 2 row: a launch was asked for a pane and execs in the caller's shell).
const LAUNCH_PANE_NOTE: &str = "fleet seat launch runs the seat in this shell; `fleet seat resume <seat>` or `fleet seat start <seat>` opens it in a pane";
/// gen3 verbs.py `launch_spec`'s usage.
const LAUNCH_SPEC_USAGE: &str = "usage: fleet launch --seat S [--cwd DIR] [--model M] [--room R] [--print] [--dry-run] [--] [claude args]";
const SPAWN_USAGE: &str = "usage: fleet seat spawn <seat> [--model M] [--cwd DIR] [--room R] [--first-turn TEXT | --no-first-turn] [--print] [--dry-run] [-- claude args]";
const RESUME_USAGE: &str = "usage: fleet seat resume <seat> [--model M] [--cwd DIR] [--room R] [--first-turn TEXT | --no-first-turn] [--print] [--dry-run] [-- claude args]";
pub const SPAWN_FIRST_TURN_DEFAULT: &str = "You are starting fresh as seat {seat}. Run `fleet seat boot-brief --rearm` (it arms your inbox waiter), then `fleet chat read`. {purpose} Run `git fetch origin` and say your tree as <sha> @ <time> versus origin/main; a clean detached clone with no local commits moves itself to origin/main (`git switch --detach origin/main`), one with local commits or a dirty tree is only reported, never moved. `fab task list --mine` names any rows your seat holds: take them up, or say you hold none.";
pub const RESTART_FIRST_TURN_DEFAULT: &str = "Back after a restart of your process. Run `fleet seat boot-brief --rearm` (it re-arms your inbox beacon), then `fleet chat read`. {purpose} Run `git fetch origin` and say your tree as <sha> @ <time> versus origin/main; a clean detached clone with no local commits moves itself to origin/main (`git switch --detach origin/main`), one with local commits or a dirty tree is only reported, never moved. You hold {held} open rows at width {width}: reopen them (`fab task list --mine`), or say you hold none.";
/// The settings that name a start's first turn, each with the default above (`first_turn_of` composes from them): fleet's
/// own words, which the owner-words readers (fleetd-hooks `settle::owner_provenance::upkeep_prompt`) recognise from these
/// templates, never from a copy of their text.
pub const FIRST_TURN_LINES: [(&str, &str); 2] =
    [("fleet_wake.first_turn_line", RESTART_FIRST_TURN_DEFAULT), ("fleet_wake.spawn_first_turn_line", SPAWN_FIRST_TURN_DEFAULT)];
const PURPOSE_LINES_DEFAULT: [&str; 3] = [
    "expert=You are the standing expert on {topic} for project {project}: hold its knowledge, answer peers' questions on it from your fold, and keep your handoff current.",
    "worker=You are a worker for project {project}: complete the assigned task and report its result; an empty queue is healthy.",
    "lead=You are the lead of project {project}: you command your own team, keep its rows moving and report to the owner.",
];

#[derive(Clone, Copy, PartialEq, Eq)]
/// What a start is: `Launch` runs in the caller's shell with no first turn; `Relaunch` is `fleet seat relaunch`'s start,
/// a launch that carries the restart first turn.
pub(super) enum StartMode { Start, Launch, Spawn, Resume, Relaunch }

/// gen3 `fleetd/seats/ownergrants.py` `card_for`/`with_card`'s read half: the seat's STANDING GRANTS card as the one
/// renderer (fleetd-store `grants`, gen3 `standinggrants.py` cf5730477f62 — the same bytes the compaction carry and
/// every other carrier print) computed off the settings map the verb already read. "" when the seat has no pinned
/// grant or the card does not read: a carrier's own text still goes, and nothing is guessed.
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

/// THE MCP LAUNCH PROJECTION at a start's effect boundary (gen3 verbs.py `_prepare_mcp`, which `_launch` ran for
/// spawn, resume and relaunch and `fleet launch` ran before its exec; lost in the gen5 port, 12-11: every seat started
/// with no `--mcp-config`, so a proxy home came up with no MCP server at all). A Claude seat's start takes the servers its
/// inventory selects (its own `mcp_inventory`, its home's declaration, else its home's own servers over the
/// `mcp.standard_inventory` floor), its own `agentmint.key_file` as the `mcp.seat_header_server` Authorization (in the
/// private file, never on argv or env), strict unless `mcp.connector_seats` grants it its account's connectors. Every
/// refusal before the start; `write = false` (a `--no-install` launch) refuses when there is anything to project.
pub(crate) fn project_mcp(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, start: crate::recipe::Start, write: bool) -> Result<crate::recipe::Start, String> {
    let mut rec = record.clone();
    rec.insert("seat".into(), json!(seat));
    // The harness the start was BUILT for (`build_start`: none named is native, and the legacy `claude` word is native).
    if matches!(rec.get("harness").and_then(Value::as_str), None | Some("claude")) {
        rec.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
    }
    // The servers a Claude start loads are read from its config home. A seat naming neither a home nor a complete set of
    // its own runs on its caller's default home, whose layout the inventory reader does not read: its start is left as
    // it was (gen3 `_mcp_refusal` asked nothing of a seat with no `config_home` either).
    let named = |k: &str| rec.get(k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    if !named("config_home") && !named("mcp_inventory") {
        return Ok(start);
    }
    let settings = start_settings_map(&duty.global_dir)?;
    let cwd = PathBuf::from(&start.cwd);
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).ok_or("the wall clock did not read")?;
    let mut usage = crate::mcpuse::Usage::new(&duty.global_dir);
    crate::projection::prepare(&rec, start, &cwd, &settings, &duty.global_dir, &mut usage, now, write).map(|p| p.start)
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
    let project = record.get("project").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    let settings = crate::team::read_obj(&duty.global_dir.join("settings.json")).ok()?.unwrap_or_default();
    let policy = crate::team::Policy::of(|k| settings.get(k).cloned()).ok()?;
    let projects = crate::team::registered(&duty.global_dir).ok()?;
    let rec_path = projects.get(project).and_then(|r| r.get("path")).and_then(Value::as_str)?;
    let team = crate::team::team_at(&duty.global_dir, project, rec_path, &policy).ok()??;
    team.members.iter().find(|m| m["seat"] == seat).and_then(|m| m["role"].as_str()).filter(|r| !r.is_empty()).map(str::to_owned)
}

/// The harness a start just made, proven before the start is published (gen3 verbs.py `_confirm_started`): a Claude seat's
/// start re-reads the process census every `seats.start_confirm_poll_s` for up to `seats.start_confirm_s` until its one
/// process in the new pane is found and its birth proven; any other harness, and a seat on another node, is read once.
/// None when nothing is proven in the window: the start still publishes, with no `session_pid`, for the rebind to finish.
pub(super) fn confirm_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, launch: &crate::wake::rebind::Launch<'_>) -> Option<crate::wake::rebind::Proven> {
    // A vendor seat whose launcher keeps its own session (a pi seat) is held to the claude bar (gen3 `census_session`).
    let claude = matches!(record.get("harness").and_then(Value::as_str), None | Some("claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY))
        || crate::recipe::family_of(record).is_some_and(|f| f.own_session.is_some());
    let local = crate::census::remote_node(&Value::Object(record.clone())).is_none();
    let settings = start_settings_map(&duty.global_dir).unwrap_or_default();
    let number = |k: &str| settings.get(k).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0);
    let window = if claude && local { number("seats.start_confirm_s").unwrap_or(0.0) } else { 0.0 };
    let poll = number("seats.start_confirm_poll_s").filter(|p| *p > 0.0).unwrap_or(0.5);
    let began = std::time::Instant::now();
    loop {
        let census = duty.walk_census();
        if let Some(proven) = crate::wake::rebind::harness_in_pane(&census, &duty.proc_root, seat, launch.session, launch.handle) { return Some(proven); }
        if began.elapsed().as_secs_f64() + poll > window { return None; }
        std::thread::sleep(fleetd_infra::time::safe_duration_secs(poll));
    }
}

/// Where a seat's LSP slice line is read (gen3 slicelimits.py `CGROUP_ROOT`).
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

fn purpose_line(settings: &Map<String, Value>, record: &Map<String, Value>) -> String {
    let mut role = record.get("role").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    let recipe = record.get("fold_recipe").and_then(Value::as_object);
    let topic = recipe.and_then(|r| r.get("topic")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("UNKNOWN (no fold topic is recorded)");
    let project = record.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("UNKNOWN (no project is recorded)");
    if recipe.and_then(|r| r.get("recipe")).and_then(Value::as_str) == Some("expert") && matches!(role.as_str(), "" | "worker" | "lead") { role = "expert".into(); }
    let list_or = |key: &str, def: &[&str]| -> Option<Vec<String>> { match settings.get(key) {
        None => Some(def.iter().map(|s| (*s).to_owned()).collect()),
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => Some(a.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
        Some(_) => None,
    }};
    let (Some(words), Some(gen_words)) = (list_or("seats.purpose_lines", &PURPOSE_LINES_DEFAULT),
        list_or("seats.brief_worker_lines", &["Complete the assigned task and report its result. An empty queue is healthy."])) else {
        return "Your purpose UNKNOWN: its settings did not read; ask your lead.".into();
    };
    if let Some((_, line)) = words.iter().filter_map(|w| w.split_once('=')).find(|(k, _)| *k == role) { return line.replace("{topic}", topic).replace("{project}", project); }
    let who = if role.is_empty() { "a seat with no recorded role".into() } else { format!("'{role}'") };
    let generic = gen_words.join(" ");
    format!("No role line for {who}: the generic worker brief applies. {}", if generic.is_empty() { "Complete the assigned task and report its result." } else { &generic })
}

/// The shipped defaults of the `seats.vendor_cli_dismiss_*` keys, which the fleet's catalog also ships
/// (`fleetd-store` `shipped_fleet.json`; `fleetd-store/tests/seats_vendor_cli_dismiss_shipped.rs` pins the
/// two to each other). This module's reader is the fallback for a home whose `settings.json` sets neither.
pub const VENDOR_CLI_DISMISS_KEY_DEFAULT: &[&str] = &["opencode=esc"];
pub const VENDOR_CLI_DISMISS_SETTLE_S_DEFAULT: f64 = 3.0;

/// gen3 `Family.catalog` at a start: a vendor-cli record with every field its catalog CLI supplies filled in, its slots
/// rendered from this Home (the seat's folder under its seats root, its `_global`, `~/` its user's), so the launch line a
/// fresh Home runs is the shipped one (task/13447). Any other harness's record comes back as it is.
pub(super) fn catalog_record(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, model: Option<&str>) -> Result<Map<String, Value>, String> {
    if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::VENDOR_CLI) { return Ok(record.clone()); }
    let mut rec = record.clone();
    rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    let seats_root = duty.global_dir.join("seats");
    let home = crate::recipe::CatalogHome { seats_root: &seats_root, global_dir: &duty.global_dir, user_home: fleet_home.parent().unwrap_or(fleet_home) };
    let mut rec = crate::recipe::catalog(&rec, &DutyRecipeSettings { global: &duty.global_dir }, &home, model).map_err(|e| e.to_string())?;
    // THE LINE RUNS THE RECORDED MODEL (12-10, fleet-rebuild-neon): `fleet seat model` had moved the record's model while
    // its agent_cmd kept the spawn's `--model`, so a relaunch typed the old model under a label naming the new one. Every
    // start aims the line at the model it chose (the caller's --model, else the record's) through the one aimer, or refuses
    // naming the disagreement.
    if let Some(chosen) = rec.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned) {
        match crate::recipe::aim_at_model(&rec, &chosen) {
            Ok(fields) => rec.extend(fields),
            Err(why) => return Err(format!("{seat}: its launch model is {chosen}, but {why}; nothing was started. `fleet seat set {seat} --agent-cmd ...` records a line that names one model")),
        }
    }
    Ok(rec)
}

/// OpenCode v2's catalog launch line: its own config/data/state/cache homes under the seat's folder, the binary at its
/// `seats.vendor_cli_bin` word (gen3 d1c5482762; before it, a `$HOME/.local/bin/opencode2` link one hub made by hand).
const OPENCODE_CMD: &str = r#"opencode=cd {worktree} && OC={seatdir}/opencode && mkdir -p "$OC/config" && export OPENCODE_CONFIG_DIR="$OC/config" XDG_DATA_HOME="$OC/data" XDG_STATE_HOME="$OC/state" XDG_CACHE_HOME="$OC/cache" OPENCODE_DISABLE_AUTOUPDATE=1 && exec {bin} --standalone --auto"#;
/// OpenCode v2's login check: the seat's model among the installed binary's models, in a probe home under `_global`.
const OPENCODE_LOGIN_CHECK: &str = r#"opencode=OC={globaldir}/.state/opencode2-probe && XDG_DATA_HOME="$OC/data" XDG_STATE_HOME="$OC/state" XDG_CACHE_HOME="$OC/cache" OPENCODE_CONFIG_DIR="$OC/config" OPENCODE_DISABLE_AUTOUPDATE=1 timeout 90 {bin} models --standalone 2>/dev/null | grep -qxF -- opencode/{model}"#;

pub(super) struct DutyRecipeSettings<'a> { pub(super) global: &'a Path }
impl crate::recipe::Settings for DutyRecipeSettings<'_> {
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        use crate::recipe::Lookup as L;
        let map = match read_settings_cached(self.global) {
            Ok(m) => m,
            Err(e) => return L::Unreadable(e),
        };
        if let Some(v) = map.get(key) { return L::Value(v.clone()); }
        match key {
            // The catalog launch line, login check and install path (fleetd-store shipped_fleet.json; gen3 d1c5482762).
            "seats.vendor_cli_cmd" => L::Value(json!([
                "agy=cd {repo} && exec agy --dangerously-skip-permissions --model {model}",
                "devin=cd {repo} && exec devin --permission-mode dangerous --respect-workspace-trust false --model {model}",
                "grok=cd {worktree} && exec grok --always-approve --model {model}",
                OPENCODE_CMD])),
            "seats.vendor_cli_login_check" => L::Value(json!([
                "agy=timeout 60 agy models 2>/dev/null | cut -f1 | grep -qxF -- {model}",
                "devin=timeout 60 devin auth status >/dev/null 2>&1",
                "grok=timeout 60 grok models 2>/dev/null | sed -n 's/^  [-*] \\([^ ]*\\).*/\\1/p' | grep -qxF -- {model}",
                OPENCODE_LOGIN_CHECK])),
            "seats.vendor_cli_bin" => L::Value(json!(["opencode=~/.local/opt/opencode-2.4.4/opencode"])),
            "seats.vendor_cli_model" => L::Value(json!(["agy=gemini-pro-orchestrator-g1-pro", "devin=swe-2-flash", "opencode=deepseek-v4.1-flash-free", "grok=grok-4.7"])),
            "seats.vendor_cli_model_regex" => L::Value(json!(["agy=gemini-[A-Za-z0-9._-]+", "devin=swe-2[A-Za-z0-9._-]*", "opencode=[a-z0-9][A-Za-z0-9._-]*-free", "grok=grok-[A-Za-z0-9._-]+"])),
            "seats.vendor_cli_limit_regex" => L::Value(json!(["agy=(?i:individual quota reached)", "opencode=Free (?:usage )?limit reached|FreeUsageLimitError|(?i:you(?:'|\u{2019})?ve used today(?:'|\u{2019})?s free messages)|^\\s*(?:They )?reset at \\d{1,2}:\\d{2} [AP]M(?: \u{b7} [\\d/]+)?\\.\\s*$", "grok=(?i:you hit your weekly limit|you hit your free usage limit|you(?:'|\u{2019})?ve hit the credit limit for your plan|you(?:'|\u{2019})?ve hit your spending cap|you(?:'|\u{2019})?ve hit the rate limit for your plan|reached your free grok build usage limit)", "cursor=(?i:you hit your weekly limit|you hit your free usage limit|you(?:'|\u{2019})?ve hit the credit limit for your plan|you(?:'|\u{2019})?ve hit your spending cap|you(?:'|\u{2019})?ve hit the rate limit for your plan|reached your free grok build usage limit)"])),
            "seats.vendor_cli_dismiss_key" => L::Value(json!(VENDOR_CLI_DISMISS_KEY_DEFAULT)),
            "seats.vendor_cli_dismiss_settle_s" => L::Value(json!(VENDOR_CLI_DISMISS_SETTLE_S_DEFAULT)),
            "seats.vendor_reset_zone" => L::Value(json!(["zai=Asia/Shanghai", "opencode=local"])),
            "seats.vendor_cli_trust_file" => L::Value(json!(["agy=~/.gemini/antigravity-cli/settings.json", "grok=~/.grok/trusted_folders.toml"])),
            "owner_web.config_backups_dir" => L::Value(json!("~/.cache/fleet/config-backups")),
            // Shipped default (`shipped_fleet.json`): empty so a fresh estate's seat names are not
            // refused by site-specific globs; an estate sets `seat.models_by_name` in its own settings.json.
            "seat.models_by_name" => L::Value(json!([])),
            "seat.model_window_suffix" => L::Value(json!("[1m]")),
            // The pane CPU quota (task/13587, gen3 b7d3ffd50c fleetd/seats/panequota.py) and the cgroup
            // mount its scope resolves under: the shipped defaults (`fleetd-store shipped_fleet.json`).
            "seats.pane_cpu_quota_pct" => L::Value(json!(["devin=60"])),
            "seat_availability.cgroup_root" => L::Value(json!("/sys/fs/cgroup")),
            _ => L::Absent,
        }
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

/// gen3's `registry.json` under `global`, through the front's file link when `global` is a front's state root
/// (fleetd_infra::fs::shared_target): the file the link names, else Err naming why it does not resolve.
pub(super) fn registry_json(global: &Path) -> Result<PathBuf, String> {
    let path = global.join("registry.json");
    fleetd_infra::fs::shared_target(&path).map_err(|e| format!("{} unreadable ({e})", path.display()))
}

pub(crate) fn project_key_from_global(global: &Path, label: &str) -> Result<Option<String>, String> {
    let registry = registry_json(global).map_err(|e| format!("registry unread: {e}"))?;
    let Some(bytes) = crate::wake::read::read_regular(&registry).map_err(|e| format!("registry unread: {e}"))? else { return Ok(None); };
    let val: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("registry unread: {e}"))?;
    let obj = val.as_object().ok_or_else(|| "registry unread: registry.json is not a JSON object".to_owned())?;
    match obj.get("projects") { None | Some(Value::Null) => Ok(None), Some(Value::Object(p)) => Ok(project_key(label, p)), Some(_) => Err("registry unread: the registry holds no projects mapping".into()) }
}

/// The project's pane folder a start carries (gen3 harnesses.py `start_for` tail: `identity.pane_folder(placement_record(record,
/// home), home)`, :1950-1951). The project is the record's own, else (gen3 `placement_record`) the one its room names when
/// `seats.pane_project_folders` files any project by folder; a record whose project cannot be read is refused, never filed
/// by its cwd.
fn start_folder(global: &Path, seat: &str, record: &Map<String, Value>, settings: &Map<String, Value>) -> Result<Option<String>, String> {
    let key = crate::identity::PANE_PROJECT_FOLDERS;
    let words = setting_words(settings, key);
    let folders = crate::identity::MapSettings::from_pairs(&[(key, settings.get(key).cloned().unwrap_or_else(|| json!([])))]);
    let pairs = crate::identity::pairs(Some(&folders), key);
    let named = record.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let project = if let Some(p) = named { Some(p.to_owned()) } else if pairs.is_empty() && !words.iter().any(|w| w.trim() == "*") { None } else {
        let (room, fix) = (record.get("room").and_then(Value::as_str).map(str::trim).unwrap_or(""), format!("`fleet seat set {seat} --project <project>` names it"));
        if room.is_empty() { return Err(format!("{seat}'s record names no project and no room, so its pane would be filed by its cwd outside its project's pane folder (seats.pane_project_folders); {fix}")); }
        match project_key_from_global(global, room) {
            Ok(Some(p)) => Some(p),
            Ok(None) => return Err(format!("{seat}'s record names no project, and its room {room} names no registered project, so its pane would be filed by its cwd outside its project's pane folder (seats.pane_project_folders); {fix}")),
            Err(exc) => return Err(format!("{seat}'s record names no project, and the project of its room {room} is unreadable ({exc}); {fix}")),
        }
    };
    Ok(project.and_then(|p| crate::identity::pane_folder(&json!({"project": p}), Some(&folders))))
}

/// `start` as the pane host files it (gen3 verbs.py `_placed`, :3044-3060, asked by `_launch` for EVERY start and relaunch,
/// :2584): the host's optional placement walk (`PaneHost::place`, Orca's `seats.orca_place_order`) names the folder the pane
/// is filed under, the project's pane folder (`folder`) its `home` rung, or refuses, before anything is stopped or started.
/// A replace offers the live pane's own filing (`prior`), and the record's host worktree (`worktree_id`) is offered when it
/// names one. No answer files the pane under its cwd; filed elsewhere, the pane enters the seat's own folder first (the
/// host's `start`), so a writer keeps its worktree.
pub(super) fn placed(host: &dyn crate::host::PaneHost, seat: &str, record: &Map<String, Value>, start: &crate::recipe::Start, replace: bool) -> Result<crate::host::Start, crate::host::HostError> {
    let text = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let line = start.line(None).map_err(|err| crate::host::HostError::unreadable(err.to_string()))?;
    let mut placed = crate::host::Start { cwd: start.cwd.clone(), place: None, title: start.title.clone(), line, folder: start.folder.clone(), seat: seat.to_owned(), had: None };
    // A list that did not answer is no proof the pane is gone, so a replace refuses on it.
    let prior = match text("handle").filter(|_| replace) {
        Some(handle) => host.list(None)?.into_iter().find(|p| p.handle == handle),
        None => None,
    };
    placed.place = host.place(&placed, prior.as_ref().and_then(|p| p.cwd.as_deref()), text("worktree_id"))?;
    // The pane the seat is in now, else the one its record keeps ([`into_its_pane`] completes it at the start).
    let live = prior.filter(crate::host::Pane::live).and_then(|p| p.pane_key);
    placed.had = live.or_else(|| text(record::PANE_KEY).map(str::to_owned)).map(|key| crate::host::HadPane { key, ..Default::default() });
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
        own_runs |= row.seat.as_deref() == Some(seat);
    }
    had.ended = record.get("handle").and_then(Value::as_str).filter(|h| !own_runs && !h.is_empty()).map(str::to_owned);
}

/// The titles fleet gives the panes of `seat`: `title`, the one its starts carry now, its bare name, and its name with its face.
fn own_titles(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, title: String) -> Vec<String> {
    let state = crate::identity::state_dir_of(&duty.global_dir);
    let face = crate::identity::worn_for_display(crate::identity::faces_read(&crate::identity::path_for(&state)), seat)
        .or_else(|| record.get("face").and_then(Value::as_str).map(str::to_owned)).filter(|f| !f.is_empty());
    [Some(title), Some(seat.to_owned()), face.map(|f| format!("{seat} {f}"))].into_iter().flatten().collect()
}

impl SeatsDuty {
    /// Close the old dead tabs of each seat of `runs` (its name, and the handle and lasting key of the live pane its process is proven to
    /// run in), as a start in its old tab does (`seats.orca_dead_tabs`). `panes` is the pass's own list: with no other pane
    /// in it that carries a title of such a seat, the host is not asked. What was done, a line a seat.
    pub(super) fn close_dead_tabs(&self, panes: &[crate::wake::rebind::PaneInfo], runs: &[(&str, &str, &str)]) -> Vec<String> {
        let mut host = None;
        let mut lines = Vec::new();
        for (seat, handle, key) in runs {
            let others: BTreeSet<&str> = panes.iter().filter(|p| p.handle != *handle).filter_map(|p| p.title.as_deref()).filter(|t| t.starts_with(seat)).collect();
            if others.is_empty() { continue; }
            let Ok(Some(record)) = self.register().get_map(seat) else { continue };
            let settings = read_settings_map(&self.global_dir).unwrap_or_default();
            let titles = own_titles(self, seat, &record, pane_title(seat, &self.global_dir, &settings));
            if !titles.iter().any(|t| others.contains(t.as_str())) { continue; }
            if host.is_none() {
                host = crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten().map(|(_, h)| h);
            }
            let Some(host) = host.as_ref() else { return lines };
            let said = host.close_dead_tabs(&titles, key);
            if !said.is_empty() { lines.push(format!("{seat}: {}", said.trim_start_matches("; "))); }
        }
        lines
    }
}

/// Resolve `seat`'s own key file path (`harnesses.py` `_identity`, `seats.key_dir` default `keys`; empty disables).
/// Custody invariant: metadata-only (`symlink_metadata`) — never reads, creates, mints, copies, chmods or relinks.
/// A path that cannot be read is an error, never "absent": only a missing file means the seat has no key file.
fn own_key_file(global_dir: &Path, settings: &Map<String, Value>, seat: &str) -> Result<OwnKey, String> {
    use std::os::unix::fs::MetadataExt;
    if !crate::record::valid_name(seat) { return Ok(OwnKey::Absent); }
    let raw = match settings.get("seats.key_dir") { Some(Value::String(s)) if s.is_empty() => return Ok(OwnKey::NoDir), Some(Value::String(s)) => s.as_str(), _ => "keys" };
    let path = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { global_dir.join(raw) }.join(format!("{seat}.json"));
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
    let word = super::fleetd_word();
    let Some(node) = crate::keycheck::other_node(seat, record, &setting, proc_root)? else {
        let within = settings.get("seats.key_check_every").and_then(Value::as_str).filter(|s| !s.is_empty())
            .map_or_else(|| "on its next pass".to_owned(), |every| format!("within {every}"));
        return Ok(Some(format!("The seat_keys check makes and enrols its key {within} (seats.key_check_every); to make it now run `{word} tick seat_keys --enrol-missing --apply`")));
    };
    let key_dir = settings.get("seats.key_dir").and_then(Value::as_str).unwrap_or("keys");
    if crate::keycheck::half_kept(&global_dir.join(key_dir), seat)? { return Ok(None); }
    Ok(Some(format!("Its record puts it on node {node}, so its key is made there: enrol that key's public half with {}", crate::keycheck::half_command(seat))))
}

/// The fab home a start names beside `fleet_home`: `fleetd_infra::fabhome::composed` (the front's own FAB_HOME when set,
/// else the `.fab` beside the fleet home, ~/.fab for ~/.fleet), the rule the front composes its own fab product by
/// (fleetd-store registry_bindings, gen3 `compose.homes`), so a seat's fab reads the ledgers its front reads.
pub(super) fn fab_home(fleet_home: &Path) -> PathBuf {
    #[cfg(test)]
    if let Some(home) = start_env::fixture_fab_home(fleet_home) { return home; }
    fleetd_infra::fabhome::composed(fleet_home)
}

/// Resolve `FLEETD_SOCK` from `state_root` (`front.py` `resolve`: pilot alias, shared alias, else `run/fleetd.sock`).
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
pub(super) struct StartReq<'a> { pub(super) flags: &'a BTreeMap<&'a str, &'a str>, pub(super) tail: &'a [String], pub(super) mode: StartMode, pub(super) inherited: Option<&'a Map<String, Value>>, pub(super) exec: bool, pub(super) dry: bool }

/// Whether `record` runs Claude Code (its harness `claude`, `claude-native` or `claude-proxy`; a record naming none is a
/// native Claude seat): every start, relaunch and home preparation asks this one reading.
pub(super) fn claude_harness(record: &Map<String, Value>) -> bool {
    matches!(record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE), "claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)
}

pub(super) fn build_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, req: StartReq<'_>) -> Result<(crate::recipe::Start, bool), String> {
    let (flags, tail, mode, inherited) = (req.flags, req.tail, req.mode, req.inherited);
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    let is_claude = claude_harness(record);
    let filled = catalog_record(duty, seat, record, flags.get("--model").copied())?;
    // The release this start runs is resolved now, from the record's own program (start_release), never pinned by it.
    let (filled, _) = start_release(duty, &filled);
    let record = &filled;
    let session = resume_session(seat, record, flags, mode, is_claude)?;
    // FLEET CHOOSES THE ID for a family whose row carries a mint shape (opencode2 picks its own at launch and no
    // hook reports it): a FRESH start mints it here, so the resume words below carry it and the record's one
    // start write names it. A resume keeps the recorded id, a plan mints nothing (it writes nothing), and a
    // start that fails writes nothing.
    let minted = if !req.dry && session.is_none() && mode != StartMode::Resume { mint_session(seat, record)? } else { None };
    let session = minted.clone().or(session);
    // A seat whose launcher resumes its own session file needs no resume words: its recorded line IS the resume.
    let launcher_owned = !is_claude && crate::recipe::family_of(record).is_some_and(|f| f.own_session.is_some());
    // A vendor CLI resumes through its family's own flag (gen3 harnesses.py `start_for`: FoldPort.resume_argv with the
    // session one shell-quoted word); a family that names none has no resume contract fleet may invent (resume.py:305-309).
    let vendor_resume = match (&session, is_claude) {
        (Some(_), false) if launcher_owned => None,
        (Some(sess), false) => match crate::recipe::resume_port(record).and_then(|p| p.resume_argv) {
            Some(tpl) => Some(tpl.replace("{session}", &crate::recipe::quote(sess))),
            None => return Err(format!("{seat}: the vendor CLI has no native resume contract on its record, so it cannot resume session {sess}; `fleet seat spawn {seat}` starts a fresh one. No session was started")),
        },
        _ => None,
    };
    // One session per start, a minted one too: a caller's own session word beside the id fleet chose refuses unless
    // it names the same id (passthrough_resume's rule for the claude words; `--session` is a vendor word).
    if minted.is_some() { passthrough_resume(seat, session.as_deref(), tail, true)?; }
    let settings_map = start_settings_map(&duty.global_dir)?;
    let folder = start_folder(&duty.global_dir, seat, record, &settings_map)?;
    // A vendor line that runs as `sh -c LINE` takes every later word inside LINE: one after it is the shell's $0.
    let shell_line = !is_claude && record.get("agent_cmd").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    // One name for the pane and for the session in it.
    let title = pane_title(seat, &duty.global_dir, &settings_map);
    let mut argv = if is_claude {
        let exe = record.get("claude_exe").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| settings_map.get("seats.claude_exe").and_then(Value::as_str).filter(|s| !s.is_empty())).unwrap_or("claude").to_owned();
        let adopted = record.get("launch_args").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
        let permission = settings_map.get(start_args::PERMISSION_KEY).and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("bypassPermissions").to_owned();
        let chosen = start_args::chosen_model(flags.get("--model").copied(), record, &settings_map);
        let resume = passthrough_resume(seat, session.as_deref(), tail, false)?;
        start_args::claude_args(start_args::Args { exe, adopted, permission, chosen, name: title.clone(), resume, extra: tail.to_vec() })
    } else if let Some(cmd) = record.get("agent_cmd").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        let line = match &vendor_resume { Some(words) => with_resume(cmd, record.get("cli").and_then(Value::as_str), words), None => cmd.to_owned() };
        // gen3 harnesses.py `_start_for`: `words = ["/bin/sh", "-c", command]`; the store-home proof
        // (recipe::local_store_home) reads exactly that shape.
        vec!["/bin/sh".to_owned(), "-c".to_owned(), line]
    } else {
        let cli = record.get("cli").and_then(Value::as_str).unwrap_or("claude");
        let resume_words = match &vendor_resume { Some(words) => crate::recipe::split_words(words)?, None => Vec::new() };
        std::iter::once(cli.to_owned()).chain(resume_words).chain(tail.iter().cloned()).collect()
    };
    if is_claude {
        // gen3 `_named_model` at the one launch boundary (harnesses.py:1662, run for both claude
        // branches at :2085/:2133): a record or flag model outside `seat.models_by_name` refuses every
        // start, naming both models. The words judged are the claude launch line only — the first-turn
        // prompt appended below is not a launch word (gen3 checks `words`, before `first_turn`).
        let rsettings = DutyRecipeSettings { global: &duty.global_dir };
        crate::recipe::named_model_guard(&rsettings, record, &argv, &[]).map_err(|e| e.to_string())?;
    }
    let (first_turn, ride) = first_turn_of(seat, harness, record, flags, mode, &settings_map, &|s| standing_card(duty.grants_card.as_ref(), &duty.global_dir, &settings_map, s))?;
    // A family whose argv carries no first turn has it typed into its new pane (TurnRide::Typed); it never rides argv too.
    let (first_turn, typed_turn) = if ride == TurnRide::Typed { (None, first_turn) } else { (first_turn, None) };
    if let (Some(ft), TurnRide::Argv(tmpl)) = (&first_turn, ride) {
        let words = tmpl.split_whitespace().map(|w| if w == "{prompt}" { ft.clone() } else { w.to_owned() });
        // THE FIRST TURN RIDES INSIDE A SHELL LINE (gen3 harnesses.py start_for, 2198-2221): each word one shell word, the
        // prompt never shell-split; appended after `sh -c LINE` it would be the shell's $0 and the CLI would never see it.
        match argv.last_mut().filter(|_| shell_line) {
            Some(line) => for w in words { line.push(' '); line.push_str(&crate::recipe::quote(&w)); },
            None => argv.extend(words),
        }
    }
    let (agent_h, backend) = match harness { "claude-proxy" => ("claude", "proxy"), "claude" | "claude-native" => ("claude", "native"), _ => (record.get("cli").and_then(Value::as_str).unwrap_or("vendor-cli"), "vendor-cli") };
    let mut env = BTreeMap::from([("FLEET_CHAT_NAME".into(), seat.to_owned()), ("FLEET_SEAT_HARNESS".into(), harness.to_owned()), ("FLEET_CELL_PROFILE".into(), seat.to_owned()), ("FLEET_STATE_ROOT".into(), duty.state_root.to_string_lossy().into_owned()), ("FLEETD_SOCK".into(), socket_for(&duty.state_root, &settings_map, seat)), ("FLEET_AGENT_HARNESS".into(), agent_h.into()), ("FLEET_MODEL_BACKEND".into(), backend.into())]);
    // The resident's fleet home (the global dir's parent, the value fleetd-hooks reads as Reading.fleet_home): without it
    // SessionStart never opens the seat's key and every seat starts "not enrolled" (sessionstart.rs Caller::read ours();
    // fleet-codex 12-07 c0e4ae17, the hooks half on lane/gen5-codex-sessionstart-enrollment-1207).
    // And fab's home beside it, named outright by the one rule the front composes its own fab product by
    // (fleetd_infra::fabhome::composed, through fleetd-store registry_bindings), so a seat's fab reads the ledgers its front
    // reads whatever fallback the seat's own fab client has (12-09: patched per family by `seat.env` FAB_HOME words, which
    // every new family missed).
    if let Some(home) = duty.global_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        env.insert("FLEET_HOME".into(), home.to_string_lossy().into_owned());
        env.insert("FAB_HOME".into(), fab_home(home).to_string_lossy().into_owned());
    }
    if let OwnKey::File(key) = own_key_file(&duty.global_dir, &settings_map, seat)? { env.insert("FLEETD_KEY_FILE".into(), key); }
    // gen3 _identity's LSP cap (harnesses.py:211, :1426), every harness: fab's seat.lsp_memory_max_mb for the PATH shim, and
    // the ledger it records the applied value in; a cap above the seat's own ceiling refuses the start by name.
    let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
    env.extend(start_env::lsp_env(seat, &duty.global_dir, fab_setting(fleet_home, start_env::LSP_KEY).as_ref(), &duty.proc_root, Path::new(CGROUP_ROOT))?);
    // gen3 _start_for:2016 (every harness): the family the census labels the process by and the seat.env overlay keys on,
    // the record's own, else seats.native_family for a native seat.
    let native_family = matches!(harness, "claude" | "claude-native").then(|| settings_map.get("seats.native_family").and_then(Value::as_str)).flatten();
    if let Some(family) = record.get("family").and_then(Value::as_str).or(native_family).filter(|s| !s.is_empty()) { env.insert(crate::recipe::FAMILY_ENV.into(), family.to_owned()); }
    let (mut pre_shed, mut shed_names) = (Vec::<String>::new(), Vec::<String>::new());
    let mut prepend: Vec<(String, String)> = Vec::new();
    let mut proxy: Option<crate::proxytriple::Triple> = None;
    // gen3 _role (harnesses.py:1355): only a recorded lead is stamped; anyone else's inherited marker is unset.
    match start_env::role(record) { Some(role) => { env.insert(start_env::ROLE_ENV.into(), role.into()); } None => shed_names.push(start_env::ROLE_ENV.into()) }
    if is_claude {
        let mark = inherited.and_then(|m| m.get("FLEET_RESTORE_LAUNCH")).and_then(Value::as_str).filter(|v| v.starts_with('/')).unwrap_or("1");
        env.insert("FLEET_RESTORE_LAUNCH".into(), mark.to_owned());
        // gen3 `_start_for`: the feedback pair, the config home and (native only) the secure store beside it, so a rehome
        // moves the login store with the home and an adopted CLAUDE_SECURESTORAGE_CONFIG_DIR can never name an old one.
        env.extend(crate::recipe::FEEDBACK_PAIR.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
        if let Some(ch) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            env.insert("CLAUDE_CONFIG_DIR".into(), ch.to_owned());
            if harness != crate::recipe::CLAUDE_PROXY { env.insert(crate::recipe::SECURE_STORE_ENV.into(), ch.to_owned()); }
        }
        // gen3 _plugin_dirs (harnesses.py:1318, :2030-2039): the folders this tree decides (fleet-carry for a power-compaction
        // seat, cv's for a precompute.cv_seats one), set where this start reads the launching shell (an in-place launch),
        // else put AHEAD of the pane shell's own list; a known list left holding only our folders is unset.
        let carries = carries_power_compact(&duty.global_dir, seat);
        // No peer-env map is UNKNOWN, not a known-empty plugin list. In particular, an in-place launch must not clear
        // unmanaged shell plugins merely because its front did not supply the shell read (gen3 _plugin_dirs).
        let shell = inherited.filter(|_| req.exec).map(|m| m.get(start_env::PLUGIN_DIRS_ENV).and_then(Value::as_str).unwrap_or("").to_owned());
        let plugins = start_env::plugin_dirs(seat, &duty.global_dir, &settings_map, carries, shell.as_deref());
        // An exec spec cannot carry a prepend. An unread in-place shell keeps its list, and a plugin this start
        // cannot deliver must not activate carry. A pane line can deliver the prepend without reading its shell.
        let can_deliver_plugins = !req.exec || shell.is_some();
        let carry_planned = start_env::carry_selected(&plugins, &settings_map);
        match plugins {
            start_env::PluginDirs::Set(dirs) if shell.is_some() => { env.insert(start_env::PLUGIN_DIRS_ENV.into(), dirs); }
            start_env::PluginDirs::Set(dirs) if can_deliver_plugins => prepend.push((start_env::PLUGIN_DIRS_ENV.into(), dirs)),
            start_env::PluginDirs::Set(_) => {},
            start_env::PluginDirs::Unset => shed_names.push(start_env::PLUGIN_DIRS_ENV.into()),
            start_env::PluginDirs::Leave => {}
        }
        // gen3 `_claude_env`: the record's adopted launch words ride over what is computed above (a relaunch that drops
        // them drops the seat's context size and signing keys); a proxy sheds an adopted compaction percentage, and any
        // start sheds an adopted window word its config home's settings.json sets (gen5 only: one carrier per window).
        let mut adopted = crate::recipe::adopted_env(record);
        pre_shed.extend(start_env::shed_home_windows(record, &mut adopted));
        env.extend(adopted);
        // gen3 _claude_env over workspace.environment: the work-tmp stanza, then the workspace placement when
        // launch.workspace_enabled, over the launching env with the seat's own on top; a selected path that will not
        // validate on the declared work filesystem refuses the start (fail-closed, fabd/storage_roots.py). The launching env
        // is the caller's only where the start execs in it (`fleet launch`); a pane's line runs in a fresh shell, so the
        // caller's TMPDIR or cache names neither win nor refuse a pane start (gen3 _start_for: `inherited` is `fleet
        // launch`'s caller).
        let mut base: BTreeMap<String, String> = inherited.filter(|_| req.exec).into_iter().flatten().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned()))).collect();
        base.extend(env.iter().map(|(k, v)| (k.clone(), v.clone())));
        let (mountinfo, by_uuid) = start_env::real_host(&duty.proc_root);
        let fab = |key: &str| fab_setting(fleet_home, key);
        let host = start_env::Host { mountinfo: &mountinfo, by_uuid: &by_uuid, uid: fleetd_infra::peer::effective_uid() };
        env.extend(start_env::workspace_env(&base, &start_env::Reads { fleet: &settings_map, fab: &fab }, &host).map_err(|e| format!("{seat}: {e}"))?);
        if harness != crate::recipe::CLAUDE_PROXY {
            let ms = settings_map.get("seats.mcp_tool_timeout_ms").and_then(Value::as_i64).filter(|&n| (1000..=86_400_000).contains(&n)).unwrap_or(300_000);
            env.insert("MCP_TOOL_TIMEOUT".into(), ms.to_string());
        }
        if harness == crate::recipe::CLAUDE_PROXY && env.remove(crate::recipe::PCT_ENV).is_some() { pre_shed.push(crate::recipe::PCT_ENV.into()); }
        if harness == crate::recipe::CLAUDE_PROXY {
            let triple = duty.proxy_triple(seat, record, &settings_map)?;
            env.insert("ANTHROPIC_BASE_URL".into(), triple.base_url.clone());
            proxy = Some(triple);
        }
        if precompute_opted_in(seat, record.get("family").and_then(Value::as_str), harness == crate::recipe::CLAUDE_PROXY, &settings_map) {
            env.extend([("DISABLE_TELEMETRY".into(), "1".into()), ("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF".into(), "1".into())]);
        } else {
            for k in ["DISABLE_TELEMETRY", "CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF"] { if !env.contains_key(k) { pre_shed.push(k.into()); } }
        }
        // gen3 harnesses.py:2124-2127: a proxy seat's child agents run its family's model, under the overlay (a seat.env word
        // for one seat still wins) and over an adopted word.
        if let Some(children) = start_env::family_model(record, &settings_map) { env.insert(start_env::SUBAGENT_MODEL_ENV.into(), children); }
        // gen3 `_overlay`, last: the family's `seat.env` words, then the seat's own, win over an adopted word.
        let family = env.get(crate::recipe::FAMILY_ENV).cloned();
        env.extend(crate::recipe::family_env(&setting_words(&settings_map, crate::recipe::SEAT_ENV_KEY), family.as_deref(), Some(seat)));
        // The pane line applies its managed prepend after env assignments. An exec spec delivers only the final env;
        // an adopted or seat.env list can replace the computed list, even when the caller's list was unreadable.
        let carry_delivered = !req.exec || env.get(start_env::PLUGIN_DIRS_ENV)
            .is_some_and(|dirs| start_env::carry_in_dirs(dirs, &settings_map));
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
        // gen3 harnesses.py:2165: a vendor seat's join reads its model beside the labels.
        if let Some(model) = record.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) { env.insert(start_env::MODEL_LABEL.into(), model.to_owned()); }
        // The family's own launch env (cursor-agent stays dumpable so the census can read it).
        if let Some(fam) = crate::recipe::family_of(record) {
            for (name, value) in crate::recipe::family_launch_env(fam) {
                env.insert((*name).to_owned(), (*value).to_owned());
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
    if is_claude {
        // gen3 harnesses.py _apply_seat_window (both claude branches): an override rides as an immutable inline --settings.
        let cap = settings_map.get(crate::recipe::WINDOW_CAP_KEY).and_then(Value::as_i64).unwrap_or(crate::recipe::DEFAULT_WINDOW_CAP);
        let window = crate::recipe::seat_window_override(&setting_words(&settings_map, crate::recipe::SEAT_WINDOWS_KEY), seat, cap);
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
    let mut unset = start_env::unset_names(&settings_map, record);
    for n in pre_shed.into_iter().chain(shed_names) { if !unset.iter().any(|u| u == &n) { unset.push(n); } }
    // A name the start sets is never also unset (a proxy's ANTHROPIC_BASE_URL): the line's `env -u` would be a no-op, and an
    // in-place exec that applied its unset list after its env would drop it.
    unset.retain(|n| !env.contains_key(n));
    let argv = sandboxed(duty, seat, record, cwd, argv, &env)?;
    if let Some(sid) = session.as_deref().filter(|_| mode == StartMode::Resume && shell_line && vendor_resume.is_some()) {
        // Use the relaunch store proof on the actual command. A wrapped or remote start cannot prove its local HOME.
        let probe = crate::recipe::Start { argv: argv.clone(), session: Some(sid.to_owned()),
            node: record.get("node").and_then(Value::as_str).map(str::to_owned), ..Default::default() };
        if crate::recipe::stored_session(record, &probe) == Some(false) {
            return Err(format!("refused - {seat}'s store holds no conversation {sid}, and its CLI opens a fresh one instead; `fleet seat spawn {seat}` starts a fresh one. No session was started"));
        }
    }
    Ok((crate::recipe::Start { argv, env, cwd: cwd.to_string_lossy().into_owned(), title, unset, folder, prepend, first_turn, typed_turn, session: session.filter(|_| is_claude || launcher_owned || vendor_resume.is_some()), minted, ..Default::default() }, is_claude))
}

/// The title a seat's pane carries (gen3 `identity.py:228-247` `_with_face`): the seat's name, and its
/// claimed face beside it when `face.show_pane` is on and `face.pane_title_chars` has room for both.
/// gen5 read neither key before this: it set every pane's title to the bare seat name, so a seat's face
/// never reached its own pane, which is the surface the owner reads a team by. A read that fails leaves
/// the bare name, because a title never fails on a face (gen3's own `except` arm).
fn pane_title(seat: &str, global_dir: &Path, settings_map: &Map<String, Value>) -> String {
    let settings = crate::identity::MapSettings::from_map(settings_map);
    crate::identity::with_face(seat, seat, global_dir, &settings)
}

/// What `seat`'s session is called where no start can say it: a copy Claude Code made in the running process, or a fold that
/// process resumes, which it would title from its first message (fleet's carry text after a compaction, owner 12-16). The name
/// a start gives ([`start_args::claude_args`]). None for a seat that is no Claude seat, or with `seats.session_rename` off.
pub(super) fn session_title(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Result<Option<String>, String> {
    if !claude_harness(record) { return Ok(None); }
    let settings = start_settings_map(&duty.global_dir)?;
    if settings.get("seats.session_rename").and_then(Value::as_bool) == Some(false) { return Ok(None); }
    let adopted: Vec<String> = record.get("launch_args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let own = start_args::named(&adopted).filter(|name| !name.is_empty()).map(str::to_owned);
    Ok(Some(own.unwrap_or_else(|| pane_title(seat, &duty.global_dir, &settings))))
}

/// How a start's first turn reaches its harness: on its argv by its family's template (gen3 harnesses.py `FirstTurn`), or
/// typed into its new pane once the process reads between turns, for a family whose CLI takes no first-turn words (pi, a
/// generic vendor CLI; gen3 0fae076e5e panewake.py `boot`, the vendor boot delivery). `Untaken`: a coordinator-driven
/// vendor seat (`driver_state`), whose coordinator delivers its own first turn (gen3 state.py `boot_position`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TurnRide { Argv(&'static str), Typed, Untaken }

/// The first turn a start carries and how it rides (gen3 harnesses.py `FirstTurn`, resume.py `default_first_turn`): the
/// `--first-turn` text, none for `--no-first-turn`, else the spawn or restart line. A launch in the caller's shell carries
/// none; a relaunch carries the restart line as a resume does (gen3 verbs.py `_relaunch`, 4181). A family with no
/// first-turn flag takes it typed (12-12 04:18Z, local-ai 57180bf7: a relaunched pi seat sat "Not listening" until a
/// hand typed its first turn into its pane).
fn first_turn_of(seat: &str, harness: &str, record: &Map<String, Value>, flags: &BTreeMap<&str, &str>, mode: StartMode, settings_map: &Map<String, Value>, card_for: &dyn Fn(&str) -> String) -> Result<(Option<String>, TurnRide), String> {
    if mode == StartMode::Launch { return Ok((None, TurnRide::Untaken)); }
    let ride = match crate::recipe::family_of(record).and_then(|f| f.first_turn_argv) {
        Some(tmpl) => TurnRide::Argv(tmpl),
        None if record.get("driver_state").is_some_and(|v| crate::pytext::py_truthy(Some(v))) => TurnRide::Untaken,
        None => TurnRide::Typed,
    };
    if let Some(explicit) = flags.get("--first-turn").copied() {
        if ride == TurnRide::Untaken { return Err(format!("--first-turn needs a family whose first turn rides its argv or its pane; {seat} runs {harness}, whose coordinator delivers its own")); }
        return Ok((Some(explicit.to_owned()), ride));
    }
    if flags.contains_key("--no-first-turn") || ride == TurnRide::Untaken { return Ok((None, ride)); }
    let (k, d) = FIRST_TURN_LINES[usize::from(mode == StartMode::Spawn)];
    let s = settings_map.get(k).and_then(Value::as_str).unwrap_or(d).replace("{seat}", seat)
        .replace("{purpose}", &purpose_line(settings_map, record)).replace("{held}", "?").replace("{width}", "UNKNOWN")
        .split_whitespace().collect::<Vec<_>>().join(" ");
    // A tree that will start stale says so last, in one plain line (gen3 resume.py
    // `default_first_turn` over seattree.with_warning; an explicit --first-turn carries none).
    if s.is_empty() { return Ok((None, ride)); }
    // gen3 resume.py `default_first_turn`: the owner's STANDING GRANTS card follows the seat's own line, a blank line
    // between (ownergrants.with_card), and the stale-tree warning stays last. An explicit --first-turn never reaches
    // here, so it carries no card. An unread card is no card: the line still goes.
    let carded = match card_for(seat) {
        card if card.is_empty() => s,
        card => format!("{s}\n\n{card}"),
    };
    Ok((Some(crate::seattree::with_warning(settings_map, record.get("seat").and_then(Value::as_str).unwrap_or(seat), record.get("worktree").and_then(Value::as_str), &carded)), ride))
}

/// The session a start resumes, picked once for every start verb (gen3 `resume.py` `plan` over `transcripts.py`
/// `binding`, and `verbs.py` `_start` with `resume=True`). An explicit `--resume` wins. A `resume` (`seat wake` is gen3's MOVED word, 12-10)
/// otherwise comes back on the session the seat's record names: gen3 binds a seat with no live process to
/// `record.session`, refuses one that names none ("seat session UNKNOWN") and never starts a fresh conversation in its
/// place, which is `fleet seat spawn`'s door. `start`, `launch` and `spawn` resume nothing they are not told to. A seat
/// whose launcher keeps and resumes its own session file (`Family::own_session`, a pi seat) comes back on the session
/// that file names (gen3 harnesses.py `own_session`, transcripts.py:144-147, start_for:2181-2190): a file that does not
/// say refuses "seat session UNKNOWN" with its reason, and an explicit --resume of another session refuses.
/// A vendor line with its family's resume words: right after the program word (the first word after `exec` whose file name is
/// the seat's CLI), else at the end as gen3's start_for appends them. 12-13 20:33Z: this host's seats.vendor_cli_cmd grok line
/// ends in its own quoted fresh-start prompt, and `--resume afa89431-…` appended after that positional started
/// fleet-rebuild-grok on a FRESH conversation; a flag beside the program reads whatever positional the line carries.
fn with_resume(cmd: &str, cli: Option<&str>, words: &str) -> String {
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
    // The program: after `exec`, past `env` and its NAME=VALUE words, a bare word whose file name is the CLI's.
    let program = cli.filter(|c| !c.is_empty()).and_then(|cli| {
        let mut it = spans.iter().skip_while(|s| word(s) != "exec").skip(1)
            .skip_while(|s| word(s) == "env" || (word(s).contains('=') && !word(s).starts_with('-')));
        it.next().filter(|s| { let w = word(s); !w.contains(['\'', '"', '=']) && w.rsplit('/').next() == Some(cli) }).map(|&(_, e)| e)
    });
    match program {
        Some(end) => format!("{} {words}{}", &cmd[..end], &cmd[end..]),
        None => format!("{cmd} {words}"),
    }
}

/// The id fleet mints for a fresh start of a family that cannot report its own (opencode2): the family row's shape with
/// `{id}` filled by 16 random bytes as hex (32 characters, past the 24 the CLI takes). None for every family that names
/// no shape, so their launch line is unchanged. An unreadable urandom refuses the start.
fn mint_session(seat: &str, record: &Map<String, Value>) -> Result<Option<String>, String> {
    let Some(port) = crate::recipe::family_of(record).and_then(|f| f.port).filter(|p| p.mint_session.is_some()) else { return Ok(None) };
    let bytes = fleetd_infra::crypto::random_bytes::<16>()
        .map_err(|e| format!("{seat}: its session id could not be minted (urandom: {e}); no session was started"))?;
    Ok(port.minted(&fleetd_infra::crypto::hex_encode(&bytes)))
}

fn resume_session(seat: &str, record: &Map<String, Value>, flags: &BTreeMap<&str, &str>, mode: StartMode, is_claude: bool) -> Result<Option<String>, String> {
    let verb = match mode { StartMode::Start => "start", StartMode::Launch => "launch", StartMode::Spawn => "spawn", StartMode::Resume => "resume", StartMode::Relaunch => "relaunch" };
    let named = match flags.get("--resume").map(|n| n.trim()) {
        Some("") => return Err(format!("{seat}: --resume names an empty session; no session was started")),
        named => named,
    };
    if !is_claude && crate::recipe::family_of(record).is_some_and(|f| f.own_session.is_some()) {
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
    // gen3 transcripts.py `SESSION`: a claude session id is one word of [A-Za-z0-9_-]; a vendor id is its harness's own.
    if !recorded.is_empty() && (!is_claude || recorded.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))) {
        return Ok(Some(recorded.to_owned()));
    }
    Err(format!("refusing to resume {seat} — seat session UNKNOWN: its record names no session to resume, and a resume never starts a fresh conversation in its place; `fleet seat spawn {seat}` starts a fresh one. No session was started"))
}

/// One session per start (codex read-after 49a8da72 on 2184e1a9d). gen3 `_claude_args` (harnesses.py:1637) lets a caller's
/// own `--resume` silently replace the picked session and lays a passthrough `--continue` or `--session-id` beside it, so
/// the harness gets two contradicting choices; gen3 neither strips nor refuses them. Here passthrough words that name a
/// session (`--resume`/`-r`/`--resume=`, `--session-id`, `--continue`/`-c`, and for a vendor CLI `--session`) beside a
/// picked one refuse, naming both, unless they name the same id. The session `claude_args` adds: the picked one, or none
/// when the passthrough already resumes it.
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

/// Wrap a start's argv per `seats.sandbox_mode` (gen3 harnesses.py `_sandbox` over sandbox.py `wrap_start_argv`), on
/// the host's own filesystem and PATH; an unavailable sandbox is a refused start, "<seat>: <reason>".
fn sandboxed(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, argv: Vec<String>, env: &BTreeMap<String, String>) -> Result<Vec<String>, String> {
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
        ..Default::default()
    };
    let harness = record.get("harness").and_then(Value::as_str);
    crate::recipe::wrap_start_argv(
        &crate::recipe::RealFs, &DutyRecipeSettings { global: &duty.global_dir }, &argv, harness,
        text("proxy_dir").or_else(|| text("directory")), std::env::consts::OS, &crate::recipe::which_on_path, &req, &|_| None,
    ).map_err(|e| format!("{seat}: {}", e.0))
}

/// A lead can start another project from anywhere. Only an explicit --cwd overrides the seat's own checkout.
fn start_cwd(explicit: Option<&str>, record: &Map<String, Value>, call: &Call<'_>) -> Option<PathBuf> {
    [explicit, record.get("worktree").and_then(Value::as_str), call.request.get("cwd").and_then(Value::as_str)]
        .into_iter().flatten().find(|s| !s.is_empty()).map(PathBuf::from)
}

/// Why nothing can start in `cwd`: its folder is gone (gen3 resume.py: "recorded worktree is absent; --cwd names an existing
/// directory"). A pane host opens the pane anyway, its `cd` fails, and the seat's tab stands at a bare shell. A folder that
/// could not be read is no proof that it is gone, so it starts as before.
pub(super) fn folder_gone(cwd: &Path) -> Option<String> {
    let why = match std::fs::metadata(cwd) {
        Ok(meta) if meta.is_dir() => return None,
        Ok(_) => "is no folder",
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "is not there",
        Err(_) => return None,
    };
    Some(format!("its folder {0} {why}, and nothing can start in it. Make it again (a worktree: `git worktree add --detach {0}` in \
        its repository), or name another with --cwd DIR", cwd.display()))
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
    let (start, _) = match build_start(duty, seat, &record, &cwd, StartReq { flags: &BTreeMap::new(), tail: &[], mode: StartMode::Launch, inherited: None, exec: false, dry: true }) { Ok(b) => b, Err(e) => return CliAnswer::refuse(1, format!("fleet seat recipe: {e}")) };
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    let smap = read_settings_map(&duty.global_dir).unwrap_or_default();
    let pane_host = record.get("pane_host").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| smap.get("seats.pane_host").and_then(Value::as_str).filter(|s| !s.is_empty())).unwrap_or("orca");
    let turn_src = crate::recipe::turn_source(harness);
    if as_json { return CliAnswer::out(0, vec![json!({"seat": seat, "harness": harness, "pane_host": pane_host, "cwd": start.cwd, "title": start.title, "env": start.env, "argv": start.argv, "turn_source": turn_src, "proxy_config": Value::Null}).to_string()]); }
    let line = match start.line(None) {
        Ok(line) => line,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat recipe: {err}")),
    };
    CliAnswer::out(0, vec![format!("{seat}: harness {harness} on {pane_host}; turn from {turn_src}"), format!("  cwd:  {}", start.cwd), format!("  line: {line}")])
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
            f @ ("--model" | "--cwd" | "--room" | "--resume" | "--first-turn") => { let Some(v) = head.get(i + 1) else { return reply(CliAnswer::refuse(2, usage.into())); }; flags.insert(f, v.as_str()); i += 2; }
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
    start_seat(duty, call, full_words, StartSpec { label: &format!("fleet seat {verb}"), verb, seat, flags: &flags, dry, no_install: false, tail, mode })
}

/// What a start runs once its words read: the verb's name in its refusals (`label`), the seat and flags, and whether it
/// only prints (`dry`) or skips the home preparation (`no_install`, gen3 `fleet launch --no-install`).
struct StartSpec<'a> { label: &'a str, verb: &'a str, seat: String, flags: &'a BTreeMap<&'a str, &'a str>, dry: bool, no_install: bool, tail: &'a [String], mode: StartMode }

/// Whether a start's words write (its record, its home, a pane): unless they ask for help or only print (`--print`,
/// `--dry-run`) before any `--`. `fleet seat start|launch|spawn|wake|resume|relaunch` and duty 1's `fleet launch`.
pub fn start_writes<S: AsRef<str>>(rest: &[S]) -> bool {
    let head = rest.split(|w| w.as_ref() == "--").next().unwrap_or(&[]);
    !asks_help(head) && !head.iter().any(|w| matches!(w.as_ref(), "--print" | "--dry-run"))
}

/// The label `fleet launch` refuses under (gen3 verbs.py `launch_spec`).
const LAUNCH_LABEL: &str = "fleet launch";

/// The seat's guide at launch (crate::guide; gen3 verbs.py `_start` calls seatconfig.render_guide after prepare_home), read
/// as a start reads its settings; a Claude seat's CLAUDE.md takes the seat rules seed (`seat.rules_*`) in the same render.
/// -> the file that holds the guide, None for a seat that gets none.
fn render_guide(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Result<Option<PathBuf>, String> {
    let mut record = record.clone();
    record.entry("seat".to_owned()).or_insert_with(|| json!(seat));
    let render = GuideRender::read(duty, &start_settings_map(&duty.global_dir)?, None, true)?;
    render.render(&record, true)?;
    Ok(render.reads.target(&record)?.map(|t| t.path).filter(|p| p.is_file()))
}

/// What a guide render reads of the estate, for one start ([`render_guide`]) or for every record of a release's pass
/// (lifecycle `guides_sync_in`), and the config writer's backups dir.
pub(super) struct GuideRender {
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
    /// gen3 `fleet launch --no-install`: the folder trust, the vendor trust and the skills link only.
    pub(super) no_install: bool,
    /// A start's `--model`, which a vendor seat's opencode config is rendered with.
    pub(super) model: Option<&'a str>,
    /// How long the folder-trust seed waits for Claude Code's config lock.
    pub(super) lock_wait: std::time::Duration,
}

/// Prepare the seat's home for the start `p` describes (gen3 verbs.py `_launch`, the one effect boundary spawn, resume and
/// every relaunch arm pass, and `fleet launch`): its config home required, the prompt hook installed (fail-closed, gen3
/// `_ensure_hooks`), the guide rendered (`seatconfig.render_guide`), a Claude seat's helper recipes (crate::roles), the folder trust seeded and read back (`_ensure_hooks`,
/// `_trust_held`), the hook render, idle compaction (`idlecompact.apply`), code mode, the harness keys and the shed
/// compaction words retired (`seatconfig.retire_compaction_words`) for a Claude seat; the opencode config, its plugin and the folder trust
/// (`_vendor_trust`) for a vendor seat; the skills link for both. Err is the refusal, label first: nothing was started.
/// `start_seat` (start, spawn, resume, launch) and the relaunch, when it fires (duty/relaunch.rs), are its callers.
pub(super) fn prepare_home(duty: &SeatsDuty, p: HomePrep<'_>) -> Result<(), String> {
    let HomePrep { label, seat, record, cwd, start, mode, no_install, model, lock_wait } = p;
    let is_claude = claude_harness(record);
    // A Claude seat's record names its own config home, or the start refuses (gen3 seatconfig.prepare_home over
    // skills_home: "record names no config home", seatconfig.py:160). With none the seat would run on the owner's own
    // Claude home, and its guide, hooks and skills would have nowhere of its own to land (crate::guide writes
    // nothing for it): a seat that starts anyway hides the break (meta 27fdd51a).
    if !no_install && matches!(record.get("harness").and_then(Value::as_str), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY))
        && !record.get("config_home").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
        return Err(format!("{label}: REFUSED - {seat}: record names no config home, so it would run on the owner's own Claude home; register the seat with a home of its own (`fleet seat add {seat} --config-home DIR`). No session was started"));
    }
    if !no_install && (mode == StartMode::Start || crate::recipe::family_of(record).is_some_and(|f| f.hooks.is_some())) {
        let smap_for_hooks = hook_settings(&duty.global_dir);
        if let Err(why) = crate::seathooks::ensure_for_seat(seat, record, &smap_for_hooks) {
            return Err(format!("{label}: REFUSED - {why}; no session was started"));
        }
    }
    let guide = if no_install { None } else {
        render_guide(duty, seat, record).map_err(|why| format!("{label}: REFUSED - {why}; no session was started"))?
    };
    if is_claude {
        // A user's own agent file of a recipe's name keeps its home as it is: said, and the start goes on.
        if !no_install {
            if let Err(why) = super::lifecycle::roles_for_launch(duty, record) {
                eprintln!("{label}: {seat}'s helper recipes were not rendered ({why}); its helpers start with the ones its home holds");
            }
        }
        if let Err(err) = duty.seed_for_start(seat, cwd, lock_wait).and_then(|_| duty.verify_start_trust(seat, cwd)) { return Err(format!("{label}: REFUSED - its folder trust: {err}; no session was started")); }
        if !no_install && record.get("config_home").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
            let mut rec = record.clone();
            rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
            if let Err(err) = crate::home::render_for_launch(&rec, &duty.global_dir) { return Err(format!("{label}: hook render failed: {err}")); }
            let smap = read_settings_map(&duty.global_dir).unwrap_or_default();
            let roles = if smap.contains_key(crate::home::IDLE_COMPACTION_KEY) { setting_words(&smap, crate::home::IDLE_COMPACTION_KEY) } else { vec!["lead".to_owned()] };
            // A project's authored lead counts as a lead whatever role its record says (gen3 idlecompact.py `role_of`); a project or
            // team that does not read names nobody, as there.
            let lead = rec.get("project").and_then(Value::as_str)
                .and_then(|p| project_key_from_global(&duty.global_dir, p).ok().flatten())
                .and_then(|key| project_lead(&duty.global_dir, &key).ok().flatten());
            if let Err(err) = crate::home::apply_idle_compaction(&rec, &roles, lead.as_deref(), true) { return Err(format!("{label}: idleCompaction render failed: {err}")); }
            if let Err(err) = super::settings::converge_seat_code_mode(&duty.global_dir, &duty.state_root, seat, &rec) { return Err(format!("{label}: code-mode render failed: {err}")); }
            // The other harness keys (compaction, subagent cache lifetime, skill listing; crate::harnesskeys) into this seat's
            // own home before its process starts, so a home the flip has not reached yet starts with them. A refusal is said
            // and the start goes on; the next flip renders the home.
            if let Some(cdir) = rec.get("config_home").and_then(Value::as_str) {
                if let Err(err) = super::lifecycle::harness_for_launch(duty, Path::new(cdir)) {
                    eprintln!("{label}: {seat}'s harness keys were not rendered ({err}); its home's own keys run until the next flip");
                }
            }
            // A compaction word this start shed from its process env leaves the home's settings.json too: Claude Code reads
            // that file beside the env, so a percentage left there still sets the compaction point (crate::home
            // retire_compaction_words; gen3 verbs.py `_launch` and `fleet launch`, task/3458, task/12807).
            if let Err(err) = crate::home::retire_compaction_words(&rec, &start.env, true) { return Err(format!("{label}: compaction-word retire failed: {err}")); }
        }
    } else {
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
        if let Err(err) = trust { return Err(format!("{label}: REFUSED - its folder trust: {err}; no session was started")); }
        if !no_install && record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
            let mut rec = record.clone();
            rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
            let _ = crate::home::render_for_launch(&rec, &duty.global_dir);
        }
    }
    if let Some(hub) = skills_hub_dir(&duty.global_dir) {
        // The shipped catalog under the host's file: the raw file names no seats.vendor_cli_skills_home here, so a vendor
        // seat's skills folder never resolved and its link was never made or checked (12-13, family-culture-parity G10).
        let smap = start_settings_map(&duty.global_dir).unwrap_or_default();
        let fleet_home = duty.global_dir.parent().unwrap_or(&duty.global_dir);
        let user_home = fleet_home.parent().unwrap_or(fleet_home);
        let mut anchored = record.clone();
        if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::VENDOR_CLI) {
            if let Some(cdir) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let estate = crate::home::estate_homes(&setting_words(&smap, crate::seathooks::HOOK_HOMES_KEY), fleet_home);
                if let Ok(real) = crate::home::config_dir(Path::new(cdir), &estate, user_home) {
                    anchored.insert("config_home".to_owned(), json!(real.to_string_lossy()));
                }
            }
        }
        let (st, detail) = crate::home::seat_skills_link(&anchored, &setting_words(&smap, crate::home::VENDOR_SKILLS_KEY), user_home, Some(&hub), true);
        let _ = crate::health::doctor_skills_link(&anchored, st, &detail);
    }
    Ok(())
}

fn start_seat(duty: &SeatsDuty, call: &Call<'_>, full_words: &[String], spec: StartSpec<'_>) -> Value {
    let StartSpec { label, verb, seat, flags, dry, no_install, tail, mode } = spec;
    // `fleet seat launch`'s refusals say where a pane start lives (LAUNCH_PANE_NOTE); `fleet launch` is gen3's own words.
    let reply = |mut ans: CliAnswer| {
        if mode == StartMode::Launch && label != LAUNCH_LABEL && ans.rc == 1 { ans.notes.push(LAUNCH_PANE_NOTE.into()); }
        as_help(full_words, ans).to_value()
    };
    let record = match duty.register().get_map(&seat) {
        Ok(Some(rec)) => rec,
        Ok(None) if label == LAUNCH_LABEL => return reply(CliAnswer::refuse(1, format!("fleet launch: unknown seat {} or record UNKNOWN: `fleet seat add` records one", fleetd_infra::text::repr(&seat)))),
        Ok(None) => return reply(CliAnswer::refuse(1, format!("{label}: unknown seat '{seat}': `fleet seat add` records one"))),
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: the register did not read: {err}"))),
    };
    if mode == StartMode::Start {
        if let Err(why) = crate::seathooks::require_prompt_hook(&seat, &record) {
            return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}; no session was started")));
        }
    }
    let mut no_key = None;
    if mode == StartMode::Spawn && crate::recipe::hookless(record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE), Some(&record)) {
        // A harness that runs no fleet hook is reached only through its pane. With no key of its own every fleet
        // command in it is refused, and a seat that goes looking for one can read another seat's private key
        // (12-15): refuse before a home is written or a pane is placed, and name the pass that makes the key.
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
    if let Err(ans) = require_manage(duty, call, label, Some(&seat)) { return reply(ans); }
    // An ordinary rest suppresses the first turn's waiter. Refuse before preparing a home or starting a proxy;
    // only a seat close records a session for resume and authorizes the rest to end on success.
    let mut record = record;
    if mode == StartMode::Resume {
        let rest = crate::wake::read::rest_record(&duty.global_dir, &seat);
        if let crate::wake::Reader::Read(r) = &rest {
            record = with_closed_session(r, record);
        }
        if !dry && !matches!(&rest, crate::wake::Reader::Read(r) if r.rest.get(crate::wake::rest::CLOSED).is_some_and(Value::is_object)) {
            if let Some(why) = crate::wake::policy::standing_rest(&rest, &seat, record::now_epoch(), false) {
                return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}; no session was started")));
            }
        }
    }
    let Some(cwd) = start_cwd(flags.get("--cwd").copied(), &record, call) else {
        return reply(CliAnswer::refuse(1, format!("{label}: {seat} has no cwd or worktree")));
    };
    if let Some(why) = (!super::observations::is_remote_node(&record)).then(|| folder_gone(&cwd)).flatten() {
        return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat}: {why}; no session was started")));
    }
    // The start reads a proxy seat's port from its config.yaml, so a config with no readable port (a first start, before it
    // is rendered) is rendered before the start is built; one that reads is re-rendered only past every refusal below, so a
    // refused start never rewrites a live proxy's config. A print writes nothing; a proxy run outside fleet is never rendered.
    let renders = !no_install && crate::proxy::renders_config(&record);
    let pre_rendered = !dry && renders && crate::proxytriple::start_port(&record).is_none();
    if pre_rendered {
        if let Some(ensure) = &duty.proxy_ensure { if let Err(err) = ensure(&record) { return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - proxy config: {err}; no session was started"))); } }
    }
    let inherited = call.request.get("env").and_then(Value::as_object);
    let (mut start, _) = match build_start(duty, &seat, &record, &cwd, StartReq { flags, tail, mode, inherited, exec: mode == StartMode::Launch && !dry, dry }) {
        Ok(built) => built,
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: {err}"))),
    };
    // A host's pane handle is not proof of an agent. Check the command before printing a plan, preparing a home,
    // or asking any adapter for a pane. A pane on another node has that node's programs, which are not looked up here.
    if let Some(path) = duty.program_path.as_deref().filter(|_| mode == StartMode::Spawn && !super::observations::is_remote_node(&record)) {
        if let Err(why) = start.pin_pane_program(Some(path)) {
            return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {why}")));
        }
    }
    if dry {
        let mut lines = match start.line(None) {
            Ok(line) => vec![line],
            Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: {err}"))),
        };
        if mode != StartMode::Launch {
            lines.push(first_turn_plan(&start));
        }
        lines.extend(duty.start_trust_warning(&seat, &record, &cwd));
        lines.extend(no_key.map(|why| format!("a real spawn now is refused: {why}")));
        return reply(CliAnswer::out(0, lines));
    }
    // A start never runs beside the seat's own live process (12-08: `fleet seat launch` started a second neon while the first
    // ran in another pane). `fleet seat relaunch` replaces a live seat; `fleet seat close` sets it down first.
    let census = duty.walk_census();
    if crate::wake::relaunch::process_gone(&seat, &record, &census, &duty.proc_root) == crate::wake::relaunch::ProcessGone::Live {
        return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - {seat} is already live (its process runs); `fleet seat relaunch {seat}` replaces it, `fleet seat close {seat} --because TEXT` sets it down. No session was started")));
    }
    let prep = HomePrep { label, seat: &seat, record: &record, cwd: &cwd, start: &start, mode, no_install, model: flags.get("--model").copied(), lock_wait: crate::home::CLAUDE_LOCK_WAIT.min(call.left()) };
    if let Err(refused) = prepare_home(duty, prep) { return reply(CliAnswer::refuse(1, refused)); }
    if renders && !pre_rendered {
        if let Some(ensure) = &duty.proxy_ensure { if let Err(err) = ensure(&record) { return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - proxy config: {err}; no session was started"))); } }
    }
    // gen3 verbs.py `_start` (start, spawn, wake, resume) asks `_refusal`, whose proxy leg starts a down proxy; `launch` execs
    // in the caller's own shell and asks none, so it starts no unit here either.
    if mode != StartMode::Launch {
        if let Some(why) = duty.proxy_refusal(&seat, &record) {
            return reply(CliAnswer::refuse(1, format!("fleet seat: refusing to {verb} {seat}: {why}")));
        }
    }
    // The MCP launch projection, past every refusal and before the exec or the pane (gen3 `_launch` and `fleet launch`).
    let start = match project_mcp(duty, &seat, &record, start, !no_install) {
        Ok(start) => start,
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - MCP preparation: {err}; no session was started"))),
    };
    if mode == StartMode::Launch {
        if !no_install {
            let release_commit = super::settings::launch_release_commit(&duty.global_dir, &seat);
            if let Err(err) = duty.register().note_launch(&seat, start.minted.as_deref(), release_commit.as_deref()) {
                return reply(CliAnswer::refuse(1, format!("{label}: {seat}'s launch record did not update: {err}; no session was started")));
            }
        }
        let inherited_path = call.request.get("env").and_then(|e| e.get("PATH")).and_then(Value::as_str);
        // A launch execs in the caller's shell, so the warning rides the answer's notes: the client prints them before it
        // execs (go/client/cmd/fleet/seat.go cliFinishEnd), and a trusted folder still prints nothing.
        let notes: Vec<String> = duty.start_trust_warning(&seat, &record, &cwd).into_iter().collect();
        return json!({"lines": [], "notes": notes, "rc": 0, "exec": {"argv": start.argv, "env": start.exec_env(inherited_path), "cwd": start.cwd, "unset": start.exec_unset()}});
    }
    // THE TREE THE SEAT STARTS IN IS NOT LEFT STALE UNNOTICED (gen3 f960b848cd5b: neon started
    // 10,173 commits behind gen3 origin/main and ported gen5 code from 11-22 files). A tree a move
    // cannot cost anything is fast-forwarded to its trunk here, on the real start path only; any
    // other stale tree writes its counted row, and its first turn already carries the warning
    // (crate::seattree). Never refuses: a stale tree still starts.
    match read_settings_map(&duty.global_dir) {
        Ok(smap) => { let _ = crate::seattree::at_start(&smap, &duty.global_dir, &seat, Path::new(&start.cwd)); }
        Err(why) => { let _ = crate::seattree::at_start_unread(&duty.global_dir, &seat, Path::new(&start.cwd), &why); }
    }
    let host = match resolve_host(duty, record.get("pane_host").and_then(Value::as_str), verb) { Ok(h) => h, Err(e) => return reply(CliAnswer::refuse(1, e)) };
    let mut host_start = match placed(host.as_ref(), &seat, &record, &start, false) {
        Ok(s) => s,
        Err(err) => return reply(CliAnswer::refuse(1, format!("{label}: REFUSED - the pane host cannot place the pane ({err}); no session was started"))),
    };
    let release_commit = super::settings::launch_release_commit(&duty.global_dir, &seat);
    // Read after the seed above and before the pane starts: what is still untrusted now is what this start meets.
    let trust_warning = duty.start_trust_warning(&seat, &record, &cwd);
    into_its_pane(duty, &seat, &record, &census, &mut host_start);
    match host.start(&host_start) {
        Ok(handle) => {
            let landed = host.landed(&handle);
            // task/13623 (c): refuse a start sitting at Claude Code's folder-trust dialog (leave pane/process up).
            if let Some(pattern) = crate::trustdialog::pattern(&DutyRecipeSettings { global: &duty.global_dir }) {
                if host.tail(&handle, 200).is_ok_and(|tail| crate::trustdialog::shows_dialog(&tail, &pattern)) {
                    let home = record.get("config_home").and_then(Value::as_str).unwrap_or("(none)");
                    return reply(CliAnswer::refuse(1, crate::trustdialog::refusal(&seat, home)));
                }
            }
            let (session, role) = (published_session(&record, &start), start_role(duty, &seat, &record));
            let launch = crate::wake::rebind::Launch { handle: &handle, pane_key: landed.pane_key.as_deref(), by: verb, session: session.as_deref(), role: role.as_deref() };
            let proven = confirm_start(duty, &seat, &record, &launch);
            if let Err(why) = crate::wake::rebind::record_start_with_release(&duty.register(), &seat, &record, &launch, proven, release_commit.as_deref()) {
                return reply(CliAnswer::refuse(1, format!("{label}: {seat} started handle={handle}, but the record did not update: {why}; do not start again; check `fleet seat rebind {seat} --apply` and its rest")));
            }
            let mut lines = vec![format!("fleet seat {verb} {seat}: started handle={handle}")];
            lines.extend(landed.said.map(|words| format!("  {words}")));
            lines.extend(trust_warning.map(|words| format!("  {words}")));
            if let Some(turn) = start.typed_turn.as_deref() { lines.push(format!("  {}", arm_typed_turn(duty, &seat, &handle, turn))); }
            if let Some(watch) = arm_prompt_answer(duty, &seat, &handle) { lines.push(format!("  {watch}")); }
            // A resume brings a closed seat back, so the rest `fleet seat close` wrote (it carries `rest::CLOSED`) ends here,
            // only once the start went in: a failed start leaves the seat closed. Any other rest (an owner's hold or pause,
            // a wall) is the owner's to end (`fleet seat rest SEAT --end`, the console's Held box), never a resume's.
            if mode == StartMode::Resume {
                let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
                let by = call.caller_text("name").unwrap_or("owner");
                let closed = matches!(crate::wake::read::rest_record(&duty.global_dir, &seat),
                    crate::wake::Reader::Read(r) if !crate::wake::rest::over(&r, now) && r.rest.contains_key(crate::wake::rest::CLOSED));
                if closed {
                    match crate::wake::rest::end(&duty.global_dir, &seat, by, "owner", Some("resumed"), now) {
                        Ok(Some(was)) => lines.push(format!("  its rest ended: it was {}", crate::wake::rest::phrase(&was))),
                        Ok(None) => {}
                        Err(err) => lines.push(format!("  its rest did NOT end: {err}; `fleet seat rest {seat} --end` ends it")),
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

/// A PANE SEAT'S CPU QUOTA (task/13587, gen3 `panequota.after_start` called after `register.put`):
/// a family `seats.pane_cpu_quota_pct` names is capped on its pane's own scope as it starts, so no
/// hand set-property follows a relaunch. After the pane is up, and it never fails the start: a
/// quota that will not set is a line in the answer, never a failed start. The record passed has
/// `session_pid`/`session_pid_identity` stripped: at this point they name the PREVIOUS generation
/// (this front does not confirm the new process — the resident's census does), and the pane row's
/// leader is the live pid the scope must be proven from.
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
    /// gen3 start_refusal's proxy leg for `seat` before any start: None to go on, Some(why) to refuse. The settings read
    /// through the bound fold (duty 11's shipped catalog under the host override), else the raw settings file.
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

    /// `fleet launch --seat S [--cwd DIR] [--model M] [--room R] [--role X] [--resume ID] [--print] [--dry-run]
    /// [--no-install] [-- args]` (gen3 fleetd/seats/verbs.py `launch_spec`, its Rust port cli_launch.rs): gen3's argv law
    /// (fleetd_infra::argv::verb_parse), then the in-place start `fleet seat launch` runs, refusing under `fleet launch`.
    /// Duty 1 owns the verb (its ledger row names `01-front-router`); the record, the start and the exec spec are built here.
    /// `--role` and `--from-launcher` are read and change nothing, as in gen3; `--no-install` skips the home preparation.
    pub fn launch(&self, call: &Call<'_>, words: &[String]) -> Result<Value, Refusal> {
        let _ = self.deny_gate()?;
        let usage = || CliAnswer::refuse(2, LAUNCH_SPEC_USAGE.into()).as_help(words).to_value();
        let args = words.get(1..).unwrap_or_default();
        let (head, tail) = match args.iter().position(|w| w == "--") { Some(at) => (&args[..at], &args[at + 1..]), None => (args, &[][..]) };
        let valued = ["--seat", "--cwd", "--model", "--room", "--role", "--resume"];
        let switches = ["--print", "--dry-run", "--no-install", "--from-launcher"];
        let flags = match fleetd_infra::argv::verb_parse(head, &valued, &switches) {
            Ok((positionals, flags)) if positionals.is_empty() => flags,
            Ok(_) | Err(fleetd_infra::argv::VerbStop::Usage(_)) => return Ok(usage()),
            Err(fleetd_infra::argv::VerbStop::NotServed(word)) => return Ok(not_served_flag(&word).to_value()),
        };
        let Some(Some(seat)) = flags.get("--seat") else { return Ok(usage()) };
        let start_flags: BTreeMap<&str, &str> = ["--cwd", "--model", "--room", "--resume"].into_iter()
            .filter_map(|k| flags.get(k).and_then(Option::as_deref).map(|v| (k, v))).collect();
        let dry = flags.contains_key("--print") || flags.contains_key("--dry-run");
        let spec = StartSpec { label: LAUNCH_LABEL, verb: "launch", seat: seat.clone(), flags: &start_flags, dry, no_install: flags.contains_key("--no-install"), tail, mode: StartMode::Launch };
        Ok(start_seat(self, call, words, spec))
    }

    pub(super) fn seat_start_home(&self, seat: &str) -> Result<Option<(PathBuf, Option<PathBuf>)>, crate::Error> {
        let Some(record) = self.register().get_map(seat)? else { return Err(crate::Error::not_found(format!("no seat record for {seat}"))); };
        let Some(cdir) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Ok(None); };
        Ok(Some((PathBuf::from(cdir), crate::home::minted_cwd(&record))))
    }

    pub fn seed_for_start(&self, seat: &str, cwd: &Path, lock_wait: std::time::Duration) -> Result<Option<PathBuf>, crate::Error> {
        let Some((cdir, minted)) = self.seat_start_home(seat)? else { return Ok(None); };
        match minted {
            Some(approved) => crate::home::seed_claude_state(&cdir, cwd, Some(&approved), lock_wait, 3),
            None => crate::home::ensure_claude_trust(&cdir, cwd, lock_wait, 3),
        }
    }

    /// What a Claude seat's start in `cwd` says when it will or may stop at Claude Code's folder-trust page (task/13832): the
    /// words `fleet seat rehome` says for the same reading. Words only: the start goes on, and no trust is written for a
    /// repository its home never trusted ([`Self::seed_for_start`]). The one reading every start door that says it shares
    /// (start, spawn, resume, launch, `fleet launch`, and the autoswitch's relaunch).
    pub(super) fn start_trust_warning(&self, seat: &str, record: &Map<String, Value>, cwd: &Path) -> Option<String> {
        if !claude_harness(record) { return None; }
        let (home, minted) = self.seat_start_home(seat).ok().flatten()?;
        match crate::home::start_trust(&home, cwd, minted.as_deref()) {
            Ok(trust) => trust.warning(cwd),
            Err(err) => Some(crate::home::trust_unread(&err)),
        }
    }

    pub fn verify_start_trust(&self, seat: &str, cwd: &Path) -> Result<(), crate::Error> {
        let Some((cdir, minted)) = self.seat_start_home(seat)? else { return Ok(()); };
        match crate::home::claude_trust_held(&cdir, cwd, minted.as_deref())? { Some(why) => Err(crate::Error::refused(why)), None => Ok(()) }
    }
}
