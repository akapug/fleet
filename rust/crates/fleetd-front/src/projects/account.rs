
use super::*;
use fleetd_infra::fs::LockGuard;
use fleetd_seats::duty::Stands;
use fleetd_seats::ownaccount::{self, Own};

const USAGE: &str = "usage: fleet projects account NAME                              what NAME's agents run on
       fleet projects account NAME --sign-in [--apply]            its own account: somebody of the project types /login in the window of the first of its agents to start, and signs in there
       fleet projects account NAME --api-key [--apply]            its own API key: you are asked for it, or it is read from stdin; never an argument
       fleet projects account NAME --shared [--apply]             back to the account this Fleet is signed in on; its key is deleted, its folder stays
Leaving off --apply is always a preview. It covers agents that run Claude Code on this computer. Codex, Gemini and others, an agent with an --endpoint of its own and an agent on another computer keep the login they have.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask { SignIn, ApiKey, Shared }

/// The verb. `args` are the words after `account`.
pub(super) fn account(layers: &Layers, state_root: &Path, global: &Path, args: &[String], caller: Option<&Value>, stdin: Option<&str>) -> Value {
    let refuse = |rc: i32, why: String| json!({"lines": [], "notes": [format!("fleet projects account: {why}")], "rc": rc});
    let (flags, words): (Vec<&str>, Vec<&str>) = args.iter().map(String::as_str).partition(|w| w.starts_with('-'));
    let apply = flags.contains(&"--apply");
    let asks: Option<Vec<Ask>> = flags.iter().filter(|f| **f != "--apply").map(|f| match *f { "--sign-in" => Some(Ask::SignIn), "--api-key" => Some(Ask::ApiKey), "--shared" => Some(Ask::Shared), _ => None }).collect();
    let (&[name], Some(asks)) = (words.as_slice(), asks) else { return json!({"lines": [], "notes": USAGE.lines().collect::<Vec<_>>(), "rc": 2}) };
    let path = match layers.merged() {
        Ok((reg, _)) => reg.get("projects").and_then(|p| p.get(name)?.get("path")?.as_str()).map(str::to_owned),
        Err(why) => return refuse(1, format!("the list of projects did not read ({why}); nothing was changed")),
    };
    // The word is not echoed: it may be a key pasted at the wrong place.
    let Some(path) = path else { return refuse(1, "no project of that name: `fleet projects list --all` names them, `fleet projects add PATH --apply` adds one, and `fleet projects restore NAME --apply` brings back a forgotten one; nothing was changed".into()) };
    // Its checkout says which project it is, where two have one name.
    let path = path.as_str();
    let stood = ownaccount::of(global, path);
    let ask = match (asks.as_slice(), apply) {
        ([], false) => return json!({"lines": stands(name, &stood), "notes": stood.as_ref().err().into_iter().collect::<Vec<_>>(), "rc": i32::from(stood.is_err())}),
        ([ask], _) => *ask,
        _ => return json!({"lines": [], "notes": USAGE.lines().collect::<Vec<_>>(), "rc": 2}),
    };
    let Some(home) = ownaccount::folder(global, name) else {
        return refuse(1, format!("{name} cannot name a folder, so it gets no account of its own: letters, digits, '.', '_' and '-' only; nothing was changed"));
    };
    // The folder that stands is kept, whatever name the project had when it was made.
    let home = stood.as_ref().ok().and_then(Option::as_ref).map_or(home, |own| own.home.clone());
    let agents = match fleetd_seats::duty::off_own_account(state_root, global, path, &home) {
        Ok(agents) => agents,
        Err(why) => return refuse(1, format!("the agents of {name} did not read ({why}); nothing was changed")),
    };
    let on_key = matches!(&stood, Ok(Some(Own { key: Some(_), .. })));
    if !apply {
        let mut lines = vec![format!("fleet projects account: {name}: {}", match ask {
            Ask::SignIn => format!("would get an account of its own, in the folder {}", home.display()),
            Ask::ApiKey => format!("would run on an API key of its own, with the folder {}", home.display()),
            Ask::Shared => "would go back to the account this Fleet is signed in on; its API key is deleted, its folder and the login in it stay".into(),
        })];
        lines.extend(after(global, ask, &agents, on_key));
        lines.push("  nothing was changed; say it again with --apply to do it".into());
        return json!({"lines": lines, "notes": [], "rc": 0});
    }
    let (who, any) = match may_change(layers, global, name, "account", "the owner", caller) {
        Ok(may) => may,
        Err(why) => return refuse(1, why),
    };
    if ask == Ask::Shared && !any {
        return refuse(1, format!("only the owner or a seat holding {} puts {name} on the account this Fleet is signed in on; nothing was changed", fleetd_seats::team::TEAM_GRANT));
    }
    let done = LockGuard::exclusive_until(&global.join("project-account.lock"), std::time::Instant::now() + lock_wait(global), std::time::Duration::from_millis(50))
        .map_err(|e| format!("another change of a project's account is running ({e})"))
        .and_then(|_held| change(layers, (state_root, global), (name, path), ask, &home, (who, caller), stdin));
    match done {
        Err(why) => refuse(1, why),
        Ok(()) => {
            let mut lines = vec![format!("fleet projects account: {name} {}", match ask {
                Ask::SignIn => format!("has an account of its own, in the folder {}", home.display()),
                Ask::ApiKey => format!("runs on an API key of its own, with the folder {}; the key was stored and never shown", home.display()),
                Ask::Shared => "is back on the account this Fleet is signed in on".into(),
            })];
            lines.extend(after(global, ask, &agents, on_key));
            json!({"lines": lines, "notes": [], "rc": 0})
        }
    }
}

/// What stands for `name`.
fn stands(name: &str, stood: &Result<Option<Own>, String>) -> Vec<String> {
    match stood {
        Err(_) => vec![format!("{name}: its account does not read, so none of its agents starts: `fleet projects account {name} --sign-in --apply` or `--api-key --apply` sets it again")],
        Ok(None) => vec![format!("{name} has no account of its own: its agents run on the account this Fleet is signed in on"), format!("  `fleet projects account {name} --sign-in` or `--api-key` gives it one")],
        Ok(Some(own)) => vec![match (&own.key, fleetd_seats::rehome::account_of(&own.home)) {
            (Some(_), _) => format!("{name} runs on an API key of its own, with the folder {}", own.home.display()),
            (None, Some(_)) => format!("{name} runs on an account of its own, signed in at the folder {}", own.home.display()),
            (None, None) => format!("{name} has an account of its own, and nobody has signed in on it yet: type /login in the window of one of its agents (folder {})", own.home.display()),
        }],
    }
}

/// What follows for the project's agents, in plain words.
fn after(global: &Path, ask: Ask, agents: &[(String, Stands)], on_key: bool) -> Vec<String> {
    let named = |at: Stands| agents.iter().filter(|(_, stand)| *stand == at).map(|(seat, _)| seat.as_str()).collect::<Vec<_>>().join(", ");
    let mut lines = Vec::new();
    match ask {
        Ask::SignIn => lines.push("  next: start one of its agents, then somebody of the project types /login in that agent's window and signs in there, once for all its agents".to_owned()),
        Ask::ApiKey => lines.push("  Claude Code asks Fleet for the key when it needs it; it stands in no setting, no environment and no log. An agent works as your own user, though, so one that sets out to read your files can find it, as it can any login on this computer".to_owned()),
        Ask::Shared => {
            let shared = fleetd_seats::duty::signed_in_home(global).ok().flatten().map_or_else(|| "DIR".to_owned(), |home| home.display().to_string());
            lines.push(format!("  an agent that stands on its folder now stays there{} until `fleet seat rehome AGENT --config-home {shared}` moves it", if on_key { ", without a login since the key is deleted," } else { "" }));
            return lines;
        }
    }
    lines.push("  none of its Claude Code agents starts on the account this Fleet is signed in on, now or later".to_owned());
    let (leaves, chosen, unclear) = (named(Stands::Leaves), named(Stands::Chosen), named(Stands::Unclear));
    if !leaves.is_empty() {
        lines.push(format!("  begins a NEW conversation there at its next start, and its old one stays where it is: {leaves}. One that runs now is not stopped; `fleet seat relaunch AGENT` starts it anew"));
    }
    if !chosen.is_empty() { lines.push(format!("  stays on the folder somebody named for it: {chosen}")); }
    if !unclear.is_empty() { lines.push(format!("  is held at its next start, since another project has the same name and no account of its own: {unclear}. `fleet seat add AGENT --replace --project PATH --room ROOM` says which one is meant")); }
    lines
}

/// The change itself, under the lock of these changes, the binding last. What a failed one did is taken back, so that the project
/// runs on what it ran on before; a key that another one replaced is gone, and that is said.
fn change(layers: &Layers, (state_root, global): (&Path, &Path), (name, path): (&str, &str), ask: Ask, home: &Path, (who, caller): (&str, Option<&Value>), stdin: Option<&str>) -> Result<(), String> {
    use fleetd_store::registry_write::{credhome, set_credhome, Refusal as RegRefusal};
    let reference = format!("project-account-{name}");
    let nobody = Value::Null;
    let caller = caller.unwrap_or(&nobody);
    let bind = |bound: Option<PyJson>| set_credhome(&layers.projection, &layers.authored, name, bound, lock_wait(global)).map_err(|refused| match refused {
        RegRefusal::Unchanged(why) | RegRefusal::ValueError(why) => why,
    });
    let helper = |key: Option<&str>| ownaccount::keep_helper(&Own { project: name.to_owned(), home: home.to_owned(), key: key.map(str::to_owned) });
    let keep = |key: Option<&str>| fleetd_actuators::secrets_cli::keep_project_key(global, state_root, caller, "project-account", &reference, key);
    if ask == Ask::Shared {
        let was = bind(None)?;
        ownaccount::leave(home).map_err(|why| match bind(was) {
            Ok(_) => format!("{why}; {name} runs on what it ran on before"),
            Err(more) => format!("{why}; and {more}"),
        })?;
        let helped = if home.is_dir() { helper(None).map(drop) } else { Ok(()) };
        return keep(None).map(drop).and(helped).map_err(|why| format!("{name} is back on the shared account, but its key was not taken away whole ({why})"));
    }
    let key = if ask == Ask::ApiKey { Some(key_of(stdin)?) } else { None };
    if fleetd_seats::duty::signed_in_home(global)?.is_some_and(|fleet| fleetd_seats::rehome::same_dir(&fleet, home)) {
        return Err(format!("the folder {} leads to the account this Fleet is signed in on, so it cannot be {name}'s own; take it away first. Nothing was changed", home.display()));
    }
    let stood = ownaccount::of(global, path);
    let fresh = ownaccount::make(global, home, name, path, matches!(&stood, Ok(Some(own)) if own.home == home))?;
    let named = key.map(|_| reference.as_str());
    let reason = if named.is_some() { "its own API key" } else { "its own account, by /login" };
    let (mut replaced, mut helped, mut bound) = (None, None, None);
    let mut steps = || -> Result<(), String> {
        if key.is_some() { replaced = Some(keep(key).map_err(|why| format!("the key was not stored: {why}"))?); }
        helped = Some(helper(named)?);
        bound = Some(bind(Some(credhome(&home.to_string_lossy(), named, reason, who)))?);
        // The starts read the list of projects at their own path.
        match ownaccount::of(global, path) {
            Ok(Some(own)) if own.home == home && own.key.as_deref() == named => Ok(()),
            read => Err(format!("the starts of its agents do not read the binding back ({}); is FAB_HOME set to another place than ~/.fab?", read.err().unwrap_or_else(|| "another one stands there, or none".into()))),
        }
    };
    if let Err(why) = steps() {
        // An old key that was in use, or may have been, cannot come back, so the new one stays in its place.
        let old_gone = replaced == Some(true) && !matches!(&stood, Ok(None) | Ok(Some(Own { key: None, .. })));
        let mut left = Vec::new();
        if let Some(was) = bound { left.extend(bind(was).err()); }
        if let Some(was) = helped { left.extend(ownaccount::put_helper(home, |_| was).err()); }
        if replaced.is_some() && !old_gone { left.extend(keep(None).err()); }
        if fresh { left.extend(ownaccount::leave(home).err()); }
        let runs = match &stood {
            Err(_) if old_gone => format!("{name}'s account does not read, as before, and its old API key is gone"),
            _ if old_gone => format!("{name} runs on the new API key now, and its old one is gone"),
            _ => format!("{name} runs on what it ran on before"),
        };
        return Err(match (left.is_empty(), old_gone) {
            (true, _) => format!("{why}; {runs}"),
            (false, true) => format!("{why}; not all of it was taken back ({}), and its old API key is gone", left.join("; ")),
            (false, false) => format!("{why}; not all of it was taken back ({})", left.join("; ")),
        });
    }
    // A key that is not used any more is not kept.
    if named.is_none() { keep(None).map_err(|why| format!("{name} has an account of its own now, but its old key was not deleted ({why})"))?; }
    Ok(())
}

/// The key on stdin: one line, no space in it. What is wrong with it is said without it.
pub(super) fn key_of(stdin: Option<&str>) -> Result<&str, String> {
    let key = stdin.unwrap_or_default().trim();
    if key.is_empty() { return Err("no key came: paste it when asked, or pipe it in; nothing was changed".into()); }
    if key.len() > 1024 || key.chars().any(|c| c.is_whitespace() || c.is_control()) { return Err("what came is not one key: one line, no spaces; nothing was changed".into()); }
    Ok(key)
}

/// `fleet projects account-key NAME`: Claude Code's own question for the key of the account it runs on (its `apiKeyHelper`).
/// `pid` is the asking process as the kernel names it.
pub(crate) fn hand_key(seats: &fleetd_seats::SeatsDuty, state_root: &Path, global: &Path, args: &[String], caller: Option<&Value>, pid: Option<i32>) -> Value {
    let nobody = Value::Null;
    let caller = caller.unwrap_or(&nobody);
    let seat = caller.get("name").and_then(Value::as_str).unwrap_or_default();
    let [name] = args else { return json!({"lines": [], "notes": ["fleet projects account-key: Claude Code asks this by itself"], "rc": 2}) };
    let allowed = seats.account_key_name(seat, name, pid);
    // The name goes into the audit row only when it is one: anybody can type any word here.
    let project = if allowed.is_ok() { name.as_str() } else { "" };
    match fleetd_actuators::secrets_cli::hand_account_key(global, state_root, caller, project, allowed) {
        Ok(key) => json!({"lines": [key], "notes": [], "rc": 0}),
        Err(why) => json!({"lines": [], "notes": [format!("fleet projects account-key: {why}")], "rc": 1}),
    }
}
