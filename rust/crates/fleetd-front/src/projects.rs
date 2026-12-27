
use crate::verbs::asks_help;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_store::registry_read::{authored_entry, merge};
use fleetd_infra::duty::Refusal;
use fleetd_infra::time::now_epoch as now;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet projects [--all] | list | move | add | state | residency | credhome | forget | restore | forgotten | repoint | remove-clone | onboard\n  fleet projects [--all]                 the activity board, newest first: light, last seen, sessions, folder\n  fleet projects list                    every registered project: its name and its folder\n  fleet projects add PATH [--name NAME] [--reason TEXT] [--apply]       register one owned Git checkout, and find, try and set what `fleet land enter` asks of a change there\n  fleet projects state [NAME (green|yellow|orange|red|clear) --reason TEXT [--apply]]   the authored light\n  fleet projects residency [NAME (lan-only|may-leave-lan|clear) --reason TEXT [--apply]] may turn text leave the LAN\n  fleet projects credhome [NAME (HOME|PROVIDER:HOME|clear) --reason TEXT [--apply]]     the home a project's lead spends\n  fleet projects forget NAME [--keep-log] [--apply] | restore NAME [--apply] | forgotten             registry membership\n  fleet projects repoint NAME --from PATH (--to PATH | --undo) [--apply]               a folder someone else moved\n  fleet projects remove-clone PATH [--apply [--losing CODE]]                                    delete a second copy of a repository whose commits its remote holds now; the preview names all else it would lose\n  fleet projects onboard NAME [--apply]  the first fab test of a registered project asks this: a member of its team adds it at the build machines\n  fleet projects publish                 rebuild the projection and every per-project mirror; writes no authority\n  fleet projects gate                    still the old release's (routes.json keeps_old)\n  fleet projects move NAME TO            a preview: every record naming NAME's folder and what it becomes; changes nothing\n  fleet projects move NAME TO --apply    moves the folder and every one of those records, journaled (needs seats.manage)\n  fleet projects move --rollback RUN     a preview of undoing run RUN; add --apply to undo it (newest run first)\n  fleet projects move --records          who records a project path, and why each record moves or is kept\nLeaving off --apply is always a preview. TO is an absolute path that doesn't exist yet.";

/// The folders `fleet projects move --apply` may write under: the example line names a project inside one of them.
const WRITE_ROOTS: &str = "project_move.write_roots";


/// The two registry layers `fleet projects list` reads.
struct Layers {
    projection: PathBuf,
    authored: PathBuf,
}

impl Layers {
    /// The roots a refusal names: the authored layer sits in the fab home the composition chose, the projection in the
    /// fleet home's, so a missing file says which home was read.
    fn named(&self) -> String {
        format!(" (authored {}, projection {})", self.authored.display(), self.projection.display())
    }
}

const SUBVERBS: [&str; 14] = [
    "state", "residency", "credhome", "add", "forget", "restore", "forgotten", "repoint", "remove-clone", "publish", "gate", "list", "move", "onboard",
];

/// `cli.run`'s data for `words` (`projects ...`): the router hands duty 1 every word of the noun, and this answers the
/// built subverbs; known-unbuilt subverbs return `not_implemented`, and unknown subverbs refuse at rc 2 with `did you mean`.
pub(crate) fn answer(state_root: &Path, global: &Path, words: &[String], cwd: Option<&str>, by: &str, caller: Option<&Value>) -> Result<Value, Refusal> {
    let (projection, authored) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let layers = Layers { projection, authored };
    let args = words.get(1..).unwrap_or_default();
    if asks_help(args) {
        return Ok(json!({"lines": layers.usage(global), "notes": [], "rc": 0}));
    }
    match args.first().map(String::as_str) {
        None => Ok(board(&layers, args, now())),
        Some(word) if word.starts_with('-') => Ok(board(&layers, args, now())),
        Some("list") => Ok(list(&layers, global, args)),
        Some("add") => Ok(set_up(&layers, global, &args[1..], cwd).unwrap_or_else(|| add(&layers, global, &args[1..], cwd, caller).to_value())),
        Some("state") => Ok(state(&layers, global, &args[1..], by)),
        Some("repoint") => Ok(repoint(&layers, global, args)),
        Some("remove-clone") => Ok(remove_clone(&layers, global, &args[1..], cwd, by)),
        Some("onboard") => Ok(onboard(state_root, global, &args[1..], caller)),
        Some("forget") => Ok(forget(&layers, global, args)),
        Some("restore") => Ok(membership_by_name("restore", &layers, global, args, fleetd_store::registry_write::restore)),
        Some("credhome") if args.len() == 1 => Ok(credhomes(&layers)),
        Some("move" | "residency" | "credhome" | "forgotten" | "publish" | "gate") => {
            let (verb, owner) = crate::words::Verbs::ledger().owner(words).unwrap_or_else(|| ("projects".to_owned(), 1));
            Err(crate::duty::unbuilt(&verb, owner))
        }
        Some(word) => {
            let hint = fleetd_infra::argv::suggest(word, &SUBVERBS);
            let note = format!(
                "fleet projects: unknown subverb {}{hint} (projects [--all]|list|move|add|state|residency|credhome|gate|forget|restore|forgotten|repoint|remove-clone|publish|onboard)",
                crate::settings::py_str(word),
            );
            Ok(json!({"lines": [], "notes": [note], "rc": 2}))
        }
    }
}

fn onboard(state_root: &Path, global: &Path, args: &[String], caller: Option<&Value>) -> Value {
    let answer = |rc: i32, lines: &[String], notes: &[String]| json!({"lines": lines, "notes": notes, "rc": rc});
    let (name, apply) = match args {
        [name] if !name.starts_with('-') => (name.as_str(), false),
        [name, flag] if !name.starts_with('-') && flag == "--apply" => (name.as_str(), true),
        _ => return answer(2, &[], &["usage: fleet projects onboard NAME [--apply]".to_owned()]),
    };
    let text = |key: &str| caller.and_then(|c| c.get(key)).and_then(Value::as_str);
    let seat = text("name").unwrap_or("");
    // A key of the fleet's own project and repository is a seat's; every other was issued for one repository.
    let own = crate::identity_scope(state_root).ok().flatten();
    let teams = matches!((&own, text("project_id"), text("repo_id")), (Some((p, r)), Some(project), Some(repo)) if p == project && r == repo)
        && !fleetd_seats::guest::is_guest(global, seat);
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    let who = fleetd_land::right::Caller { name: seat, own: None, teams };
    let done = fleetd_land::right::member_of(&who, name, global, &fab_home).and_then(|()| {
        let (box_root, prefix) = member_onboard_root(&fab_home, name).map_err(|why| format!(
            "{why}. Next: ask a fabd admin to verify the box's project mapping and enroll the project by hand if needed"
        ))?;
        if !apply {
            return Ok(format!("{seat} is on the team of {name}, so its first fab test may add it at the build machines; --apply asks for it now"));
        }
        Ok(if fleetd_fab::fabd_node::onboard_member_project(&fleet_home, &box_root, name, seat, &prefix)? {
            format!("{name} is added at the build machines for its first test, asked by {seat}")
        } else {
            format!("{name} stands at the build machines already")
        })
    });
    match done {
        Ok(line) => answer(0, &[line], &[]),
        Err(why) => answer(1, &[], &[format!("fleet projects onboard: {why}")]),
    }
}

/// The identity-only subset of Go's `fabdName`/`boxName`. Records can veto, never select the name to grant.
fn member_onboard_root(fab_home: &Path, name: &str) -> Result<(PathBuf, String), String> {
    use fleetd_fab::route_read::{is_fabd_atom, literal_project};
    use fleetd_store::settings::catalog::Catalog;
    use fleetd_store::settings::products::{read_file_shared, Product, CONFIG};
    use std::{fs, io::ErrorKind, path::Component};

    const PREFIX: &str = "fabd.reserved_project_prefix";
    const BOX_ROOT: &str = "fabd.box_client_root";
    let catalog = Catalog::shipped_fab();
    let settings = fab_home.join("_global").join(CONFIG);
    let (doc, fault) = read_file_shared(&settings);
    if let Some(why) = fault {
        return Err(format!("{} {why}", settings.display()));
    }
    let now = Product::now_secs();
    let host_text = |key: &str| -> Result<String, String> {
        let seen = doc.as_deref().map(|d| fleetd_store::settings::timed::view(d, key, now));
        if seen.as_ref().is_some_and(|s| s.malformed) {
            return Err(format!("{key} has a malformed timed override"));
        }
        seen.and_then(|s| s.value).as_ref().or_else(|| catalog.default_of(key)).and_then(PyJson::as_str).map(str::to_owned)
            .ok_or_else(|| format!("{key} must be text in {}", settings.display()))
    };
    let prefix = host_text(PREFIX)?;
    if !literal_project(name, &prefix) {
        return Err(format!("routing must preserve {name:?}: use a raw fabd atom outside the reserved prefix {prefix:?}, and set {PREFIX} to a valid fabd atom of at most 12 bytes"));
    }
    let configured = host_text(BOX_ROOT)?;
    let box_root = if configured.is_empty() {
        fab_home.join("_global/fabd-client")
    } else {
        fleetd_infra::fs::configwrite::expand_path(&configured, None)
    };
    if !box_root.is_absolute() || box_root.components().any(|c| c == Component::ParentDir) || configured.starts_with("~//") {
        return Err(format!("{BOX_ROOT} must name an absolute path without '..' for member onboarding"));
    }
    let box_root = match fs::canonicalize(&box_root) {
        Ok(real) => real,
        Err(e) if e.kind() == ErrorKind::NotFound => box_root,
        Err(e) => return Err(format!("{} does not resolve ({e})", box_root.display())),
    };
    let root = box_root.to_str().ok_or("the box root is not UTF-8")?;

    for entry in fs::read_dir(fab_home).map_err(|e| format!("{} does not list ({e})", fab_home.display()))? {
        let entry = entry.map_err(|e| format!("{} does not list ({e})", fab_home.display()))?;
        let record = entry.path().join("fabd-onboarded.json");
        let bytes = match fleetd_infra::fs::read_no_follow(&record, 1 << 20, false) {
            Ok((bytes, false)) => bytes,
            Ok((_, true)) => return Err(format!("{} is too large to verify", record.display())),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => continue,
            Err(e) => return Err(format!("{} does not read ({e})", record.display())),
        };
        let held: serde_json::Map<String, Value> = serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} does not read ({e})", record.display()))?;
        if held.get("root").and_then(Value::as_str) != Some(root) {
            continue;
        }
        let target = held.get("project").and_then(Value::as_str).filter(|s| is_fabd_atom(s))
            .ok_or_else(|| format!("{} holds no valid fabd project", record.display()))?;
        if (entry.file_name() == std::ffi::OsStr::new(name)) != (target == name) {
            return Err(format!("{} records a conflicting mapping to {target:?} for this box", record.display()));
        }
    }
    Ok((box_root, prefix))
}

fn list(layers: &Layers, global: &Path, args: &[String]) -> Value {
    let rest = args.get(1..).unwrap_or_default();
    if let Some(flag) = rest.iter().find(|w| w.starts_with("--") && w.as_str() != "--json") {
        return json!({"lines": [], "notes": [format!("{flag} is not served here")], "rc": 2, "not_moved": true});
    }
    if args.first().map(String::as_str) != Some("list") || rest.iter().any(|w| w != "--json") {
        return json!({"lines": [], "notes": layers.usage(global), "rc": 2});
    }
    match layers.rows() {
        Ok(rows) => json!({"lines": listing(&rows, rest.iter().any(|w| w == "--json")), "notes": [], "rc": 0}),
        Err(why) => json!({"lines": [], "notes": [format!("fleet projects list: the registry did not read ({why})")], "rc": 2}),
    }
}

fn board(layers: &Layers, args: &[String], now: f64) -> Value {
    let refuse = |rc: i32, note: String| json!({"lines": [], "notes": [note], "rc": rc});
    if let Some(junk) = args.iter().find(|a| a.as_str() != "--all") {
        let hint = fleetd_infra::argv::suggest(junk, &["--all"]);
        return refuse(2, format!("fleet projects: unknown arg {}{hint} (projects [--all])", crate::settings::py_str(junk)));
    }
    let (reg, auth) = match layers.merged() {
        Ok(read) => read,
        Err(why) => return refuse(1, format!("fleet projects: registry UNKNOWN: {why}{}", layers.named())),
    };
    let records = match reg.get("projects") {
        Some(PyJson::Object(records)) => records.as_slice(),
        _ => &[],
    };
    let (mut projects, mut malformed) = (Vec::new(), 0usize);
    for (key, rec) in records {
        if !matches!(rec, PyJson::Object(_)) {
            malformed += 1;
            continue;
        }
        let text = |field: &str| rec.get(field).and_then(PyJson::as_str).filter(|s| !s.is_empty());
        let said = match authored_entry(&auth, key, text("path")) {
            Ok(entry) => entry.and_then(|e| e.get("state")).filter(|s| matches!(s, PyJson::Object(_))),
            Err(why) => return refuse(1, format!("fleet projects: registry UNKNOWN: {why}{}", layers.named())),
        };
        let authored = said.and_then(|s| s.get("colour")).and_then(PyJson::as_str).filter(|c| STATE_COLOURS.contains(c));
        let colour = authored.or(text("status")).unwrap_or("dormant");
        projects.push(Row {
            name: text("name").unwrap_or(key).to_owned(),
            light: format!("{colour}{}", if authored.is_some() { "*" } else { "" }),
            last_seen: number(rec.get("last_seen")),
            sessions: rec.get("sessions"),
            path: text("path").unwrap_or("").to_owned(),
            shelf: text("status") == Some("shelf"),
            retired: rec.get("retired").is_some_and(|r| !falsy(r)),
        });
    }
    if projects.is_empty() {
        if malformed > 0 {
            let s = if malformed == 1 { "" } else { "s" };
            return refuse(1, format!("fleet: {malformed} unreadable registry row{s} and no usable project — `fleet sync` rebuilds"));
        }
        return json!({"lines": ["fleet: no projects yet — run `fleet sync`"], "notes": [], "rc": 0});
    }
    let show_all = args.iter().any(|a| a == "--all");
    projects.sort_by(|a, b| b.last_seen.unwrap_or(0.0).total_cmp(&a.last_seen.unwrap_or(0.0)));
    let shelf = projects.iter().filter(|p| p.shelf).count();
    let rows: Vec<[String; 6]> = projects
        .iter()
        .filter(|p| show_all || !(p.retired || p.shelf))
        .map(|p| {
            let (total, harnesses) = sessions(p.sessions);
            [p.name.clone(), p.light.clone(), age(p.last_seen, now), total, harnesses, p.path.clone()]
        })
        .collect();
    if rows.is_empty() {
        return json!({"lines": [format!("fleet: {shelf} shelf repos only — `fleet projects --all`")], "notes": [], "rc": 0});
    }
    let width: Vec<usize> = (0..5).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
    let mut lines: Vec<String> = rows
        .iter()
        .map(|r| {
            let cols: Vec<String> = (0..5).map(|i| format!("{:<w$}", r[i], w = width[i])).collect();
            format!("{}  {}", cols.join("  "), r[5])
        })
        .collect();
    if rows.iter().any(|r| r[1].ends_with('*')) {
        lines.push("  (* an AUTHORED light — somebody decided it; the rest is what the scan saw. A project's light outranks any \
                    credential flag: a green cred is capacity, never permission.)".to_owned());
    }
    if shelf > 0 && !show_all {
        lines.push(format!("  (+{shelf} shelf repos on disk with no agent activity — `fleet projects --all`)"));
    }
    json!({"lines": lines, "notes": [], "rc": 0})
}

const STATE_COLOURS: [&str; 4] = ["green", "yellow", "orange", "red"];

struct Row<'a> {
    name: String,
    light: String,
    last_seen: Option<f64>,
    sessions: Option<&'a PyJson>,
    path: String,
    shelf: bool,
    retired: bool,
}

/// A JSON number as Python holds it, else None.
fn number(v: Option<&PyJson>) -> Option<f64> {
    match v? {
        PyJson::Int(digits) => digits.parse().ok(),
        PyJson::Float(f) => Some(*f),
        _ => None,
    }
}

fn age(epoch: Option<f64>, now: f64) -> String {
    let Some(epoch) = epoch.filter(|e| *e != 0.0) else { return "never".to_owned() };
    let days = (now - epoch) / 86400.0;
    if days < 1.0 {
        "today".to_owned()
    } else if days < 2.0 {
        "1d".to_owned()
    } else {
        format!("{}d", days.trunc() as i64)
    }
}

fn sessions(sess: Option<&PyJson>) -> (String, String) {
    let Some(PyJson::Object(pairs)) = sess else { return ("0".to_owned(), "-".to_owned()) };
    let ints: Option<i128> = pairs.iter().try_fold(0i128, |sum, (_, v)| match v {
        PyJson::Int(d) => d.parse::<i128>().ok().and_then(|n| sum.checked_add(n)),
        PyJson::Bool(b) => sum.checked_add(i128::from(*b)),
        _ => None,
    });
    let total = match ints {
        Some(n) => n.to_string(),
        None => pyjson::float_repr(pairs.iter().filter_map(|(_, v)| number(Some(v))).sum()),
    };
    let mut names: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    names.sort_unstable();
    (total, if names.is_empty() { "-".to_owned() } else { names.join("+") })
}


fn listing(rows: &[(String, String)], as_json: bool) -> Vec<String> {
    if as_json {
        let doc = PyJson::Array(
            rows.iter()
                .map(|(name, path)| {
                    PyJson::Object(vec![("name".into(), PyJson::Str(name.clone())), ("path".into(), PyJson::Str(path.clone()))])
                })
                .collect(),
        );
        return vec![pyjson::dumps_indented(&doc, 1)];
    }
    let width = rows.iter().map(|(name, _)| name.chars().count()).max().unwrap_or(0).max(4);
    let mut lines: Vec<String> = rows.iter().map(|(name, path)| format!("{name:<width$}  {path}")).collect();
    lines.push(format!("{} projects; `fleet projects move NAME TO` previews moving one", rows.len()));
    lines
}

impl Layers {
    fn merged(&self) -> Result<(PyJson, PyJson), String> {
        let auth = layer_strict(&self.authored)?;
        Ok((merge(&layer_strict(&self.projection)?, &auth)?, auth))
    }

    /// Each merged record's name (its `name`, else its key) and folder (its `path`, else empty), sorted.
    fn rows(&self) -> Result<Vec<(String, String)>, String> {
        let merged = merge(&layer(&self.projection)?, &layer(&self.authored)?).map_err(|e| format!("ValueError: {e}"))?;
        let mut rows: Vec<(String, String)> = match merged.get("projects") {
            Some(PyJson::Object(projects)) => projects
                .iter()
                .map(|(key, rec)| {
                    let text = |field| rec.get(field).and_then(PyJson::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                    (text("name").unwrap_or_else(|| key.clone()), text("path").unwrap_or_default())
                })
                .collect(),
            _ => Vec::new(),
        };
        rows.sort();
        Ok(rows)
    }

    fn usage(&self, global: &Path) -> Vec<String> {
        let mut lines: Vec<String> = USAGE.lines().map(str::to_owned).collect();
        lines.extend(self.example(global));
        lines
    }

    fn example(&self, global: &Path) -> Option<String> {
        let roots: Vec<String> = match crate::tick::setting(global, WRITE_ROOTS) {
            Value::Array(roots) => roots.iter().filter_map(Value::as_str).filter(|r| r.starts_with('/')).map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        let (name, path) = self.rows().ok()?.into_iter().find(|(_, path)| {
            path.starts_with('/') && Path::new(path).is_dir() && (roots.is_empty() || roots.iter().any(|root| under(path, root)))
        })?;
        Some(format!("example (a preview): fleet projects move {name} {path}-moved"))
    }
}

fn under(path: &str, root: &str) -> bool {
    let trimmed = root.trim_end_matches('/');
    path == root || path.strip_prefix(trimmed).is_some_and(|rest| rest.starts_with('/'))
}

fn layer(path: &Path) -> Result<PyJson, String> {
    let empty = || PyJson::Object(vec![("projects".into(), PyJson::Object(Vec::new()))]);
    let Some(bytes) = layer_bytes(path)? else { return Ok(empty()) };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("UnicodeDecodeError: {e}"))?;
    let doc = pyjson::loads(text).ok_or_else(|| "JSONDecodeError: not one JSON document".to_string())?;
    Ok(if falsy(&doc) { empty() } else { doc })
}

fn layer_strict(path: &Path) -> Result<PyJson, String> {
    let Some(bytes) = layer_bytes(path)? else {
        return Ok(PyJson::Object(vec![("version".into(), PyJson::int(1)), ("projects".into(), PyJson::Object(Vec::new()))]));
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    pyjson::loads_strict(text).ok_or_else(|| format!("{}: not one strict JSON document", path.display()))
}

/// `registry.DEFAULT_MAX_SOURCE_BYTES`: the most of one layer read.
const MAX_LAYER_BYTES: u64 = 4 << 20;

/// One layer's bytes, None when it is not there.
fn layer_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fleetd_infra::fs::shared_target(path).and_then(|p| fleetd_infra::fs::read_no_follow(&p, MAX_LAYER_BYTES, false)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(os_error(&e, path)),
        Ok((bytes, _)) => Ok(Some(bytes)),
    }
}

/// Python's truth of a JSON value.
fn falsy(doc: &PyJson) -> bool {
    match doc {
        PyJson::Null => true,
        PyJson::Bool(b) => !b,
        PyJson::Int(digits) => digits.trim_start_matches('-').bytes().all(|b| b == b'0'),
        PyJson::Float(f) => *f == 0.0,
        PyJson::Str(s) => s.is_empty(),
        PyJson::Array(items) => items.is_empty(),
        PyJson::Object(pairs) => pairs.is_empty(),
    }
}

/// An `OSError`'s words as Python prints them: `<Type>: [Errno N] <strerror>: '<path>'`.
fn os_error(e: &std::io::Error, path: &Path) -> String {
    let text = e.to_string();
    let strerror = text.split(" (os error").next().unwrap_or(&text);
    match e.raw_os_error() {
        Some(n) => format!("{}: [Errno {n}] {strerror}: {}", fleetd_infra::unit_census::io_class(e), crate::settings::py_str(&path.to_string_lossy())),
        None => format!("{}: {strerror}", fleetd_infra::unit_census::io_class(e)),
    }
}


// ---------------------------------------------------------------- the writes

fn lock_wait(global: &Path) -> std::time::Duration {
    let settings = fleetd_store::SettingsDuty::new(global);
    let fold = settings.fold();
    let secs = fold
        .get("fleet")
        .and_then(|p| p.lookup("projects.lock_wait_s", None))
        .map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
        .and_then(|v| v.as_f64())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(10.0);
    fleetd_infra::time::safe_duration_secs(secs)
}

/// The token after `flag` (the guard already refused a flag with no value).
pub(crate) fn opt<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().position(|w| w == flag).and_then(|i| args.get(i + 1)).map(String::as_str)
}

/// `argv.guard_tail` as a `cli.run` answer: Some(the help or the refusal), None to proceed.
fn guarded(prog: &str, args: &[String], flags: &[&str], valued: &[&str], usage: &str) -> Option<fleetd_infra::duty::CliAnswer> {
    let (rc, said) = fleetd_infra::argv::guard_tail(prog, args, flags, valued, usage)?;
    Some(if rc == 0 { fleetd_infra::duty::CliAnswer::out(0, vec![said]) } else { fleetd_infra::duty::CliAnswer::refuse(rc, said) })
}

fn unchanged(line: String) -> Value {
    json!({"lines": [line.clone()], "notes": [], "rc": 0, "unchanged": line})
}

/// Finding, trying and setting what a project's landings ask, by a process at the caller's terminal, once `add` has nothing
/// against this checkout. None: the list alone is asked for (`--list-only`), or there is no commit to try anything on.
fn set_up(layers: &Layers, global: &Path, args: &[String], cwd: Option<&str>) -> Option<Value> {
    if args.is_empty() || args.iter().any(|a| a == "--list-only") {
        return None;
    }
    let only: Vec<String> = args.iter().filter(|a| *a != "--apply").cloned().collect();
    let preview = add_inner(layers, global, &only, cwd, None, true);
    let (path, name) = placed(args, cwd).ok()?; // fail-open-allow: add refuses it in its own words
    if preview.rc != 0 {
        return None;
    }
    let root = Path::new(&path);
    // Any commit at all, on a branch or a detached HEAD. A git that does not answer proves nothing.
    let any = trunk_git(root, &["rev-list", "-n1", "--all"], false);
    if any.ok() && any.out.trim().is_empty() {
        return Some(no_commit_yet(root).to_value());
    }
    let words = ["add".to_owned(), path, name].into_iter().chain(args[1..].iter().cloned()).collect::<Vec<_>>();
    Some(crate::project_setup::exec(global, &words))
}

/// A repository without a commit has nothing to test or to land on: the one line that makes the first, and sends it where
/// there is a remote to send it to.
fn no_commit_yet(root: &Path) -> fleetd_infra::duty::CliAnswer {
    let remotes = trunk_git(root, &["remote"], false).out;
    let remote = remotes.split_whitespace().find(|r| *r == "origin").or_else(|| remotes.split_whitespace().next());
    let push = remote.map_or_else(String::new, |r| format!(" && git push -u {r} HEAD"));
    let root = fleetd_infra::shell::quote(&root.display().to_string());
    fleetd_infra::duty::CliAnswer::refuse(1, format!(
        "fleet projects add: {root} has no commit yet. Nothing changed. Paste this, then run this command again:\n  cd {root} && git commit --allow-empty -m start{push}"
    ))
}

/// The checkout `add` names, as `os.path.expanduser`, then against the caller's folder, then `os.path.normpath`; and its name.
fn placed(args: &[String], cwd: Option<&str>) -> Result<(String, String), String> {
    let first = args.first().map_or("", String::as_str);
    let home = std::env::var("HOME").unwrap_or_default();
    let expanded = match first {
        "~" => home.clone(),
        p => p.strip_prefix("~/").map_or_else(|| p.to_string(), |rest| format!("{}/{rest}", home.trim_end_matches('/'))),
    };
    let raw = if expanded.starts_with('/') {
        expanded
    } else {
        match cwd.filter(|c| c.starts_with('/')) {
            Some(c) => format!("{}/{expanded}", c.trim_end_matches('/')),
            None => return Err("a relative path needs the caller's folder, which this call did not carry; name the checkout whole".into()),
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in raw.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let name = opt(args, "--name").unwrap_or_else(|| parts.last().copied().unwrap_or(""));
    Ok((format!("/{}", parts.join("/")), name.to_owned()))
}

fn add(layers: &Layers, global: &Path, args: &[String], cwd: Option<&str>, caller: Option<&Value>) -> fleetd_infra::duty::CliAnswer {
    add_inner(layers, global, args, cwd, caller, false)
}

fn add_inner(
    layers: &Layers,
    global: &Path,
    args: &[String],
    cwd: Option<&str>,
    caller: Option<&Value>,
    may_replace_trunk: bool,
) -> fleetd_infra::duty::CliAnswer {
    use fleetd_infra::duty::CliAnswer;
    use fleetd_store::registry_write::{register_git, Refusal as RegRefusal, Request};
    const ADD_USAGE: &str = "projects add <path> [--name NAME] [--reason TEXT] [--remote NAME] [--trunk refs/heads/BRANCH] [--test COMMAND|none] [--quick COMMAND|none] [--risky found|none|PATTERN,...] [--public yes|no] [--even-red] [--apply] | <path> --list-only [--apply]";
    if args.first().is_none_or(|s| s.starts_with('-')) {
        return CliAnswer::refuse(2, format!("usage: {ADD_USAGE}"));
    }
    if let Some(answer) = guarded("fleet projects add", &args[1..], &crate::project_setup::ADD_FLAGS, &crate::project_setup::ADD_VALUED, ADD_USAGE) {
        return answer;
    }
    let trunk = opt(args, "--trunk");
    if let Some(t) = trunk {
        if !(t.starts_with("refs/heads/") && t.len() > "refs/heads/".len()) {
            return CliAnswer::refuse(2, "fleet projects add: declare a full branch ref (refs/heads/BRANCH); no trunk is inferred".into());
        }
    }
    let (path, name) = match placed(args, cwd) {
        Ok(placed) => placed,
        Err(why) => return CliAnswer::refuse(2, format!("fleet projects add: {why}")),
    };
    let apply = args[1..].iter().any(|w| w == "--apply");
    let reason = opt(args, "--reason").unwrap_or("registered explicitly via `fleet projects add`").to_string();
    let wait = lock_wait(global);
    let refuse = |e: RegRefusal| match e {
        RegRefusal::ValueError(sentence) => CliAnswer::refuse(1, format!("fleet projects add: {sentence}")),
        RegRefusal::Unchanged(line) => CliAnswer::out(0, vec![line]),
    };
    let check_trunk = |root: &Path| -> Result<(), String> {
        let Some(t) = trunk else { return Ok(()) };
        if may_replace_trunk {
            // `project_setup::Setup::write` handles explicit `--trunk`/`--remote` replacement and records the prior
            // values for `forget`; still fail closed on a syntactically invalid branch ref here.
            if !trunk_git(root, &["check-ref-format", t], false).ok() {
                return Err(format!("{t} is not a literal git branch ref"));
            }
            return Ok(());
        }
        declare_trunk_config(root, t, opt(args, "--remote"), false).map(|_| ())
    };
    // One that was forgotten comes back as it was: its team and what else was written about it are kept with it.
    let archived = layer_strict(&layers.authored).ok().and_then(|auth| Some(auth.get("forgotten_projects")?.get(&name)?.get("record")?.get("path")?.as_str()? == path)); // fail-open-allow: the write door reads it again
    let mut restored = false;
    if archived == Some(true) {
        // Validate explicit --trunk fail-closed BEFORE restoring (never un-forget on a bad or conflicting ref).
        if let Err(why) = check_trunk(Path::new(&path)) {
            return CliAnswer::refuse(2, format!("fleet projects add: {why}"));
        }
        if !apply {
            return CliAnswer::out(0, vec![format!("fleet projects: dry-run add {name} ({path}): it was forgotten and comes back as it was"), "  repeat with --apply to register it".into()]);
        }
        if let Err(e) = fleetd_store::registry_write::restore(&layers.projection, &layers.authored, &name, true, wait) {
            return refuse(e);
        }
        restored = true;
    }
    let preview = Request { name: &name, path: &path, reason: &reason, apply: false, expect: None };
    let plan = match register_git(&layers.projection, &layers.authored, &preview, wait) {
        Ok(plan) => plan,
        Err(e) => return refuse(e),
    };
    let rec_path = plan.record.get("path").and_then(PyJson::as_str).unwrap_or("").to_string();
    // Validate explicit --trunk fail-closed BEFORE applying registry changes (never leave half-registered on bad ref).
    if let Err(why) = check_trunk(Path::new(&rec_path)) {
        return CliAnswer::refuse(2, format!("fleet projects add: {why}"));
    }
    let plan = if apply {
        let write = Request { name: &name, path: &path, reason: &reason, apply: true, expect: Some(plan.expect.as_str()) };
        match register_git(&layers.projection, &layers.authored, &write, wait) {
            Ok(written) => written,
            // On the list already (or just restored above): trunk declaration and team summary still run.
            Err(RegRefusal::Unchanged(_)) if trunk.is_some() || restored => plan,
            Err(e) => return refuse(e),
        }
    } else {
        plan
    };
    let field = |k: &str| plan.record.get(k).and_then(PyJson::as_str).unwrap_or("").to_string();
    let rec_path = field("path");
    let trunk_line = match trunk {
        Some(_) if may_replace_trunk => String::new(),
        Some(t) => match declare_trunk_config(Path::new(&rec_path), t, opt(args, "--remote"), apply) {
            Ok(decl) => format!(
                "  trunk: {} {} on {} (git config fab.trunkRef / fab.trunkRemote)",
                if apply { "declared" } else { "--apply declares" },
                decl.reference,
                decl.remote
            ),
            Err(why) => return CliAnswer::refuse(1, format!("fleet projects add: {why}")),
        },
        None => declare_trunk_line(Path::new(&rec_path), &field("name"), apply),
    };
    let project_name = field("name");
    let mut lines = vec![
        format!("fleet projects: {} add {project_name} ({rec_path})", if apply { "applied" } else { "dry-run" }),
        trunk_line,
    ];
    lines.extend(join_team(global, &project_name, caller, apply, wait));
    let engine_log = global.join("land").join(format!("{project_name}.jsonl"));
    let engine_running = engine_log.is_file() && !fleetd_land::log::Rows::lock_free(&engine_log);
    if let Some(line) = fleetd_release::units::user_unit_dir_for(Some(global))
        .and_then(|dir| fleetd_release::units::land_engine_start_hint(&dir, &project_name, engine_running))
    {
        lines.push(format!("  {line}"));
    }
    if !apply {
        lines.push("  repeat with --apply to register it".into());
    }
    CliAnswer::out(0, lines)
}

/// The first member of a project's new team, through `fleet team set` and by its own rule: only who may set a team is put on
/// one, so adding a project lets nobody into its main who could not go there before. A team that stands is left alone.
fn join_team(global: &Path, key: &str, caller: Option<&Value>, apply: bool, wait: std::time::Duration) -> Option<String> {
    use fleetd_seats::team;
    let name = caller?.get("name")?.as_str().filter(|n| !n.is_empty() && !n.contains(['/', ':']) && !n.starts_with('.'))?;
    if !apply {
        return Some(format!("  team: --apply makes {name} its lead, where nobody is on it yet and {name} may set teams"));
    }
    let read = team::home_policy(global).and_then(|policy| team::team_of(global, key, &policy));
    match read {
        Err(why) => return Some(format!("  team: not read ({why}). Next: fleet team {key}")),
        Ok(Some(stands)) => return Some(format!("  team: stands already, at version {}. Next: fleet team {key} says who is on it", stands.v)),
        Ok(None) => {}
    }
    // fail-open-allow: a person has no seat record, and then no model family is claimed for them
    let record = fleetd_infra::fs::read_no_follow(&global.join("fleetd-front/seats").join(format!("{name}.json")), 1 << 20, false).ok();
    let record = record.and_then(|(raw, _)| serde_json::from_slice::<Value>(&raw).ok()).unwrap_or_default();
    let family = record["family"].as_str().map(str::trim).filter(|f| !f.is_empty() && !f.contains(':')).unwrap_or("unknown");
    let words = ["team", "set", key, "--expect", "0", "--add", &format!("{name}:lead:{family}"), "--reason", "added the project", "--apply"].map(str::to_owned);
    let said = team::serve(global, &words, caller, wait);
    if said["rc"] == 0 {
        return Some(format!("  team: {name} leads it, so {name}'s changes may go in (fleet team {key} shows it and how to add others)"));
    }
    Some(format!("  team: nobody is on it, and {name} may not set teams. Next: a seat holding {} runs: fleet {} --apply",
        team::TEAM_GRANT, format_args!("team set {key} --expect 0 --add {name}:lead:{family} --reason TEXT")))
}

const TRUNK_SELECTION_ENV: [&str; 17] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS",
    "GIT_ALTERNATE_REFS", "GIT_REPLACE_REF_BASE",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrunkDeclaration {
    reference: String,
    remote: String,
}

fn first_line(s: &str) -> &str {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

pub(crate) fn trunk_git(root: &Path, args: &[&str], raw: bool) -> fleetd_tasks::git::Ran {
    let git = fleetd_tasks::git::Git { timeout: std::time::Duration::from_secs(10) };
    git.call(
        root,
        args,
        fleetd_tasks::git::How { raw, unset: &TRUNK_SELECTION_ENV, ..fleetd_tasks::git::How::default() },
    )
}

fn read_trunk_key<G>(root: &Path, key: &str, git: &mut G) -> Result<Option<String>, String>
where
    G: FnMut(&[&str], bool) -> fleetd_tasks::git::Ran,
{
    let ran = git(&["config", "--local", "--get-all", key], true);
    if ran.code == 1 && ran.out.is_empty() && ran.err.is_empty() {
        return Ok(None);
    }
    if ran.code != 0 || !ran.err.is_empty() {
        let why = first_line(&ran.err);
        let detail = if why.is_empty() { format!("git returned {}", ran.code) } else { why.to_owned() };
        return Err(format!("the trunk declaration in {} does not read ({key}): {detail}", root.display()));
    }
    let lines: Vec<&str> = ran.out.strip_suffix('\n').unwrap_or(&ran.out).split('\n').collect();
    if lines.len() > 1 {
        return Err(format!(
            "{key} holds {} values in {}; fix it by hand: git -C {} config --local --unset-all {key}",
            lines.len(),
            root.display(),
            root.display()
        ));
    }
    Ok(lines.first().map(|l| l.trim().to_owned()).filter(|s| !s.is_empty()))
}

fn declare_trunk_with<G>(
    root: &Path,
    reference: &str,
    remote: Option<&str>,
    apply: bool,
    mut git: G,
) -> Result<TrunkDeclaration, String>
where
    G: FnMut(&[&str], bool) -> fleetd_tasks::git::Ran,
{
    if !(reference.starts_with("refs/heads/") && reference.len() > "refs/heads/".len()) {
        return Err("declare a full branch ref (refs/heads/BRANCH); no trunk is inferred".into());
    }
    if !git(&["check-ref-format", reference], false).ok() {
        return Err(format!("{reference} is not a literal git branch ref"));
    }
    let fab_ref = read_trunk_key(root, "fab.trunkref", &mut git)?;
    let fab_remote = read_trunk_key(root, "fab.trunkremote", &mut git)?;
    let canonical = fab_ref.is_some();
    let (held_ref, held_remote) = if fab_ref.is_some() || fab_remote.is_some() {
        (fab_ref, fab_remote)
    } else {
        (
            read_trunk_key(root, "fleet.trunkref", &mut git)?,
            read_trunk_key(root, "fleet.trunkremote", &mut git)?,
        )
    };
    if let Some(hr) = held_ref.as_deref() {
        if hr != reference {
            return Err(format!(
                "{} already declares its trunk {hr}; trunk declare never replaces a declaration: git -C {} config --local fab.trunkRef {reference}",
                root.display(),
                root.display()
            ));
        }
    }
    if let (Some(want), Some(hr)) = (remote, held_remote.as_deref()) {
        let norm = if hr.is_empty() || hr == "." { "." } else { hr };
        if norm != want {
            return Err(format!(
                "{} already declares its trunk remote {norm}; trunk declare never replaces a declaration: git -C {} config --local fab.trunkRemote {want}",
                root.display(),
                root.display()
            ));
        }
    }
    let resolved_remote = match remote.map(str::to_owned).or_else(|| held_remote.clone()) {
        Some(r) if !r.is_empty() => r,
        _ => {
            let ran = git(&["remote"], false);
            if !ran.ok() {
                let why = first_line(&ran.err);
                let detail = if why.is_empty() { format!("rc {}", ran.code) } else { why.to_owned() };
                return Err(format!("the remotes of {} could not be listed ({detail})", root.display()));
            }
            let names: Vec<&str> = ran.out.split_whitespace().collect();
            if names.contains(&"origin") {
                "origin".to_owned()
            } else if names.len() == 1 {
                names[0].to_owned()
            } else if names.is_empty() {
                ".".to_owned()
            } else {
                return Err(format!(
                    "{} has remotes {} and none is origin, so which one the trunk lives on is a choice: git -C {} config --local fab.trunkRemote <remote>",
                    root.display(),
                    names.join(", "),
                    root.display()
                ));
            }
        }
    };
    let mut write: Vec<(&'static str, &str)> = Vec::new();
    if !(held_ref.is_some() && canonical) {
        write.push(("fab.trunkRef", reference));
    }
    if !(held_remote.is_some() && canonical) {
        write.push(("fab.trunkRemote", resolved_remote.as_str()));
    }
    if apply {
        let mut done: Vec<&'static str> = Vec::new();
        for (key, value) in &write {
            let ran = git(&["config", "--local", key, value], false);
            if !ran.ok() {
                for undo in &done {
                    let _ = git(&["config", "--local", "--unset-all", undo], false);
                }
                let why = first_line(&ran.err);
                let detail = if why.is_empty() { format!("rc {}", ran.code) } else { why.to_owned() };
                return Err(format!(
                    "git config --local {key} {value} did not take in {}: {detail}; nothing this call wrote is kept",
                    root.display()
                ));
            }
            done.push(*key);
        }
    }
    drop(write);
    Ok(TrunkDeclaration {
        reference: reference.to_owned(),
        remote: resolved_remote,
    })
}

fn declare_trunk_config(root: &Path, reference: &str, remote: Option<&str>, apply: bool) -> Result<TrunkDeclaration, String> {
    declare_trunk_with(root, reference, remote, apply, |args, raw| trunk_git(root, args, raw))
}

fn declare_trunk_line(root: &Path, name: &str, apply: bool) -> String {
    let cure = format!("fleet projects add {} --name {name} --trunk refs/heads/<branch> --apply", root.display());
    let mut git = |args: &[&str], raw: bool| trunk_git(root, args, raw);
    let existing = (|| -> Result<Option<(String, Option<String>)>, String> {
        let fab_ref = read_trunk_key(root, "fab.trunkref", &mut git)?;
        let fab_remote = read_trunk_key(root, "fab.trunkremote", &mut git)?;
        let (r_ref, r_rem) = if fab_ref.is_some() || fab_remote.is_some() {
            (fab_ref, fab_remote)
        } else {
            (
                read_trunk_key(root, "fleet.trunkref", &mut git)?,
                read_trunk_key(root, "fleet.trunkremote", &mut git)?,
            )
        };
        if r_ref.is_none() && r_rem.is_none() {
            return Ok(None);
        }
        let branch = r_ref
            .as_deref()
            .and_then(|r| r.strip_prefix("refs/heads/").or(Some(r)))
            .map(str::to_owned);
        let remote = r_rem
            .map(|r| if r.is_empty() || r == "." { ".".to_owned() } else { r })
            .unwrap_or_else(|| "origin".to_owned());
        Ok(Some((remote, branch)))
    })();
    match existing {
        Err(exc) => return format!("  trunk: not declared ({exc}): {cure}"),
        Ok(Some((remote, branch))) => {
            let what = branch.map_or_else(|| "the base branch".to_owned(), |b| format!("refs/heads/{b}"));
            return format!("  trunk: declared ({what} on {remote})");
        }
        Ok(None) => {}
    }
    // Infer the fallback trunk branch from refs/heads/main, origin/HEAD, master, else refuse without guessing.
    let base = if git(&["rev-parse", "--verify", "-q", "refs/heads/main"], false).ok() {
        "main".to_owned()
    } else {
        let head = git(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"], false);
        if let Some(b) = head.ok().then(|| head.out.strip_prefix("refs/remotes/origin/")).flatten().filter(|b| !b.is_empty()) {
            b.to_owned()
        } else if git(&["rev-parse", "--verify", "-q", "refs/heads/master"], false).ok()
            || git(&["rev-parse", "--verify", "-q", "refs/remotes/origin/master"], false).ok()
        {
            "master".to_owned()
        } else {
            "main".to_owned()
        }
    };
    let remote_tracking = format!("refs/remotes/origin/{base}");
    let local_ref = format!("refs/heads/{base}");
    let (ref_name, remote) = if git(&["rev-parse", "--verify", "-q", &format!("{remote_tracking}^{{commit}}")], false).ok() {
        (local_ref, "origin".to_owned())
    } else if git(&["rev-parse", "--verify", "-q", &format!("{local_ref}^{{commit}}")], false).ok() {
        let remotes = git(&["remote"], false);
        if remotes.ok() && remotes.out.trim().is_empty() {
            (local_ref, ".".to_owned())
        } else {
            return format!(
                "  trunk: none declared, and the trunk it would fall back to does not read (fallback {remote_tracking} does not read here): {cure}"
            );
        }
    } else {
        return format!(
            "  trunk: none declared, and the trunk it would fall back to does not read (fallback {local_ref} does not read here): {cure}"
        );
    };
    match declare_trunk_config(root, &ref_name, Some(&remote), apply) {
        Ok(said) => format!(
            "  trunk: {} {} on {} (git config fab.trunkRef / fab.trunkRemote)",
            if apply { "declared" } else { "--apply declares" },
            said.reference,
            said.remote
        ),
        Err(exc) => format!("  trunk: not declared ({exc}): {cure}"),
    }
}

fn state(layers: &Layers, global: &Path, args: &[String], by: &str) -> Value {
    use fleetd_store::registry_write::{set_state, Refusal as RegRefusal, StateRequest, STATE_COLOURS};
    const STATE_USAGE: &str = "projects state [<name> (green|yellow|orange|red|clear) [--reason TEXT] [--apply]]";
    let refuse = |rc: i32, note: String| json!({"lines": [], "notes": [note], "rc": rc});
    if args.is_empty() {
        return authored_lights(layers);
    }
    if args.len() < 2 || args[1].starts_with('-') {
        return refuse(2, format!("usage: {STATE_USAGE}"));
    }
    if let Some(answer) = guarded("fleet projects state", &args[2..], &["--apply"], &["--reason"], STATE_USAGE) {
        return answer.to_value();
    }
    let (name, colour) = (args[0].as_str(), args[1].as_str());
    let apply = args[2..].iter().any(|a| a == "--apply");
    let reason = opt(args, "--reason");
    if colour != "clear" && reason.is_none_or(str::is_empty) {
        return refuse(2, "fleet projects state: a colour needs --reason (what decided it, and what would change it back)".into());
    }
    if colour != "clear" && reason.unwrap_or("").trim().is_empty() {
        return refuse(1, "fleet projects state: a colour needs a reason (what decided it, and what would change it back)".into());
    }
    if colour != "clear" && !STATE_COLOURS.contains(&colour) {
        return refuse(1, format!("fleet projects state: colour must be one of {} (or 'clear' to hand the light back to the scan)", STATE_COLOURS.join(", ")));
    }
    let req = StateRequest { name, colour, reason: reason.unwrap_or(""), by, apply };
    match set_state(&layers.projection, &layers.authored, &req, lock_wait(global)) {
        Ok(change) => {
            let col = |s: &Option<PyJson>| s.as_ref().and_then(|s| s.get("colour")).and_then(PyJson::as_str).unwrap_or("(the scan's)").to_string();
            let mut lines = vec![format!("fleet projects state: {} {name} {} -> {}", if apply { "applied" } else { "dry-run" }, col(&change.was), col(&change.now))];
            if !apply {
                lines.push("  repeat with --apply to author it".into());
            }
            json!({"lines": lines, "notes": [], "rc": 0})
        }
        Err(RegRefusal::Unchanged(line)) => unchanged(line),
        Err(RegRefusal::ValueError(e)) => refuse(1, format!("fleet projects state: {e}")),
    }
}

/// Bare `fleet projects state`: every authored light, by name, with who set it, how long ago and why.
fn authored_lights(layers: &Layers) -> Value {
    let refuse = |why: String| json!({"lines": [], "notes": [format!("fleet projects state: registry UNKNOWN: {why}")], "rc": 1});
    let (reg, auth) = match layers.merged() {
        Ok(read) => read,
        Err(why) => return refuse(why),
    };
    let Some(PyJson::Object(records)) = reg.get("projects") else {
        return refuse("registry project population is malformed".into());
    };
    let mut records: Vec<&(String, PyJson)> = records.iter().collect();
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let now = now();
    let mut rows: Vec<[String; 5]> = Vec::new();
    for (key, rec) in records {
        let path = rec.get("path").and_then(PyJson::as_str);
        let Ok(Some(said)) = authored_entry(&auth, key, path).map(|e| e.and_then(|e| e.get("state"))) else { continue };
        let Some(colour) = said.get("colour").and_then(PyJson::as_str).filter(|c| fleetd_store::registry_write::STATE_COLOURS.contains(c)) else { continue };
        let text = |k: &str| said.get(k).and_then(PyJson::as_str).unwrap_or("").to_string();
        let ts = match said.get("ts") {
            Some(PyJson::Int(d)) => d.parse::<f64>().ok().filter(|t| *t != 0.0),
            Some(PyJson::Float(f)) if *f != 0.0 => Some(*f),
            _ => None,
        };
        let age = match ts {
            None => "never".to_string(),
            Some(t) if (now - t) / 86400.0 < 1.0 => "today".to_string(),
            Some(t) if (now - t) / 86400.0 < 2.0 => "1d".to_string(),
            Some(t) => format!("{}d", ((now - t) / 86400.0) as i64),
        };
        let by = Some(text("by")).filter(|b| !b.is_empty()).unwrap_or_else(|| "-".into());
        rows.push([key.clone(), colour.to_string(), by, age, text("reason")]);
    }
    if rows.is_empty() {
        return json!({"lines": ["fleet projects state: no project light is authored — every one is whatever the scan last saw"], "notes": [], "rc": 0});
    }
    let mut w = [0usize; 4];
    for r in &rows {
        for (i, width) in w.iter_mut().enumerate() {
            *width = (*width).max(r[i].chars().count());
        }
    }
    let lines: Vec<String> = rows
        .iter()
        .map(|r| {
            let head = (0..4).map(|i| format!("{}{}", r[i], " ".repeat(w[i] - r[i].chars().count()))).collect::<Vec<_>>().join("  ");
            if r[4].is_empty() { head } else { format!("{head}  {}", r[4]) }
        })
        .collect();
    json!({"lines": lines, "notes": [], "rc": 0})
}

fn credhomes(layers: &Layers) -> Value {
    let refuse = |why: String| json!({"lines": [], "notes": [format!("fleet projects credhome: registry UNKNOWN: {why} — no project binds a credhome")], "rc": 1});
    let (reg, auth) = match layers.merged() {
        Ok(read) => read,
        Err(why) => return refuse(why),
    };
    let Some(PyJson::Object(records)) = reg.get("projects") else {
        return refuse("registry project population is malformed".into());
    };
    let mut records: Vec<&(String, PyJson)> = records.iter().collect();
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let mut rows: Vec<(&str, &str, String, String)> = Vec::new();
    for (key, rec) in records {
        if !matches!(rec, PyJson::Object(_)) {
            continue;
        }
        let said = authored_entry(&auth, key, rec.get("path").and_then(PyJson::as_str)).ok().flatten().and_then(|e| e.get("credhome"));
        let bound = said.and_then(|s| s.get("value")).and_then(PyJson::as_str).filter(|v| !v.is_empty());
        rows.push(match bound {
            Some(value) => {
                let reason = said.and_then(|s| s.get("reason")).and_then(PyJson::as_str).unwrap_or("");
                (key.as_str(), "*", value.to_string(), reason.to_string())
            }
            None => (key.as_str(), "", "-".into(), String::new()),
        });
    }
    if rows.is_empty() {
        return json!({"lines": ["fleet projects credhome: no projects in the registry"], "notes": [], "rc": 0});
    }
    let pad = |s: &str, w: usize| format!("{s}{}", " ".repeat(w.saturating_sub(s.chars().count())));
    let w0 = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0) + 1;
    let w1 = rows.iter().map(|r| r.2.chars().count()).max().unwrap_or(0);
    let mut lines: Vec<String> = rows
        .iter()
        .map(|(key, star, value, reason)| {
            let head = format!("{}  {}", pad(&format!("{key}{star}"), w0), pad(value, w1));
            if reason.is_empty() { head } else { format!("{head}  {reason}") }
        })
        .collect();
    lines.push("  (* authored. An unmarked '-' project has no binding — its lead's launch picks the home it would have anyway.)".into());
    json!({"lines": lines, "notes": [], "rc": 0})
}

const MEMBERSHIP_USAGE: &str = "projects forget <name> [--apply] | restore <name> [--apply] | forgotten | repoint <name> --from PATH (--to PATH | --undo) [--apply]";

fn membership_answer(verb: &str, name: &str, apply: bool, outcome: Result<String, fleetd_store::registry_write::Refusal>) -> Value {
    use fleetd_store::registry_write::Refusal as RegRefusal;
    match outcome {
        Ok(path) => {
            let mut lines = vec![format!("fleet projects: {} {verb} {name} ({path}) — project files are untouched", if apply { "applied" } else { "dry-run" })];
            if !apply {
                lines.push("  repeat with --apply to change registry membership".into());
            }
            json!({"lines": lines, "notes": [], "rc": 0})
        }
        Err(RegRefusal::Unchanged(line)) => unchanged(line),
        Err(RegRefusal::ValueError(e)) => json!({"lines": [], "notes": [format!("fleet projects: {e}")], "rc": 1}),
    }
}

fn membership_by_name(
    verb: &str,
    layers: &Layers,
    global: &Path,
    args: &[String],
    door: fn(&Path, &Path, &str, bool, std::time::Duration) -> Result<String, fleetd_store::registry_write::Refusal>,
) -> Value {
    if args.len() < 2 || args[1].starts_with('-') {
        return json!({"lines": [], "notes": [format!("usage: {MEMBERSHIP_USAGE}")], "rc": 2});
    }
    let tail = &args[2..];
    let prog = format!("fleet projects {verb}");
    if let Some(answer) = guarded(&prog, tail, &["--apply"], &[], MEMBERSHIP_USAGE) {
        return answer.to_value();
    }
    let (name, apply) = (args[1].as_str(), tail.iter().any(|a| a == "--apply"));
    membership_answer(verb, name, apply, door(&layers.projection, &layers.authored, name, apply, lock_wait(global)))
}

fn forget(layers: &Layers, global: &Path, args: &[String]) -> Value {
    use fleetd_store::registry_write as registry;
    if args.iter().any(|a| a == "--list-only") {
        let words: Vec<String> = args.iter().filter(|a| *a != "--list-only").cloned().collect();
        return membership_by_name("forget", layers, global, &words, registry::forget_standing);
    }
    let name = args.get(1).map_or("", String::as_str);
    let listed = layers.rows().ok().and_then(|rows| rows.into_iter().find(|(n, _)| n == name)); // fail-open-allow: the list's own refusal is said below
    let Some((_, path)) = listed.filter(|(_, path)| Path::new(path).exists()) else {
        return membership_by_name("forget", layers, global, args, registry::forget);
    };
    if let Some(answer) = guarded("fleet projects forget", &args[2..], &["--apply", "--keep-log"], &[], MEMBERSHIP_USAGE) {
        return answer.to_value();
    }
    let words = ["forget".to_owned(), path, name.to_owned()].into_iter().chain(args[2..].iter().cloned()).collect::<Vec<_>>();
    crate::project_setup::exec(global, &words)
}

/// `fleet projects remove-clone PATH [--dry-run] [--apply [--losing CODE]]`: delegates to the one whole-clone removal door
/// (`fleetd_gates::commitguard::remove_clone`) so callers can remove clean standalone clones whose `.git/hooks`
/// were frozen read-only by the leak guard.
fn remove_clone(layers: &Layers, global: &Path, args: &[String], cwd: Option<&str>, by: &str) -> Value {
    let estate = fleetd_release::release_follower::estate_root(global);
    let ctx = fleetd_gates::commitguard::remove_clone::Context {
        estate: &estate,
        global,
        projection: &layers.projection,
        authored: &layers.authored,
        cwd: cwd.map(Path::new),
        by,
    };
    let (rc, lines, notes) = fleetd_gates::commitguard::remove_clone::run_for_projects(&ctx, args);
    json!({"lines": lines, "notes": notes, "rc": rc})
}

fn repoint(layers: &Layers, global: &Path, args: &[String]) -> Value {
    use fleetd_store::registry_write::{repoint as repoint_door, RepointRequest};
    let usage = || json!({"lines": [], "notes": [format!("usage: {MEMBERSHIP_USAGE}")], "rc": 2});
    if args.len() < 2 || args[1].starts_with('-') {
        return usage();
    }
    let tail = &args[2..];
    if let Some(answer) = guarded("fleet projects repoint", tail, &["--apply", "--undo"], &["--from", "--to"], MEMBERSHIP_USAGE) {
        return answer.to_value();
    }
    let has = |flag: &str| tail.iter().any(|a| a == flag);
    if !has("--from") || has("--to") == has("--undo") {
        return usage();
    }
    let name = args[1].as_str();
    let apply = has("--apply");
    let req = RepointRequest { name, source: opt(tail, "--from").unwrap_or(""), target: opt(tail, "--to"), undo: has("--undo"), apply };
    membership_answer("repoint", name, apply, repoint_door(&layers.projection, &layers.authored, &req, lock_wait(global)))
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn sessions_handles_i128_overflow_without_panic() {
        let sess = PyJson::Object(vec![
            ("a".into(), PyJson::Int(i128::MAX.to_string())),
            ("b".into(), PyJson::int(1)),
        ]);
        let (total, harnesses) = sessions(Some(&sess));
        assert!(!total.is_empty());
        assert_eq!(harnesses, "a+b");
    }

    #[test]
    fn declare_trunk_rolls_back_first_key_when_second_write_fails() {
        let dir = std::env::temp_dir().join(format!("g5-trunk-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let init = trunk_git(&dir, &["init", "-q"], false);
        assert!(init.ok(), "{init:?}");

        // Inject a failure on the second config write (`fab.trunkRemote`) after `fab.trunkRef` already succeeded.
        let err = declare_trunk_with(&dir, "refs/heads/main", None, true, |args, raw| {
            if args.len() == 4 && args[0] == "config" && args[1] == "--local" && args[2] == "fab.trunkRemote" {
                return fleetd_tasks::git::Ran {
                    code: 4,
                    out: String::new(),
                    err: "simulated lock failure".into(),
                };
            }
            trunk_git(&dir, args, raw)
        })
        .unwrap_err();
        assert!(err.contains("nothing this call wrote is kept"), "{err}");

        // Neither key may remain in repo-local git config after rollback.
        let got_ref = trunk_git(&dir, &["config", "--local", "--get-all", "fab.trunkRef"], false);
        let got_rem = trunk_git(&dir, &["config", "--local", "--get-all", "fab.trunkRemote"], false);
        assert_eq!(got_ref.code, 1, "fab.trunkRef leaked after rollback: {got_ref:?}");
        assert_eq!(got_rem.code, 1, "fab.trunkRemote leaked after rollback: {got_rem:?}");

        // Malformed ref fails closed before any write.
        let bad = declare_trunk_config(&dir, "refs/heads/bad..name", None, true).unwrap_err();
        assert!(bad.contains("not a literal git branch ref"), "{bad}");
        let bare = declare_trunk_config(&dir, "main", None, true).unwrap_err();
        assert!(bare.contains("declare a full branch ref"), "{bare}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod join_team_tests {
    use super::*;

    /// danger: refusal: a seat that may set no team adds a repository and is let into its main by that alone
    #[test]
    fn who_adds_a_project_leads_it_only_where_they_may_set_teams() {
        let home = std::env::temp_dir().join(format!("join-team-{}", std::process::id()));
        let global = home.join(".fleet/_global");
        std::fs::create_dir_all(home.join(".fab/_global")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("registry.json"), json!({"version": 1, "projects": {"demo": {"name": "demo", "path": &home}}}).to_string()).unwrap();
        let ask = |name: &str, caps: Value| join_team(&global, "demo", Some(&json!({"name": name, "capabilities": caps})), true, std::time::Duration::from_secs(1)).unwrap();
        let team = || fleetd_seats::team::team_of(&global, "demo", &fleetd_seats::team::home_policy(&global).unwrap()).unwrap();
        let said = ask("builder", json!(["settings.set"]));
        assert!(said.contains("may not set teams") && said.contains("--add builder:lead:unknown") && team().is_none(), "{said}");
        let said = ask("admin", json!(["seats.manage"]));
        assert!(said.contains("admin leads it") && team().and_then(|t| t.lead()).as_deref() == Some("admin"), "{said}");
        let said = ask("other", json!(["seats.manage"]));
        assert!(said.contains("stands already") && team().unwrap().members.len() == 1, "{said}");
        std::fs::remove_dir_all(&home).unwrap();
    }
}

#[cfg(test)]
mod add_realm_read_tests {
    use super::*;

    fn init_repo(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        let git = |args: &[&str]| {
            let ran = trunk_git(root, args, false);
            assert!(ran.ok(), "{args:?}: {}", ran.err);
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("README.md"), "hi\n").unwrap();
        git(&["add", "README.md"]);
        git(&["-c", "user.name=a", "-c", "user.email=a@example.invalid", "commit", "-qm", "init"]);
    }

    fn setup_forgotten(tag: &str) -> (PathBuf, PathBuf, PathBuf, Layers) {
        let home = std::env::temp_dir().join(format!("projects-add-14935-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let global = home.join(".fleet/_global");
        let state_root = global.join("fleetd-front");
        let fab_global = home.join(".fab/_global");
        let repo = home.join("shop");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        init_repo(&repo);
        let layers = Layers {
            projection: global.join("registry.json"),
            authored: fab_global.join("projects.json"),
        };
        let words: Vec<String> = [repo.to_str().unwrap(), "--list-only", "--apply"].into_iter().map(str::to_owned).collect();
        let first = add(&layers, &global, &words, None, None);
        assert_eq!(first.rc, 0, "initial add failed: {first:?}");
        let forgot = fleetd_store::registry_write::forget_standing(
            &layers.projection,
            &layers.authored,
            "shop",
            true,
            std::time::Duration::from_secs(5),
        );
        assert!(forgot.is_ok(), "forget failed: {forgot:?}");
        // Mirror `project_setup::forget` unsetting repo-local trunk config.
        let _ = trunk_git(&repo, &["config", "--local", "--unset-all", "fab.trunkRef"], false);
        let _ = trunk_git(&repo, &["config", "--local", "--unset-all", "fab.trunkRemote"], false);
        (home, global, repo, layers)
    }

    /// danger: refusal: bad `--trunk` on a forgotten project must fail closed without restoring it in the registry
    #[test]
    fn forgotten_project_bad_trunk_fails_closed_without_restoring() {
        let (home, global, repo, layers) = setup_forgotten("bad-trunk");
        let words: Vec<String> = [
            repo.to_str().unwrap(),
            "--trunk",
            "refs/heads/bad..ref",
            "--list-only",
            "--apply",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let res = add(&layers, &global, &words, None, None);
        assert_eq!(res.rc, 2, "bad --trunk must refuse at rc 2: {res:?}");
        let auth = layer_strict(&layers.authored).unwrap();
        assert!(
            auth.get("forgotten_projects").and_then(|f| f.get("shop")).is_some(),
            "bad --trunk mutated registry and un-forgot shop: {auth:?}"
        );
        let rows = layers.rows().unwrap();
        assert!(
            !rows.iter().any(|(n, _)| n == "shop"),
            "bad --trunk restored shop into active merged registry: {rows:?}"
        );
        // Dry-run with bad --trunk must also refuse instead of reporting rc 0.
        let dry_words: Vec<String> = [
            repo.to_str().unwrap(),
            "--trunk",
            "refs/heads/bad..ref",
            "--list-only",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let dry = add(&layers, &global, &dry_words, None, None);
        assert_eq!(dry.rc, 2, "dry-run bad --trunk on forgotten project must refuse: {dry:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: false-green: re-adding a forgotten project without `--trunk` must not lie "no change needed" or skip trunk declaration
    #[test]
    fn forgotten_project_readd_without_trunk_applies_and_declares_trunk() {
        let (home, global, repo, layers) = setup_forgotten("readd-no-trunk");
        let words: Vec<String> = [repo.to_str().unwrap(), "--list-only", "--apply"].into_iter().map(str::to_owned).collect();
        let res = add(&layers, &global, &words, None, None);
        assert_eq!(res.rc, 0, "re-add failed: {res:?}");
        let joined = res.lines.join("\n");
        assert!(
            joined.contains("applied add shop") && !joined.contains("no change needed"),
            "restored forgotten project lied unchanged or skipped applied summary: {joined}"
        );
        let got_ref = trunk_git(&repo, &["config", "--local", "--get", "fab.trunkRef"], false);
        assert_eq!(got_ref.out.trim(), "refs/heads/main", "re-add skipped declaring fab.trunkRef: {got_ref:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: refusal: `fleet projects add PATH --trunk NEW` must reach project-setup when overriding an existing declaration, while `--list-only` still refuses
    #[test]
    fn set_up_allows_trunk_override_for_project_setup_while_list_only_refuses() {
        let home = std::env::temp_dir().join(format!("projects-add-14935-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let global = home.join(".fleet/_global");
        let fab_global = home.join(".fab/_global");
        let repo = home.join("shop");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        init_repo(&repo);
        assert!(trunk_git(&repo, &["config", "--local", "fab.trunkRef", "refs/heads/master"], false).ok());
        assert!(trunk_git(&repo, &["config", "--local", "fab.trunkRemote", "origin"], false).ok());
        let layers = Layers {
            projection: global.join("registry.json"),
            authored: fab_global.join("projects.json"),
        };
        let args: Vec<String> = [repo.to_str().unwrap(), "--trunk", "refs/heads/main"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let setup_ans = set_up(&layers, &global, &args, None);
        assert!(
            setup_ans.as_ref().is_some_and(|v| v.get("exec").is_some()),
            "set_up blocked project-setup on explicit --trunk override: {setup_ans:?}"
        );
        let list_only_args: Vec<String> = [repo.to_str().unwrap(), "--trunk", "refs/heads/main", "--list-only"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let list_only = add(&layers, &global, &list_only_args, None, None);
        assert_eq!(list_only.rc, 2, "--list-only must still refuse replacing an existing declaration: {list_only:?}");
        let bad_args: Vec<String> = [repo.to_str().unwrap(), "--trunk", "refs/heads/bad..ref"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(set_up(&layers, &global, &bad_args, None), None, "set_up must still refuse malformed --trunk");
        let _ = std::fs::remove_dir_all(&home);
    }
}
