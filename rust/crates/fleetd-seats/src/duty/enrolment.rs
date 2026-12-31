use super::*;

const ADOPT_USAGE: &str = "usage: fleet seat add <seat> --adopt-launch PATH [--provider P] [--upstream-model M] [--model M] [--plan P] [--replace] [--dry-run]";
const ADD_USAGE: &str = "usage: fleet seat add <seat> [--cli CLI] [--harness claude-native|claude-proxy|vendor-cli] [--family F] [--project P] [--model M] [--provider P] [--upstream-model M] [--plan P] [--proxy-port N | --proxy-dir DIR] [--endpoint URL [--token-file PATH]] [--agent-cmd C] [--driver-state DIR] [--cwd DIR | --worktree DIR] [--pane-host H] [--role R [--with-rights]] [--room R] [--config-home DIR] [--approve-start] [--title T] [--repo DIR] [--node N] [--test] [--replace] [--dry-run]\n  a Claude agent is named after its area (<project>-<area>-claude); --test marks a test seat, which takes any name\n  --approve-start (with an absolute --config-home and --cwd) lets the seat's first start trust that worktree and its repository; without it a named home is seeded with preferences only\n  --role R records the role and names the rights it would bring (seats.role_grants); --with-rights gives them to the seat's key\n  what you leave out is taken from the seat name's ending, the programs on PATH and your git folder, and said; --harness then --family name it yourself";

const ADD_VALUED: [&str; 36] = [
    "--harness", "--pane-host", "--cwd", "--role", "--room", "--project", "--model", "--config-home", "--title",
    "--driver-state", "--agent-cmd", "--cli", "--process", "--repo", "--worktree", "--usage-cmd", "--login-hint",
    "--post-cmd", "--until", "--require-cmd", "--mcp-inventory", "--limit-regex", "--limit-sleep-s", "--directory",
    "--node", "--family", "--plan", "--proxy-port", "--proxy-dir", "--endpoint", "--token-file", "--adopt-launch",
    "--provider", "--upstream-model", "--upstream-key-file", "--claude-exe",
];
const ADD_RECORD_FLAGS: [&str; 32] = [
    "--harness", "--pane-host", "--cwd", "--role", "--room", "--project", "--model", "--config-home", "--title",
    "--driver-state", "--agent-cmd", "--cli", "--process", "--repo", "--worktree", "--usage-cmd", "--login-hint",
    "--post-cmd", "--until", "--require-cmd", "--mcp-inventory", "--limit-regex", "--limit-sleep-s", "--directory",
    "--node", "--family", "--plan", "--proxy-port", "--proxy-dir", "--endpoint", "--token-file", "--claude-exe",
];
const ADD_PROVENANCE: [&str; 4] = ["--provider", "--upstream-model", "--model", "--plan"];

/// An agent on a server of the owner's own answers him alone until he says that no person's plan pays for it. The address
/// does not show that (a gate on this computer may spend one), so the add gives him the line instead of writing it.
fn members_wait(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>) -> Option<String> {
    use fleetd_infra::seatfamily::{registered_family, serves_others, shared_words, SHARED_FAMILIES};
    if !record.contains_key("endpoint") || record.contains_key("token_file") { return None; }
    let family = registered_family(seat, record).filter(|family| !["claude", "codex"].contains(family))?;
    let own = read_settings_file(&duty.global_dir).ok()?;
    if serves_others(seat, record, &shared_words(own.get(SHARED_FAMILIES))) { return None; }
    Some(format!("  other people you let in: it takes no work from them yet. If no person's plan pays for the {family} agents here: `fleet settings set {SHARED_FAMILIES} --add {family} --because \"my own model server\"`"))
}

fn provenance(flags: &BTreeMap<String, String>) -> Result<Map<String, Value>, crate::Error> {
    let mut fields = Map::new();
    for flag in ADD_PROVENANCE {
        let Some(value) = flags.get(flag) else { continue };
        let valid = if matches!(flag, "--model" | "--upstream-model") {
            crate::recipe::model_shape(value)
        } else {
            record::valid_name(value)
        };
        if !valid { return Err(crate::Error::refused(format!("{flag} {value:?} is not valid identity metadata"))); }
        fields.insert(flag[2..].replace('-', "_"), json!(value));
    }
    Ok(fields)
}

fn adopt_launch(duty: &SeatsDuty, seat: &str, path: &str, flags: &BTreeMap<String, String>) -> CliAnswer {
    let dry_run = flags.contains_key("--dry-run");
    let input = std::fs::canonicalize(path).and_then(|path| {
        let bytes = fleetd_infra::fs::read_regular(&path)?;
        let text = String::from_utf8(bytes).map_err(std::io::Error::other)?;
        Ok((path, text))
    });
    let identity = provenance(flags);
    let mut summary = String::new();
    let result = record::adopt_launch(&duty.register(), seat, flags.contains_key("--replace"), dry_run, |held| {
        let refused = |why: String| crate::Error::refused(format!("{seat}'s launch words were not adopted: {why}"));
        let (path, text) = input.map_err(|e| refused(e.to_string()))?;
        let directory = held.get("directory").and_then(Value::as_str).map(Path::new);
        let words = adopt::from_launch_sh(&text, directory).map_err(|_| refused("unrecognized launcher".into()))?;
        let front = words.front_route.as_ref().map(|r| format!(", wall-hold front {r}")).unwrap_or_default();
        summary = format!("fleet seat add: {seat} adopted from {}: {} env word(s), {} claude word(s){front}",
                          path.display(), words.launch_env.len(), words.launch_args.len());
        let origin = json!({"path": path, "sha256": fleetd_infra::crypto::sha256_hex(text.as_bytes()), "at": record::now_ts()});
        words.apply_to(held, origin);
        held.extend(identity?);
        Ok(())
    });
    match result {
        Ok(mut plan) if dry_run => {
            // A plan shows environment names only, even for a previously adopted record.
            let mut names: Vec<_> = plan.get("launch_env").and_then(Value::as_object).into_iter().flat_map(|m| m.keys().cloned()).collect();
            names.sort();
            plan.insert("launch_env".into(), json!(names));
            json_answer(&json!({"seat": seat, "record": plan}))
        }
        Ok(_) => CliAnswer::out(0, vec![summary]),
        Err(err) => CliAnswer::refuse(1, format!("fleet seat add: {err}")),
    }
}

/// A `--role` (`fleet seat add`, `fleet seat set`) whose `seats.role_grants` word gives capabilities is a promotion: the
/// seat-key check grants a key what its record's role gives, with the administrator's key, so naming the role is held to
/// `fleet seat grant`'s rule ([`super::may_promote`]: the capability `seats.promote_by` names, after
/// `seats.denied_capabilities`). A role that gives nothing beyond the seat verbs is anyone's to name.
pub(super) fn role_refusal(duty: &SeatsDuty, call: &Call<'_>, role: Option<&str>, verb: &str) -> Option<CliAnswer> {
    let role = role?;
    let refuse = |why: String| Some(CliAnswer::refuse(1, format!("{verb}: --role {role}: {why}; nothing was recorded")));
    let settings = match start_settings_map(&duty.global_dir) {
        Ok(map) => map,
        Err(err) => return refuse(format!("the settings did not read ({err})")),
    };
    let gives = match identity::role_grants(settings.get(identity::ROLE_GRANTS), role) {
        Ok(gives) => gives,
        Err(err) => return refuse(err.to_string()),
    };
    if gives.is_empty() { return None; }
    match super::may_promote(&duty.global_dir, call.caller, &gives) {
        Ok((_, true)) => None,
        Ok((by, false)) => {
            let who = call.caller_text("name").filter(|s| !s.is_empty()).unwrap_or("the caller");
            refuse(format!("the role gives {} ({}), and giving capabilities needs {by} ({}), which {who} does not hold",
                gives.join(", "), identity::ROLE_GRANTS, identity::PROMOTE_BY))
        }
        Err(why) => refuse(why),
    }
}

/// What `role` would bring a seat's key (`seats.role_grants`); nothing where the settings do not read ([`role_refusal`] has
/// refused that call already).
pub(super) fn role_gives(duty: &SeatsDuty, role: &str) -> Vec<&'static str> {
    start_settings_map(&duty.global_dir).ok()
        .and_then(|map| identity::role_grants(map.get(identity::ROLE_GRANTS), role).ok())
        .unwrap_or_default()
}

/// The line that says what a role's rights came to: what it would bring and the one command that gives it.
pub(super) fn would_bring(seat: &str, role: &str, rights: &str) -> String {
    format!("role {role} would bring {rights} ({}), and nothing was given; {} gives them", identity::ROLE_GRANTS, crate::keycheck::with_rights_command(seat, role))
}

/// `fleet seat set --role R --with-rights` grants the seat's key what its role gives in the same act, through
/// `fleet seat grant`'s own door ([`super::identity_admin::seat_promote`], the call the seat-key pass makes for a
/// role change), scoped to this seat and run as the caller, whom [`role_refusal`] already held to the promote rule.
/// Before, the key gained them only at the next 15-minute pass. None when the role gives nothing; a refusal is
/// named and the record write stands.
pub(super) fn role_grant_now(duty: &SeatsDuty, call: &Call<'_>, seat: &str, role: &str) -> Option<String> {
    let gives = role_gives(duty, role);
    if gives.is_empty() { return None; }
    let caps = gives.join(", ");
    let words = [seat.to_owned(), gives.join(","), "--json".to_owned()];
    let answer = super::identity_admin::seat_promote(duty, call, &words, "grant");
    Some(if answer.rc == 0 {
        format!("fleet seat set: granted: {caps} to {seat}'s key ({})", identity::ROLE_GRANTS)
    } else {
        format!("fleet seat set: {seat}'s key was not granted {caps} ({}): {}; the next seat_keys pass grants them",
            identity::ROLE_GRANTS, answer.lines.iter().chain(&answer.notes).map(String::as_str).collect::<Vec<_>>().join(" "))
    })
}

/// `fleet seat set --role R` without `--with-rights`: the rights the role would bring that `seat`'s key lacks, read by
/// `fleet seat grant`'s own preview, and the command that gives them; what the key holds already stands and is named so.
/// None when the role gives nothing.
pub(super) fn role_rights_named(duty: &SeatsDuty, call: &Call<'_>, seat: &str, role: &str) -> Option<String> {
    let gives = role_gives(duty, role);
    if gives.is_empty() { return None; }
    let words = [seat.to_owned(), gives.join(","), "--dry-run".to_owned(), "--json".to_owned()];
    let plan = super::identity_admin::seat_promote(duty, call, &words, "grant");
    let lacks: Option<Vec<String>> = (plan.rc == 0).then(|| serde_json::from_str::<Value>(&plan.lines.join("\n")).ok()).flatten()
        .and_then(|plan| serde_json::from_value(plan["added"].clone()).ok());
    Some(match lacks {
        Some(lacks) if lacks.is_empty() => format!("fleet seat set: {seat}'s key already holds {}, which its role {role} would bring; they stand, and `fleet seat set {seat} --drop-right RIGHT --why TEXT` takes one",
            gives.join(", ")),
        lacks => format!("fleet seat set: {}", would_bring(seat, role, &lacks.map_or_else(|| gives.join(", "), |l| l.join(", ")))),
    })
}

/// Ordinary enrolment and launcher adoption share authority, not the harness requirement.
pub(super) fn seat_add(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, mut flags) = match scan_add(rest) {
        Ok(AddScan::Help) => return CliAnswer::refuse(2, format!("{ADD_USAGE}\n{ADOPT_USAGE}")),
        Ok(AddScan::Unknown(flag)) => return CliAnswer::refuse(2, format!("fleet seat add: {flag} is not a flag it takes")),
        Ok(AddScan::Words(words, flags)) => (words, flags),
        Err(err) => return CliAnswer::refuse(2, format!("fleet seat add: {err}")),
    };
    let Some(seat) = words.first().filter(|s| words.len() == 1 && record::valid_name(s)) else {
        return CliAnswer::refuse(2, ADD_USAGE.into());
    };
    let seat = seat.as_str();
    let dry = flags.contains_key("--dry-run");
    if let Some(path) = flags.get("--adopt-launch") {
        if flags.keys().any(|k| !matches!(k.as_str(), "--adopt-launch" | "--replace" | "--dry-run") && !ADD_PROVENANCE.contains(&k.as_str())) {
            return CliAnswer::refuse(2, ADOPT_USAGE.into());
        }
        if let Some(denied) = add_may_act(duty, call, seat, dry) { return denied; }
        return adopt_launch(duty, seat, path, &flags);
    }
    if let Some(denied) = add_may_act(duty, call, seat, dry) { return denied; }
    let mut took = Vec::new();
    if addfill::applies(&flags) {
        if !flags.contains_key("--replace") && matches!(duty.register().add_slot(seat), Ok(record::AddSlot::Held)) {
            return CliAnswer::refuse(1, format!("fleet seat add: {seat} already has a record; --replace overwrites it"));
        }
        let caller_path = call.request.get("env").and_then(|env| env.get("PATH")).and_then(Value::as_str);
        match addfill::fill(duty, call.request.get("cwd").and_then(Value::as_str), caller_path, seat, &mut flags) {
            Ok(said) => took = said,
            Err(refusal) => return CliAnswer::refuse(2, refusal),
        }
    }
    if !flags.contains_key("--harness") { return CliAnswer::refuse(2, ADD_USAGE.into()); }
    if let Some(refusal) = family_refusal(seat, flags.get("--family").map(String::as_str)) { return CliAnswer::refuse(2, refusal); }
    if flags.contains_key("--mint-proxy") || flags.contains_key("--upstream-key-file") {
        // A seat's proxy config is one file written by `fleet secrets render-proxy` (its key read from the vault), never a
        // mint beside the record: the rendered folder is read as the seat's record on its first read, as an old seat's is.
        return CliAnswer::refuse(2, "fleet seat add: --mint-proxy and --upstream-key-file are not served: store the provider key with `fleet secrets put REF --from-file PATH (--json-path A.B | --env-key NAME)`, then write the seat folder's proxy config with `fleet secrets render-proxy <global>/seats/<seat> --provider P --model M --upstream-key-ref REF`; the folder is read as the seat's record on its first read".into());
    }
    if let Some(denied) = role_refusal(duty, call, flags.get("--role").map(String::as_str), "fleet seat add") { return denied; }
    let with_rights = flags.contains_key("--with-rights");
    let mut record = Map::new();
    if flags.contains_key("--test") { record.insert("test".into(), json!(true)); }
    match flags.get("--role").map(|role| (role.trim().to_lowercase(), role_gives(duty, role))) {
        None if with_rights => return CliAnswer::refuse(2, "fleet seat add: --with-rights gives the rights of the role --role names; name one. Nothing was recorded".into()),
        // The seat_keys pass after the add gives the key what the record says was given with the role, and nothing else.
        Some((role, gives)) if !gives.is_empty() => {
            record.insert(crate::keycheck::ROLE_RIGHTS.into(), if with_rights { json!(gives) } else { json!([]) });
            took.push(if with_rights { format!("role {role} gives its key {} (--with-rights)", gives.join(", ")) } else { would_bring(seat, &role, &gives.join(", ")) });
        }
        Some((role, _)) if with_rights => took.push(format!("role {role} brings no rights ({}), so --with-rights gave none", identity::ROLE_GRANTS)),
        _ => {}
    }
    for flag in ADD_RECORD_FLAGS {
        if let Some(value) = flags.get(flag) { record.insert(flag[2..].replace('-', "_"), json!(value)); }
    }
    if let Some(text) = flags.get("--proxy-port") {
        let value = match crate::recipe::parse_py_int(text) {
            Some(n) => n,
            None => return CliAnswer::refuse(1, format!("fleet seat add: --proxy-port {text:?} is not a port")),
        };
        if !(1024..=65535).contains(&value) {
            return CliAnswer::refuse(1, format!("fleet seat add: --proxy-port {value} is not a port a proxy may hold"));
        }
        record.insert("proxy_port".into(), json!(value));
    }
    if let Some(dir) = record.get("proxy_dir").and_then(Value::as_str) {
        // A folder that is not absolute or holds no `config.yaml` names no proxy to ride, so it is refused rather than
        // recorded as a fact nothing can use. The file's NAME is the whole read; its contents are never opened.
        if !Path::new(dir).is_absolute() {
            return CliAnswer::refuse(1, "fleet seat add: --proxy-dir takes an absolute path".into());
        }
        if !Path::new(dir).join("config.yaml").is_file() {
            return CliAnswer::refuse(1, format!("fleet seat add: --proxy-dir {dir} holds no config.yaml, so it names no proxy to ride"));
        }
        let harness = record.get("harness").and_then(Value::as_str);
        if !matches!(harness, Some(crate::recipe::CLAUDE_PROXY | crate::recipe::VENDOR_CLI)) {
            return CliAnswer::refuse(1, "fleet seat add: --proxy-dir is a claude-proxy or vendor-cli seat's (it rides the proxy that folder serves)".into());
        }
    }
    if let Some(url) = record.get("endpoint").and_then(Value::as_str) {
        if let Err(why) = crate::proxytriple::valid_endpoint_url(url) {
            return CliAnswer::refuse(1, format!("fleet seat add: --endpoint: {why}. Nothing was recorded"));
        }
        let harness = record.get("harness").and_then(Value::as_str);
        if harness == Some(crate::recipe::CLAUDE_PROXY) || flags.contains_key("--proxy-port") || flags.contains_key("--proxy-dir") {
            return CliAnswer::refuse(1, "fleet seat add: --endpoint is for a direct-endpoint seat (--harness claude-native --endpoint URL), not claude-proxy or --proxy-port/--proxy-dir. Nothing was recorded".into());
        }
    }
    if let Some(path) = record.get("token_file").and_then(Value::as_str) {
        let harness = record.get("harness").and_then(Value::as_str);
        if !record.contains_key("endpoint") || !matches!(harness, Some("claude" | crate::recipe::CLAUDE_NATIVE)) {
            return CliAnswer::refuse(1, "fleet seat add: --token-file requires --harness claude-native and --endpoint URL. Nothing was recorded".into());
        }
        if !Path::new(path).is_absolute() || path.chars().any(char::is_control) {
            return CliAnswer::refuse(1, "fleet seat add: --token-file takes an absolute path. Nothing was recorded".into());
        }
        if let Some(url) = record.get("endpoint").and_then(Value::as_str) {
            if let Err(why) = crate::proxytriple::valid_token_endpoint_url(url) {
                return CliAnswer::refuse(1, format!("fleet seat add: --endpoint: {why}. Nothing was recorded"));
            }
        }
    }
    match provenance(&flags) {
        Ok(fields) => record.extend(fields),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {err}")),
    }
    let cwd = record.remove("cwd").and_then(|v| v.as_str().map(str::to_owned));
    let named = cwd.or_else(|| record.get("worktree").and_then(Value::as_str).map(str::to_owned));
    let asked_from = call.request.get("cwd").and_then(Value::as_str);
    let (room, no_room) = match &named {
        Some(dir) if crate::healthtick::remote_node_map(&record).is_none() && matches!(Path::new(asked_from.unwrap_or("/")).join(dir).try_exists(), Ok(false)) => {
            if !Path::new(dir).is_absolute() || crate::seattree::repo_of_new_room(dir).is_none() {
                let form = match own_room(duty, seat, &record, None) {
                    Ok(Some(room)) => format!("name a folder that is there, or --cwd {room}, which the add makes"),
                    Ok(None) => format!("name a folder that is there, or --cwd REPO-wt/seats/{seat} beside its repository REPO, which the add makes"),
                    Err(why) => why,
                };
                return CliAnswer::refuse(1, format!("fleet seat add: the folder {dir} is not there, and it lies in no repository's rooms, so it is not made: {form}. Nothing was recorded"));
            }
            (Some(dir.clone()), None)
        }
        Some(_) => (None, None),
        None => match own_room(duty, seat, &record, asked_from) {
            Ok(room) => (room, None),
            Err(why) => (None, Some(why)),
        },
    };
    let worktree = named
        .or_else(|| room.clone())
        .or_else(|| asked_from.map(str::to_owned));
    match worktree {
        Some(dir) => { record.insert("worktree".into(), json!(dir)); }
        None => { record.remove("worktree"); }
    }
    if record.get("pane_host").and_then(Value::as_str).is_none() {
        record.insert("pane_host".into(), json!(pane_host_setting(&duty.global_dir)));
    }
    if !record.contains_key("mcp_inventory") && matches!(record.get("harness").and_then(Value::as_str), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)) {
        let declared = start_settings_map(&duty.global_dir).and_then(|map| {
            crate::mcp::standard(&map, &duty.global_dir, 1 << 20)
        });
        match declared {
            Ok(Some((path, servers))) if !servers.is_empty() => { record.insert("mcp_inventory".into(), json!(path.to_string_lossy())); }
            Ok(_) => {}
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {err}")),
        }
    }
    let register = duty.register();
    let replace = flags.contains_key("--replace");
    // Occupancy, read without importing a folder or running the new-name admission pass (a plan writes nothing, and the
    // write below reads it again inside the seat's fence). Only --replace goes past a held seat.
    let slot = match register.add_slot(seat) {
        Ok(record::AddSlot::Held) if !replace => {
            return CliAnswer::refuse(1, format!("fleet seat add: {seat} already has a record; --replace overwrites it"));
        }
        Ok(slot) => slot,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {err}")),
    };
    if !matches!(slot, record::AddSlot::Held) {
        let shared = start_settings_map(&duty.global_dir)
            .and_then(|map| crate::keycheck::shared_key(&duty.global_dir, &|key| map.get(key).cloned().unwrap_or(Value::Null), seat));
        match shared {
            Ok(None) => {}
            Ok(Some(path)) => return CliAnswer::refuse(1, format!("fleet seat add: {seat}: {} is another name's key (two names, one file), so a new agent under this name would act as that one; take another name. Nothing was recorded", path.display())),
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat add: {seat}: whether a key file already holds the name is not known ({why}). Nothing was recorded")),
        }
        let roster = match duty.chat_dir.as_deref() {
            Some(dir) => {
                let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.unix_parts().0).unwrap_or(0);
                match record::read_roster_view(dir, now) {
                    Ok(view) => Some(view),
                    Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {seat}: whether chat holds an active alias for this name is not known ({err}). Nothing was recorded")),
                }
            }
            None => None,
        };
        match record::add_name_refusal(&duty.global_dir, &register, seat, roster.as_ref()) {
            Ok(None) => {}
            Ok(Some(why)) => return CliAnswer::refuse(1, format!("fleet seat add: {why}. Nothing was recorded")),
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {seat}: whether this name belongs to another seat is not known ({err}). Nothing was recorded")),
        }
    }
    // A CLAUDE SEAT'S RECORD NAMES A HOME, so an add that names none takes the fleet home where that is signed in and
    // open to the seat, else the seat's own folder under fleet's global one. A folder that already names the seat's
    // home (a proxy's, whose home is `<folder>/claude`) supplies it, as the add below writes the folder's facts under
    // its own words.
    let folder_home = matches!(&slot, record::AddSlot::Folder(base) if base.get("config_home").and_then(Value::as_str).is_some_and(|h| !h.trim().is_empty()));
    let vendor_homeless = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI)
        && !record.get("config_home").and_then(Value::as_str).is_some_and(|h| !h.trim().is_empty());
    if (homeless_claude(&record).is_some() || vendor_homeless) && !folder_home {
        // A project with an account of its own gives its agents that account's folder; one that does not read, none at all.
        let bound = if super::rehome::spends_home_login(&record) {
            crate::ownaccount::of(&duty.global_dir, record.get("project").and_then(Value::as_str).unwrap_or_default())
        } else { Ok(None) };
        let bound = match bound {
            Ok(bound) => bound,
            Err(why) => return CliAnswer::refuse(1, format!("fleet seat add: {seat}: {why}. Nothing was recorded")),
        };
        let own = bound.as_ref().map_or_else(
            || duty.global_dir.join("seats").join(seat).join(if vendor_homeless { record.get("cli").and_then(Value::as_str).unwrap_or("cli") } else { "claude" }),
            |b| b.home.clone());
        let fresh = !own.exists();
        if let Some(b) = bound.as_ref().filter(|_| fresh) {
            return CliAnswer::refuse(1, format!("fleet seat add: {seat}: project {0} has an account of its own, and its folder {1} is gone: `fleet projects account {0} {2} --apply` makes it again. Nothing was recorded",
                b.project, own.display(), if b.key.is_some() { "--api-key" } else { "--sign-in" }));
        }
        // A seat's own folder that holds a login stays its home, as a --replace finds it.
        let shared = if bound.is_some() || crate::rehome::account_of(&own).is_some() { Err(None) } else { super::rehome::shared_home(duty, seat, &record) };
        let shown = shared.as_ref().unwrap_or(&own).to_string_lossy().into_owned();
        took.push(match &shared {
            _ if bound.is_some() => format!("--config-home {shown}: the account of its own project (fleet projects account), never the one this Fleet is signed in on"),
            Ok(_) => format!("--config-home {shown}: the fleet home, signed in (accounts.fleet_home_path); --config-home DIR names another"),
            Err(None) => format!("--config-home {shown}: the seat's own folder (--config-home)"),
            Err(Some(why)) => format!("--config-home {shown}: the seat's own folder, not the fleet home: {why} (--config-home)"),
        });
        if let Some(bound) = bound.as_ref().filter(|b| b.key.is_none() && crate::rehome::account_of(&b.home).is_none()) {
            took.push(format!("sign in: after `fleet seat spawn {seat}` whoever owns the account of project {} types /login in its window and signs in there, once for all its agents", bound.project));
        } else if shared.is_err() && fresh && !record.contains_key("endpoint") && record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_NATIVE) {
            took.push(format!("sign in: that home has no login yet; after `fleet seat spawn {seat}`, type /login in the seat's window. A model behind an address of your own needs no sign-in: `fleet seat add {seat} --replace --harness claude-native --family claude --project PROJECT --room ROOM --cwd DIR --endpoint URL --token-file PATH --approve-start` names it, and Fleet starts the agent with that endpoint and key"));
        }
        record.insert("config_home".into(), json!(shown));
    }
    if let Some(cli) = crate::cliprompt::cli_of(&record) {
        if let Some((_, _, way)) = crate::cliprompt::SIGNIN_PAGES.iter().find(|(word, _, _)| *word == cli) {
            took.push(format!("sign in: {} signs in in its own window, the first time it runs with no login. {} After `fleet seat spawn {seat}` do that there: `{}`",
                cli, way, crate::cliprompt::window_word(record.get("pane_host").and_then(Value::as_str), seat)));
        }
    }
    let folder_port = matches!(&slot, record::AddSlot::Folder(base) if crate::proxytriple::start_port(base).is_some());
    if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY)
        && crate::proxytriple::start_port(&record).is_none()
        && !folder_port
    {
        return CliAnswer::refuse(1, format!(
            "fleet seat add: REFUSED - {seat}: a claude-proxy seat needs a proxy port (--proxy-port N, or --proxy-dir DIR / --directory DIR whose config.yaml names a port); for a seat talking straight to its vendor endpoint, use --harness claude-native --endpoint URL. Nothing was recorded"
        ));
    }
    // EXPLICIT APPROVAL, bound to this home and this worktree: the permission seed (folder trust) of a start
    // reads only this stamp (`home::minted_cwd`), so a named home gets preferences alone unless the operator says so.
    if flags.contains_key("--approve-start") {
        let named = |key: &str| record.get(key).and_then(Value::as_str).filter(|s| Path::new(s).is_absolute()).map(str::to_owned);
        let (home, wt) = (named("config_home"), named("worktree"));
        let (home_missing, cwd_missing) = (home.is_none(), wt.is_none());
        let (Some(home), Some(wt)) = (home, wt) else {
            return CliAnswer::refuse(1, approve_start_refusal(duty, call, seat, rest, &flags, home_missing, cwd_missing));
        };
        record.insert("minted_home".into(), crate::home::approval_stamp(&home, &wt));
    }
    // A model named at enrolment is this seat's start model (start_args::start_model), unlike one a launch or an in-pane
    // switch recorded, which never chooses.
    if record.get("model").and_then(Value::as_str).is_some_and(|m| !m.is_empty()) {
        record.insert("model_source".into(), json!(start_args::ENROLLED_MODEL));
    }
    let not_admitted = |err| match err {
        crate::Error::Refused(why) => CliAnswer::refuse(1, why),
        err => CliAnswer::refuse(1, format!("fleet seat add: {err}")),
    };
    if flags.contains_key("--dry-run") {
        // The door the add itself passes, writing nothing: a name it refuses gets the same refusal, not a plan.
        if let Err(err) = record::admit_new_seat_mode(&duty.global_dir, &register, seat, &mut record.clone(), true, replace) { return not_admitted(err); }
        // The plan names every piece the add makes beside the record, each from the gate the add itself reads.
        let mut lines = vec![format!(
            "fleet seat add {seat} - plan (nothing recorded): harness {} on {}",
            record.get("harness").and_then(Value::as_str).unwrap_or(""),
            record.get("pane_host").and_then(Value::as_str).unwrap_or(""),
        )];
        if let Some(note) = super::identity_admin::dry_run_plan_note(duty, call, seat) { lines.insert(0, note); }
        let carries = crate::carryoptin::power_compact(None, record.get("harness").and_then(Value::as_str));
        if carries {
            let bytes = crate::carryoptin::DEFAULT_OPTIN_CARRY_BYTES;
            lines.push(format!("  power compaction: on by default, max_carry_bytes {bytes} (no file entry written)"));
        }
        lines.push(format!("  {}", match start_settings_map(&duty.global_dir) {
            Ok(map) => crate::keycheck::add_plan(&duty.global_dir, &|key| map.get(key).cloned().unwrap_or(Value::Null), &duty.proc_root, seat, &record),
            Err(why) => format!("signing key: not known before the add (the settings did not read: {why}); the seat_keys pass after the add decides"),
        }));
        lines.extend(room.iter().map(|dir| format!("  its folder: {dir}, a room of its own in its project")));
        lines.extend(no_room.iter().map(|why| format!("  {why}")));
        lines.extend(agentmint_plan_on_add(duty, &register, seat, &record).into_iter().map(|line| format!("  {line}")));
        lines.extend(took.iter().map(|line| format!("  {line}")));
        return CliAnswer::out(0, lines);
    }
    record.insert("ts".into(), json!(record::now_ts()));
    match record::admit_new_seat_mode(&duty.global_dir, &register, seat, &mut record, false, replace) {
        Ok(()) => {
            let mut lines = vec![format!(
                "fleet seat add: {seat} recorded, harness {} on {}",
                record.get("harness").and_then(Value::as_str).unwrap_or(""),
                record.get("pane_host").and_then(Value::as_str).unwrap_or(""),
            )];
            lines.extend(took.iter().map(|line| format!("  {line}")));
            if crate::carryoptin::power_compact(None, record.get("harness").and_then(Value::as_str)) {
                lines.push("  power compaction: on by default for a Claude-harness seat (the opt-in file only overrides)".to_owned());
            }
            lines.extend(room.iter().map(|dir| format!("  {}", make_own_room(seat, dir))));
            lines.extend(no_room.iter().map(|why| format!("  {why}")));
            lines.extend(super::windows::window_from_server(duty, call, seat, &record));
            lines.extend(members_wait(duty, seat, &record));
            lines.extend(crate::team::join_at_open(&duty.global_dir, seat, &record, call.caller).into_iter().map(|words| format!("  {words}")));
            if let Some(dir) = record.get("worktree").and_then(Value::as_str) {
                lines.extend(duty.start_trust_warning(seat, &record, Path::new(dir), true).map(|words| format!("  {words}")));
            }
            lines.push(format!("next: fleet seat start {seat} opens it in a pane of its own; fleet seat launch {seat} runs it in this terminal (this shell becomes the seat's)"));
            let mut answer = CliAnswer::out(0, lines);
            agentmint_on_add(duty, &register, seat, &record, &mut answer);
            answer
        }
        Err(err) => not_admitted(err),
    }
}

/// The room a new Claude seat gets when its add names no folder and was asked from outside the seat's project:
/// `<project>-wt/seats/<seat>`, where every seat's room lies. None when the add was asked from inside the project, or the
/// project names no registered checkout: the request's own cwd stands then. So it does where the project's checkout is an
/// old copy of the code ([`crate::oldcopy`]), and the line of the Err says so.
fn own_room(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, asked_from: Option<&str>) -> Result<Option<String>, String> {
    let Some((main, rooms)) = rooms_of(duty, record, asked_from) else { return Ok(None) };
    let Ok(settings) = start_settings_map(&duty.global_dir) else { return Ok(None) };
    let get = |key: &str| settings.get(key).cloned();
    let Some(old) = crate::oldcopy::Known::read(&get).at(&main, &mut Default::default()) else {
        return Ok(Some(rooms.join("seats").join(seat).to_string_lossy().into_owned()));
    };
    let today = crate::oldcopy::measured_repo(&get, crate::identity::running_release_root().as_deref());
    let name = today.map_or("--cwd DIR, a room of today's code".to_owned(), |t| format!("--cwd {t}-wt/seats/{seat}, a room of today's code"));
    Err(format!("no room of its own: its project's folder {} is an old copy{}; name {name}", old.root.display(), old.date.map(|d| format!(" of {d}")).unwrap_or_default()))
}

/// The seat's project's main checkout and the folder its rooms lie in; None as [`own_room`] says.
fn rooms_of(duty: &SeatsDuty, record: &Map<String, Value>, asked_from: Option<&str>) -> Option<(PathBuf, PathBuf)> {
    if !claude_harness(record) { return None; }
    let project = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty())?;
    let projects = crate::team::registered(&duty.global_dir).ok()?;
    let (_, rec) = projects.iter().find(|(key, rec)| rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key) == project)?;
    let main = std::fs::canonicalize(rec.get("path").and_then(Value::as_str)?).ok().filter(|p| p.join(".git").is_dir())?;
    let rooms = PathBuf::from(format!("{}-wt", main.display()));
    let from = asked_from.filter(|c| !c.is_empty()).map(|c| std::fs::canonicalize(c).unwrap_or_else(|_| PathBuf::from(c)));
    if from.is_some_and(|c| c.starts_with(&main) || c.starts_with(&rooms)) { return None; }
    Some((main, rooms))
}

/// Make the seat's room, [`own_room`]'s or the one its add names, by the seat-room door `fleet seat set --cwd DIR --move` uses; one that is there stays as it is.
fn make_own_room(seat: &str, dir: &str) -> String {
    if std::fs::read_dir(dir).is_ok_and(|mut held| held.next().is_some()) {
        return format!("its folder: {dir}, which was there");
    }
    match crate::seattree::plan_room_make(dir).and_then(|plan| crate::seattree::make_room(&plan).map(|()| plan)) {
        Ok(plan) => format!("its folder: {dir}, a fresh worktree of {} at {}", plan.main.display(), plan.base),
        Err(why) => format!("its folder: {dir}, which is NOT made ({why}); `fleet seat set {seat} --cwd {dir} --move` makes it"),
    }
}

/// What one `fleet seat add` scan came to: a help ask, the positionals and the valued/boolean flags it saw, or the
/// first unknown flag. A boolean flag binds `String::new()`, so presence is `contains_key`.
enum AddScan { Help, Words(Vec<String>, BTreeMap<String, String>), Unknown(String) }

const RELATIVE_HOME_FLAGS: [&str; 3] = ["--config-home", "--cwd", "--worktree"];
fn approve_start_refusal(duty: &SeatsDuty, call: &Call<'_>, seat: &str, rest: &[String], flags: &BTreeMap<String, String>, home_missing: bool, cwd_missing: bool) -> String {
    let sentence = "fleet seat add: --approve-start binds a home to a worktree, so it needs an absolute --config-home and --cwd. Nothing was recorded";
    let here = || call.request.get("cwd").and_then(Value::as_str).filter(|dir| Path::new(dir).is_absolute()).map(Path::new);
    // The words typed, with a relative value of a home flag read against the folder this call was made in: `Components`
    // drops the `.` and `..` it leaves, so `--cwd .` becomes the folder itself and not a path ending in `/.`.
    let mut words: Vec<String> = vec!["fleet".to_owned(), "seat".to_owned(), "add".to_owned()];
    let mut typed = rest.iter();
    while let Some(word) = typed.next() {
        words.push(word.clone());
        if !ADD_VALUED.contains(&word.as_str()) { continue; }
        // As in scan_add, the next word is a value even if it looks like another flag.
        let Some(value) = typed.next() else { return sentence.to_owned() };
        if RELATIVE_HOME_FLAGS.contains(&word.as_str()) && !Path::new(value).is_absolute() {
            let Some(base) = here() else { return sentence.to_owned() };
            words.push(base.join(value).components().collect::<PathBuf>().to_string_lossy().into_owned());
        } else {
            words.push(value.clone());
        }
    }
    // A flag the words left out is added with the real path; one they typed stands as it now reads.
    if home_missing && !flags.contains_key("--config-home") {
        match crate::record::seat_dir(&duty.global_dir.join("seats"), seat) { Ok(dir) => { words.push("--config-home".into()); words.push(dir.to_string_lossy().into_owned()); }, Err(_) => return sentence.to_owned() }
    }
    if cwd_missing && !flags.contains_key("--cwd") && !flags.contains_key("--worktree") {
        match here() { Some(dir) => { words.push("--cwd".into()); words.push(dir.to_string_lossy().into_owned()); }, None => return sentence.to_owned() }
    }
    format!("{sentence} Run: {}", words.iter().map(|word| fleetd_infra::shell::quote(word)).collect::<Vec<_>>().join(" "))
}

fn scan_add(rest: &[String]) -> Result<AddScan, String> {
    let (mut words, mut seen, mut i) = (Vec::new(), BTreeMap::<String, String>::new(), 0);
    while i < rest.len() {
        let word = rest[i].as_str();
        if HELP.contains(&word) { return Ok(AddScan::Help); }
        if ADD_VALUED.contains(&word) {
            let Some(value) = rest.get(i + 1) else { return Err(format!("{word} wants one value")); };
            if seen.contains_key(word) { return Err(format!("{word} wants one value")); }
            seen.insert(word.to_owned(), value.clone());
            i += 2;
        } else if word == "--replace" || word == "--dry-run" || word == "--mint-proxy" || word == "--approve-start" || word == "--with-rights" || word == "--test" {
            seen.insert(word.to_owned(), String::new());
            i += 1;
        } else if word.starts_with("--") {
            return Ok(AddScan::Unknown(word.to_owned()));
        } else {
            words.push(word.to_owned());
            i += 1;
        }
    }
    Ok(AddScan::Words(words, seen))
}

/// What `--family` must say, in the refusal of an add that does not say it.
const FAMILY_FORM: &str = "--family WORD names the model family the seat is (claude, codex, gemini, grok, ...): lowercase letters, digits, - and _, up to 32, never `unknown` and never the seat's own name; nothing reads it from the harness, the model or the billing";

fn family_refusal(seat: &str, family: Option<&str>) -> Option<String> {
    let why = match family {
        Some(word) if crate::seatwords::names_a_family(seat, word) => return None,
        Some(word) => format!("--family {word:?} names no family"),
        None => "it names no --family".to_owned(),
    };
    Some(format!("fleet seat add: REFUSED - {seat}: {why}; {FAMILY_FORM}. Nothing was recorded"))
}
