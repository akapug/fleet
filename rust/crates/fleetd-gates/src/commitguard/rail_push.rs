//! ```text
//!     push-land [remote [url]]     a trunk push that drops trunk work the pusher never saw, or carries held history
//!     lease-fence [remote [url]]   a lane push by a seat whose lease moved away; then lane-base and authorship ride it
//!     push-tests [remote [url]]    a trunk push whose selected tests show a NEW red
//! ```

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleetd_store::settings::catalog::Catalog;
use fleetd_store::registry_publish::forkparent;
use fleetd_store::settings::products::Product;
use fleetd_infra::pyjson::PyJson;
use serde_json::Value;

use super::git::Repo;
use crate::land::{push_land::push_land_verdict, shared::trunk_destination};

const LANE_PREFIX: &str = "lane/";
const SEAT_ENV: [&str; 3] = ["FLEET_CHAT_NAME", "FAB_CHAT_NAME", "MELD_CHAT_NAME"];
const CLAIMS_KEY: &str = "push.lease_fence.claims_file";
/// Ref template for lease-fence rescue branches.
const RESCUE_TEMPLATE: &str = "lane/{lane}-rescue-g{generation}-{short}";
const UNREAD_OUT: &str = "way out: `git fetch origin main` so the trunk this push replaces is readable here, then push again";

/// One pre-push ref line: (local ref, local sha, remote ref, remote sha).
type Push = [String; 4];

fn is_zero(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

fn pushes(stdin: &mut dyn Read) -> Result<(String, Vec<Push>), String> {
    let mut raw = String::new();
    stdin.read_to_string(&mut raw).map_err(|e| format!("git's pre-push ref lines did not read ({e})"))?;
    let lines = super::hostpath::ref_records(&raw)?;
    Ok((raw, lines))
}

/// The settings the rungs read, from the fab and fleet products over this fleet home, for this checkout's project.
struct Settings {
    fab: Product,
    fleet: Product,
    project: Option<String>,
}

impl Settings {
    fn at(global: &Path, top: &Path) -> Settings {
        let fab_home = fleetd_infra::fabhome::for_global(global);
        let project = fleetd_infra::routeread::project_of(top, &global.join("registry.json")).ok().flatten();
        Settings {
            fab: Product::fab(&fab_home, Some(global), Catalog::shipped_fab()),
            fleet: Product::fleet(global, Some(&fab_home), Catalog::shipped_fleet_arc()),
            project,
        }
    }

    /// A fab setting and where its value came from.
    fn fab(&self, key: &str) -> Option<(Value, String)> {
        self.fab.lookup(key, self.project.as_deref()).map(|(v, source)| (json(&v), source))
    }

    fn fab_value(&self, key: &str) -> Option<Value> {
        self.fab(key).map(|(v, _)| v)
    }

    fn fleet(&self, key: &str) -> Option<Value> {
        self.fleet.lookup(key, None).map(|(v, _)| json(&v))
    }
}

/// A setting's value as serde holds it (an integer's digits as its number, a float past JSON's range as null).
/// A custody book row, or a lane record's move story.
type Row = serde_json::Map<String, Value>;

fn json(v: &PyJson) -> Value {
    match v {
        PyJson::Null => Value::Null,
        PyJson::Bool(b) => Value::Bool(*b),
        PyJson::Int(digits) => digits.parse::<i64>().map(Value::from).or_else(|_| digits.parse::<u64>().map(Value::from))
            .unwrap_or_else(|_| digits.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map_or(Value::Null, Value::Number)),
        PyJson::Float(f) => serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number),
        PyJson::Str(s) => Value::String(s.clone()),
        PyJson::Array(items) => Value::Array(items.iter().map(json).collect()),
        PyJson::Object(pairs) => Value::Object(pairs.iter().map(|(k, v)| (k.clone(), json(v))).collect()),
    }
}

fn say(err: &mut dyn Write, line: &str) {
    let _ = writeln!(err, "{line}");
}

// ------------------------------------------------------------------------------------------------------------- push-land

const LAND_RUNG: &str = "[fab push-land]";

pub fn push_land(args: &[String], repo: &Repo, global: &Path, stdin: &mut dyn Read, err: &mut dyn Write) -> i32 {
    let refuse = |err: &mut dyn Write, detail: &str| {
        say(err, &format!("{LAND_RUNG} REFUSED: {detail}"));
        1
    };
    let Some(top) = repo.toplevel() else {
        return refuse(err, "the pushing repository cannot be identified, so whether this push drops trunk work is UNMEASURED\nway out: push from inside the repository's worktree, where `git rev-parse --show-toplevel` answers");
    };
    let lines = match pushes(stdin) {
        Ok((_, lines)) => lines,
        Err(why) => return refuse(err, &format!("the push-land rung could not complete its reads ({why})\n{UNREAD_OUT}")),
    };
    if lines.is_empty() {
        return 0;
    }
    let trunk = trunk_destination(&top);
    let remote = args.first().map(String::as_str).unwrap_or("");
    let fab_home = fleetd_infra::fabhome::for_global(global);
    for [_, new, rref, old] in &lines {
        if *rref != trunk || is_zero(new) {
            continue;
        }
        let (refused, notes) = push_land_verdict(&fab_home, &top, new, old, remote);
        for note in notes {
            say(err, &format!("{LAND_RUNG} {note}"));
        }
        if let Some(detail) = refused {
            return refuse(err, &detail);
        }
    }
    0
}

// ----------------------------------------------------------------------------------------------------------- lease-fence

const FENCE_RUNG: &str = "[fab lease-fence]";

pub(super) fn seat(repo: &Repo) -> Option<String> {
    let raw = SEAT_ENV.iter().find_map(|k| repo.var(k))?;
    (raw.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))).then_some(raw)
}

#[derive(Debug, Default)]
struct Record {
    generation: i64,
    holder: Option<String>,
    fence: Option<i64>,
    moves: Vec<Row>,
    left: Vec<(String, i64)>,
}

impl Record {
    fn left(&self, who: &str) -> Option<i64> {
        self.left.iter().rev().find(|(w, _)| w == who).map(|(_, g)| *g)
    }
}

/// The lane record in the common config, one read (`git config --get-regexp`); an absent record is the default.
fn lane_record(repo: &Repo, common: &Path, lane: &str) -> Result<Record, String> {
    let config = common.join("config");
    let escaped: String = lane.chars().map(|c| if c == '.' { "\\.".to_owned() } else { c.to_string() }).collect();
    let pattern = format!("^branch\\.lane/{escaped}\\.fablease");
    let o = repo.git(&["config", "--file", &config.to_string_lossy(), "--get-regexp", &pattern]);
    let mut rec = Record::default();
    if o.rc == Some(1) && o.out.is_empty() {
        return Ok(rec);
    }
    if !o.ok() {
        return Err(format!("the lane record branch.lane/{lane}.fabLease* did not read ({})", if o.err_text().is_empty() { format!("rc {:?}", o.rc) } else { o.err_text() }));
    }
    let prefix = format!("branch.lane/{lane}.");
    for line in o.text().lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        let Some(name) = key.strip_prefix(&prefix) else { continue };
        let number = |v: &str| v.trim().parse::<i64>().map(|n| n.max(0)).map_err(|_| format!("the lane record branch.lane/{lane}.{name} is not a number"));
        match name.to_ascii_lowercase().as_str() {
            "fableasegeneration" => rec.generation = number(value)?,
            "fableasefence" => rec.fence = Some(number(value)?),
            "fableaseholder" => rec.holder = Some(value.to_owned()).filter(|v| !v.is_empty()),
            "fableaseleft" => {
                if let Some((who, gen)) = value.rsplit_once(' ') {
                    if !who.is_empty() && !gen.is_empty() && gen.bytes().all(|b| b.is_ascii_digit()) {
                        rec.left.push((who.to_owned(), gen.parse().unwrap_or(0)));
                    }
                }
            }
            "fableasemove" => {
                if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(value) {
                    rec.moves.push(m);
                }
            }
            _ => {}
        }
    }
    Ok(rec)
}

fn legacy_claims_file(repo: &Repo, s: &Settings) -> Option<(&'static str, PathBuf)> {
    if let Some(dir) = repo.var("FAB_CHAT_DIR") {
        return Some(("FAB_CHAT_DIR", Path::new(&dir).join(".claims.json")));
    }
    match s.fab(CLAIMS_KEY) {
        Some((Value::String(path), source)) if source.contains("override") && !path.is_empty() => {
            Some((CLAIMS_KEY, PathBuf::from(path)))
        }
        _ => None,
    }
}

/// Use the same validated settings as the writer. A legacy name may agree, but cannot select a second book.
fn claims_file(root: &Path, legacy: Option<(&str, PathBuf)>) -> Result<PathBuf, String> {
    let book = fleetd_infra::claimsbook::path(root)?;
    if let Some((name, path)) = legacy.filter(|(_, path)| path != &book) {
        return Err(format!("{name} names {}, but the native custody book is {}; align or unset {name}", path.display(), book.display()));
    }
    Ok(book)
}

fn ledger_grant(path: &Path, resource: &str) -> Result<(Option<Row>, Option<Row>), String> {
    let raw = match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(e) => return Err(e.to_string()),
    };
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("claim state is unreadable: {e}"))?;
    let Value::Object(book) = doc else { return Err("claim state is unreadable: expected an object".into()) };
    let Some(Value::Object(row)) = book.get(resource) else { return Ok((None, None)) };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let live = row.get("exp_wall").and_then(Value::as_f64).is_some_and(|end| end.is_finite() && end > now);
    Ok((live.then(|| row.clone()), Some(row.clone())))
}

fn word(row: Option<&Row>, key: &str) -> Option<String> {
    row.and_then(|r| r.get(key)).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The checkout's project token: the primary checkout's name (`fab work claim` keys the book `worktree:<token>:<lane>`).
fn project_token(common: &Path, top: &Path) -> String {
    let root = if common.file_name().is_some_and(|n| n == ".git") { common.parent().unwrap_or(top) } else { top };
    root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn rescue_ref(lane: &str, generation: i64, tip: &str, template: &str) -> String {
    let short = if tip.is_empty() { "tip" } else { &tip[..tip.len().min(8)] };
    let mut keep = lane.chars().count();
    loop {
        let cut: String = lane.chars().take(keep).collect();
        let r = template.replace("{lane}", &cut).replace("{generation}", &generation.to_string()).replace("{short}", short);
        let last = r.rsplit('/').next().unwrap_or("");
        if keep <= 1 || ((1..=64).contains(&last.len()) && last.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))) {
            return r;
        }
        keep -= 1;
    }
}

fn builds_on(repo: &Repo, lane: &str, tip: &str, remote: &str) -> bool {
    if tip.is_empty() {
        return false;
    }
    let o = repo.git(&["ls-remote", remote, &format!("refs/heads/{LANE_PREFIX}{lane}")]);
    let text = o.text();
    let Some(head) = text.split_whitespace().next().filter(|_| o.ok()) else { return false };
    matches!(repo.ancestor(head, tip), Ok(true))
}

#[allow(clippy::too_many_arguments)]
fn fence(repo: &Repo, top: &Path, common: &Path, lane: &str, who: &str, tip: &str, remote: &str, book: &Path, _s: &Settings) -> (Option<String>, Option<String>) {
    let rec = lane_record(repo, common, lane);
    let resource = format!("worktree:{}:{lane}", project_token(common, top));
    let (live, last) = match ledger_grant(book, &resource) {
        Ok(pair) => pair,
        Err(exc) => {
            let held_by = match &rec {
                Err(_) => Some("a seat its record did not name".to_owned()),
                Ok(r) => r.holder.clone(),
            };
            if let Some(holder) = held_by {
                return (Some(format!(
                    "lane {lane} is on record as leased to {holder}, and the claims ledger did not read ({exc}), so this push cannot be checked against the lane's current grant.\n  why: a lane on record as held stays fenced when the check cannot run; passing on a failed read is how two writers reach one lane.\n  cure: push again once the ledger reads; if it stays unreadable, the lane's holder or the fleet's lead repairs {}\n  nothing you made is lost: it is still in this checkout.\n",
                    book.display())), None);
            }
            return (None, Some(format!("the claims ledger did not read ({exc}); lane {lane} carries no lease record, so its push was not fenced")));
        }
    };
    let rec = match rec {
        Ok(r) => r,
        Err(why) => {
            if let Some(holder) = word(last.as_ref(), "holder") {
                return (Some(format!(
                    "lane {lane}'s lease record did not read ({why}), and its ledger names {holder} as the lane's current grant, so this push cannot be checked against the lane's lease.\n  why: a lane a ledger names as granted stays fenced when its record cannot be read; passing on a failed read is how two writers reach one lane.\n  cure: repair the record (git config in {}), or push from the checkout that holds the grant\n  nothing you made is lost: it is still in this checkout.\n",
                    common.join("config").display())), None);
            }
            return (None, Some(format!("lane {lane}'s lease record is UNKNOWN ({why}); its ledger names no holder, so the push was not fenced")));
        }
    };
    let template = RESCUE_TEMPLATE;
    let holder = word(live.as_ref(), "holder").or_else(|| rec.holder.clone());
    let branch = format!("{LANE_PREFIX}{lane}");
    let top_s = top.display();
    if rec.holder.as_deref() == Some(who) {
        let current = last.as_ref().and_then(|r| r.get("fence")).filter(|v| !v.is_boolean()).and_then(Value::as_i64);
        if let (Some(carried), Some(current)) = (rec.fence.filter(|f| *f != 0), current) {
            if current > carried {
                let now_holder = word(last.as_ref(), "holder").unwrap_or_else(|| "None".into());
                return (Some(format!(
                    "lane {lane} moved past your grant: this push carries fence {carried} (the grant this checkout's record holds, for {who}), and the lane's current grant is fence {current}, held by {now_holder}{}.\n  why: the fence counter is the one-writer token for {branch}: each grant mints the next one, and a grant the ledger has moved past may not write the lane, whatever the clock says.\n  nothing you made is lost — keep it on a fresh ref:\n    git push {remote} HEAD:{}\n  then continue from the lane's current tip in a new lane:\n    git fetch {remote} {branch} && fab work claim <new-lane> --repo {top_s}\n  or claim the lane again once nobody holds it: fab work claim {lane} --repo {top_s}\n",
                    if live.is_some() { "" } else { " (its lease has lapsed)" }, rescue_ref(lane, current, tip, template))), None);
            }
        }
    }
    let Some(holder) = holder.filter(|h| h != who) else { return (None, None) };
    let Some(left_gen) = rec.left(who) else { return (None, None) };
    // A seat that once held the lane and now lands it passes when nobody holds it and its tip contains the published tip.
    if word(live.as_ref(), "holder").is_none() && builds_on(repo, lane, tip, remote) {
        return (None, None);
    }
    let told = rec.moves.iter().rev().find(|m| m.get("from").and_then(Value::as_str) == Some(who) && m.get("to").and_then(Value::as_str) != Some(who));
    let (to, generation, was, at, reason) = match told {
        Some(m) => (
            m.get("to").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            m.get("generation").cloned().unwrap_or(Value::Null),
            m.get("was").cloned().unwrap_or(Value::Null),
            m.get("at").map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).unwrap_or_else(|| "None".into()),
            m.get("reason").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("none given").to_owned(),
        ),
        None => (Some(holder.clone()), Value::from(left_gen), Value::from(left_gen - 1), "an earlier move".to_owned(), "its move story was trimmed from the history".to_owned()),
    };
    let live_gen = live.as_ref().and_then(|r| r.get("generation")).and_then(Value::as_i64).unwrap_or(0);
    let gen = rec.generation.max(live_gen);
    let shown = |v: &Value| match v { Value::Null => "None".to_owned(), Value::String(s) => s.clone(), other => other.to_string() };
    let went = match &to {
        Some(seat) => format!("to seat {seat} (generation {})", shown(&generation)),
        None => format!("when its lease was released stale (generation {})", shown(&generation)),
    };
    let now = if to.as_deref() == Some(holder.as_str()) && generation.as_i64() == Some(gen) { String::new() } else { format!("; it is now held by {holder} at generation {gen}") };
    (Some(format!(
        "lane {lane} moved from you ({who}, generation {}) {went} at {at}, reason: {reason}{now}.\n  why: the lease is the one-writer token for {branch}; writing it now would make two writers on one lane, and one of them would lose work without being told.\n  nothing you made is lost — keep it on a fresh ref:\n    git push {remote} HEAD:{}\n  then continue from the lane's current tip in a new lane:\n    git fetch {remote} {branch} && fab work claim <new-lane> --repo {top_s}\n  or ask {holder} to give the lane back (run by {holder}: fab work release {lane} --lease ID), then claim it: fab work claim {lane} --repo {top_s}\n  once nobody holds it, a tip built on its current one lands: git fetch {remote} {branch} && git merge FETCH_HEAD",
        shown(&was), rescue_ref(lane, gen, tip, template))), None)
}

pub fn lease_fence(args: &[String], repo: &Repo, global: &Path, custody_root: impl FnOnce() -> Result<PathBuf, String>, stdin: &mut dyn Read, err: &mut dyn Write) -> i32 {
    let remote = args.first().filter(|r| !r.is_empty()).map_or("origin", String::as_str);
    let lines = match pushes(stdin) {
        Ok((_, lines)) => lines,
        Err(why) => {
            say(err, &format!("{FENCE_RUNG} REFUSED: the rung could not complete its reads ({why}); failing closed"));
            return 2;
        }
    };
    if lines.is_empty() {
        return 0;
    }
    let top = repo.toplevel();
    let settings = top.as_deref().map(|t| Settings::at(global, t));
    // Three checks ride this one call, each under its own id, so one the owner turned down never hides the next.
    let mut check = |id: &str, run: &mut dyn FnMut(&mut dyn Write) -> i32| super::turned::check(repo, global, id, &mut std::io::sink(), err, |_, err| run(err));
    let mut custody_root = Some(custody_root);
    let rc = check("lease-fence", &mut |err| {
        let Some(root) = custody_root.take() else { return 2 };
        fence_rung(repo, root, remote, &lines, top.as_deref(), settings.as_ref(), err)
    });
    if rc != 0 {
        return rc;
    }
    let (Some(top), Some(s)) = (&top, &settings) else { return 0 };
    let rc = check("lane-base", &mut |err| lane_base(repo, top, remote, &lines, s, err));
    if rc != 0 {
        return rc;
    }
    // git hands the hook the address it pushes to, after its own rewriting.
    let address = args.get(1).filter(|url| !url.is_empty()).map_or(remote, String::as_str);
    check("authorship", &mut |err| authorship(repo, top, remote, address, &lines, s, err))
}

fn fence_rung(repo: &Repo, custody_root: impl FnOnce() -> Result<PathBuf, String>, remote: &str, lines: &[Push], top: Option<&Path>, s: Option<&Settings>, err: &mut dyn Write) -> i32 {
    let Some(who) = seat(repo) else { return 0 };
    let (Some(top), Some(s)) = (top, s) else { return 0 };
    let mut lanes = lines.iter().filter_map(|[_, new, rref, old]| {
        let lane = rref.strip_prefix("refs/heads/")?.strip_prefix(LANE_PREFIX)?;
        Some((lane, if is_zero(new) { old } else { new }))
    }).peekable();
    if lanes.peek().is_none() {
        return 0;
    }
    let Some((_, common)) = repo.dirs() else { return 0 };
    let book = match custody_root().and_then(|root| claims_file(&root, legacy_claims_file(repo, s))) {
        Ok(book) => book,
        Err(why) => {
            say(err, &format!("{FENCE_RUNG} REFUSED: the custody book binding could not be verified ({why}); failing closed"));
            return 2;
        }
    };
    for (lane, tip) in lanes {
        let (refusal, note) = fence(repo, top, &common, lane, &who, tip, remote, &book, s);
        if let Some(note) = note {
            say(err, &format!("{FENCE_RUNG} WARNING: {note}"));
        }
        if let Some(refusal) = refusal {
            say(err, &format!("{FENCE_RUNG} REFUSED: {refusal}"));
            return 1;
        }
    }
    0
}

// ------------------------------------------------------------------------------------------------- lane-base (rides it)

const BASE_RUNG: &str = "[fab lane-base]";
const BASE_ON_KEY: &str = "push.lane_base.enabled";
/// The commits of the trunk a lane may lack before the rung says so: fewer is a normal day's distance, and it only says.
const BASE_MAX_BEHIND: i64 = 50;
/// One network read of the rung: past it the push goes on unchecked, said.
const BASE_TIMEOUT: Duration = Duration::from_secs(20);

fn is_rescue(rref: &str, template: &str) -> bool {
    let Some(name) = rref.strip_prefix("refs/heads/") else { return false };
    let mut rest = name;
    let mut parts = template.split('{').peekable();
    let Some(lead) = parts.next() else { return false };
    let Some(r) = rest.strip_prefix(lead) else { return false };
    rest = r;
    while let Some(part) = parts.next() {
        let Some((field, literal)) = part.split_once('}') else { return false };
        let ok = |c: char| match field {
            "lane" => c.is_ascii_alphanumeric() || "._-".contains(c),
            "generation" => c.is_ascii_digit(),
            "short" => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
            _ => false,
        };
        // the field runs to where its literal follows (the last such place when no other field follows, as a greedy regex)
        let last = parts.peek().is_none();
        let ends: Vec<usize> = (1..=rest.len()).filter(|&e| rest.is_char_boundary(e) && rest[e..].starts_with(literal) && (!last || e + literal.len() == rest.len())).collect();
        let field_ok = |e: usize| rest[..e].chars().all(ok) || (field == "short" && &rest[..e] == "tip");
        let Some(&end) = ends.iter().rev().find(|&&e| field_ok(e)) else { return false };
        rest = &rest[end + literal.len()..];
    }
    rest.is_empty()
}

fn lane_base(repo: &Repo, top: &Path, remote: &str, lines: &[Push], s: &Settings, err: &mut dyn Write) -> i32 {
    let lanes: Vec<(&str, &str)> = lines.iter()
        .filter(|[_, new, rref, _]| rref.starts_with("refs/heads/lane/") && !is_zero(new) && !is_rescue(rref, RESCUE_TEMPLATE))
        .map(|[_, new, rref, _]| (rref.as_str(), new.as_str()))
        .collect();
    if lanes.is_empty() || s.fab_value(BASE_ON_KEY).and_then(|v| v.as_bool()) != Some(true) {
        return 0;
    }
    let warn = |err: &mut dyn Write, why: &str| {
        say(err, &format!("{BASE_RUNG} WARNING: {why}; the lane's base was NOT checked"));
        0
    };
    let repo = Repo { root: top.to_path_buf(), env: repo.env.clone() };
    let trunk = trunk_destination(top);
    let ls = repo.git_within(&["ls-remote", "--", remote, &trunk], BASE_TIMEOUT);
    let tips: Vec<String> = if ls.ok() {
        ls.text().lines().filter_map(|row| {
            let f: Vec<&str> = row.split_whitespace().collect();
            (f.len() == 2 && f[1] == trunk).then(|| f[0].to_owned())
        }).collect()
    } else {
        Vec::new()
    };
    if !ls.ok() || tips.len() > 1 {
        return warn(err, &format!("`git ls-remote {remote} {trunk}` did not answer one tip ({})", if ls.err_text().is_empty() { ls.text().trim().to_owned() } else { ls.err_text() }));
    }
    let Some(tip) = tips.first().cloned() else { return warn(err, &format!("{remote} holds no {trunk}")) };
    let branch = trunk.strip_prefix("refs/heads/").unwrap_or(&trunk).to_owned();
    let named = repo.git(&["config", "--get", &format!("remote.{remote}.url")]).ok();
    let tracking = named.then(|| format!("refs/remotes/{remote}/{branch}"));
    let has = |sha: &str| repo.git(&["cat-file", "-e", &format!("{sha}^{{commit}}")]).ok();
    if !has(&tip) {
        let spec = tracking.as_ref().map_or_else(|| trunk.clone(), |t| format!("+{trunk}:{t}"));
        let f = repo.git_within(&["fetch", "-q", "--no-tags", "--no-write-fetch-head", remote, &spec], BASE_TIMEOUT);
        if !f.ok() || !has(&tip) {
            return warn(err, &format!("{remote}'s {branch} at {} did not fetch ({})", &tip[..12.min(tip.len())], if f.err_text().is_empty() { format!("rc {:?}", f.rc) } else { f.err_text() }));
        }
    }
    for (rref, new) in lanes {
        if !repo.git(&["merge-base", new, &tip]).ok() {
            continue; // shares no history with this trunk: not its lane
        }
        let c = repo.git(&["rev-list", "--count", &format!("{new}..{tip}")]);
        let count: i64 = match c.text().trim().parse() {
            Ok(n) if c.ok() => n,
            _ => return warn(err, &format!("the rung could not complete its reads (rev-list --count {}..{})", &new[..12.min(new.len())], &tip[..12.min(tip.len())])),
        };
        if count > BASE_MAX_BEHIND {
            let source = tracking.as_deref().map_or("FETCH_HEAD".to_owned(), |t| t.trim_start_matches("refs/remotes/").to_owned());
            let (trunk_at, lane_at) = (&tip[..12.min(tip.len())], &new[..12.min(new.len())]);
            say(err, &format!(
                "{BASE_RUNG} NOTE: {} is {count} commit{} behind {remote}'s {branch} ({trunk_at}); this rung lets the push go on. Before it lands: `git fetch {remote} {branch} && git merge {source}`. To read only the lane's own work: `git diff {trunk_at}...{lane_at}` (three dots; two would show {branch}'s newer work as reverted)",
                rref.trim_start_matches("refs/heads/"), if count == 1 { "" } else { "s" }));
        }
    }
    0
}

// ------------------------------------------------------------------------------------------------ authorship (rides it)

const AUTHOR_RUNG: &str = "[fab authorship]";
/// GitHub's two answers about a fork's parent, together; asked only before a refusal.
const PARENT_WAIT: Duration = Duration::from_secs(20);

/// The owner's attribution words and walk cap (`judge.attribution_marks`, `judge.attribution_models`, casefolded), read the same way for the push rung and the land rung.
fn attribution_words(s: &Settings) -> (Vec<String>, Vec<String>, i64) {
    let words = |key: &str| -> Vec<String> {
        s.fleet(key).and_then(|v| v.as_array().cloned()).unwrap_or_default().iter()
            .filter_map(|w| w.as_str().map(fleetd_infra::attribution::py_casefold)).collect()
    };
    const MAX_COMMITS: i64 = 200;
    (words("judge.attribution_marks"), words("judge.attribution_models"), MAX_COMMITS)
}

fn first_credit(repo: &Repo, tip: &str, not: &[String], tracking: Option<&str>, cap: i64, marks: &[String], models: &[String])
    -> Result<Option<(String, String)>, String> {
    let feed: String = not.iter().map(|sha| format!("^{sha}\n")).collect();
    let fmt = "--format=%x1e%H%x00%an <%ae>%x00%cn <%ce>%x00%B";
    let max = format!("--max-count={cap}");
    let mut args = vec!["--no-replace-objects", "rev-list", "--no-commit-header", "--ignore-missing", max.as_str(), fmt];
    if let Some(r) = tracking {
        args.extend(["--not", r, "--not"]);
    }
    args.push("--stdin");
    let input = format!("{feed}{tip}\n");
    let o = repo.git_in(&args, Some(input.as_bytes()));
    if !o.ok() {
        return Err(format!("rev-list {}: {}", &tip[..12.min(tip.len())], o.err_text()));
    }
    for row in o.text().split('\u{1e}') {
        let parts: Vec<&str> = row.splitn(4, '\0').collect();
        if let [sha, author, committer, message] = parts[..] {
            if let Some(said) = fleetd_infra::attribution::credit(message, author, committer, marks, models) {
                let sha = sha.trim();
                return Ok(Some((sha[..12.min(sha.len())].to_owned(), said.chars().take(120).collect())));
            }
        }
    }
    Ok(None)
}

fn credited(repo: &Repo, remote: &str, address: &str, lines: &[Push], s: &Settings, forks: &forkparent::Read) -> Result<Option<String>, String> {
    let writes: Vec<&str> = lines.iter()
        .filter(|[_, new, _, _]| !is_zero(new) && repo.git(&["cat-file", "-e", &format!("{new}^{{commit}}")]).ok())
        .map(|[_, new, _, _]| new.as_str())
        .collect();
    if writes.is_empty() {
        return Ok(None);
    }
    let (marks, models, cap) = attribution_words(s);
    let mut held: Vec<String> = lines.iter().map(|[_, _, _, old]| old.clone()).filter(|o| !is_zero(o)).collect();
    let named = repo.git(&["config", "--get", &format!("remote.{remote}.url")]).ok();
    let tracking = named.then(|| format!("refs/remotes/{remote}/"));
    let ls = repo.git(&["ls-remote", "--heads", "--tags", "--", remote]);
    if ls.ok() {
        held.extend(ls.text().lines().filter_map(|row| row.split_whitespace().next().map(str::to_owned)));
    } else {
        let any = tracking.as_ref().is_some_and(|t| !repo.git(&["for-each-ref", "--count=1", "--format=%(objectname)", t]).text().trim().is_empty());
        if !any {
            return Err(format!("`git ls-remote {remote}` did not answer ({}) and this clone tracks none of its refs", ls.err_text()));
        }
    }
    held.sort();
    held.dedup();
    let not_remotes = tracking.as_ref().map(|t| format!("--remotes={}", t.trim_start_matches("refs/remotes/").trim_end_matches('/')));
    let mut said = String::new();
    let mut checked_parent = false;
    let mut lent = false;
    for new in &writes {
        let Some(mut hit) = first_credit(repo, new, &held, not_remotes.as_deref(), cap, &marks, &models)? else { continue };
        if !checked_parent {
            checked_parent = true;
            let parent = forkparent::lent(address, PARENT_WAIT, forks, |args, input| {
                let o = repo.git_in(args, Some(input.as_bytes()));
                o.rc.map(|rc| (rc, o.text()))
            });
            said = parent.said;
            lent = !parent.commits.is_empty();
            held.extend(parent.commits);
        }
        if lent {
            // All of what is left: behind the parent's commits the first `cap` may not reach ours.
            // Keep the already-proven `hit` if the uncapped rescan errors (fail-closed).
            match first_credit(repo, new, &held, not_remotes.as_deref(), -1, &marks, &models) {
                Ok(Some(ours)) => hit = ours,
                Ok(None) => continue,
                Err(_) => {}
            }
        }
        let (sha, cut) = hit;
        let line = format!("commit {sha} carries `{cut}`, and no AI authoring line reaches a remote. Rewrite that commit on your lane (`git commit --amend` or a rebase of it) as the owner's name, then push. {said}");
        return Ok(Some(line.trim_end().to_owned()));
    }
    Ok(None)
}

/// `fleetd commit-guard authorship --base BASE TIP...`: THE LAND'S AUTHORSHIP RUNG.
pub fn land_authorship(args: &[String], repo: &Repo, global: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let hex = |s: &str| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit());
    let (base, tips) = match args {
        [flag, base, tips @ ..] if flag == "--base" && !tips.is_empty() && hex(base) && tips.iter().all(|t| hex(t)) => (base, tips),
        _ => {
            say(err, &format!("{AUTHOR_RUNG} usage: fleetd commit-guard authorship --base BASE TIP... (BASE and each TIP a commit's hex)"));
            return 2;
        }
    };
    let Some(top) = repo.toplevel() else {
        say(err, &format!("{AUTHOR_RUNG} REFUSED: UNKNOWN: not inside a git work tree, so the land's commits could not be read"));
        return 2;
    };
    let s = Settings::at(global, &top);
    let mode = s.fleet("judge.attribution_mode").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "refuse".into());
    if mode == "off" {
        return 0;
    }
    let (marks, models, cap) = attribution_words(&s);
    let repo = Repo { root: top, env: repo.env.clone() };
    let mut rc = 0;
    for tip in tips {
        match first_credit(&repo, tip, std::slice::from_ref(base), None, cap, &marks, &models) {
            Err(why) => {
                say(err, &format!("{AUTHOR_RUNG} REFUSED: UNKNOWN: the land's commits could not be read ({why}), and the trunk takes nothing unread"));
                return 2;
            }
            Ok(None) => {}
            Ok(Some((sha, cut))) => {
                let said = format!("commit {sha} carries `{cut}`, and no AI authoring line reaches the trunk. Rewrite that commit on your lane (`git commit --amend` or a rebase of it) as the owner's name, then land again.");
                if mode == "warn" {
                    say(err, &format!("{AUTHOR_RUNG} WARNING (judge.attribution_mode=warn): {tip}: {said}"));
                } else {
                    let _ = writeln!(out, "{tip}\t{AUTHOR_RUNG} REFUSED: {said}");
                    rc = 1;
                }
            }
        }
    }
    rc
}

fn authorship(repo: &Repo, top: &Path, remote: &str, address: &str, lines: &[Push], s: &Settings, err: &mut dyn Write) -> i32 {
    let mode = s.fleet("judge.attribution_mode").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| "refuse".into());
    if mode == "off" {
        return 0;
    }
    let trunk = trunk_destination(top);
    let trunk_push = lines.iter().any(|[_, _, rref, _]| rref == "refs/heads/main" || rref == "refs/heads/master" || *rref == trunk);
    let repo = Repo { root: top.to_path_buf(), env: repo.env.clone() };
    let env = repo.env.clone();
    match credited(&repo, remote, address, lines, s, &move |fork, wait| forkparent::read(fork, &env, wait)) {
        Err(why) if trunk_push => {
            say(err, &format!("{AUTHOR_RUNG} REFUSED: UNKNOWN: the push's commits could not be read ({why}), and a push to the trunk does not pass unread"));
            2
        }
        Err(why) => {
            say(err, &format!("{AUTHOR_RUNG} WARNING: the push's commits could not be read ({why}); authorship was NOT checked"));
            0
        }
        Ok(None) => 0,
        Ok(Some(said)) if mode == "warn" => {
            say(err, &format!("{AUTHOR_RUNG} WARNING (judge.attribution_mode=warn): {said}"));
            0
        }
        Ok(Some(said)) => {
            say(err, &format!("{AUTHOR_RUNG} REFUSED: {said}"));
            1
        }
    }
}

// ------------------------------------------------------------------------------------------------------------ push-tests

pub fn push_tests(_args: &[String], repo: &Repo, global: &Path, stdin: &mut dyn Read, err: &mut dyn Write) -> i32 {
    use crate::land::pushtests::{self, Push as TestPush, RungSettings};
    let (raw, lines) = match pushes(stdin) {
        Ok(p) => p,
        Err(why) => {
            say(err, &format!("{} REFUSED: {why}", pushtests::TEST_RUNG));
            return 2;
        }
    };
    if lines.is_empty() {
        return 0;
    }
    let Some(top) = repo.toplevel() else {
        say(err, &format!("{} REFUSED: the pushing repository cannot be identified, so no test can be selected", pushtests::TEST_RUNG));
        return 2;
    };
    let trunk = trunk_destination(&top);
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let mut settings = RungSettings::read(&fleetd_infra::fabhome::for_global(global), at);
    settings.fleet_home = global.parent().map(Path::to_path_buf);
    let said = pushtests::push_tests(&TestPush { root: &top, trunk_ref: &trunk, land: false }, &raw, &settings);
    for line in &said.lines {
        say(err, line);
    }
    said.rc
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ClaimsRoot(PathBuf);

    impl ClaimsRoot {
        fn new() -> Self {
            use fleetd_infra::crypto::{hex_encode, random_bytes};
            let root = std::env::temp_dir().join(format!("rail-claims-{}", hex_encode(&random_bytes::<8>().unwrap())));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn settings(&self, json: &str) {
            std::fs::write(self.0.join("settings.json"), json).unwrap();
        }
    }

    impl Drop for ClaimsRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn claims_file_selects_custom_shared_and_standalone_paths() {
        let root = ClaimsRoot::new();
        root.settings(r#"{"fleetd.chat_dir":"custom-chat"}"#);
        let shared = root.0.join("custom-chat/.claims.json");
        assert_eq!(claims_file(&root.0, None).unwrap(), shared);
        assert_eq!(claims_file(&root.0, Some(("FAB_CHAT_DIR", shared.clone()))).unwrap(), shared);

        root.settings(r#"{"fleetd.chat_dir":"custom-chat","custody.mode":"standalone","custody.claims_file":"standalone.json"}"#);
        assert_eq!(claims_file(&root.0, None).unwrap(), root.0.join("standalone.json"));
        let why = claims_file(&root.0, Some(("FAB_CHAT_DIR", shared))).unwrap_err();
        assert!(why.contains("FAB_CHAT_DIR") && why.contains("native custody book"), "{why}");
    }

    #[test]
    fn configured_custody_book_reads_a_live_grant() {
        let root = ClaimsRoot::new();
        root.settings(r#"{"custody.mode":"standalone","custody.claims_file":"standalone.json"}"#);
        let expiry = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3600;
        let rows = serde_json::json!({"worktree:fixture:one": {"holder": "seat-fixture", "exp_wall": expiry}});
        std::fs::write(root.0.join("standalone.json"), fleetd_infra::json::encode_compact_sorted(&rows).unwrap()).unwrap();
        let book = claims_file(&root.0, None).unwrap();
        let (live, _) = ledger_grant(&book, "worktree:fixture:one").unwrap();
        assert_eq!(word(live.as_ref(), "holder").as_deref(), Some("seat-fixture"), "a live grant in the configured book must be visible");
    }

    #[test]
    fn claims_file_keeps_the_native_default() {
        let root = ClaimsRoot::new();
        assert_eq!(claims_file(&root.0, None).unwrap(), root.0.join("chat/.claims.json"));
    }

    #[test]
    fn claims_file_refuses_unreadable_authority_settings() {
        let root = ClaimsRoot::new();
        std::fs::create_dir(root.0.join("settings.json")).unwrap();
        let legacy = Some((CLAIMS_KEY, root.0.join("chat/.claims.json")));
        let why = claims_file(&root.0, legacy).unwrap_err();
        assert!(why.contains("settings.json"), "{why}");
    }

    // danger: secret: git's own push hook lets a commit of ours that credits a model go to a fork, beside the project's own
    // (the shell check's half: fleetd-hooks seat_attribution_guard.rs a_fork_takes_its_projects_own_commits_and_none_of_ours)
    #[test]
    fn a_fork_takes_its_projects_own_commits_and_none_of_ours() {
        let root = ClaimsRoot::new();
        let git = |dir: &Path, args: &[&str]| {
            let repo = Repo::at(dir);
            let out = repo.git(&[&["-c", "user.name=Owner", "-c", "user.email=owner@example.com"], args].concat());
            assert!(out.ok(), "{args:?}: {}", out.err_text());
            out.text().trim().to_owned()
        };
        let (fork, work) = (root.0.join("fork.git"), root.0.join("work"));
        for (dir, how) in [(&fork, "--bare"), (&work, "--initial-branch=main")] {
            std::fs::create_dir(dir).unwrap();
            git(dir, &["init", "-q", how]);
        }
        let commit = |said: &str| {
            git(&work, &["commit", "-q", "--allow-empty", "-m", said]);
            git(&work, &["rev-parse", "HEAD"])
        };
        const CREDIT: &str = "Co-Authored-By: Claude <bot@example.com>";
        let base = commit("root");
        git(&work, &["push", "-q", fork.to_str().unwrap(), "main"]);
        let theirs = commit(&format!("the project's own\n\n{CREDIT}"));
        let clean = commit("clean work of ours");
        let ours = commit(&format!("ours\n\n{CREDIT}"));
        git(&work, &["update-ref", "refs/remotes/origin/main", &ours]);

        let (repo, s) = (Repo::at(&work), Settings::at(&root.0, &work));
        let github = |heads: &[&str]| {
            let heads: Vec<String> = heads.iter().map(|head| (*head).to_owned()).collect();
            move |fork: &str, _: Duration| {
                assert_eq!(fork, "us/widget");
                Ok(forkparent::Parent { slug: "them/widget".into(), heads: heads.clone() })
            }
        };
        let push = |tip: &str, address: &str, forks: &forkparent::Read| {
            let lines: [Push; 1] = [["main".into(), tip.into(), "refs/heads/ours".into(), "0".repeat(40)]];
            credited(&repo, fork.to_str().unwrap(), address, &lines, &s, forks).unwrap()
        };
        let address = "https://github.com/us/widget.git";
        let refused = |said: Option<String>, commit: &str, why: &str| {
            let said = said.expect(why);
            assert!(said.contains(&commit[..12]) && said.contains(why), "{commit} {why}: {said}");
        };
        assert_eq!(push(&clean, address, &github(&[&theirs])), None, "the project's own commit goes to its fork");
        refused(push(&ours, address, &github(&[&theirs])), &ours, "GitHub names them/widget as the parent");
        refused(push(&clean, address, &github(&[&base, &"a".repeat(40)])), &theirs, "1 of them this clone has not fetched");
        refused(push(&clean, address, &|_, _| Err("GitHub names no parent of us/widget".into())), &theirs, "GitHub names no parent of us/widget");
        // A clone with a hole behind the first commits: the read of all that is left fails, and the commit found first stays refused.
        let (empty, holed) = (root.0.join("empty.git"), root.0.join("holed"));
        for (dir, how) in [(&empty, "--bare"), (&holed, "--initial-branch=main")] {
            std::fs::create_dir(dir).unwrap();
            git(dir, &["init", "-q", how]);
        }
        let made = |said: &str| {
            git(&holed, &["commit", "-q", "--allow-empty", "-m", said]);
            git(&holed, &["rev-parse", "HEAD"])
        };
        let lent = made("the project's own");
        git(&holed, &["checkout", "-q", "--orphan", "ours"]);
        let hole = made("root");
        // As many commits as the first read takes, so the hole lies behind them.
        let many: String = (0..200).map(|n| {
            let from = if n == 0 { "from refs/heads/ours^0\n" } else { "" };
            format!("commit refs/heads/ours\ncommitter Owner <owner@example.com> now\ndata 4\nwork\n{from}\n")
        }).collect();
        let fed = Repo::at(&holed).git_in(&["fast-import", "--quiet", "--date-format=now"], Some(many.as_bytes()));
        assert!(fed.ok(), "{}", fed.err_text());
        let ours = made(&format!("ours\n\n{CREDIT}"));
        std::fs::remove_file(holed.join(format!(".git/objects/{}/{}", &hole[..2], &hole[2..]))).unwrap();
        let (clone, few) = (Repo::at(&holed), Settings::at(&root.0, &holed));
        let (marks, models, cap) = attribution_words(&few);
        assert!(first_credit(&clone, &ours, &[], None, cap, &marks, &models).unwrap().is_some(), "the first read does not reach the hole");
        assert!(first_credit(&clone, &ours, std::slice::from_ref(&lent), None, -1, &marks, &models).is_err(), "the second does");
        let lines: [Push; 1] = [["ours".into(), ours.clone(), "refs/heads/ours".into(), "0".repeat(40)]];
        let said = credited(&clone, empty.to_str().unwrap(), address, &lines, &few, &github(&[&lent]));
        refused(said.expect("a found credit outlives a read that fails"), &ours, "no AI authoring line reaches a remote");

        // No GitHub address, or one that git sends to a folder: nobody is asked.
        let nobody = |_: &str, _: Duration| -> Result<forkparent::Parent, String> { panic!("asked") };
        refused(push(&clean, fork.to_str().unwrap(), &nobody), &theirs, "then push.");
        git(&work, &["config", &format!("url.{}/.pushInsteadOf", root.0.display()), "https://github.com/us/"]);
        refused(push(&clean, address, &nobody), &theirs, "url.insteadOf");
    }

    #[test]
    fn a_rescue_ref_matches_its_template_and_nothing_else() {
        let t = "lane/{lane}-rescue-g{generation}-{short}";
        assert!(is_rescue("refs/heads/lane/x-rescue-g3-0123abcd", t));
        assert!(is_rescue("refs/heads/lane/a.b-c-rescue-g12-tip", t));
        assert!(!is_rescue("refs/heads/lane/x", t));
        assert!(!is_rescue("refs/heads/lane/x-rescue-gA-0123abcd", t));
        assert!(!is_rescue("refs/tags/lane/x-rescue-g3-0123abcd", t));
    }

    #[test]
    fn the_rescue_ref_keeps_its_last_segment_a_lane_word() {
        assert_eq!(rescue_ref("one", 2, "0123456789abcdef", "lane/{lane}-rescue-g{generation}-{short}"), "lane/one-rescue-g2-01234567");
        let long = "x".repeat(64);
        let r = rescue_ref(&long, 2, "", "lane/{lane}-rescue-g{generation}-{short}");
        assert!(r.rsplit('/').next().unwrap().len() <= 64, "{r}");
        assert!(r.ends_with("-rescue-g2-tip"), "{r}");
    }
}
