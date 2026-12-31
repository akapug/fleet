//! THE THREE SETTINGS WORDS. `capacity.homed_pools`, `switchrule.excluded_homes` and `autoswitch.account_copy_never` keep an
//! account and a project apart everywhere they are read. A bound project counts as if its words stood there: [`counted`] lays
//! them over the settings as both readers load them (this crate's `read_settings_cached`, fleetd-planner's `Settings::load`).
//! No settings file is written, and a word set by hand goes on counting.
//!
//! WHAT DOES NOT READ HOLDS. The folder carries a mark file. A binding that does not read, or a mark whose binding is not to be
//! found (the list of projects does not read, or lost it), is an Err with the project's name: a start is held on it and its words
//! still count, so nothing falls back to the shared account.

use crate::accountpage::{project_folder, same_place, APART, CLAUDE_FAMILY, NEVER_KEY};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The field of a project's authored record that binds it.
pub const FIELD: &str = "credhome";
/// Where `fleet accounts store` lists account folders, below the global dir.
const STORE: &str = "accounts/claude";
/// The file in a project's account folder that says a project was bound to it.
const MARK: &str = ".fleet-project-account";
/// What that file is called once the project went back to the shared account: it says whose the folder was, and binds nothing.
const WAS: &str = ".fleet-project-account-was";
/// Claude Code's own setting: a command whose output is the key it sends.
const KEY_HELPER: &str = "apiKeyHelper";
const HOMED_KEY: &str = "capacity.homed_pools";
const EXCLUDED_KEY: &str = "switchrule.excluded_homes";

/// A project's own account: its folder, and the name of its API key's secret when it runs on one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    pub project: String,
    pub home: PathBuf,
    pub key: Option<String>,
}

/// One project of the two lists: its key, the names it answers to, its checkout, and its account (None: none of its own) or why
/// that does not read.
struct Row {
    key: String,
    names: Vec<String>,
    path: Option<String>,
    own: Option<Result<Own, String>>,
}

/// The account folder of `project`, or None for a name that is no plain folder name (nor one the words above could carry).
pub fn folder(global: &Path, project: &str) -> Option<PathBuf> {
    let plain = project.len() <= 100 && project.starts_with(|c: char| c.is_ascii_alphanumeric())
        && project.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    plain.then(|| global.join(STORE).join(project))
}

/// The account `project` (a name, or its checkout's path, as a seat's record says it) is bound to: None when it has none of its
/// own, Err when it has one and what it is does not read, or when the name alone does not say which project is meant.
pub fn of(global: &Path, project: &str) -> Result<Option<Own>, String> {
    let Listed { rows, scan, store } = listed(global, false);
    let (by_path, hits) = answering(&rows, project);
    let (mut found, mut others) = (None::<(&Own, &Row)>, false);
    for row in hits {
        match &row.own {
            None => others = true,
            Some(own) => {
                let own = own.as_ref().map_err(String::clone)?;
                if found.is_some_and(|(other, _)| other != own) {
                    return Err(format!("project {} has an account of its own, and two projects of that name are bound to different ones: `fleet projects credhome` lists them", own.project));
                }
                found = Some((own, row));
            }
        }
    }
    let Some((own, row)) = found else {
        // Whose folders stand there is not known, so nobody is known to be bound to none.
        return store.map_or(Ok(None), |why| Err(format!("whether project {project} has an account of its own is not known ({why})")));
    };
    let name = &own.project;
    // A folder that moved keeps its name; two folders that both stand there are two projects.
    if let Some(at) = row.path.as_deref().filter(|at| !by_path && project.trim().starts_with('/') && Path::new(project.trim()).is_dir() && Path::new(at).is_dir()) {
        return Err(format!("{0} is not on the list of projects, and the one called {name} at {at} has an account of its own: `fleet projects add {0} --name NAME --apply` says that they are two", project.trim()));
    }
    if let Some(why) = scan.filter(|_| !by_path) {
        return Err(format!("project {name} has an account of its own, and whether another one has its name is not known: the list of projects does not read ({why})"));
    }
    if others && !by_path {
        return Err(format!("two projects are called {name}, and only the one at {} has an account of its own: `fleet seat add AGENT --replace --project PATH --room ROOM` says which one is meant", row.path.as_deref().unwrap_or("an unknown place")));
    }
    Ok(Some(own.clone()))
}

/// The projects a seat's word means, and whether its path said so: an entry with that folder alone decides; the name does
/// where none has it (a folder that moved), as it is written before any case.
fn answering<'a>(rows: &'a [Row], word: &str) -> (bool, Vec<&'a Row>) {
    let word = word.trim().trim_end_matches('/');
    let all = |is: &dyn Fn(&Row) -> bool| rows.iter().filter(|row| is(row)).collect::<Vec<_>>();
    if word.starts_with('/') {
        let at = all(&|row| row.path.as_deref() == Some(word));
        let at = if at.is_empty() { all(&|row| row.path.as_deref().is_some_and(|path| same_place(path, word))) } else { at };
        if !at.is_empty() { return (true, at); }
    }
    let exact = all(&|row| row.names.iter().any(|n| n == word));
    if !exact.is_empty() { return (false, exact); }
    let name = project_folder(word);
    (false, if name.is_empty() { Vec::new() } else { all(&|row| row.names.iter().any(|n| project_folder(n) == name)) })
}

/// For a seat's word: whether it means the project at `path` (None: another one), and Some(false) where another project has that
/// name too, so that its start is held once only one of them is bound ([`of`]).
pub(crate) fn meant(global: &Path, path: &str) -> impl Fn(&str) -> Option<bool> {
    let (rows, path) = (listed(global, true).rows, path.trim_end_matches('/').to_owned());
    move |word| {
        let hits = answering(&rows, word).1;
        let here = |row: &&Row| row.path.as_deref() == Some(path.as_str());
        hits.iter().any(here).then(|| hits.iter().all(here))
    }
}

/// The names (as [`project_folder`] writes them) and the checkouts of the projects a seat's `word` means, the word's own name
/// among them; Err where a list of projects does not read.
pub(crate) fn known(global: &Path, word: &str) -> Result<(Vec<String>, Vec<String>), String> {
    crate::team::authored_doc_shared(global)?;
    let Listed { rows, scan, .. } = listed(global, true);
    if let Some(why) = scan { return Err(format!("the list of projects does not read ({why})")); }
    let hits = answering(&rows, word).1;
    let names = hits.iter().flat_map(|row| &row.names).map(String::as_str).chain([word]).map(project_folder).filter(|n| !n.is_empty()).collect();
    let paths: std::collections::BTreeSet<_> = hits.iter().filter_map(|row| row.path.clone()).collect();
    Ok((names, paths.into_iter().collect()))
}

/// What [`listed`] found, and why the scan's list, or the folder of the account folders, does not read.
struct Listed { rows: Vec<Row>, scan: Option<String>, store: Option<String> }

/// Every project of the authored list and of the scan's, one of both once; nothing where none is bound, unless `all` is asked.
fn listed(global: &Path, all: bool) -> Listed {
    let unread = |name: &str, why: &str| Some(Err(format!("project {name} has an account of its own, and {why}: `fleet projects account {name}` says what stands")));
    let text = |entry: &Value, k: &str| entry.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let path_of = |entry: &Value| text(entry, "path").map(|p| p.trim_end_matches('/').to_owned());
    let names_of = |key: &str, entry: &Value| {
        // A name that stands at a second place carries that place's stamp after a slash.
        let mut names = vec![key.split_once('/').map_or(key, |(name, _)| name).to_owned()];
        names.extend(text(entry, "name"));
        names.extend(entry.get("aliases").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
        names
    };
    let (mut marks, store) = match marked(global) { Ok(marks) => (marks, None), Err(why) => (Vec::new(), Some(why)) };
    let (doc, lost) = match crate::team::authored_doc_shared(global) {
        Ok(Some(doc)) if doc.get("projects").is_some_and(|p| !p.is_null() && !p.is_object()) => (None, "the list of projects does not read (its projects are not a mapping)".to_owned()),
        Err(why) => (None, format!("the list of projects does not read ({why})")),
        Ok(doc) => (doc, "the list of projects no longer says which".to_owned()),
    };
    let part = |field: &str| doc.as_deref().and_then(|d| d.get(field)).and_then(Value::as_object);
    let mut out = Vec::new();
    for (key, entry) in part("projects").into_iter().flatten() {
        let names = names_of(key, entry);
        let bound = entry.get(FIELD).filter(|b| !b.is_null());
        let own = bound.and_then(|bound| match bound.get("value").and_then(Value::as_str) {
            Some("") => None,
            Some(home) if Path::new(home).is_absolute() && bound.get("key").is_none_or(|k| k.as_str().is_some_and(|k| !k.is_empty())) => {
                Some(Ok(Own { project: names[0].clone(), home: home.into(), key: bound.get("key").and_then(Value::as_str).map(str::to_owned) }))
            }
            _ => unread(&names[0], "its record of it does not read"),
        });
        if own.is_some() {
            // A renamed project's folder keeps the name it was made under.
            let folder = bound.and_then(|b| b.get("value")).and_then(Value::as_str).unwrap_or_default();
            let at = path_of(entry);
            marks.retain(|(m, path)| (path.is_none() || *path != at) && !names.iter().map(String::as_str).chain([folder]).any(|n| project_folder(n) == project_folder(m)));
        }
        out.push(Row { key: key.clone(), names, path: path_of(entry), own });
    }
    for (name, path) in marks {
        let own = unread(&name, &lost);
        let mut known = false;
        for row in out.iter_mut().filter(|row| row.names.contains(&name) || (path.is_some() && row.path == path)) { (known, row.own) = (true, own.clone()); }
        if !known { out.push(Row { key: name.clone(), names: vec![name], path, own }); }
    }
    if !all && out.iter().all(|row| row.own.is_none()) { return Listed { rows: Vec::new(), scan: None, store }; }
    let scan = match crate::team::registered(global) { Ok(scan) => scan, Err(why) => return Listed { rows: out, scan: Some(why), store } };
    for (key, entry) in &scan {
        let Some(path) = path_of(entry) else { continue };
        // Where it stood before it moved, and one that was forgotten: no project of today.
        let gone = part("project_bindings").and_then(|b| b.get(key)?.get("locations")?.get(&path)).is_some()
            || part("forgotten_projects").and_then(|f| f.get(key)?.pointer("/record/path")?.as_str()) == Some(path.as_str());
        if gone { continue; }
        if let Some(row) = out.iter_mut().find(|row| row.path.as_deref() == Some(path.as_str())) {
            // One place under two names, as after a rename.
            for name in names_of(key, entry) { if !row.names.contains(&name) { row.names.push(name); } }
            continue;
        }
        match out.iter_mut().find(|row| row.key == *key && row.path.is_none()) {
            Some(row) => row.path = Some(path),
            None => out.push(Row { key: key.clone(), names: names_of(key, entry), path: Some(path), own: None }),
        }
    }
    Listed { rows: out, scan: None, store }
}

/// The projects whose account folder carries the mark, with the checkout it names. No such folder is the everyday case; one that
/// does not read is not.
fn marked(global: &Path) -> Result<Vec<(String, Option<String>)>, String> {
    let store = global.join(STORE);
    let fail = |e: std::io::Error| format!("{} does not read ({e})", store.display());
    let entries = match std::fs::read_dir(&store) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.map_err(fail)?,
    };
    let mut marks = Vec::new();
    for entry in entries {
        let entry = entry.map_err(fail)?;
        let mark = entry.path().join(MARK);
        let Some(name) = entry.file_name().into_string().ok().filter(|_| mark.symlink_metadata().is_ok()) else { continue };
        // fail-open-allow: a mark that does not read binds all the same, by its folder's name
        marks.push((name, std::fs::read_to_string(&mark).ok().and_then(|said| said.lines().nth(1).map(|path| path.trim_end_matches('/').to_owned()).filter(|path| path.starts_with('/')))));
    }
    Ok(marks)
}

/// Make the account folder `home` of `project` (its checkout is `path`), this user's alone, with its mark. -> whether the mark is
/// new. A folder with something in it that was never this project's may hold somebody's login, and is refused; `stands` says
/// that the project is bound to it now.
pub fn make(global: &Path, home: &Path, project: &str, path: &str, stands: bool) -> Result<bool, String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let shown = home.display();
    let fail = |e: std::io::Error| format!("the account folder {shown} was not made ({e}); nothing was changed");
    if home.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) { return Err(format!("{shown} is a link to another folder, so it is not made this project's own; nothing was changed")); }
    let elsewhere = |row: &&Row| row.path.as_deref() != Some(path.trim_end_matches('/')) && matches!(&row.own, Some(Ok(own)) if crate::rehome::same_dir(&own.home, home));
    if let Some(other) = listed(global, false).rows.iter().find(elsewhere) {
        return Err(format!("the folder {shown} is the account of the project at {}, so it is not given to {project} too; nothing was changed", other.path.as_deref().unwrap_or("another place")));
    }
    let (mark, was) = (home.join(MARK), home.join(WAS));
    // The mark says the project's name and its checkout then; one whose checkout is gone since has moved.
    // fail-open-allow: a mark that does not read is nobody's word, and the folder is then refused
    let mine = |mark: &Path| std::fs::read_to_string(mark).is_ok_and(|said| {
        let mut said = said.lines();
        said.next() == Some(project) && said.next().is_none_or(|then| then == path || !Path::new(then).is_dir())
    });
    let held = match std::fs::read_dir(home) {
        Ok(mut held) => held.next().is_some(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(fail(e)),
    };
    if held && !stands && !mine(&mark) && !mine(&was) {
        return Err(format!("the folder {shown} was there before and was never {project}'s, so somebody else's login may stand in it: move it away first; nothing was changed"));
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(home).map_err(fail)?;
    std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700)).map_err(fail)?;
    let fresh = mark.symlink_metadata().is_err();
    if fresh { std::fs::write(&mark, format!("{project}\n{path}\n")).map_err(fail)?; }
    Ok(fresh)
}

/// Turn the mark of the account folder `home` into one that says whose it was and binds nothing; the folder and what is signed
/// in there stay.
pub fn leave(home: &Path) -> Result<(), String> {
    match std::fs::rename(home.join(MARK), home.join(WAS)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{} was not taken away ({e})", home.join(MARK).display())),
        _ => Ok(()),
    }
}

/// The command Claude Code runs for the key of `project`: the client of the release that serves, `exec`, so that Claude Code
/// itself is the asking process's parent ([`asked_by_claude`]). Where no release serves, `fleet` as the agent finds it.
fn helper_line(project: &str) -> String {
    let release = crate::identity::running_release_root();
    let served = release.as_deref().and_then(|r| Some(r.parent()?.parent()?.join("live/bin/fleetc")));
    let beside = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("fleetc")));
    let client = [served, release.map(|r| r.join("bin/fleetc")), beside].into_iter().flatten().find(|p| p.is_file());
    let client = client.map_or_else(|| "fleet".to_owned(), |c| format!("{} cli", crate::recipe::quote(&c.to_string_lossy())));
    format!("GOMAXPROCS=1 exec {client} projects account-key {project}")
}

/// Set (or, with no key, take out) Claude Code's key command in the folder's own settings.json. -> what stood there before.
pub fn keep_helper(own: &Own) -> Result<Option<Value>, String> {
    put_helper(&own.home, |was| match &own.key {
        Some(_) => Some(helper_line(&own.project).into()),
        None => was.filter(|w| !w.as_str().is_some_and(|w| w.contains(" projects account-key "))),
    })
}

/// Put what `next` makes of Claude Code's key command in `home` there; every other word stays. -> what stood there before.
pub fn put_helper(home: &Path, next: impl FnOnce(Option<Value>) -> Option<Value>) -> Result<Option<Value>, String> {
    let path = home.join("settings.json");
    let fail = |why: String| format!("{} did not take the key's command ({why})", path.display());
    let mut doc = match crate::wake::read::read_regular(&path).map_err(|e| fail(e.to_string()))? {
        None => Map::new(),
        Some(bytes) => match fleetd_infra::json::decode::<Value>(&bytes) { Ok(Value::Object(doc)) => doc, _ => return Err(fail("it is not a JSON object".into())) },
    };
    let was = doc.get(KEY_HELPER).cloned();
    let now = next(was.clone());
    if now == was { return Ok(was); }
    match now { Some(word) => { doc.insert(KEY_HELPER.into(), word); } None => { doc.remove(KEY_HELPER); } }
    crate::wake::write_atomic_json(&path, &Value::Object(doc)).map_err(fail)?;
    Ok(was)
}

/// Whether the process `pid` was started by Claude Code itself, as its key command is. A command an agent types runs below its
/// tool's shell, and its output would stand in the transcript; one that takes that shell's place (`exec`) carries the words
/// Claude Code gives every command of a tool, which its own program does not. What does not read was not.
pub fn asked_by_claude(proc: &dyn crate::census::ProcFs, pid: i32) -> bool {
    let marks = |pid: i32| proc.file(pid, "environ").ok().map(|raw| raw.split(|b| *b == 0).filter(|w| w.starts_with(b"CLAUDECODE=") || w.starts_with(b"CLAUDE_CODE_SESSION_ID=")).map(<[u8]>::to_vec).collect::<std::collections::BTreeSet<_>>());
    let parent = proc.stat(pid).ok().flatten().map(|stat| stat.ppid);
    parent.filter(|parent| crate::census::claude_process(proc, *parent)).and_then(|parent| Some(marks(pid)? == marks(parent)?)).unwrap_or(false)
}

/// `settings` with the words of every bound project counted in; the same map when no project is bound.
pub fn counted(global: &Path, settings: Arc<Map<String, Value>>) -> Arc<Map<String, Value>> {
    let rows = listed(global, false).rows;
    if rows.is_empty() { return settings; }
    let mut map = (*settings).clone();
    for key in [HOMED_KEY, EXCLUDED_KEY, NEVER_KEY] {
        let held = map.remove(key);
        map.insert(key.into(), laid(global, &rows, key, held));
    }
    Arc::new(map)
}

/// One setting's value with the words of every bound project counted in, for a reader that holds the value alone.
pub fn counted_value(global: &Path, key: &str, value: Option<Value>) -> Option<Value> {
    if ![HOMED_KEY, EXCLUDED_KEY, NEVER_KEY].contains(&key) { return value; }
    let rows = listed(global, false).rows;
    if rows.is_empty() { value } else { Some(laid(global, &rows, key, value)) }
}

/// A list that does not read stays as it is: its readers refuse on it, which holds more than these words do. Where a project
/// without an account of its own has the name of a bound one, `NAME!=PATH` keeps the two apart ([`crate::accountpage::apart`]);
/// a name set by hand means both, as it always did.
fn laid(global: &Path, rows: &[Row], key: &str, held: Option<Value>) -> Value {
    let mut words = match held {
        Some(v) if !crate::accountpage::words_read(&v) => return v,
        Some(Value::Array(words)) => words,
        _ => Vec::new(),
    };
    let by_hand = if key == HOMED_KEY { crate::rehome::homed_projects(Some(&Value::Array(words.clone()))) } else { crate::rehome::words(Some(&Value::Array(words.clone()))) };
    for row in rows {
        let Some(own) = &row.own else { continue };
        let name = &row.names[0];
        // A seat recorded by its checkout's path is compared by that folder's name, which need not be the project's.
        let folder_name = row.path.as_deref().map(project_folder).filter(|f| !f.is_empty() && !row.names.iter().any(|n| project_folder(n) == *f));
        let names: Vec<String> = row.names.iter().cloned().chain(folder_name).collect();
        let home = own.as_ref().ok().map(|own| own.home.clone()).or_else(|| folder(global, name));
        let login = home.as_deref().and_then(crate::rehome::account_of);
        let mut add = |word: String| if !words.iter().any(|w| w.as_str() == Some(&word)) { words.push(word.into()) };
        match key {
            // Not signed in yet, or on an API key: the project is homed all the same, on an account that is nobody else's.
            HOMED_KEY => for name in &names { add(format!("{name}={CLAUDE_FAMILY}:{}:project={name}", login.clone().unwrap_or_else(|| format!("own-account-of-{name}")))) },
            EXCLUDED_KEY => { if let Some(login) = login { add(login) } continue; }
            _ => { for name in &names { add(name.clone()); } if let Some(login) = login { add(login) } }
        }
        for name in &names {
            let same = |other: &str| project_folder(other) == project_folder(name);
            if by_hand.iter().any(|word| same(word)) { continue; }
            let others: std::collections::BTreeSet<&str> = rows.iter().filter(|other| other.own.is_none())
                .flat_map(|other| other.path.iter().chain(other.names.iter().filter(|n| !row.names.contains(n)))).map(String::as_str).filter(|other| same(other)).collect();
            if !others.is_empty() { add(others.iter().fold(name.clone(), |word, other| word + APART + other)); }
        }
    }
    Value::Array(words)
}
