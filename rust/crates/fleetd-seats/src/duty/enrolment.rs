use super::*;

const ADOPT_USAGE: &str = "usage: fleet seat add <seat> --adopt-launch PATH [--provider P] [--upstream-model M] [--model M] [--plan P] [--replace] [--dry-run]";
/// Gen3 `verbs.py:1949`: ordinary enrolment records a seat whose login exists.
const ADD_USAGE: &str = "usage: fleet seat add <seat> --harness claude-native|claude-proxy|vendor-cli [--project P] [--family F] [--model M] [--provider P] [--upstream-model M] [--plan P] [--proxy-port N | --proxy-dir DIR] [--cli CLI | --agent-cmd C] [--driver-state DIR] [--cwd DIR | --worktree DIR] [--pane-host H] [--role R] [--room R] [--config-home DIR] [--title T] [--repo DIR] [--node N] [--replace] [--dry-run]";

/// The valued flags `fleet seat add` takes (gen3 `verbs.py:34` `_ADD_FLAGS`, plus the mint and adopt valued flags its
/// `parse` also accepts). gen3 folds each pane host's coordinator flags in (`hosts.coordinator_flags`); gen5 has no such
/// table yet, so the slice takes the record flags it can carry and defers the rest with the unknown-flag refusal.
const ADD_VALUED: [&str; 33] = [
    "--harness", "--pane-host", "--cwd", "--role", "--room", "--project", "--model", "--config-home", "--title",
    "--driver-state", "--agent-cmd", "--cli", "--process", "--repo", "--worktree", "--usage-cmd", "--login-hint",
    "--post-cmd", "--until", "--require-cmd", "--mcp-inventory", "--limit-regex", "--limit-sleep-s", "--directory",
    "--node", "--family", "--plan", "--proxy-port", "--proxy-dir", "--adopt-launch", "--provider", "--upstream-model",
    "--upstream-key-file",
];
/// The valued flags whose value lands on the record verbatim (`_ADD_FLAGS`); provenance (`ADD_PROVENANCE`) and the int
/// flag (`--proxy-port`) are validated and set apart, as gen3 does.
const ADD_RECORD_FLAGS: [&str; 29] = [
    "--harness", "--pane-host", "--cwd", "--role", "--room", "--project", "--model", "--config-home", "--title",
    "--driver-state", "--agent-cmd", "--cli", "--process", "--repo", "--worktree", "--usage-cmd", "--login-hint",
    "--post-cmd", "--until", "--require-cmd", "--mcp-inventory", "--limit-regex", "--limit-sleep-s", "--directory",
    "--node", "--family", "--plan", "--proxy-port", "--proxy-dir",
];
/// Explicit, non-secret identity (`verbs.py:54` `PROVENANCE_FLAGS`): `--model`/`--upstream-model` by the model grammar,
/// `--provider`/`--plan` by the name grammar, else refused. Never inferred from a proxy alias.
const ADD_PROVENANCE: [&str; 4] = ["--provider", "--upstream-model", "--model", "--plan"];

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

/// Gen3 `verbs.py:_adopt`: gather the inputs after authority but before custody. The
/// register judges the held record first, then applies the edit under the same fence.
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

/// Ordinary enrolment and launcher adoption share authority, not the harness requirement.
pub(super) fn seat_add(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let (words, flags) = match scan_add(rest) {
        Ok(AddScan::Help) => return CliAnswer::refuse(2, format!("{ADD_USAGE}\n{ADOPT_USAGE}")),
        Ok(AddScan::Unknown(flag)) => return CliAnswer::refuse(2, format!("fleet seat add: {flag} is not a flag it takes")),
        Ok(AddScan::Words(words, flags)) => (words, flags),
        Err(err) => return CliAnswer::refuse(2, format!("fleet seat add: {err}")),
    };
    if words.len() == 1 && flags.is_empty() {
        // A bare `fleet seat add <family>` minted a login and a proxy for a family; that is not in this tree yet.
        return CliAnswer::refuse(2, format!(
            "fleet seat add {}: minting a family's login and proxy is not in fleet 0.1 yet; `fleet seat add <seat> --harness ...` records a seat whose login exists",
            words[0]
        ));
    }
    let Some(seat) = words.first().filter(|s| words.len() == 1 && record::valid_name(s)) else {
        return CliAnswer::refuse(2, ADD_USAGE.into());
    };
    let seat = seat.as_str();
    if let Some(path) = flags.get("--adopt-launch") {
        if flags.keys().any(|k| !matches!(k.as_str(), "--adopt-launch" | "--replace" | "--dry-run") && !ADD_PROVENANCE.contains(&k.as_str())) {
            return CliAnswer::refuse(2, ADOPT_USAGE.into());
        }
        if let Some(denied) = add_may_act(duty, call, seat) { return denied; }
        return adopt_launch(duty, seat, path, &flags);
    }
    if !flags.contains_key("--harness") { return CliAnswer::refuse(2, ADD_USAGE.into()); }
    if flags.contains_key("--mint-proxy") || flags.contains_key("--upstream-key-file") {
        // A seat's proxy config is one file written by `fleet secrets render-proxy` (its key read from the vault), never a
        // mint beside the record: the rendered folder is read as the seat's record on its first read, as an old seat's is.
        return CliAnswer::refuse(2, "fleet seat add: --mint-proxy and --upstream-key-file are not served: store the provider key with `fleet secrets put REF --from-file PATH (--json-path A.B | --env-key NAME)`, then write the seat folder's proxy config with `fleet secrets render-proxy <global>/seats/<seat> --provider P --model M --upstream-key-ref REF`; the folder is read as the seat's record on its first read".into());
    }
    // AUTHORITY BEFORE ANY READ OF THE REGISTER (gen3 `_may_act`, `verbs.py:317`): "recorded so" and "already has a
    // record" both say what is held, so one who may not write the seat hears the same refusal whether or not it exists.
    if let Some(denied) = add_may_act(duty, call, seat) { return denied; }
    let mut record = Map::new();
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
    match provenance(&flags) {
        Ok(fields) => record.extend(fields),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {err}")),
    }
    if let Some(family) = record.get("family").and_then(Value::as_str) {
        if !valid_family(family) {
            return CliAnswer::refuse(2, format!("fleet seat add: --family {family:?} is not a family word (lowercase letters, digits, - and _, up to 32)"));
        }
    }
    // The worktree is the caller's `--cwd`, else an explicit `--worktree`, else the request's own cwd (gen3 `ctx.cwd`).
    // gen3 POPS `cwd` into `worktree`, so the record never keeps both.
    let cwd = record.remove("cwd").and_then(|v| v.as_str().map(str::to_owned));
    let worktree = cwd
        .or_else(|| record.get("worktree").and_then(Value::as_str).map(str::to_owned))
        .or_else(|| call.request.get("cwd").and_then(Value::as_str).map(str::to_owned));
    match worktree {
        Some(dir) => { record.insert("worktree".into(), json!(dir)); }
        None => { record.remove("worktree"); }
    }
    if record.get("pane_host").and_then(Value::as_str).is_none() {
        record.insert("pane_host".into(), json!(pane_host_setting(&duty.global_dir)));
    }
    // NOT BUILT HERE, named rather than faked: gen3 derives a vendor CLI's `config_home` from its own words
    // (`harnesses.vendor_config_home`; this crate records only an explicit one, the same seam `record::shaped` names).
    // The fleet's one declared MCP inventory, taken at the mint (gen3 verbs.py:1996-2007): a Claude seat that names none
    // is recorded against the standard set, never left silently poorer than its siblings; an unreadable one refuses.
    if !record.contains_key("mcp_inventory") && matches!(record.get("harness").and_then(Value::as_str), Some(crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)) {
        let declared = start_settings_map(&duty.global_dir).and_then(|map| {
            let limit = map.get("mcp.document_bytes").and_then(Value::as_u64).ok_or("mcp.document_bytes did not read")?;
            crate::mcp::standard(&map, &duty.global_dir, limit)
        });
        match declared {
            Ok(Some((path, servers))) if !servers.is_empty() => { record.insert("mcp_inventory".into(), json!(path.to_string_lossy())); }
            Ok(_) => {}
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {err}")),
        }
    }
    // Power compaction by the family's default carry bound (`powercompact.optin_default_bytes`), read before anything is
    // recorded so a file or setting that does not read refuses the add; written once the record is.
    let optin = match start_settings_map(&duty.global_dir).and_then(|map| powercompact_optin(&duty.global_dir, &map, seat, &record)) {
        Ok(optin) => optin,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: power compaction opt-in: {err}")),
    };
    let register = duty.register();
    let replace = flags.contains_key("--replace");
    if flags.contains_key("--dry-run") {
        // Preserve the read-only plan: inspect occupancy without importing folders or
        // running the new-name admission pass. Only --replace can plan over a held seat.
        match register.add_slot(seat) {
            Ok(record::AddSlot::Held) if !replace => {
                return CliAnswer::refuse(1, format!("fleet seat add: {seat} already has a record; --replace overwrites it"));
            }
            Ok(_) => {}
            Err(err) => return CliAnswer::refuse(1, format!("fleet seat add: {err}")),
        }
        return CliAnswer::out(0, vec![format!(
            "fleet seat add {seat} - plan (nothing recorded): harness {} on {}",
            record.get("harness").and_then(Value::as_str).unwrap_or(""),
            record.get("pane_host").and_then(Value::as_str).unwrap_or(""),
        )]);
    }
    record.insert("ts".into(), json!(record::now_ts()));
    match record::admit_new_seat_mode(&duty.global_dir, &register, seat, &mut record, false, replace) {
        Ok(()) => {
            let mut lines = vec![format!(
                "fleet seat add: {seat} recorded, harness {} on {}",
                record.get("harness").and_then(Value::as_str).unwrap_or(""),
                record.get("pane_host").and_then(Value::as_str).unwrap_or(""),
            )];
            if let Some(bytes) = optin {
                lines.push(match write_optin(&duty.global_dir, seat, bytes) {
                    Ok(()) => format!("  power compaction: opted in, max_carry_bytes {bytes} ({OPTIN_BYTES_KEY})"),
                    Err(why) => format!("  power compaction: NOT opted in ({why}); add {seat} to {OPTIN_SEATS} under the global dir"),
                });
            }
            let mut answer = CliAnswer::out(0, lines);
            agentmint_on_add(duty, &register, seat, &record, &mut answer);
            answer
        }
        Err(crate::Error::Refused(why)) => CliAnswer::refuse(1, why),
        Err(err) => CliAnswer::refuse(1, format!("fleet seat add: {err}")),
    }
}

/// What one `fleet seat add` scan came to: a help ask, the positionals and the valued/boolean flags it saw, or the
/// first unknown flag. A boolean flag binds `String::new()`, so presence is `contains_key`.
enum AddScan { Help, Words(Vec<String>, BTreeMap<String, String>), Unknown(String) }

/// `scan_add`: gen3's `parse(args, valued=…)` (`verbs.py:129`) — a valued flag binds the next word, a boolean flag is
/// seen, an unknown `--flag` is refused, and a help flag stops the scan (the caller answers with its usage).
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
        } else if word == "--replace" || word == "--dry-run" || word == "--mint-proxy" {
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

/// `tokensource.valid_family` for a `--family` word.
use crate::recipe::is_family_word as valid_family;
