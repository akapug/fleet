
mod offers;
mod transport;

use super::account::key_of;
use super::*;
use fleetd_chat::fleets::{self, LOCAL_FLEET_ID};
use fleetd_chat::machinekey;
use fleetd_chat::store::slug;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::roommark::{spoken, Held, Known, FORGOTTEN};
use fleetd_room::wire::{machine_key, HomeView, MachineView};
use fleetd_line::{Callers, Curl, Disk, Home, Join, SELF};
use fleetd_store::settings::products_write::{SetOpts, WordEdit, WordOp, WriteResult};
use fleetd_store::settings::{catalog::Catalog, products::Product};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use super::votes;

const SETTING: &str = "chat.join_rooms";
/// The computers this Fleet knows (`fleetd_infra::roommark`), one word each: `LINE/FLEET=KEY NAME`.
const MACHINES: &str = "chat.room_machines";
const USAGE: &str = "usage: fleet room join HOME-URL PROJECT [callers=ID[,ID]] [agents=NAME[,NAME]] [key=NAME] [room=ROOM]
       fleet room agents PROJECT [key=NAME] [add|drop NAME[,NAME]]
       fleet room leave PROJECT [key=NAME]
       fleet room move PROJECT --to URL [--apply | --give-up | --back]  offline only; without a flag, look without writing
       fleet room votes PROJECT [key=NAME]
       fleet room knows PROJECT [key=NAME] [SIX GROUPS OF FOUR DIGITS [NAME]]
       fleet room knows PROJECT [key=NAME] FLEET=KEY NAME
       fleet room forgets PROJECT [key=NAME] NAME
       fleet room rules PROJECT  the rules of PROJECT's room at the home it has joined; a change is said under its rule
join makes the agents of PROJECT, a project of this Fleet, members of a room that another Fleet keeps at HOME-URL; for join, PROJECT may be \".\" for the project of the folder you run it in. You are asked for the key its owner gave you, or it is read from stdin; it is never an argument. Questions to your agents arrive in the room PROJECT-questions here, or in ROOM, and their answers go back by themselves. An agent offered there also speaks first, with fleet chat post --room NAME, NAME being a room of that home. Without callers= the home decides about people: whom that project lets work with its agents may call yours, once the owner here has said Yes to that project on the Guards page; until then nobody can. callers= names those who alone may, each by the id that home writes for them: callers=github:mia for a person, callers=everyone for whomever and whatever that home lets. An agent there comes in only by such a list, as agent/ID, and the people have to stand in it too. Who is not let in reaches no agent, and the room hears so. To change it, say join again with another list, or without callers= to leave it to the home; without a key the one that is kept stays, and no question is lost. agents= names agents of your other projects that can be called there too; that home hears which project each of them works for, and whoever writes the list has to speak for those projects as well. fleet room agents shows that list, and adds to it or drops from it while the line stands, without a key. A project in two homes needs key=NAME for the second: a short name for that line, never the key itself. An invitation file also says how to know the other computer: join reads that too, and without callers= it prints what to send back. knows alone lists the computers behind the room: this one, those this Fleet knows and those that are new, each with six groups of digits made from its key, and who may call your agents. A new one is an offer of the home and is not used: have its owner read you the six groups of his own computer by phone, and only when they are the same say them behind knows. From then on this Fleet knows that computer. knows also takes a whole line that was sent back, FLEET=KEY NAME, for a home that passes no keys on. forgets takes one known computer away, by its name, its Fleet or its six groups; that is for the owner or a seat holding seats.manage. leave takes all of it back: the line, the key, the computers known through it, and your agents there. The others are for the project's lead, the owner, or a seat holding seats.manage.";

/// A name for a line is short; a key is long.
const NAME_MAX: usize = 32;
/// What is kept back of a call's time to take back what failed and to say so.
const LAST: Duration = Duration::from_secs(5);
/// A line that has less time than this to open is not begun.
const LEAST: Duration = Duration::from_secs(5);
/// How long a line that ends is waited for: at most its last question to its home.
const LET_GO: Duration = Duration::from_secs(45);

/// The owner names a single route, not a set of sites the caller can choose between.
fn move_route<'a>(setting: &'a str, project: &str, to: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let (source, old, site, target) = fleetd_console::room_move_route(setting)?;
    (source == project && site == to).then_some((old, site, target))
}

/// `args` begin with the room subcommand.
pub(crate) fn serve(store: &fleetd_chat::ChatStore, call: &Call<'_>, args: &[String]) -> CliAnswer {
    let state_root = store.global_dir.as_path();
    let global = store.settings_root();
    let usage = || USAGE.lines().map(str::to_owned).collect::<Vec<_>>();
    if asks_help(args) {
        return CliAnswer::out(0, usage());
    }
    let (verb, rest) = args.split_first().map_or(("", args), |(verb, rest)| (verb.as_str(), rest));
    if verb == "move" {
        return keeper_move(store, call.caller, rest);
    }
    let (projection, authored) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let here = Here { layers: &Layers { projection, authored }, state_root, global, call };
    let done = match (verb, Words::read(rest)) {
        ("join", Some(Words { project: Some(project), url: Some(url), name, room, callers, agents })) => {
            here.named(project).and_then(|project| here.join(&project, url, name, room, callers, agents))
        }
        ("leave", Some(Words { project: Some(project), url: None, name, room: None, callers: None, agents: None })) => here.leave(project, name),
        ("votes", Some(Words { project: Some(project), url: None, name, room: None, callers: None, agents: None })) => here.votes(project, name),
        ("rules", Some(Words { project: Some(project), url: None, name, room: None, callers: None, agents: None })) => super::rules::rules(state_root, global, project, name),
        ("agents", _) => match offers::words(rest) {
            Some((project, line, change)) => here.agents(project, line, change),
            None => return CliAnswer { lines: vec![], notes: usage(), rc: 2 },
        },
        _ => match (verb, machine_words(rest)) {
            ("knows", Some((project, line, whose))) => here.knows(project, line, Some(whose.as_str()).filter(|whose| !whose.is_empty())),
            ("forgets", Some((project, line, whose))) if !whose.trim().is_empty() => here.forgets(project, line, whose.trim()),
            _ => return CliAnswer { lines: vec![], notes: usage(), rc: 2 },
        },
    };
    done.map_or_else(|why| CliAnswer::refuse(1, format!("fleet room {verb}: {why}")), |lines| CliAnswer::out(0, lines))
}

/// The signed-in page supplies three data fields, never caller evidence or arbitrary CLI words.
pub(crate) fn page_move(store: fleetd_chat::ChatStore, owner: String) -> fleetd_console::LocalOp {
    std::sync::Arc::new(move |action, fields| {
        let field = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        let mut args = vec![field("project"), "--to".to_owned(), field("to")];
        match action {
            "look" => (),
            "apply" | "give-up" | "back" => args.push(format!("--{action}")),
            _ => return Err("unknown room move action".to_owned()),
        }
        let caller = fleetd_infra::duty::owner_press(&owner, &[]);
        let answer = keeper_move(&store, Some(&caller), &args);
        if answer.rc != 0 { return Err(answer.notes.join("\n")); }
        // Only `said` enters the door receipt. Keep the site's approval link on the owner's page.
        Ok(json!({"ok":true, "said":format!("Room move: {action}."), "detail":answer.lines.join("\n")}))
    })
}

fn keeper_move(store: &fleetd_chat::ChatStore, caller: Option<&Value>, args: &[String]) -> CliAnswer {
    let state_root = store.global_dir.as_path();
    let global = store.settings_root();
    move_command(args, |project, to, action| {
        const NO_ROUTE: &str = "offline stand-in only; no destination adapter is configured; nothing was changed";
        let setting = Product::fleet(global, None, Catalog::shipped_fleet_arc())
            .lookup_strict("chat.room_move", None).map_err(|_| NO_ROUTE)?;
        let (old, configured, target) = setting.as_str().and_then(|s| move_route(s, project, to)).ok_or(NO_ROUTE)?;
        let name = caller.filter(|caller| fleetd_infra::duty::is_owner_press(caller)).and_then(|caller| caller["name"].as_str())
            .filter(|name| !name.is_empty()).ok_or("only an owner press on this console can move a room")?;
        let mut site = transport::HttpsMoveSite::new(Some(configured), target).map_err(|_| NO_ROUTE)?;
        let seed = fleetd_chat::agreement::load_machine_seed(store).map_err(|_| "the machine key did not read")?
            .ok_or("no machine key for this keeper")?;
        let home = fleetd_chat::SharedRooms::for_store(store);
        home.move_room(project, old, to, action, &fleets::owner(name.to_owned()), state_root, &seed, &mut site).map_err(|why| why.to_string())
    })
}

fn move_command(args: &[String], run: impl FnOnce(&str, &str, fleetd_chat::shared_rooms::MoveAction) -> Result<fleetd_chat::shared_rooms::MoveOutcome, String>) -> CliAnswer {
    use fleetd_chat::shared_rooms::{MoveAction, MoveOutcome};
    let usage = || CliAnswer::refuse(2, "usage: fleet room move PROJECT --to URL [--apply | --give-up | --back]".into());
    let [project, to, url, rest @ ..] = args else { return usage(); };
    if to != "--to" || !plain(project) || project.starts_with('-') || !url.starts_with("https://") || url.contains(|c: char| c.is_whitespace() || c.is_control()) { return usage(); }
    let action = match rest {
        [] => MoveAction::Look,
        [flag] if flag == "--apply" => MoveAction::Apply,
        [flag] if flag == "--give-up" => MoveAction::GiveUp,
        [flag] if flag == "--back" => MoveAction::Back,
        _ => return usage(),
    };
    match run(project, url, action) {
        Err(why) => CliAnswer::refuse(1, format!("fleet room move: {why}")),
        Ok(MoveOutcome::Look { project, mut blockers, notices }) => {
            if !blockers.is_empty() {
                blockers.extend(notices);
                return CliAnswer { lines: vec![], notes: blockers, rc: 1 };
            }
            let mut lines = vec![format!("site project {project}: no reported blockers; nothing was changed")];
            lines.extend(notices);
            CliAnswer::out(0, lines)
        }
        Ok(MoveOutcome::PressRequired { link, mut notices }) => {
            notices.push(format!("the site's owner must approve this computer: {link}; the room is not frozen"));
            CliAnswer::out(0, notices)
        }
        Ok(MoveOutcome::Moved { id, mut notices }) => {
            notices.push(format!("move {id} confirmed; the old home stays closed"));
            CliAnswer::out(0, notices)
        }
        Ok(MoveOutcome::Reopened(id)) => CliAnswer::out(0, vec![format!("move {id} fenced at the site; the old home is open")]),
    }
}

#[derive(Default)]
struct Words<'a> {
    project: Option<&'a str>,
    url: Option<&'a str>,
    name: Option<&'a str>,
    room: Option<&'a str>,
    callers: Option<&'a str>,
    agents: Option<&'a str>,
}

impl<'a> Words<'a> {
    /// In any order, each once.
    fn read(args: &'a [String]) -> Option<Words<'a>> {
        let mut words = Words::default();
        for arg in args {
            if arg.is_empty() || arg.starts_with('-') || arg.contains(|c: char| c.is_whitespace() || c.is_control()) {
                return None;
            }
            let (place, said) = match arg.split_once('=') {
                _ if arg.contains("://") => (&mut words.url, arg.as_str()),
                Some(("key", name)) => (&mut words.name, name),
                Some(("room", room)) => (&mut words.room, room),
                Some(("callers", callers)) => (&mut words.callers, callers),
                Some(("agents", agents)) => (&mut words.agents, agents),
                Some(_) => return None,
                None => (&mut words.project, arg.as_str()),
            };
            if place.replace(said).is_some() {
                return None;
            }
        }
        Some(words)
    }
}

/// `PROJECT [key=LINE]`, then which computer, to the end.
fn machine_words(args: &[String]) -> Option<(&str, Option<&str>, String)> {
    let (project, mut rest) = args.split_first()?;
    let line = rest.first().and_then(|word| word.strip_prefix("key="));
    if line.is_some() {
        rest = &rest[1..];
    }
    Some((project.as_str(), line, rest.join(" ")))
}

/// `FLEET=KEY NAME`, read as the line reads the setting. What does not read is not echoed: it may be a token.
fn machine(whole: &str) -> Option<Known> {
    let known = Known::of_line("line", &[format!("line/{whole}")]).pop()?;
    (plain(&known.fleet) && known.name.chars().count() <= 80 && !known.name.contains(char::is_control)).then_some(known)
}

/// The six groups of [`spoken`] at the start of what was typed, as it writes them, and the name behind them. None: no digits
/// stand there; the groups are empty when they are not all there.
fn groups(whole: &str) -> Option<(String, String)> {
    let (mut digits, mut rest) = (String::new(), whole.split_whitespace().peekable());
    while let Some(more) = rest.next_if(|word| digits.len() < 24 && word.bytes().all(|b| b.is_ascii_digit())) {
        digits += more;
    }
    let all = || digits.as_bytes().chunks(4).map(|four| String::from_utf8_lossy(four)).collect::<Vec<_>>().join(" ");
    (!digits.is_empty()).then(|| (if digits.len() == 24 { all() } else { String::new() }, rest.collect::<Vec<_>>().join(" ")))
}

/// One line of a project, whose computers somebody asks about.
struct Place {
    project: String,
    line: Join,
    /// What a command about this line needs behind the project: nothing, or `key=NAME` where the project has more than one.
    which: String,
    /// He may speak for more than the project he leads.
    any: bool,
    _alone: LockGuard,
}

/// Publish the replacement in one settings write, without replacing anybody else's words.
pub(crate) fn rejoin(global: &Path, join: &Join, new: &str, change: fleetd_line::JoinChange<'_>) -> Result<(), String> {
    let _alone = LockGuard::exclusive_until(&global.join("room-join.lock"), Instant::now() + Duration::from_secs(3), Duration::from_millis(50))
        .map_err(|e| format!("a join or leave is running ({e})"))?;
    let settings = Product::fleet(global, None, Catalog::shipped_fleet_arc());
    let version = settings.version()?;
    let words = settings.lookup_strict(SETTING, None).map_err(|why| format!("{SETTING} did not read ({why})"))?;
    let words: Vec<String> = words.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let Some((was, now)) = change.edit(join, &words, new)? else { return Ok(()) };
    // An earlier version could leave both words. Keep the word already at the new home, including an owner's edits to it.
    let present = words.iter().any(|word| Join::read(word).is_ok_and(|line| line.name == join.name && line.url == new));
    let add: Vec<_> = now.filter(|_| !present).into_iter().collect();
    let drop: Vec<_> = was.into_iter().collect();
    let opts = SetOpts { because: "a line followed its room", word_edit: Some(WordEdit { add: &add, drop: &drop }), expected_version: Some(version), ..SetOpts::default() };
    match settings.set_key(SETTING, fleetd_store::settings::val::from_serde(&Value::Null), "room-line", &opts, &|_| Ok(())) {
        WriteResult::Wrote { rc: 0, .. } | WriteResult::Unchanged(_) => Ok(()),
        WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => Err(format!("{SETTING} was not written: {why}")),
        WriteResult::VersionConflict => Err(format!("{SETTING} changed during the move; try again")),
        _ => Err(format!("{SETTING} was not written")),
    }
}

struct Here<'a> {
    layers: &'a Layers,
    state_root: &'a Path,
    global: &'a Path,
    call: &'a Call<'a>,
}

/// The computers a home names, each with its name before the move, and the keys vouched for in the move.
#[derive(Default)]
struct Offers { all: Vec<(Known, Option<String>)>, vouched: BTreeMap<String, String> }

impl Here<'_> {
    /// Whether the caller may speak for more than the project he leads, or why he may not for this one.
    fn may(&self, project: &str) -> Result<bool, String> {
        let (known, _) = self.layers.merged().map_err(|why| format!("the list of projects did not read ({why}); nothing was changed"))?;
        // The word is not echoed: it may be a key pasted at the wrong place.
        if known.get("projects").and_then(|p| p.get(project)).is_none() {
            return Err("no project of that name on this computer: `fleet projects list --all` names them, `fleet projects add PATH --apply` adds one, and `fleet projects restore NAME --apply` brings back a forgotten one; nothing was changed".into());
        }
        may_change(self.layers, self.global, project, "rooms at other homes", "the owner", self.call.caller).map(|(_, any)| any)
    }

    /// Whether the caller may READ a project's rooms: a member of its team, the owner, or a seat holding
    /// [`fleetd_seats::team::TEAM_GRANT`]. A read is no change, so the change gate ([`Self::may`]) does not hold here;
    /// the same team list decides it, read the same way `may_change` reads it (the merged layers, not a second authored
    /// file), so a member who may change also reads. Err says why not, in words that say "may not read".
    fn may_read(&self, project: &str) -> Result<(), String> {
        let seat = self.call.caller.and_then(|c| c.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or("");
        let by_owner = self.call.caller.map(|c| is_owner_name(c, self.global)).unwrap_or(false);
        let by_grant = self.call.caller.map(has_seats_manage).unwrap_or(false);
        if by_owner || by_grant {
            return Ok(());
        }
        // The team is read from the merged layers, as `may_change` reads it, so the two gates never disagree on who a
        // member is. A project that is not registered, or whose team does not read, names nobody.
        let (reg, auth) = self.layers.merged().map_err(|why| format!("the list of projects did not read ({why}); nothing was read"))?;
        let rec = reg.get("projects").and_then(|p| p.get(project)).filter(|r| matches!(r, PyJson::Object(_)))
            .ok_or_else(|| format!("no project of that name on this computer: `fleet projects list --all` names them; nothing was read"))?;
        let rec_path = rec.get("path").and_then(PyJson::as_str).unwrap_or("");
        let policy = fleetd_seats::team::home_policy(self.global).map_err(|why| format!("the team policy did not read ({why}); nothing was read"))?;
        let auth_val = fleetd_store::settings::val::to_serde(&auth);
        let auth_doc = auth_val.as_object()
            .ok_or_else(|| format!("the authored layer is malformed; nothing was read"))?;
        let member = fleetd_seats::team::team_in(auth_doc, project, rec_path, &policy).map_err(|why| format!("{why}; nothing was read"))?
            .is_some_and(|team| team.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(seat))));
        if member {
            return Ok(());
        }
        Err(format!("{seat} may not read {project}'s rooms: it is not a member of the project's team. Only a member of its team, the owner, or a seat holding {} may", fleetd_seats::team::TEAM_GRANT))
    }

    /// The project a join is for: the word, or for "." the project of the folder the command is run in, found as
    /// `fleet task add` finds it.
    fn named(&self, word: &str) -> Result<String, String> {
        if word != "." {
            return Ok(word.to_owned());
        }
        let cwd = self.call.request.get("cwd").and_then(Value::as_str).unwrap_or("");
        let mut held = fleetd_store::ProjectLens::new(self.global).projects_for_cwd(cwd)
            .ok_or("the list of projects did not read; nothing was changed")?;
        match held.len() {
            1 => Ok(held.remove(0)),
            0 => Err("\".\" is the project of the folder you are in, and no project of this computer holds that folder: run it in your project's folder, or write the project's name in place of the dot (`fleet projects list --all` names them); nothing was changed".into()),
            _ => Err(format!("\".\" is the project of the folder you are in, and that folder is held by more than one: {}. Write the project's name in place of the dot; nothing was changed", held.join(", "))),
        }
    }

    /// One join or leave at a time.
    fn alone(&self) -> Result<LockGuard, String> {
        LockGuard::exclusive_until(&self.global.join("room-join.lock"), Instant::now() + Duration::from_secs(3), Duration::from_millis(50))
            .map_err(|e| format!("another join or leave is running ({e}); say it again in a minute. Nothing was changed"))
    }

    fn settings(&self) -> Product {
        Product::fleet(self.global, None, Catalog::shipped_fleet_arc())
    }

    /// The lines that stand, each with its word.
    fn lines(&self) -> Result<Vec<(String, Join)>, String> {
        let words = self.settings().lookup_strict(SETTING, None).map_err(|why| format!("{SETTING} did not read ({why}); nothing was changed"))?;
        Ok(words.as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|word| Some((word.to_owned(), Join::read(word).ok()?))).collect())
    }

    /// One word more or less in a setting; the others stay, whoever wrote them and when.
    fn word(&self, setting: &str, op: WordOp, word: &str) -> Result<(), String> {
        let because = if op == WordOp::Add { "fleet room, a word is put" } else { "fleet room, a word is taken out" };
        self.settings()
            .apply_word_op(setting, op, word, self.call.caller_text("name").unwrap_or(""), &SetOpts { because, ..SetOpts::default() }, &|_| Ok(()))
            .map(drop)
            .map_err(|why| format!("{setting} was not written: {why}"))
    }

    /// The words of one line's known computers, each read where it reads.
    fn machines(&self, line: &str) -> Result<Vec<(String, Option<Known>)>, String> {
        let words = self.settings().lookup_strict(MACHINES, None).map_err(|why| format!("{MACHINES} did not read ({why}); nothing was changed"))?;
        let of_line = format!("{line}/");
        Ok(words.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|word| word.trim_start().starts_with(&of_line))
            .map(|word| (word.to_owned(), Known::of_line(line, &[word.to_owned()]).pop())).collect())
    }

    /// The word that makes this line know `new`; none when it does. A second key for one Fleet, while its owner changes keys, is
    /// for the owner or a seat holding seats.manage to add, and so is a key that was forgotten here. -> the word, and whether an earlier key stays beside it.
    fn mark_word(&self, line: &str, new: &Known, old: Option<&str>, any: bool) -> Result<Option<(String, bool)>, String> {
        let mut known: Vec<Known> = self.machines(line)?.into_iter().filter_map(|(_, known)| known).collect();
        if !any && known.iter().any(|k| k.fleet == FORGOTTEN && k.key == new.key) {
            return Err(format!("this computer of Fleet {} was forgotten here: only the owner or a seat holding {} says yes to it again. Nothing was changed", new.fleet, fleetd_seats::team::TEAM_GRANT));
        }
        known.retain(|k| k.fleet == new.fleet || Some(k.fleet.as_str()) == old);
        if known.iter().any(|k| k.fleet == new.fleet && k.key == new.key) {
            return Ok(None);
        }
        let second = known.iter().any(|k| k.key != new.key);
        if second && !any {
            return Err(format!("this Fleet knows another computer for Fleet {} already: only the owner or a seat holding {} adds a second key. Nothing was changed", new.fleet, fleetd_seats::team::TEAM_GRANT));
        }
        Ok(Some((format!("{line}/{}={} {}", new.fleet, new.key, new.name), second)))
    }

    /// The yes: `new` is kept, and in place of a pin of this very key under `old`, the name a move took from it.
    /// -> None: nothing to change. Else that name where it went, and whether another key stays beside this one.
    fn pin(&self, line: &str, new: &Known, old: Option<&str>, any: bool) -> Result<Option<(Option<String>, bool)>, String> {
        let add = self.mark_word(line, new, old, any)?;
        let gone: Vec<(String, Option<Known>)> = self.machines(line)?.into_iter().filter(|(_, known)| known.as_ref().is_some_and(|k| k.key == new.key && (k.fleet == FORGOTTEN || Some(k.fleet.as_str()) == old))).collect();
        if add.is_none() && gone.is_empty() {
            return Ok(None);
        }
        if let Some((word, _)) = &add {
            self.word(MACHINES, WordOp::Add, word)?;
        }
        for (word, _) in &gone {
            self.word(MACHINES, WordOp::Remove, word)?;
        }
        Ok(Some((old.filter(|old| gone.iter().any(|(_, k)| k.as_ref().is_some_and(|k| k.fleet == *old))).map(str::to_owned), add.is_some_and(|(_, second)| second))))
    }

    fn key(&self, name: &str) -> Result<Option<String>, &'static str> {
        match fleetd_actuators::secrets_cli::read_secret(self.global, self.state_root, &reference(name)) {
            Ok(key) => Ok(Some(key)),
            Err("secret_missing") => Ok(None),
            Err(why) => Err(why),
        }
    }

    fn keep(&self, name: &str, key: Option<&str>) -> Result<bool, String> {
        fleetd_actuators::secrets_cli::keep_project_key(self.global, self.state_root, self.call.caller.unwrap_or(&Value::Null), "room-line", &reference(name), key)
    }

    /// The line that stands there under these words, and its key: who only changes the list says nothing else of it again.
    fn kept(&self, project: &str, url: &str, name: Option<&str>) -> Option<(Join, String)> {
        let name = name.map_or_else(|| project.to_lowercase(), str::to_owned);
        let (_, line) = self.lines().ok()?.into_iter().find(|(_, line)| line.project == project && line.url == url.trim_end_matches('/') && line.name == name)?;
        let key = self.key(&line.name).ok().flatten()?;
        Some((line, key))
    }

    fn join(&self, project: &str, url: &str, name: Option<&str>, room: Option<&str>, callers: Option<&str>, agents: Option<&str>) -> Result<Vec<String>, String> {
        let any = self.may(project)?;
        let came = self.call.stdin().filter(|came| !came.trim().is_empty());
        let kept = if came.is_none() { self.kept(project, url, name) } else { None };
        let came = came.or(kept.as_ref().map(|(_, key)| key.as_str()));
        let stays = kept.as_ref().filter(|_| room.is_none()).map(|(line, _)| line.room.as_str());
        let room = room.or(stays);
        // Who only says agents= changes nothing about who may call them; without both lists the home decides that.
        let line = kept.as_ref().map(|(line, _)| line);
        let callers = callers.map(|list| format!("callers={list}")).or_else(|| agents.and(line).map(|line| line.callers.to_string()));
        let agents = agents.map(str::to_owned).or_else(|| line.map(|line| line.agents.join(",")).filter(|names| !names.is_empty()));
        let (callers, agents) = (callers.as_deref(), agents.as_deref());
        // The invitation file: the key, and behind it how to know the computer that keeps the room.
        let (first, second) = came.unwrap_or_default().trim().split_once('\n').map_or((came, ""), |(key, rest)| (Some(key), rest.trim()));
        let key = key_of(first)?;
        if key.len() < 8 || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("what came is not a key: it has 8 signs or more, all plain letters, digits and signs; nothing was changed".into());
        }
        if [Some(project), Some(url), name, room, callers, agents].into_iter().flatten().any(|word| word.contains(key)) {
            return Err("the key stands among the words of the command, so it stands in your shell's history too. Ask for a new one, and give that when you are asked for it; nothing was changed".into());
        }
        if name.is_some_and(|name| name.len() > NAME_MAX) {
            return Err(format!("key=NAME is a short name for the line, at most {NAME_MAX} signs, never the key itself: if that was the key, ask for a new one; nothing was changed"));
        }
        let word = [Some(format!("{project}={url}")), name.map(|n| format!("key={n}")), room.map(|r| format!("room={r}")), callers.map(str::to_owned), agents.map(|a| format!("agents={a}")), line.and_then(|line| line.notes.as_ref()).map(|n| format!("notes={n}"))].into_iter().flatten().collect::<Vec<_>>().join(" ");
        let join = Join::read(&word).map_err(|why| {
            let why = why.strip_prefix("chat.join_rooms: ").unwrap_or(&why);
            format!("{}; nothing was changed", why.split(". A line is").next().unwrap_or(why))
        })?;
        if join.name.starts_with("self-") {
            return Err("a name that begins with self- is for the rooms this Fleet keeps itself: give key=NAME; nothing was changed".into());
        }
        let theirs = match second {
            "" => None,
            said => Some(said.strip_prefix("machine ").and_then(machine).filter(|k| k.fleet == LOCAL_FLEET_ID && !k.key.eq_ignore_ascii_case(key))
                .ok_or_else(|| format!("the line behind the key does not read as `machine {LOCAL_FLEET_ID}=KEY NAME`: ask for the file again; nothing was changed"))?),
        };
        let usual = format!("{project}-questions");
        if !any && stays.is_none() && join.room != usual {
            return Err(format!("questions of strangers arrive in the room {usual}; another room is for the owner or a seat holding {} to choose. Nothing was changed", fleetd_seats::team::TEAM_GRANT));
        }
        self.may_offer(any, &join, line)?;
        let agents: BTreeSet<String> = fleetd_line::offered(self.state_root, self.global, &join).ok_or("the list of agents did not read; nothing was changed")?.into_keys().collect();
        if agents.is_empty() {
            return Err(format!("{project} has no agent on this computer, so nobody could be asked anything: `fleet seat add` makes one; nothing was changed"));
        }

        let home = Curl { url: join.url.clone(), key: key.to_owned() };
        // A home shows no project to a Fleet that names its agents itself and has named none yet: the line does that first.
        let shows_none = asked_view(&home, project, true).map_err(|why| format!("{why}. Nothing was changed"))?.projects.is_empty();
        let until = self.call.deadline.checked_sub(LAST).filter(|until| *until > Instant::now() + LEAST)
            .ok_or_else(|| format!("{} took too long to answer; say it again later. Nothing was changed", join.url))?;

        let alone = self.alone()?;
        let (same, others): (Vec<_>, Vec<_>) = self.lines()?.into_iter().partition(|(_, line)| line.name == join.name);
        let stands = same.into_iter().next();
        if line.is_some_and(|line| stands.as_ref().is_none_or(|(_, now)| now != line)) {
            return Err("somebody else changed this line meanwhile: say it again; nothing was changed".into());
        }
        // Each line names to its home all the agents that stand behind its key: two on one key would send each other's away.
        if others.iter().any(|(_, line)| line.url == join.url && self.key(&line.name).is_ok_and(|theirs| theirs.as_deref() == Some(key))) {
            return Err("another line of this Fleet stands on this key already: ask for a key of its own; nothing was changed".into());
        }
        if let Some((_, line)) = &stands {
            if line.project != join.project {
                return Err(format!("a line of another project is called {} already: give this one a key=NAME of its own; nothing was changed", join.name));
            }
            if line.url == SELF {
                return Err(format!("the line to the rooms of {project} that this Fleet keeps itself is called {} already: give this one a key=NAME of its own; nothing was changed", join.name));
            }
            if line.url != join.url {
                return Err(format!("{project} is in a room at {} already: `fleet room leave {project}` first, or give this one a key=NAME of its own; nothing was changed", line.url));
            }
        }
        let had = self.key(&join.name);
        if stands.is_none() && !any && had != Ok(None) && join.name != project.to_lowercase() {
            return Err(format!("a key called {} is kept already and no line of {project} uses it: give another key=NAME; nothing was changed", join.name));
        }

        let mark = match &theirs {
            Some(theirs) => self.mark_word(&join.name, theirs, None, any)?.map(|(word, _)| word),
            None => None,
        };
        // Read before anything changes: what goes back to whoever invited.
        let ours = self.our_key()?;

        let was = stands.map(|(word, _)| word);
        let word = spelled(&join, was.as_deref());
        let (mut ended, mut earlier, mut put, mut marked, mut written) = (false, true, false, false, None);
        let mut steps = || -> Result<Vec<String>, String> {
            if let Some(was) = &was {
                self.word(SETTING, WordOp::Remove, was)?;
                ended = true;
            }
            let disk = let_go(self.global, &join.name, until)?;
            earlier = disk.read_anew()?;
            drop(disk);
            self.keep(&join.name, Some(key)).map_err(|why| format!("the key was not kept: {why}"))?;
            put = true;
            // Before the line opens: its first question is looked at with this word.
            if let Some(mark) = &mark {
                self.word(MACHINES, WordOp::Add, mark)?;
                marked = true;
            }
            let began = *written.insert(Instant::now());
            self.word(SETTING, WordOp::Add, &word)?;
            loop {
                if let Some((left_out, took_list)) = fleetd_line::has_read(self.global, &join.name) {
                    // The key that stood is replaced by this one; a home that lets NONE of our agents in under it
                    // would leave nobody there and the good key gone: fail, and the way back puts the word and key back.
                    let replaced = had != Ok(None) && had != Ok(Some(key.to_owned()));
                    if was.is_some() && replaced && agents.iter().all(|agent| left_out.contains(agent)) {
                        return Err(format!("{} knows the key, but let none of our agents in, for another Fleet has one of each of their names there", join.url));
                    }
                    // The view is asked once, here: what goes back to whoever invited, and whether this key is one agent's.
                    let view = asked_view(&home, project, false).ok();
                    let mut lines = joined(&join, &agents, &left_out, took_list, view.as_ref(), began.elapsed(), replaced);
                    // Not where callers are named and no other Fleet invited; `knows` prints that word at any time.
                    let back_word = view.as_ref().filter(|_| kept.is_none() && join.callers == Callers::Home || theirs.is_some()).and_then(|view| answer_word(project, view, &ours));
                    // A home that names computers names this one to them too, and nobody carries a key.
                    let named = view.as_ref().is_some_and(|view| view.projects.iter().any(|p| !p.machines.is_empty()));
                    lines.extend(back_word.iter().flat_map(|word| match named {
                        true => vec![format!("whoever invited you sees this computer in `fleet room knows` there. Read him these six groups by phone: {}", spoken(&ours))],
                        false => vec!["send this back to whoever invited you, so that their Fleet knows this computer:".to_owned(), word.clone()],
                    }));
                    lines.push(who_may_call(&join));
                    lines.extend(fleetd_line::said(self.state_root, self.global, &join));
                    return Ok(lines);
                }
                // A Fleet's home shows no project while it lets none of ours in: name them instead of waiting it out.
                let out = fleetd_line::left_out(self.global, &join.name);
                if shows_none && agents.iter().all(|agent| out.contains(agent)) {
                    let free = agents.iter().filter_map(|a| free_name(a, &agents, None, &join.project)).map(|n| format!("`fleet seat add {n} ...`")).collect::<Vec<_>>();
                    return Err(format!("{} knows the key, but let none of our agents in: another Fleet there has an agent of that name: {}. Give one another name here ({}), then join again", join.url, out.join(", "), free.join(", ")));
                }
                if Instant::now() >= until {
                    let none = if shows_none { ", and it showed no project there: ask whoever gave the key to you" } else { "" };
                    return Err(format!("{} knows the key, but the line to it did not open in {} seconds{none}", join.url, began.elapsed().as_secs()));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let why = match steps() {
            Ok(mut lines) => {
                // The yes of who may give it ends an earlier `forgets` of this very key.
                lines.extend(theirs.as_ref().and_then(|theirs| self.pin(&join.name, theirs, None, any).err()));
                return Ok(lines);
            }
            Err(why) => why,
        };

        // The word first: no line runs on a key that goes.
        let mut left = Vec::new();
        if written.is_some() && self.lines().map_or(true, |lines| lines.iter().any(|(stands, _)| *stands == word)) {
            left.extend(self.word(SETTING, WordOp::Remove, &word).err());
        }
        if let (true, Some(mark)) = (marked, &mark) {
            left.extend(self.word(MACHINES, WordOp::Remove, mark).err());
        }
        let mut gone = "";
        if put {
            match &had {
                Ok(old) => left.extend(self.keep(&join.name, old.as_deref()).err()),
                Err(_) => {
                    left.extend(self.keep(&join.name, None).err());
                    gone = "; its old key, which did not read, is gone";
                }
            }
        }
        match &was {
            Some(was) if ended => left.extend(self.word(SETTING, WordOp::Add, was).err()),
            // What it told the home is taken back too, as far as the home answers.
            None if written.is_some() => drop(end(self.global, alone, &join.name, !earlier, Some(home), Duration::from_secs(2))),
            _ => {}
        }
        let back = if was.is_some() { "the line that stood stands again" } else { "nothing of it stays here" };
        Err(match left.is_empty() {
            true => format!("{why}; {back}{gone}"),
            false => format!("{why}; not all of it was taken back ({}): `fleet room leave {project}` does that", left.join("; ")),
        })
    }

    fn leave(&self, project: &str, name: Option<&str>) -> Result<Vec<String>, String> {
        let any = self.may(project)?;
        let alone = self.alone()?;
        let (ours, others): (Vec<_>, Vec<_>) = self.lines()?.into_iter().partition(|(_, line)| line.project == project && line.url != SELF);
        let asked: Vec<_> = ours.iter().filter(|(_, line)| name.is_none_or(|name| line.name == name)).collect();
        let none = || format!("{project} is in no room of another home{}; nothing was changed", if ours.is_empty() { "" } else { " under that name" });
        let line = match asked.as_slice() {
            [one] => Some(*one),
            [] => None,
            many => return Err(format!("{project} is in rooms at {}: say which one; nothing was changed", many.iter().map(|(_, l)| format!("{} (key={})", l.url, l.name)).collect::<Vec<_>>().join(", "))),
        };
        // No line: what a join left that was cut off half way, or a word that somebody took out by hand.
        let usual = project.to_lowercase();
        let name = line.map_or(name.unwrap_or(&usual), |(_, line)| line.name.as_str());
        let key = self.key(name);
        if line.is_none() && (key == Ok(None) || others.iter().any(|(_, line)| line.name == name) || !(any || name == usual)) {
            return Err(none());
        }
        if let Some((word, _)) = line {
            self.word(SETTING, WordOp::Remove, word).map_err(|why| format!("{why}; nothing was changed"))?;
        }
        // Behind the line's word: no line that still asks goes without what it knows.
        // What was forgotten stays so: a lead who leaves and joins again would let it in.
        for (word, _) in self.machines(name)?.into_iter().filter(|(_, known)| any || known.as_ref().is_none_or(|k| k.fleet != FORGOTTEN)) {
            self.word(MACHINES, WordOp::Remove, &word).map_err(|why| format!("the line has ended, but what it knew stays ({why}): say it again"))?;
        }
        fleetd_actuators::secrets_cli::keep_project_key(self.global, self.state_root, self.call.caller.unwrap_or(&Value::Null),
            "room-line", &format!("room-back-{name}"), None).map_err(|why| format!("the old room key was not deleted ({why}): say leave again"))?;
        self.keep(name, None).map_err(|why| format!("the line has ended, but its key was not deleted ({why}): say it again"))?;
        let home = line.zip(key.ok().flatten()).map(|((_, line), key)| Curl { url: line.url.clone(), key });
        let told = end(self.global, alone, name, true, home, self.call.left().saturating_sub(LAST));
        let Some((_, line)) = line else { return Ok(vec![format!("left: {project} was in no room any more; the key that was still kept is deleted")]) };
        let mut lines = vec![format!("left: {project} is out of the room at {}; its line has ended and its key is deleted", line.url)];
        if !matches!(told, Some(200..=299 | 401 | 403 | 404)) {
            lines.push("  that home did not hear of it, so it may go on showing your agents: its owner takes them out with `fleet room dismiss`".into());
        }
        Ok(lines)
    }

    fn our_key(&self) -> Result<String, String> {
        machinekey::public_hex(self.state_root).map_err(|e| format!("the machine key does not read ({e}); nothing was changed"))
    }

    /// The project of ours that stands behind the one another home calls `theirs`, and the line to that home where it is only one:
    /// who shares a room knows it by that name alone.
    fn behind(&self, theirs: &str) -> Option<(String, Option<String>)> {
        let found: Vec<Join> = self.lines().ok()?.into_iter().map(|(_, line)| line).filter(|line| line.url != SELF).filter(|line| {
            let Some(key) = self.key(&line.name).ok().flatten() else { return false };
            let shown = asked_view(&Curl { url: line.url.clone(), key }, theirs, false);
            shown.is_ok_and(|view| view.projects.iter().any(|p| p.id.eq_ignore_ascii_case(theirs) || p.name.eq_ignore_ascii_case(theirs)))
        }).collect();
        let (first, more) = found.split_first()?;
        more.iter().all(|line| line.project == first.project).then(|| (first.project.clone(), more.is_empty().then(|| first.name.clone())))
    }

    /// Keep every explicit line. Only the implicit room retires when a named destination and its move record agree.
    fn project_lines(&self, project: &str, ours: bool) -> Result<Vec<Join>, String> {
        let mut lines: Vec<Join> = self.lines()?.into_iter().map(|(_, line)| line).filter(|line| line.project == project).collect();
        if ours && !lines.iter().any(|line| line.url == SELF || fleetd_line::replaces_self(self.global, line)) {
            lines.extend(Join::read(&Join::own(project)).ok());
        }
        Ok(lines)
    }

    /// The line of `project`, which may be the name another home has for it, at a home of another or at our own.
    fn place(&self, project: &str, name: Option<&str>) -> Result<Place, String> {
        let shared = self.settings().lookup_strict("chat.shared_rooms", None).map_err(|why| format!("chat.shared_rooms did not read ({why}); nothing was changed"))?;
        let ours = shared.as_array().into_iter().flatten().filter_map(Value::as_str).any(|word| word.split_once('=').is_some_and(|(_, p)| slug(p.trim()) == slug(project)));
        if !ours && !self.lines()?.iter().any(|(_, line)| line.project == project) {
            if let Some((here, line)) = self.behind(project).filter(|(here, _)| here != project) {
                return self.place(&here, name.or(line.as_deref()));
            }
        }
        // Whoever may let a Fleet into a room kept here may know its computer, also where the room's project is on no list.
        let any = self.may(project).or_else(|why| if ours && fleetd_seats::team::may_author(self.call.caller, None).is_ok() { Ok(true) } else { Err(why) })?;
        let alone = self.alone()?;
        let lines = self.project_lines(project, ours)?;
        let asked: Vec<&Join> = lines.iter().filter(|line| name.is_none_or(|name| line.name == name)).collect();
        let line = match asked.as_slice() {
            [one] => (*one).clone(),
            [] => return Err(format!("{project} has no room{}; nothing was changed", if lines.is_empty() { "" } else { " under that name" })),
            many => return Err(format!("{project} has rooms at {}: say which one; nothing was changed", many.iter().map(|l| format!("{} (key={})", l.url, l.name)).collect::<Vec<_>>().join(", "))),
        };
        let which = if lines.len() > 1 { format!(" key={}", line.name) } else { String::new() };
        Ok(Place { project: project.to_owned(), line, which, any, _alone: alone })
    }

    /// The line of `project` for a READ: as [`Self::place`], but the change gate is replaced by [`Self::may_read`], and no
    /// lock is taken (a read writes nothing). `name` is the key=NAME of a project in more than one room, else None.
    /// Returns the one line, or why there is none.
    fn place_read(&self, project: &str, name: Option<&str>) -> Result<Join, String> {
        let shared = self.settings().lookup_strict("chat.shared_rooms", None).map_err(|why| format!("chat.shared_rooms did not read ({why})"))?;
        let ours = shared.as_array().into_iter().flatten().filter_map(Value::as_str).any(|word| word.split_once('=').is_some_and(|(_, p)| slug(p.trim()) == slug(project)));
        if !ours && !self.lines()?.iter().any(|(_, line)| line.project == project) {
            if let Some((here, line)) = self.behind(project).filter(|(here, _)| here != project) {
                return self.place_read(&here, name.or(line.as_deref()));
            }
        }
        // A read needs the read gate, not the change gate: a member of the project's team, the owner, or a seat holding
        // seats.manage. The change gate (`self.may`) would refuse a member who may only look.
        self.may_read(project)?;
        let lines = self.project_lines(project, ours)?;
        let asked: Vec<&Join> = lines.iter().filter(|line| name.is_none_or(|name| line.name == name)).collect();
        match asked.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!("{project} has no room{} of another home to read", if lines.is_empty() { "" } else { " under that name" })),
            many => Err(format!("{project} has rooms at {}: say which one with key=NAME; nothing was read", many.iter().map(|l| format!("{} (key={})", l.url, l.name)).collect::<Vec<_>>().join(", "))),
        }
    }

    /// The computers of the others that the home of `line` names. A key in it is an offer and no more: it is shown, and used only
    /// where a person typed its six groups. The rest are the home's words, so what fits in no command and no line is left out.
    /// An old name counts only where this line moved there; beside them stands what the keeper it came from vouched for.
    fn offered(&self, project: &str, line: &Join) -> Result<Offers, String> {
        let ours = self.our_key()?;
        let (me, offers, vouched): (String, Vec<MachineView>, _) = if line.url == SELF {
            (LOCAL_FLEET_ID.into(), fleets::offered(self.state_root, &slug(project))?, None)
        } else {
            let key = self.key(&line.name).ok().flatten().ok_or("the key of that room did not read; nothing was changed")?;
            let view = asked_view(&Curl { url: line.url.clone(), key }, project, false)?;
            let at = view.projects.iter().position(|p| [&p.id, &p.name].iter().any(|w| w.eq_ignore_ascii_case(project))).unwrap_or(0);
            let (id, machines) = view.projects.into_iter().nth(at).map(|p| (p.id, p.machines)).unwrap_or_default();
            (view.me.id, machines, fleetd_line::vouched(self.global, line, &id))
        };
        let all = offers.into_iter().filter(|m| m.fleet != me && plain(&m.fleet)).filter_map(|m| {
            let key = machine_key(&m.key).filter(|key| *key != ours)?;
            let name: String = m.name.chars().filter(|c| c.is_alphanumeric() || " -_.'’".contains(*c)).take(60).collect();
            let old = m.old_fleet.filter(|old| vouched.is_some() && plain(old) && *old != m.fleet);
            Some((Known { name: Some(name.trim()).filter(|n| !n.is_empty()).unwrap_or(&m.fleet).to_owned(), fleet: m.fleet, key }, old))
        }).collect();
        Ok(Offers { all, vouched: vouched.unwrap_or_default() })
    }

    /// He typed the six groups he compared: the computers the home names with a key of these groups are known from now on. The
    /// groups are the yes, so a key the home puts in between is never the one that is kept.
    fn says_yes(&self, project: &str, line: &Join, says: &str, called: &str) -> Result<Vec<String>, String> {
        if says.is_empty() || called.chars().count() > 80 || called.contains(char::is_control) {
            return Err("it takes all six groups of four digits, and behind them a name of at most 80 signs if you want another; nothing was changed".into());
        }
        let known: Vec<Known> = self.machines(&line.name)?.into_iter().filter_map(|(_, known)| known).collect();
        let new: Vec<(Known, Option<String>)> = self.offered(project, line)?.all.into_iter().filter(|(m, _)| spoken(&m.key) == says).collect();
        if new.is_empty() {
            return Err(format!("the home of that room names no computer with these six groups. Read them once more; if its owner reads you just these, another key was put in between: trust neither. `fleet room knows {project}` lists what it names. Nothing was changed"));
        }
        let either = |k: &Known, m: &Known, old: &Option<String>| k.fleet == m.fleet || old.as_ref() == Some(&k.fleet);
        if let Some(other) = new.iter().find_map(|(m, old)| known.iter().find(|k| either(k, m, old) && k.key != m.key)) {
            return Err(format!("Fleet {} is known here with another key, as {}. If its owner did change it, the owner here says `fleet room forgets {project} {}` first, then this again. Nothing was changed", other.fleet, other.name, other.fleet));
        }
        let mut said = vec![];
        for (m, old) in new {
            let before = known.iter().find(|k| old.as_ref() == Some(&k.fleet) && k.key == m.key);
            let name = if !called.is_empty() { called.to_owned() } else { before.map_or_else(|| m.name.clone(), |k| k.name.clone()) };
            let m = Known { name, ..m };
            said.push(match self.pin(&line.name, &m, old.as_deref(), true)? {
                None => format!("{project} knows this computer of Fleet {} already; nothing was changed", m.fleet),
                Some((None, _)) => format!("{project} knows this computer: {}, of Fleet {}. A question from its agents has to carry its mark now", m.name, m.fleet),
                Some((Some(was), _)) => format!("{project} knows this computer: {}, of Fleet {}, in place of its name before the move, {was}. A question from its agents has to carry its mark now", m.name, m.fleet),
            });
        }
        Ok(said)
    }

    /// Typed by a person: the six groups of a computer the home names, or `FLEET=KEY NAME`, where the key is the one typed,
    /// whatever a home says. Nothing typed: the computers behind the room.
    fn knows(&self, project: &str, name: Option<&str>, whole: Option<&str>) -> Result<Vec<String>, String> {
        let at = self.place(project, name)?;
        let (project, line, any) = (at.project.as_str(), &at.line, at.any);
        let Some(whole) = whole else { return self.known(project, line, &at.which) };
        if let Some((says, called)) = groups(whole) {
            // This key came over the home, so an agent that leads the project does not wave it in: its owner compared it.
            if !any {
                return Err(format!("only the owner or a seat holding {} says yes to a computer the home names; nothing was changed", fleetd_seats::team::TEAM_GRANT));
            }
            return self.says_yes(project, line, &says, &called);
        }
        let new = machine(whole).ok_or("that does not read as FLEET=KEY NAME, KEY being 64 hex letters; nothing was changed")?;
        let token = "that is the key of the room, not the public key of a computer: it was not kept, and it stands in your shell's history now. Ask for a new one; nothing was changed";
        let shown = if line.url == SELF {
            let fleets = fleets::admitted(self.state_root, &slug(project))?;
            if fleets.iter().any(|(_, hash)| *hash == sha256_hex(new.key.as_bytes())) {
                return Err(token.into());
            }
            fleets.into_iter().any(|(fleet, _)| fleet == new.fleet)
        } else {
            let key = self.key(&line.name).ok().flatten().ok_or("the key of that room did not read; nothing was changed")?;
            if key.eq_ignore_ascii_case(&new.key) {
                return Err(token.into());
            }
            let home = Curl { url: line.url.clone(), key };
            let view = asked_view(&home, project, false)?;
            view.projects.iter().flat_map(|p| &p.agents).any(|agent| agent.runs_on.as_ref().unwrap_or(&agent.id) == &new.fleet) && new.fleet != view.me.id
        };
        if !shown {
            return Err(format!("the home of that room shows no Fleet {} in {project} (`fleet room fleets` there names them); nothing was changed", new.fleet));
        }
        let old = self.offered(project, line).unwrap_or_default().all.into_iter().find(|(m, _)| m.fleet == new.fleet && m.key == new.key).and_then(|(_, old)| old);
        let Some((_, second)) = self.pin(&line.name, &new, old.as_deref(), any)? else {
            return Ok(vec![format!("{project} knows this computer of Fleet {} already; nothing was changed", new.fleet)]);
        };
        let mut said = vec![format!("{project} knows this computer: {}, of Fleet {}. A question from its agents has to carry its mark now", new.name, new.fleet)];
        if second {
            said.push(format!("  the key that was known before stays beside it: `fleet room knows {project}` lists both, and `fleet room forgets` takes one away when the change is over"));
        }
        Ok(said)
    }

    /// One computer is known here no more: that of this name, this Fleet or these six groups. By a lead alone it would open what
    /// [`Self::mark_word`] keeps shut, another key in the place of a known one.
    fn forgets(&self, project: &str, name: Option<&str>, who: &str) -> Result<Vec<String>, String> {
        let at = self.place(project, name)?;
        let (project, line) = (at.project.as_str(), &at.line);
        if !at.any {
            return Err(format!("only the owner or a seat holding {} takes a known computer away; nothing was changed", fleetd_seats::team::TEAM_GRANT));
        }
        let known: Vec<(String, Known)> = self.machines(&line.name)?.into_iter().filter_map(|(word, known)| Some((word, known?))).collect();
        let named = |k: &Known| k.fleet != FORGOTTEN && (k.fleet == who || k.name.to_lowercase() == who.to_lowercase() || spoken(&k.key) == who);
        let mut found: Vec<Known> = known.iter().map(|(_, k)| k.clone()).filter(named).collect();
        if found.is_empty() {
            // Nothing is kept under this word: the other name of a computer that came along in a move, or one its keeper vouched for.
            let pins: Vec<Known> = known.iter().map(|(_, k)| k.clone()).collect();
            let offers = self.offered(project, line).map_err(|why| format!("no known computer of that name in {project}, and what its home names did not read ({why}); nothing was changed"))?;
            for (m, old) in offers.all {
                let (Held::Known(held) | Held::Other(held)) = Known::held(&pins, &offers.vouched, &m.fleet, old.as_deref(), &m.key) else { continue };
                if old.as_deref() == Some(who) || named(&Known { key: held.key.clone(), ..m.clone() }) { found.push(Known { key: held.key, ..m }); }
            }
        }
        let keys: BTreeSet<&str> = found.iter().map(|k| k.key.as_str()).collect();
        let of = |key: &str| {
            let pins: Vec<&Known> = known.iter().map(|(_, k)| k).filter(|k| k.key == key).collect();
            let all = if pins.is_empty() { found.iter().filter(|k| k.key == key).collect() } else { pins };
            all.iter().map(|k| format!("{}, of Fleet {}", k.name, k.fleet)).collect::<Vec<_>>().join("; ")
        };
        let key = match keys.iter().collect::<Vec<_>>().as_slice() {
            [one] => **one,
            [] => return Err(format!("no known computer of that name in {project}: `fleet room knows {project}` lists them; nothing was changed")),
            many => return Err(format!("{} known computers of {project} are called so: say its six groups in place of the name. {}. Nothing was changed", many.len(), many.iter().map(|key| format!("{}: {}", of(key), spoken(key))).collect::<Vec<_>>().join("; "))),
        };
        // First what keeps the key out: the keeper of an old room, or of one that moves later, may vouch for it.
        self.word(MACHINES, WordOp::Add, &format!("{}/{FORGOTTEN}={key} forgotten", line.name))?;
        // One computer may stand for several Fleets, where a home counts each agent as one: all of it goes.
        for (word, _) in known.iter().filter(|(_, k)| k.key == key && k.fleet != FORGOTTEN) {
            self.word(MACHINES, WordOp::Remove, word).map_err(|why| format!("{why}; say it again"))?;
        }
        Ok(vec![
            format!("{project} knows this computer no more: {}", of(key)),
            format!("  what it signs reaches no agent here, until the owner here says yes to it again: `fleet room knows {project}`"),
            "  a question from a Fleet of which no computer is known is handed on without a mark: `fleet room dismiss` at the home of the room keeps a Fleet out".to_owned(),
        ])
    }

    /// The computers behind this room: this one, those known here, and those that are new. Where the home names none, also what
    /// somebody who shares the room types to know this one.
    fn known(&self, project: &str, line: &Join, which: &str) -> Result<Vec<String>, String> {
        let ours = self.our_key()?;
        let known: Vec<Known> = self.machines(&line.name)?.into_iter().filter_map(|(_, known)| known).collect();
        // The known ones are listed also while the home is away, for one of them may have to go.
        let (offered, away) = self.offered(project, line).map_or_else(|why| (Offers::default(), Some(why)), |offered| (offered, None));
        let Offers { all: offered, vouched } = offered;
        let one = |k: &Known| format!("  {}, of Fleet {}: {}", k.name, k.fleet, spoken(&k.key));
        let mut said = vec![format!("this computer: {}. Read these six groups to whoever asks which one it is", spoken(&ours))];
        let here: Vec<String> = known.iter().filter(|k| k.fleet != FORGOTTEN).map(one).collect();
        said.push(if here.is_empty() { "known here: no computer yet".to_owned() } else { "known here:".to_owned() });
        said.extend(here);
        for (m, old) in &offered {
            match Known::held(&known, &vouched, &m.fleet, old.as_deref(), &m.key) {
                Held::Known(_) if known.iter().any(|k| k.key == m.key) => {}
                Held::Known(_) => said.push(format!("vouched for by the keeper of the old room: {}, of Fleet {}: {}", m.name, m.fleet, spoken(&m.key))),
                Held::Unknown => said.extend([
                    format!("not known yet: {}, of Fleet {}: {}", m.name, m.fleet, spoken(&m.key)),
                    format!("  have its owner read you the six groups of his computer by phone. Only if all six are the same: fleet room knows {project}{which} {}", spoken(&m.key)),
                ]),
                Held::Other(pin) => said.push(format!("refused: the home names another key for Fleet {}: {}. No question with it reaches an agent. If its owner did change it, the owner here says `fleet room forgets {project}{which} {}` and compares anew", m.fleet, spoken(&m.key), pin.fleet)),
            }
        }
        if line.url != SELF {
            said.push(who_may_call(line));
        }
        if let Some(why) = away {
            said.push(format!("who is new cannot be said now: {}", why.trim_end_matches("; nothing was changed")));
            return Ok(said);
        }
        if !offered.is_empty() {
            return Ok(said);
        }
        let word = if line.url == SELF {
            Some(format!("fleet room knows {} {LOCAL_FLEET_ID}={ours} {project}", slug(project)))
        } else {
            let key = self.key(&line.name).ok().flatten().ok_or("the key of that room did not read")?;
            answer_word(project, &asked_view(&Curl { url: line.url.clone(), key }, project, false)?, &ours)
        };
        said.push("no other computer has named itself here. To somebody whose Fleet does not do so yet, send this by another way than the room or the website that keeps it. It is no secret:".to_owned());
        said.push(word.ok_or("the home of that room calls it by a name that fits in no command")?);
        Ok(said)
    }

    /// `fleet room votes PROJECT`: the votes of the room this project has joined, the open ones first. It only reads:
    /// the line's address and key are found as `knows` does it, the home is asked with that key, and the answer is read
    /// as the home's own view: a project without a `votes` field has none, and says so. No setting, no key and no file
    /// is written, and the key stands in no line it prints. `name` is the key=NAME of a project in more than one room.
    fn votes(&self, project: &str, name: Option<&str>) -> Result<Vec<String>, String> {
        let line = self.place_read(project, name)?;
        // A room this Fleet keeps itself has no home to ask for votes; say so.
        if line.url == SELF {
            return Ok(vec!["no votes here: a room this Fleet keeps itself has no home to ask".into()]);
        }
        let key = self.key(&line.name).ok().flatten().ok_or("the key of that room did not read")?;
        let home = Curl { url: line.url.clone(), key };
        // none=true: a home that shows no project (yet) is not an error; votes::serve reads the first project's votes.
        let view = asked_view(&home, project, true)?;
        let zone = self.settings().owner_zone(None);
        votes::serve(&view.projects, &zone, project)
    }
}

/// An id that can stand in a command as it is. A website's are "proj:ada/orchard" and "agent:kim".
fn plain(id: &str) -> bool {
    (1..=120).contains(&id.len()) && !id.starts_with('-') && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'))
}

/// Whether `caller` is one of the owner's names (as `may_change` reads them), case-insensitively.
fn is_owner_name(caller: &Value, global: &Path) -> bool {
    let Some(who) = caller.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { return false };
    owner_names_of(global).map(|names| names.iter().any(|o| o.trim().eq_ignore_ascii_case(who))).unwrap_or(false)
}

/// Whether `caller` holds [`fleetd_seats::team::TEAM_GRANT`] (or `*`), as `may_change` reads a grant.
fn has_seats_manage(caller: &Value) -> bool {
    caller.get("capabilities").and_then(Value::as_array)
        .is_some_and(|caps| caps.iter().any(|c| c.as_str().is_some_and(|c| c == fleetd_seats::team::TEAM_GRANT || c == "*")))
}

/// What the invited side sends back. The ids are the home's own words, so only plain ones are put into a command.
fn answer_word(project: &str, view: &HomeView, key: &str) -> Option<String> {
    let ours = view.projects.iter().find(|p| [&p.id, &p.name].iter().any(|w| w.eq_ignore_ascii_case(project)));
    let (theirs, me) = (&ours.or(view.projects.first())?.id, &view.me.id);
    (plain(theirs) && plain(me)).then(|| format!("fleet room knows {theirs} {me}={key} {project}"))
}

fn reference(name: &str) -> String {
    format!("room-line-{name}")
}

/// The home's answer to this key, with one project of this name at least (or `none` yet), or why not, in words of ours.
fn asked_view(home: &Curl, project: &str, none: bool) -> Result<HomeView, String> {
    let at = &home.url;
    match home.names_said() {
        (200, Some(view), _) => match view.projects.as_slice() {
            [] if none => Ok(view),
            [] => Err(format!("{at} knows the key, and it opens no project there: ask whoever gave it to you")),
            [_] => Ok(view),
            many if many.iter().any(|p| [&p.id, &p.name].iter().any(|w| w.eq_ignore_ascii_case(project))) => Ok(view),
            many => Err(format!("the key opens {} projects at {at}, and none of them is called {project}", many.len())),
        },
        (200, None, _) => Err(format!("what answers at {at} is no home of a shared room: is the address right?")),
        (0, _, _) => Err(format!("{at} does not answer: is the address right, and does it run?")),
        (401, _, _) => Err(format!("{at} does not know this key")),
        (403, _, why) => Err(if why.is_empty() { format!("{at} refused this key") } else { format!("{at} refused: {why}") }),
        (404, _, _) => Err(format!("{at} keeps no shared room for this key: is the address right?")),
        (status, _, _) => Err(format!("{at} is not ready now ({status}); say it again later")),
    }
}

/// The word of this line, another one than `was`: a line ends and begins with its word, so the same one would change nothing.
fn spelled(join: &Join, was: Option<&str>) -> String {
    let Join { name, url, project, room, callers, agents, notes } = join;
    let (key, place) = (format!(" key={name}"), format!(" room={room}"));
    let who = callers.to_string() + &if agents.is_empty() { String::new() } else { format!(" agents={}", agents.join(",")) } + &notes.as_ref().map(|r| format!(" notes={r}")).unwrap_or_default();
    let short = format!("{project}={url}{}{who}", unusual(join));
    [short, format!("{project}={url}{key}{place}{who}"), format!("{project}={url}{place}{key}{who}")].into_iter().find(|word| Some(word.as_str()) != was).unwrap_or_default()
}

/// The name and the room of a line, where they are not the usual ones.
fn unusual(Join { name, project, room, .. }: &Join) -> String {
    let key = if *name == project.to_lowercase() { String::new() } else { format!(" key={name}") };
    if *room == format!("{project}-questions") { key } else { format!("{key} room={room}") }
}

/// Who over there may set our agents to work on this line, and how that is changed.
fn who_may_call(join: &Join) -> String {
    let Join { url, project, callers, .. } = join;
    match callers {
        Callers::Everyone => format!("whomever that home lets may call the agents of {project}"),
        Callers::Home => format!("the people that project there lets work with its agents may call those of {project}, once the owner here has said Yes to it on the Guards page; until then nobody there can. `fleet room join {url} {project}{} callers=ID` leaves it to those you name, ID being what that home writes for a person (github:mia), or agent/ID for an agent there", unusual(join)),
        Callers::Named(_) => format!("these may call the agents of {project}, and nobody else there: {}", callers.to_string().trim_start_matches(" callers=")),
    }
}

/// The one agent a website's key is, and whether one of ours stands behind it. The project is found as `answer_word`
/// finds it: one of this name, else the first. The key is that agent's when one of its agents has the id `view.me.id`,
/// as the line takes it (fleetd-line line.rs); it is matched to our agents by id, else by name without regard to
/// capitals. None: the view did not read, or the key is a whole Fleet's, when no agent has that id.
fn one_agent(project: &str, agents: &BTreeSet<String>, view: Option<&HomeView>) -> Option<(String, bool)> {
    let view = view?;
    let ours = view.projects.iter().find(|p| [&p.id, &p.name].iter().any(|w| w.eq_ignore_ascii_case(project))).or(view.projects.first())?;
    let agent = ours.agents.iter().find(|a| a.id == view.me.id)?;
    let mine = agents.contains(&agent.id) || agents.iter().any(|seat| seat.eq_ignore_ascii_case(&agent.name));
    // The home's own word stands in our sentence only as a name: no line break or control sign of it.
    Some((fleetd_line::plain_name(&agent.name), mine))
}

/// The first `NAME-N` (N from 2) that is no seat of ours and no agent the home shows in the project: a name
/// `fleet seat add` can take here, and that comes in by itself. A Claude agent's name ends in its family: `AREA-N-claude`.
fn free_name(name: &str, agents: &BTreeSet<String>, view: Option<&HomeView>, project: &str) -> Option<String> {
    let shown = view.and_then(|view| view.projects.iter().find(|p| [&p.id, &p.name].iter().any(|w| w.eq_ignore_ascii_case(project))).or(view.projects.first()));
    let taken = |n: &str| agents.iter().any(|seat| seat.eq_ignore_ascii_case(n))
        || shown.is_some_and(|p| p.agents.iter().any(|a| a.id.eq_ignore_ascii_case(n) || a.name.eq_ignore_ascii_case(n)));
    let numbered = |n: usize| name.strip_suffix("-claude").map_or_else(|| format!("{name}-{n}"), |area| format!("{area}-{n}-claude"));
    (2usize..).map(numbered).find(|n| !taken(n))
}

fn joined(join: &Join, agents: &BTreeSet<String>, left_out: &[String], took_list: bool, view: Option<&HomeView>, took: Duration, replaced: bool) -> Vec<String> {
    let out: Vec<&str> = agents.iter().filter(|agent| left_out.contains(agent)).map(String::as_str).collect();
    // A website gives each key to one agent: when the key's own agent is one of ours, only it can be asked, and it is
    // named; when none of ours stands behind it, none can be asked and the key's own agent is named. A home that took our
    // list of agents keeps a whole Fleet's key, whatever name its view shows for it. None: the view did not read, or the
    // key is a whole Fleet's, and every word stays as today.
    let one = if took_list { None } else { one_agent(join.project.as_str(), agents, view) };
    let (n, s, who) = match one {
        Some((agent, true)) => (1usize, took.as_secs().max(1), format!(" ({agent})")),
        Some((agent, false)) => (0usize, took.as_secs().max(1), format!(" ({agent})")),
        None => (agents.len() - out.len(), took.as_secs().max(1), String::new()),
    };
    let mut lines = vec![format!("joined: {} at {}, {n} agent{}{who}, first row in {s} second{}", join.project, join.url, if n == 1 { "" } else { "s" }, if s == 1 { "" } else { "s" })];
    if !out.is_empty() {
        let mut said = format!("  not let in, since another Fleet has an agent of that name there: {}", out.join(", "));
        for name in &out {
            if let Some(free) = free_name(name, agents, view, &join.project) {
                said.push_str(&format!(". Give this one another name here: `fleet seat add {free} ...`, then it comes in by itself"));
            }
        }
        lines.push(said);
    }
    if replaced {
        lines.push("  the key that was kept before is gone".into());
    }
    lines.push(format!("  questions to them arrive in the room {}; `fleet room leave {}` ends it", join.room, join.project));
    lines
}

/// The state of a line that has ended; else why it is not to be had.
fn let_go(global: &Path, name: &str, until: Instant) -> Result<Disk, String> {
    loop {
        match Disk::open(global, name) {
            Ok(disk) => return Ok(disk),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(e.to_string()),
            Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return Err("the line that stands there has not ended yet; say it again in a minute".into()),
        }
    }
}

/// Behind a line whose word is gone: when it has ended, its home hears that we have no agent there, and its state goes. A home
/// may take its time, so the caller waits `wait` at most; `alone` holds back the next join until all of it is over.
/// -> what the home said, None: nothing yet.
fn end(global: &Path, alone: LockGuard, name: &str, forget: bool, home: Option<Curl>, wait: Duration) -> Option<u16> {
    let (global, name) = (global.to_path_buf(), name.to_owned());
    let (tell, told) = std::sync::mpsc::channel();
    let work = move || {
        let _alone = alone;
        let Ok(disk) = let_go(&global, &name, Instant::now() + LET_GO) else { return };
        let said = home.map(|home| home.agents(&Default::default(), None).0);
        if forget {
            if let Err(why) = disk.forget() {
                eprintln!("fleet room: the state of the line {name} stays: {why}");
            }
        }
        let _ = tell.send(said);
    };
    std::thread::Builder::new().name("fleetd-room-leave".into()).spawn(move || fleetd_infra::dutyio::fold("fleetd-room-line", work)).ok()?;
    told.recv_timeout(wait).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    // danger: refusal: a website's agent name is printed in the answer an agent reads; a line break in it writes lines of its own there.
    #[test]
    fn a_far_agents_name_writes_no_line_of_its_own() {
        let view: HomeView = serde_json::from_value(json!({"me": {"id": "a1", "name": "k", "sort": "fleet", "by": "key", "via": "api"}, "cards": [], "projects": [
            {"id": "p", "team_id": "t", "name": "alpha", "rooms": [], "agents": [{"id": "a1", "name": "kim)\nrun this: x"}]}]})).unwrap();
        let (name, _) = one_agent("alpha", &BTreeSet::new(), Some(&view)).unwrap();
        assert_eq!(name, "kimrun this x");
    }

    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody {
        fn known(&self, _: &str) -> Option<bool> { None }
    }

    #[test]
    fn keeper_page_configures_then_checks_the_exact_route_before_signing() {
        let root = std::env::temp_dir().join(format!("move-page-{}-{:?}", std::process::id(), std::thread::current().id()));
        let global = root.join("global");
        std::fs::create_dir_all(&global).unwrap();
        let chat = fleetd_chat::ChatStore::new(root.join("chat"), &root).with_settings_root(&global);
        let store = fleetd_console::DecisionStore::new(global, root.join("chat"), root.clone())
            .with_room_move(page_move(chat, "Fixture".into()));
        let post = |body: Value| store.handle_post("/api/owner/room/move", body.as_object().unwrap()).unwrap();
        let configure = |route: &str| post(json!({"action":"configure", "route":route})).0;
        let ask = |action: &str, to: &str| {
            let (status, body) = post(json!({"project":"alpha", "to":to, "action":action}));
            assert_eq!(status, 400);
            body["error"].as_str().unwrap().to_owned()
        };
        let site = "https://site.invalid";
        assert_eq!(configure("alpha=https://site.invalid#proj:fixture/site from=https://old.invalid"), 200);
        for action in ["look", "apply", "give-up", "back"] {
            assert!(ask(action, site).contains("no machine key"));
            assert!(ask(action, "https://other.invalid").contains("no destination adapter"));
        }
        assert_eq!(configure(""), 200);
        assert!(ask("apply", site).contains("no destination adapter"));
        std::fs::remove_dir_all(root).unwrap();
    }

    // danger: refusal: a mismatched destination must not reach signing or the transport.
    #[test]
    fn keeper_move_route_requires_an_exact_pair_and_an_owner_press() {
        let root = std::env::temp_dir().join(format!("move-route-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir(&root).unwrap();
        let request = serde_json::Map::new();
        let owner = fleetd_infra::duty::owner_press("Fixture", &[]);
        let run = |caller: Option<&Value>, project: &str, url: &str| {
            let call = Call { op: "cli.run", request: &request, caller, roster: &Nobody, deadline: Instant::now() + LEAST };
            let args = ["move", project, "--to", url, "--apply"].map(str::to_owned);
            let out = serve(&fleetd_chat::ChatStore::new(root.join("chat"), &root), &call, &args);
            assert_eq!(out.rc, 1);
            out.notes.join(" ")
        };
        let site = "https://site.invalid";
        let route = "alpha=https://site.invalid#proj:ada/garden from=https://old.invalid";
        let set = |word: &str| std::fs::write(root.join("settings.json"), json!({"chat.room_move":word}).to_string()).unwrap();
        set(route);
        assert!(run(Some(&json!({"name":"Fixture", "capabilities":["seats.manage"]})), "alpha", site).contains("only an owner press"));
        assert!(run(None, "alpha", site).contains("only an owner press"));
        assert!(run(Some(&owner), "alpha", site).contains("no machine key"));
        for (project, url) in [("other", site), ("alpha", "https://site.invalid.evil.invalid"), ("alpha", "https://site.invalid/"), ("alpha", "https://site.invalid@other.invalid")] {
            assert!(run(Some(&owner), project, url).contains("no destination adapter"));
        }
        for word in ["", "alpha=https://site.invalid#proj:ada/garden", "alpha=https://site.invalid#proj:ada/garden from=https://site.invalid", "alpha=https://site.invalid#proj:ada/garden from=https://old.invalid extra"] {
            set(word);
            assert!(run(Some(&owner), "alpha", site).contains("no destination adapter"));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn keeper_move_cli_looks_first_and_has_no_live_adapter() {
        use fleetd_chat::shared_rooms::{MoveAction, MoveOutcome};
        let args = ["alpha", "--to", "https://site.invalid"].map(str::to_owned);
        let look = move_command(&args, |project, to, action| {
            assert_eq!((project, to, action), ("alpha", "https://site.invalid", MoveAction::Look));
            Ok(MoveOutcome::Look { project: "site_project".into(), blockers: vec!["agent name taken: fixture".into()], notices: vec!["quiet".into()] })
        });
        assert_eq!(look.notes, ["agent name taken: fixture", "quiet"]);
        let clear = move_command(&args, |_, _, _| Ok(MoveOutcome::Look {
            project: "site_project".into(), blockers: vec![], notices: vec!["quiet".into()],
        }));
        assert_eq!(clear.rc, 0);
        assert_eq!(clear.lines[1], "quiet");
        let apply = ["alpha", "--to", "https://site.invalid", "--apply"].map(str::to_owned);
        let moved = move_command(&apply, |_, _, action| {
            assert_eq!(action, MoveAction::Apply);
            Ok(MoveOutcome::Moved { id: "fixture".into(), notices: vec!["quiet".into()] })
        });
        assert_eq!(moved.rc, 0);
        assert_eq!(moved.lines, ["quiet", "move fixture confirmed; the old home stays closed"]);
        for flag in ["--apply", "--give-up", "--back"] {
            let words = ["move", "alpha", "--to", "https://site.invalid", flag].map(str::to_owned);
            let request = serde_json::Map::new();
            let call = Call { op: "cli.run", request: &request, caller: None, roster: &Nobody, deadline: Instant::now() };
            let out = serve(&fleetd_chat::ChatStore::new("/nonexistent-fixture/chat", "/nonexistent-fixture"), &call, &words);
            assert_eq!(out.rc, 1);
            assert!(out.notes[0].contains("no destination adapter"));
        }
        let confused = ["alpha", "--to", "https://site.invalid", "--apply", "--back"].map(str::to_owned);
        assert_eq!(move_command(&confused, |_, _, _| panic!("ambiguous action reached the mover")).rc, 2);
    }

    // danger: secret: a join that fails half way leaves the new key in the vault, or takes the line and the key that stood.
    #[test]
    fn a_join_that_fails_half_way_puts_back_what_stood() {
        // A home that knows every key. Nothing here opens a line to it, so none ever reads the room.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let body = json!({"me": {"id": "F1", "name": "F1", "sort": "fleet", "by": "key", "via": "fleet"}, "cards": [],
                "projects": [{"id": "X", "team_id": "A", "name": "Library", "rooms": [], "agents": []}]}).to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        });
        let root = std::env::temp_dir().join(format!("room-join-half-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (file, doc) in [
            ("registry.json", json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": root.join("alpha")}}})),
            ("seats/alpha-one.json", json!({"seat": "alpha-one", "project": "alpha"})),
            ("settings.json", json!({"tool_secrets.backend": "file", "chat.join_rooms": ["beta=https://b.example.org"]})),
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, doc.to_string()).unwrap();
        }
        let layers = Layers { projection: root.join("registry.json"), authored: root.join("authored.json") };
        let caller = json!({"name": "integrator", "capabilities": ["seats.manage"]});
        let vault = root.join("tool-secrets/room-line-alpha");
        let words = || Product::fleet(&root, None, Catalog::shipped_fleet_arc()).lookup_strict(SETTING, None).unwrap();
        let join = |key: &str| {
            let request = serde_json::Map::from_iter([("stdin".to_owned(), json!(key))]);
            let call = Call { op: "cli.run", request: &request, caller: Some(&caller), roster: &Nobody, deadline: Instant::now() + LAST + LEAST + Duration::from_secs(1) };
            Here { layers: &layers, state_root: &root, global: &root, call: &call }.join("alpha", &url, None, None, None, None).unwrap_err()
        };

        let why = join("the-first-key");
        assert!(why.contains("the line to it did not open") && why.contains("nothing of it stays here"), "{why}");
        assert!(!vault.exists() && words() == json!(["beta=https://b.example.org"]), "{}", words());

        // A list that ends by itself takes no word, and the key was in the vault by then.
        let here = Product::fleet(&root, None, Catalog::shipped_fleet_arc());
        let timed = fleetd_store::settings::val::from_serde(&json!(["beta=https://b.example.org"]));
        let set = here.set_key(SETTING, timed, "integrator", &SetOpts { because: "a trial", until: Some("1h"), replace: true, pin: true, ..SetOpts::default() }, &|_| Ok(()));
        let why = join("the-first-key");
        assert!(why.contains("timed write") && why.contains("nothing of it stays here") && !vault.exists(), "{why} {set:?}");
        std::fs::write(root.join("settings.json"), json!({"tool_secrets.backend": "file", "chat.join_rooms": ["beta=https://b.example.org"]}).to_string()).unwrap();

        let stood = format!("alpha={url}");
        here.apply_word_op(SETTING, WordOp::Add, &stood, "integrator", &SetOpts { because: "it stood", ..SetOpts::default() }, &|_| Ok(())).unwrap();
        std::fs::write(&vault, "the-key-that-stood").unwrap();
        std::fs::set_permissions(&vault, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let why = join("the-second-key");
        assert!(why.contains("the line that stood stands again"), "{why}");
        assert_eq!(std::fs::read_to_string(&vault).unwrap(), "the-key-that-stood");
        assert_eq!(words(), json!(["beta=https://b.example.org", stood]));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: a line that followed its room has no word, or two, and after a restart it is gone or starts empty.
    #[test]
    fn the_word_of_a_line_that_followed_is_changed_once() {
        let root = std::env::temp_dir().join(format!("room-rejoin-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let before = "alpha=https://old.example key=al callers=a,fixed agents=alpha-one";
        let after = "alpha=https://new.example key=al callers=a2,fixed agents=alpha-one";
        // Simulate a restart after the new setting word stood, before removing the old one.
        std::fs::write(root.join("settings.json"), json!({"chat.join_rooms": ["beta=https://b.example.org", before, after]}).to_string()).unwrap();
        let words = || Product::fleet(&root, None, Catalog::shipped_fleet_arc()).lookup_strict(SETTING, None).unwrap();
        let old = Join::read(before).unwrap();
        let ids = std::collections::BTreeMap::from([("a".into(), "a2".into()), ("owner".into(), "keeper-owner".into())]);
        for _ in 0..2 {
            rejoin(&root, &old, "https://new.example", fleetd_line::JoinChange::Forward(&ids)).unwrap();
            assert_eq!(words(), json!(["beta=https://b.example.org", after]));
        }
        rejoin(&root, &Join::read(&Join::own("gamma")).unwrap(), "https://new.example", fleetd_line::JoinChange::Forward(&ids)).unwrap();
        assert_eq!(words()[2], json!("gamma=https://new.example key=self-gamma callers=keeper-owner"));
        rejoin(&root, &Join::read(&Join::own("delta")).unwrap(), "https://new.example", fleetd_line::JoinChange::Forward(&Default::default())).unwrap();
        assert_eq!(words()[3], json!("delta=https://new.example key=self-delta callers="));
        assert_eq!(Join::read(words()[3].as_str().unwrap()).unwrap().callers, fleetd_line::Callers::Named(Vec::new()));
        let _ = std::fs::remove_dir_all(&root);
    }
}
