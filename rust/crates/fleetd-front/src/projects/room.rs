
use super::account::key_of;
use super::*;
use fleetd_chat::fleets::{self, LOCAL_FLEET_ID};
use fleetd_chat::machinekey;
use fleetd_chat::store::slug;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::roommark::Known;
use fleetd_room::wire::HomeView;
use fleetd_line::{Callers, Curl, Disk, Home, Join, SELF};
use fleetd_store::settings::products_write::{SetOpts, WordOp};
use fleetd_store::settings::{catalog::Catalog, products::Product};
use std::time::{Duration, Instant};

const SETTING: &str = "chat.join_rooms";
/// The computers this Fleet knows (`fleetd_infra::roommark`), one word each: `LINE/FLEET=KEY NAME`.
const MACHINES: &str = "chat.room_machines";
const USAGE: &str = "usage: fleet room join HOME-URL PROJECT [callers=ID[,ID]] [key=NAME] [room=ROOM]
       fleet room leave PROJECT [key=NAME]
       fleet room knows PROJECT [key=NAME] [FLEET=KEY NAME]
join makes the agents of PROJECT, a project of this Fleet, members of a room that another Fleet keeps at HOME-URL. You are asked for the key its owner gave you, or it is read from stdin; it is never an argument. Questions to your agents arrive in the room PROJECT-questions here, or in ROOM, and their answers go back by themselves. callers names who there may call your agents, each by the id that home writes for them: callers=github:mia for a person, agent/ID for an agent there, callers=everyone for whomever that home lets. Without it nobody there can: a question of theirs reaches no agent, and the room hears so. To change the list, say join again with the new one; without a key the one that is kept stays, and no question is lost. A project in two homes needs key=NAME for the second: a short name for that line, never the key itself. An invitation file also says how to know the other computer: join reads that too, and without callers= it prints what to send back. knows takes what was sent back: from then on this Fleet knows this computer. Without it, knows prints what to send to somebody else who shares the room, also where a website keeps it, the computers known there, and who may call your agents. leave takes all of it back: the line, the key, the computers known through it, and your agents there. All are for the project's lead, the owner, or a seat holding seats.manage.";

/// A name for a line is short; a key is long.
const NAME_MAX: usize = 32;
/// What is kept back of a call's time to take back what failed and to say so.
const LAST: Duration = Duration::from_secs(5);
/// A line that has less time than this to open is not begun.
const LEAST: Duration = Duration::from_secs(5);
/// How long a line that ends is waited for: at most its last question to its home.
const LET_GO: Duration = Duration::from_secs(45);

/// `args`: `join ...`, `leave ...` or `knows ...`.
pub(crate) fn serve(state_root: &Path, global: &Path, call: &Call<'_>, args: &[String]) -> CliAnswer {
    let usage = || USAGE.lines().map(str::to_owned).collect::<Vec<_>>();
    if asks_help(args) {
        return CliAnswer::out(0, usage());
    }
    let (verb, rest) = args.split_first().map_or(("", args), |(verb, rest)| (verb.as_str(), rest));
    let (projection, authored) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let here = Here { layers: &Layers { projection, authored }, state_root, global, call };
    let done = match (verb, Words::read(rest)) {
        ("join", Some(Words { project: Some(project), url: Some(url), name, room, callers })) => here.join(project, url, name, room, callers),
        ("leave", Some(Words { project: Some(project), url: None, name, room: None, callers: None })) => here.leave(project, name),
        _ => match knows_words(verb, rest) {
            Some((project, line, whose)) => here.knows(project, line, Some(whose.as_str()).filter(|whose| !whose.is_empty())),
            None => return CliAnswer { lines: vec![], notes: usage(), rc: 2 },
        },
    };
    done.map_or_else(|why| CliAnswer::refuse(1, format!("fleet room {verb}: {why}")), |lines| CliAnswer::out(0, lines))
}

#[derive(Default)]
struct Words<'a> {
    project: Option<&'a str>,
    url: Option<&'a str>,
    name: Option<&'a str>,
    room: Option<&'a str>,
    callers: Option<&'a str>,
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

/// `PROJECT [key=LINE] [FLEET=KEY NAME]`, the NAME to the end.
fn knows_words<'a>(verb: &str, args: &'a [String]) -> Option<(&'a str, Option<&'a str>, String)> {
    let ("knows", Some((project, mut rest))) = (verb, args.split_first()) else { return None };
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

struct Here<'a> {
    layers: &'a Layers,
    state_root: &'a Path,
    global: &'a Path,
    call: &'a Call<'a>,
}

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
    /// for the owner or a seat holding seats.manage to add. -> the word, and whether an earlier key stays beside it.
    fn mark_word(&self, line: &str, new: &Known, any: bool) -> Result<Option<(String, bool)>, String> {
        let known: Vec<Known> = self.machines(line)?.into_iter().filter_map(|(_, known)| known).filter(|k| k.fleet == new.fleet).collect();
        if known.iter().any(|k| k.key == new.key) {
            return Ok(None);
        }
        if !known.is_empty() && !any {
            return Err(format!("this Fleet knows another computer for Fleet {} already: only the owner or a seat holding {} adds a second key. Nothing was changed", new.fleet, fleetd_seats::team::TEAM_GRANT));
        }
        Ok(Some((format!("{line}/{}={} {}", new.fleet, new.key, new.name), !known.is_empty())))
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

    fn join(&self, project: &str, url: &str, name: Option<&str>, room: Option<&str>, callers: Option<&str>) -> Result<Vec<String>, String> {
        let any = self.may(project)?;
        let came = self.call.stdin().filter(|came| !came.trim().is_empty());
        let kept = callers.filter(|_| came.is_none()).and_then(|_| self.kept(project, url, name));
        let came = came.or(kept.as_ref().map(|(_, key)| key.as_str()));
        let stays = kept.as_ref().filter(|_| room.is_none()).map(|(line, _)| line.room.as_str());
        let room = room.or(stays);
        // The invitation file: the key, and behind it how to know the computer that keeps the room.
        let (first, second) = came.unwrap_or_default().trim().split_once('\n').map_or((came, ""), |(key, rest)| (Some(key), rest.trim()));
        let key = key_of(first)?;
        if key.len() < 8 || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("what came is not a key: it has 8 signs or more, all plain letters, digits and signs; nothing was changed".into());
        }
        if [Some(project), Some(url), name, room, callers].into_iter().flatten().any(|word| word.contains(key)) {
            return Err("the key stands among the words of the command, so it stands in your shell's history too. Ask for a new one, and give that when you are asked for it; nothing was changed".into());
        }
        if name.is_some_and(|name| name.len() > NAME_MAX) {
            return Err(format!("key=NAME is a short name for the line, at most {NAME_MAX} signs, never the key itself: if that was the key, ask for a new one; nothing was changed"));
        }
        let word = [Some(format!("{project}={url}")), name.map(|n| format!("key={n}")), room.map(|r| format!("room={r}")), callers.map(|c| format!("callers={c}")), kept.as_ref().filter(|(line, _)| line.of_ours).map(|_| "own=yes".to_owned())].into_iter().flatten().collect::<Vec<_>>().join(" ");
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
        let agents = fleetd_seats::record::standing_seats_of(self.state_root, self.global, project).ok_or("the list of agents did not read; nothing was changed")?;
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
            Some(theirs) => self.mark_word(&join.name, theirs, any)?.map(|(word, _)| word),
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
                if let Some(left_out) = fleetd_line::has_read(self.global, &join.name) {
                    // The view is asked once, here: what goes back to whoever invited, and whether this key is one agent's.
                    let view = asked_view(&home, project, false).ok();
                    let mut lines = joined(&join, &agents, &left_out, view.as_ref(), began.elapsed(), had != Ok(None) && had != Ok(Some(key.to_owned())));
                    // Not where callers are named and no other Fleet invited; `knows` prints that word at any time.
                    let back_word = view.as_ref().filter(|_| join.callers.nobody() || theirs.is_some()).and_then(|view| answer_word(project, view, &ours));
                    lines.extend(back_word.iter().flat_map(|word| ["send this back to whoever invited you, so that their Fleet knows this computer:".to_owned(), word.clone()]));
                    lines.push(who_may_call(&join));
                    return Ok(lines);
                }
                if Instant::now() >= until {
                    let none = if shows_none { ", and it showed no project there: ask whoever gave the key to you" } else { "" };
                    return Err(format!("{} knows the key, but the line to it did not open in {} seconds{none}", join.url, began.elapsed().as_secs()));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let why = match steps() {
            Ok(lines) => return Ok(lines),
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
        for (word, _) in self.machines(name)? {
            self.word(MACHINES, WordOp::Remove, &word).map_err(|why| format!("the line has ended, but what it knew stays ({why}): say it again"))?;
        }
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

    /// `FLEET=KEY NAME`, typed by a person: this Fleet knows that computer on the line of `project`, at a home of another or at
    /// our own. The key is the one typed, whatever a home says. Nothing typed: what others type to know this one.
    fn knows(&self, project: &str, name: Option<&str>, whole: Option<&str>) -> Result<Vec<String>, String> {
        let shared = self.settings().lookup_strict("chat.shared_rooms", None).map_err(|why| format!("chat.shared_rooms did not read ({why}); nothing was changed"))?;
        let ours = shared.as_array().into_iter().flatten().filter_map(Value::as_str).any(|word| word.split_once('=').is_some_and(|(_, p)| slug(p.trim()) == slug(project)));
        if !ours && !self.lines()?.iter().any(|(_, line)| line.project == project) {
            if let Some((here, line)) = self.behind(project).filter(|(here, _)| here != project) {
                return self.knows(&here, name.or(line.as_deref()), whole);
            }
        }
        // Whoever may let a Fleet into a room kept here may know its computer, also where the room's project is on no list.
        let any = self.may(project).or_else(|why| if ours && fleetd_seats::team::may_author(self.call.caller, None).is_ok() { Ok(true) } else { Err(why) })?;
        let new = whole.map(|whole| machine(whole).ok_or("that does not read as FLEET=KEY NAME, KEY being 64 hex letters; nothing was changed")).transpose()?;
        let _alone = self.alone()?;
        let mut lines: Vec<Join> = self.lines()?.into_iter().map(|(_, line)| line).filter(|line| line.project == project).collect();
        if ours && !lines.iter().any(|line| line.url == SELF) {
            lines.extend(Join::read(&Join::own(project)).ok());
        }
        let asked: Vec<&Join> = lines.iter().filter(|line| name.is_none_or(|name| line.name == name)).collect();
        let line = match asked.as_slice() {
            [one] => *one,
            [] => return Err(format!("{project} has no room{}; nothing was changed", if lines.is_empty() { "" } else { " under that name" })),
            many => return Err(format!("{project} has rooms at {}: say which one; nothing was changed", many.iter().map(|l| format!("{} (key={})", l.url, l.name)).collect::<Vec<_>>().join(", "))),
        };
        let Some(new) = new else { return self.known(project, line) };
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
        let Some((word, second)) = self.mark_word(&line.name, &new, any)? else {
            return Ok(vec![format!("{project} knows this computer of Fleet {} already; nothing was changed", new.fleet)]);
        };
        self.word(MACHINES, WordOp::Add, &word)?;
        let mut said = vec![format!("{project} knows this computer: {}, of Fleet {}. A question from it has to carry its mark now", new.name, new.fleet)];
        if second {
            said.push(format!("  the key that was known before stays beside it: take its word out of {MACHINES} when the change is over"));
        }
        Ok(said)
    }

    /// What somebody who shares this room types to know this computer, and the computers known in it here.
    fn known(&self, project: &str, line: &Join) -> Result<Vec<String>, String> {
        let ours = self.our_key()?;
        let word = if line.url == SELF {
            Some(format!("fleet room knows {} {LOCAL_FLEET_ID}={ours} {project}", slug(project)))
        } else {
            let key = self.key(&line.name).ok().flatten().ok_or("the key of that room did not read")?;
            answer_word(project, &asked_view(&Curl { url: line.url.clone(), key }, project, false)?, &ours)
        };
        let mut said = vec!["send this to whoever shares the room, by another way than the room or the website that keeps it. It is no secret:".to_owned()];
        said.push(word.ok_or("the home of that room calls it by a name that fits in no command")?);
        let known: Vec<String> = self.machines(&line.name)?.into_iter().filter_map(|(_, k)| k).map(|k| format!("{}, of Fleet {}", k.name, k.fleet)).collect();
        said.push(if known.is_empty() { "known here: no computer yet".to_owned() } else { format!("known here: {}", known.join("; ")) });
        if line.url != SELF {
            said.push(who_may_call(line));
        }
        Ok(said)
    }
}

/// An id that can stand in a command as it is. A website's are "proj:ada/orchard" and "agent:kim".
fn plain(id: &str) -> bool {
    (1..=120).contains(&id.len()) && !id.starts_with('-') && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'))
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
    match home.names() {
        (200, Some(view)) => match view.projects.as_slice() {
            [] if none => Ok(view),
            [] => Err(format!("{at} knows the key, and it opens no project there: ask whoever gave it to you")),
            [_] => Ok(view),
            many if many.iter().any(|p| [&p.id, &p.name].iter().any(|w| w.eq_ignore_ascii_case(project))) => Ok(view),
            many => Err(format!("the key opens {} projects at {at}, and none of them is called {project}", many.len())),
        },
        (200, None) => Err(format!("what answers at {at} is no home of a shared room: is the address right?")),
        (0, _) => Err(format!("{at} does not answer: is the address right, and does it run?")),
        (401 | 403, _) => Err(format!("{at} does not know this key")),
        (404, _) => Err(format!("{at} keeps no shared room for this key: is the address right?")),
        (status, _) => Err(format!("{at} is not ready now ({status}); say it again later")),
    }
}

/// The word of this line, another one than `was`: a line ends and begins with its word, so the same one would change nothing.
fn spelled(join: &Join, was: Option<&str>) -> String {
    let Join { name, url, project, room, callers, of_ours } = join;
    let (key, place) = (format!(" key={name}"), format!(" room={room}"));
    let who = if callers.nobody() { String::new() } else { format!(" callers={callers}") } + if *of_ours { " own=yes" } else { "" };
    let short = format!("{project}={url}{}{who}", unusual(join));
    [short, format!("{project}={url}{key}{place}{who}"), format!("{project}={url}{place}{key}{who}")].into_iter().find(|word| Some(word.as_str()) != was).unwrap_or_default()
}

/// The name and the room of a line, where they are not the usual ones.
fn unusual(Join { name, project, room, .. }: &Join) -> String {
    let key = if *name == project.to_lowercase() { String::new() } else { format!(" key={name}") };
    if *room == format!("{project}-questions") { key } else { format!("{key} room={room}") }
}

/// Who over there may set our agents to work on this line, and how somebody is let in while nobody is.
fn who_may_call(join: &Join) -> String {
    let Join { url, project, callers, .. } = join;
    match callers {
        Callers::Everyone => format!("whomever that home lets may call the agents of {project}"),
        one if one.nobody() => format!("nobody there can call an agent of {project} yet: `fleet room join {url} {project}{} callers=ID` lets one in, ID being what that home writes for a person (github:mia), or agent/ID for an agent there", unusual(join)),
        named => format!("these may call the agents of {project}, and nobody else there: {named}"),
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
    Some((agent.name.clone(), mine))
}

fn joined(join: &Join, agents: &BTreeSet<String>, left_out: &[String], view: Option<&HomeView>, took: Duration, replaced: bool) -> Vec<String> {
    let out: Vec<&str> = agents.iter().filter(|agent| left_out.contains(agent)).map(String::as_str).collect();
    // A website gives each key to one agent: when the key's own agent is one of ours, only it can be asked, and it is
    // named; when none of ours stands behind it, none can be asked and the key's own agent is named. None: the view did
    // not read, or the key is a whole Fleet's, and every word stays as today.
    let (n, s, who) = match one_agent(join.project.as_str(), agents, view) {
        Some((agent, true)) => (1usize, took.as_secs().max(1), format!(" ({agent})")),
        Some((agent, false)) => (0usize, took.as_secs().max(1), format!(" ({agent})")),
        None => (agents.len() - out.len(), took.as_secs().max(1), String::new()),
    };
    let mut lines = vec![format!("joined: {} at {}, {n} agent{}{who}, first row in {s} second{}", join.project, join.url, if n == 1 { "" } else { "s" }, if s == 1 { "" } else { "s" })];
    if !out.is_empty() {
        lines.push(format!("  not let in, since another Fleet has an agent of that name there: {}", out.join(", ")));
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
        let said = home.map(|home| home.agents(&BTreeSet::new()).0);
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

    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody {
        fn known(&self, _: &str) -> Option<bool> { None }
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
            Here { layers: &layers, state_root: &root, global: &root, call: &call }.join("alpha", &url, None, None, None).unwrap_err()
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
}
