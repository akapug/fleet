use super::*;
use crate::record::NameFacts;

type Flags = BTreeMap<String, String>;

/// Flags that name a route of their own, which no program on PATH tells: such an add names its `--harness`.
const ROUTE_FLAGS: [&str; 5] = ["--endpoint", "--token-file", "--proxy-port", "--proxy-dir", "--directory"];

/// An agent program this host may run: the word `--cli` takes, and where it was found (`None`: nowhere yet).
/// `off_path`: found in [`usual_places`] while a PATH holds another program.
struct Program { cli: String, found: Option<PathBuf>, off_path: bool }

pub(super) fn applies(flags: &Flags) -> bool {
    !flags.contains_key("--harness") && !ROUTE_FLAGS.iter().any(|f| flags.contains_key(*f))
}

/// Fill `flags` and return what was taken, one line each; Err is the whole refusal. `caller_path` is the PATH of the
/// process that asked, read from its environment by the front for this verb alone.
pub(super) fn fill(duty: &SeatsDuty, asked_from: Option<&str>, caller_path: Option<&str>, seat: &str, flags: &mut Flags) -> Result<Vec<String>, String> {
    let refuse = |why: String| format!("fleet seat add: REFUSED - {seat}: {why}. Nothing was recorded");
    let settings = start_settings_map(&duty.global_dir).map_err(|e| refuse(format!("the settings did not read ({e})")))?;
    let mut said = Vec::new();
    program(duty, &settings, caller_path, seat, flags, &mut said).map_err(&refuse)?;
    folder(duty, asked_from, seat, flags, &mut said).map_err(&refuse)?;
    Ok(said)
}

fn words_of<'a>(settings: &'a Map<String, Value>, key: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    settings.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter_map(|w| w.split_once('='))
}

fn word_of<'a>(settings: &'a Map<String, Value>, key: &'a str, name: &str) -> Option<&'a str> {
    words_of(settings, key).filter(|(k, _)| *k == name).last().map(|(_, v)| v)
}

/// The folders an install drops an agent program in that no shell profile puts on PATH: the makers' own folders
/// ([`crate::recipe::maker_bin_dirs`], the ONE list every reader shares: `~/.local/bin`, `~/.opencode/bin`), npm's
/// global `bin`, Homebrew (both prefixes, so an Intel and an Apple Mac both read), and the system bins. Looked in
/// only after the caller's and the server's PATHs come up empty, so a program already on either is found where it is.
fn usual_places(user_home: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = user_home.map(|home| {
        let mut dirs = crate::recipe::maker_bin_dirs(home);
        dirs.push(home.join(".npm-global/bin"));
        dirs
    }).unwrap_or_default();
    out.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/local/sbin"].iter().map(PathBuf::from));
    out
}

/// Claude Code and every CLI `seats.vendor_cli_cmd` has a launch line for, and where each was found.
fn programs(global_dir: &Path, settings: &Map<String, Value>, caller_path: Option<&str>) -> Vec<Program> {
    let user_home = global_dir.parent().and_then(Path::parent);
    let claude = settings.get("seats.claude_exe").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("claude");
    let words: Vec<String> = words_of(settings, "seats.vendor_cli_cmd").map(|(cli, _)| cli.to_owned()).collect();
    let named = |cli: &str| word_of(settings, crate::recipe::VENDOR_BIN_KEY, cli).map(|bin| fleetd_infra::fs::configwrite::expand_path(bin, user_home));
    let pinned = |bin: &Path| bin.is_absolute() || bin.as_os_str().to_string_lossy().contains('/');
    // The same `executable` rule at every place: a file, executable to us, found against this process's folder.
    let here = || std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let on = |path: &str, cli: &str| match named(cli) {
        Some(bin) if pinned(&bin) => bin.is_file().then_some(bin),
        Some(bin) => crate::recipe::executable_on_path(&bin.to_string_lossy(), std::ffi::OsStr::new(path), &here()),
        None => crate::recipe::executable_on_path(cli, std::ffi::OsStr::new(path), &here()),
    };
    let gather = |seek: &dyn Fn(&str) -> Option<PathBuf>| -> Vec<Program> {
        let mut out = vec![Program { cli: "claude".to_owned(), found: seek(claude), off_path: false }];
        for cli in &words {
            if out.iter().any(|p| p.cli == *cli) { continue }
            out.push(Program { cli: cli.clone(), found: seek(cli), off_path: false });
        }
        out
    };
    // The caller's own PATH first, then the server's: each read now, neither one carried from the server's start.
    let held = [caller_path, std::env::var_os("PATH").and_then(|p| p.into_string().ok()).as_deref()].into_iter().flatten()
        .filter(|path| !path.is_empty()).map(|path| gather(&|cli| on(path, cli))).find(|out| out.iter().any(|p| p.found.is_some()));
    // A program that PATH lacks, or all of them where neither holds one: the folders an install uses that no shell profile puts on PATH. The file a cli's
    // install names: its bare `seats.vendor_cli_bin` word when there is one, else the cli's own name.
    let usual = gather(&|cli| {
        let file = match named(cli) {
            Some(bin) if !pinned(&bin) => bin,
            _ => PathBuf::from(cli),
        };
        usual_places(user_home).into_iter().map(|dir| dir.join(&file)).find(|p| p.is_file())
    });
    let Some(mut out) = held else { return usual };
    for (p, other) in out.iter_mut().zip(usual) {
        if p.found.is_none() && other.found.is_some() { (p.found, p.off_path) = (other.found, true); }
    }
    out
}

pub fn agent_programs(global_dir: &Path) -> Result<Vec<(String, bool)>, String> {
    let settings = start_settings_map(global_dir).map_err(|e| format!("the settings did not read ({e})"))?;
    Ok(programs(global_dir, &settings, None).into_iter().map(|p| (p.cli, p.found.is_some())).collect())
}

/// Whether `model` is one `cli` may start on (`seats.vendor_cli_model_regex`; a CLI with no word takes any).
fn runs(settings: &Map<String, Value>, cli: &str, model: &str) -> bool {
    word_of(settings, "seats.vendor_cli_model_regex", cli)
        .is_none_or(|shape| fleetd_infra::regex::python(&format!("^(?:{shape})\\z")).is_ok_and(|rx| rx.is_match(model)))
}

/// The family word of the model `cli` starts on when nothing names one, else the CLI's own name.
fn own_family(settings: &Map<String, Value>, table: &BTreeMap<String, String>, cli: &str) -> String {
    let model = word_of(settings, "seats.vendor_cli_model", cli).map(str::to_owned);
    let facts = NameFacts { model, family: Some(cli.to_owned()), ..Default::default() };
    crate::record::family_word(&facts, table).unwrap_or_else(|_| cli.to_owned())
}

/// Whether a seat name ending in `word` asks for `cli`: its own name, its default model's family, or a family of a model it runs.
fn answers(settings: &Map<String, Value>, table: &BTreeMap<String, String>, cli: &str, word: &str) -> bool {
    if cli == word { return true; }
    cli != "claude" && (own_family(settings, table, cli) == word || table.iter().any(|(model, w)| w == word && model != word && runs(settings, cli, model)))
}

/// The last dash part of a seat name, past a second seat's number (`app-claude-2` ends in `claude`).
fn ending(seat: &str) -> &str {
    seat.rsplit('-').find(|part| !part.bytes().all(|b| b.is_ascii_digit())).unwrap_or(seat)
}

/// Look for an executable `name` on caller PATH, server PATH, or usual install dirs.
fn find_on_any_path(user_home: Option<&Path>, caller_path: Option<&str>, name: &str) -> Option<PathBuf> {
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for path in [caller_path, std::env::var_os("PATH").and_then(|p| p.into_string().ok()).as_deref()].into_iter().flatten() {
        if path.is_empty() { continue }
        if let Some(found) = crate::recipe::executable_on_path(name, std::ffi::OsStr::new(path), &here) {
            return Some(found);
        }
    }
    usual_places(user_home).into_iter().map(|dir| dir.join(name)).find(|p| p.is_file())
}

fn program(duty: &SeatsDuty, settings: &Map<String, Value>, caller_path: Option<&str>, seat: &str, flags: &mut Flags, said: &mut Vec<String>) -> Result<(), String> {
    let table = crate::record::name_families_table(&duty.global_dir);
    let word = ending(seat);
    let mut kept = None;
    let cli = match flags.get("--cli") {
        Some(named) => named.clone(),
        None if flags.contains_key("--agent-cmd") => {
            flags.insert("--harness".into(), crate::recipe::VENDOR_CLI.into());
            said.push(format!("--harness {}: it names its own line (--harness)", crate::recipe::VENDOR_CLI));
            return Ok(());
        }
        None => {
            let all = programs(&duty.global_dir, settings, caller_path);
            let named: Vec<&Program> = all.iter().filter(|p| answers(settings, &table, &p.cli, word)).collect();
            let pool: Vec<&Program> = if named.is_empty() { all.iter().collect() } else { named.clone() };
            let mut found: Vec<&Program> = pool.into_iter().filter(|p| p.found.is_some()).collect();
            // What a PATH holds is taken before what only a maker's folder holds.
            if found.iter().any(|p| !p.off_path) { found.retain(|p| !p.off_path); }
            let line = |p: &Program| format!("`fleet seat add {seat} --cli {}`", p.cli);
            match found.as_slice() {
                [only] => {
                    let why = if named.is_empty() { "the only agent program found".to_owned() } else { format!("the name ends in {word}") };
                    said.push(format!("--cli {}: {why} (--cli)", only.cli));
                    // Where it was found is carried on the record for a Claude seat, whose argv[0] is that program
                    // (`claude_exe`); a vendor CLI's own line is its launch line and keeps its flags.
                    kept = only.found.clone();
                    only.cli.clone()
                }
                [] if !named.is_empty() => return Err(format!("the name ends in {word}, which runs on {}, and that is not installed; install it, or name another program with {}",
                    named.iter().map(|p| p.cli.as_str()).collect::<Vec<_>>().join(" or "),
                    line(&Program { cli: "PROGRAM".into(), found: None, off_path: false }))),
                [] => {
                    let user_home = duty.global_dir.parent().and_then(Path::parent);
                    if let Some(at) = find_on_any_path(user_home, caller_path, "gemini") {
                        return Err(format!("`gemini` is installed ({}), but Fleet runs Gemini seats through Antigravity (`agy`); install `agy`, or pass your own `--agent-cmd`", at.display()));
                    }
                    return Err(format!("no agent program is installed (looked for {} on the PATH of the process that asked, then on the server's, then in {}); install one, then `fleet seat add {seat}`",
                        all.iter().map(|p| p.cli.as_str()).collect::<Vec<_>>().join(", "),
                        usual_places(user_home).iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")));
                }
                several => return Err(format!("which program? found {}; type one of {}",
                    several.iter().map(|p| p.cli.as_str()).collect::<Vec<_>>().join(", "), several.iter().map(|p| line(p)).collect::<Vec<_>>().join(", "))),
            }
        }
    };
    // `claude` is Claude Code's own harness, never a vendor CLI's line: the record carries no `cli`.
    let claude = cli == "claude";
    let harness = if claude { crate::recipe::CLAUDE_NATIVE } else { crate::recipe::VENDOR_CLI };
    if claude { flags.remove("--cli"); } else { flags.insert("--cli".into(), cli.clone()); }
    flags.insert("--harness".into(), harness.into());
    if claude && kept.is_some() && !flags.contains_key("--claude-exe") {
        if let Some(at) = &kept {
            flags.insert("--claude-exe".into(), at.display().to_string());
            said.push(format!("claude {}: the program found at this add (--claude-exe)", at.display()));
        }
    }
    said.push(format!("--harness {harness}: what {cli} runs as (--harness)"));
    let family = if claude { "claude".to_owned() } else { own_family(settings, &table, &cli) };
    if !flags.contains_key("--family") {
        flags.insert("--family".into(), family.clone());
        said.push(format!("--family {family}: who makes {cli}'s model (--family)"));
    }
    if flags.contains_key("--model") { return Ok(()); }
    if claude {
        let shipped = fleetd_infra::settings_read::ShippedView::fleet(settings).text("seat.start_model");
        let word = shipped.as_str();
        // A bare tier word (`opus`) names the exact id `seat.model_tier_models` gives it, as the start resolves it.
        let tier_models: Vec<String> = settings.get(super::model::TIER_MODELS_KEY).and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect();
        let suffix = crate::recipe::MODEL_WINDOW_SUFFIX;
        let model = super::model::tier_model_id(&tier_models, suffix, word);
        said.push(format!("model {model}: from seat.start_model at each start (--model)"));
        return Ok(());
    }
    if word == family || word == cli || !answers(settings, &table, &cli, word) {
        if let Some(model) = word_of(settings, "seats.vendor_cli_model", &cli) {
            said.push(format!("model {model}: from seats.vendor_cli_model at each start (--model)"));
        }
        return Ok(());
    }
    // The name asks for another family of this program's models (`neon` on `agy`): its shipped word, else the one model it has.
    let mut models: Vec<&str> = match word_of(settings, "seats.vendor_cli_model", word).filter(|m| runs(settings, &cli, m)) {
        Some(model) => vec![model],
        None => table.iter().filter(|(model, w)| *w == word && *model != word && runs(settings, &cli, model)).map(|(m, _)| m.as_str()).collect(),
    };
    models.dedup();
    let [model] = models.as_slice() else {
        return Err(format!("which {word} model? {}; type one of {}", models.join(", "),
            models.iter().map(|m| format!("`fleet seat add {seat} --model {m}`")).collect::<Vec<_>>().join(", ")));
    };
    flags.insert("--model".into(), (*model).to_owned());
    said.push(format!("--model {model}: the name ends in {word} (--model)"));
    Ok(())
}

/// The folder's git checkout: its top, and the main checkout it is a worktree of.
pub(super) fn checkout(folder: &str) -> Option<(PathBuf, PathBuf)> {
    let out = std::process::Command::new("git").args(["-C", folder, "rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"])
        .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_COMMON_DIR").output().ok().filter(|o| o.status.success())?;
    let text = String::from_utf8(out.stdout).ok()?;
    let mut lines = text.lines();
    let (top, common) = (PathBuf::from(lines.next()?), PathBuf::from(lines.next()?));
    let main = common.parent().filter(|_| common.file_name().is_some_and(|n| n == ".git")).map_or_else(|| top.clone(), Path::to_path_buf);
    Some((top, main))
}

/// Project name of `folder`: its registered project (matched by git main checkout or the folder itself), else the main
/// git checkout's folder name when valid. Shared by `fleet seat add` autofill and `fleet expert open`.
pub(super) fn project_of_folder(global_dir: &Path, folder: &str) -> Result<Option<String>, String> {
    let registered = crate::team::registered(global_dir).map_err(|e| format!("the project registry did not read ({e})"))?;
    let git = checkout(folder);
    let candidate = git.as_ref().map(|(_, main)| main.as_path()).unwrap_or_else(|| Path::new(folder));
    let real = std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let by_reg = registered.iter()
        .find(|(_, rec)| rec.get("path").and_then(Value::as_str).and_then(|p| std::fs::canonicalize(p).ok()).is_some_and(|p| p == real))
        .map(|(key, rec)| rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key).to_owned());
    Ok(by_reg.or_else(|| git.as_ref().and_then(|(_, main)| {
        let main = std::fs::canonicalize(main).unwrap_or_else(|_| main.clone());
        main.file_name().and_then(|n| n.to_str()).filter(|n| crate::record::valid_name(n)).map(str::to_owned)
    })))
}

fn folder(duty: &SeatsDuty, asked_from: Option<&str>, seat: &str, flags: &mut Flags, said: &mut Vec<String>) -> Result<(), String> {
    let named = flags.get("--cwd").or_else(|| flags.get("--worktree")).cloned();
    let Some(from) = named.clone().or_else(|| asked_from.filter(|c| !c.is_empty()).map(str::to_owned)) else { return Ok(()) };
    let git = checkout(&from);
    let here = if git.is_some() { project_of_folder(&duty.global_dir, &from)? } else { None };
    if !flags.contains_key("--project") {
        let Some(name) = here.clone().filter(|n| crate::record::valid_name(n)) else {
            return Err(format!("{from} is no git checkout with a name for a project; type `fleet seat add {seat} --project NAME`"));
        };
        said.push(format!("--project {name}: the git folder {from} (--project)"));
        flags.insert("--project".into(), name);
    }
    let project = flags["--project"].clone();
    if named.is_none() && here.as_deref() == Some(project.as_str()) {
        if let Some((top, _)) = &git {
            let top = top.to_string_lossy().into_owned();
            said.push(format!("--cwd {top}: this checkout (--cwd)"));
            flags.insert("--cwd".into(), top);
        }
    }
    if !flags.contains_key("--room") {
        // The room the project's other seats already sit in; with none, the project's own name.
        let register = duty.register();
        let mut rooms = BTreeSet::new();
        for other in register.names().map_err(|e| format!("the register did not read ({e})"))? {
            if other == seat { continue; }
            let Ok(Some(record)) = register.peek_map(&other) else { continue };
            if record.get("project").and_then(Value::as_str) != Some(project.as_str()) { continue; }
            rooms.extend(record.get("room").and_then(Value::as_str).filter(|r| !r.is_empty()).map(str::to_owned));
        }
        let room = match rooms.iter().next() {
            Some(only) if rooms.len() == 1 => only.clone(),
            Some(_) if !rooms.contains(&project) => return Err(format!("which room? {project}'s seats sit in {}; type `fleet seat add {seat} --room ROOM`",
                rooms.iter().map(String::as_str).collect::<Vec<_>>().join(", "))),
            _ => project.clone(),
        };
        said.push(format!("--room {room}: the project's room (--room)"));
        flags.insert("--room".into(), room);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn codex_only_path_selects_codex_vendor_cli() {
        let dir = std::env::temp_dir().join(format!("addfill-codex-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        let global = dir.join("home/.fleet/_global");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        let codex = bin.join("codex");
        std::fs::write(&codex, "#!/bin/sh\necho codex\n").unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let duty = SeatsDuty::new(&global, &dir.join("state"), None);
        let mut flags = BTreeMap::new();
        let mut settings = start_settings_map(&global).unwrap();
        // Keep the test isolated from any host-installed claude on the test machine's PATH.
        settings.insert("seats.claude_exe".into(), Value::String("no-such-claude-binary-for-test".into()));
        let mut said = Vec::new();
        program(&duty, &settings, Some(bin.to_str().unwrap()), "demo-codex", &mut flags, &mut said).unwrap();
        assert_eq!(flags.get("--cli").map(String::as_str), Some("codex"));
        assert_eq!(flags.get("--harness").map(String::as_str), Some(crate::recipe::VENDOR_CLI));
        assert_eq!(flags.get("--family").map(String::as_str), Some("codex"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bare_vendor_cli_bin_word_is_found_in_the_makers_folders() {
        let dir = std::env::temp_dir().join(format!("addfill-oc-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (home, global, empty) = (dir.join("home"), dir.join("home/.fleet/_global"), dir.join("empty"));
        let bin = home.join(".opencode/bin");
        for d in [&bin, &empty, &global] { std::fs::create_dir_all(d).unwrap(); }
        let exe = bin.join("ocfixture");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let duty = SeatsDuty::new(&global, &dir.join("state"), None);
        let mut settings = start_settings_map(&global).unwrap();
        // Keep the test isolated from any host-installed claude on the test machine's PATH.
        settings.insert("seats.claude_exe".into(), Value::String("no-such-claude-binary-for-test".into()));
        settings.insert("seats.vendor_cli_cmd".into(), serde_json::json!(["ocfixture=cd {repo} && exec {bin} --auto"]));
        settings.insert("seats.vendor_cli_bin".into(), serde_json::json!(["ocfixture=ocfixture"]));
        let caller = empty.to_str().unwrap();
        let mut flags = BTreeMap::new();
        program(&duty, &settings, Some(caller), "demo-ocfixture", &mut flags, &mut Vec::new()).unwrap();
        assert_eq!(flags.get("--cli").map(String::as_str), Some("ocfixture"));
        std::fs::remove_file(&exe).unwrap();
        let mut flags = BTreeMap::new();
        let err = program(&duty, &settings, Some(caller), "demo-ocfixture", &mut flags, &mut Vec::new()).unwrap_err();
        assert!(err.contains("not installed"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
