//! A machine lent to fab for a time (`fab node add NAME --ssh USER@ADDRESS`): any Linux VM plain ssh reaches, taken in by one
//! command and gone by one command, by its hours, or once nothing has run there for a while. The September relay to rented
//! machines was a program of its own beside fab, and went with it; here a lent machine is a node like the others, with an end.
//!
//! Its row is a file of its own (`<state root>/lent/NAME/row.json`) beside a key pair made for it alone and the host keys it showed
//! inside a login its person already trusted. fabd dials it with those and nothing else (`Lent::argv`): no ssh config, no agent,
//! no other key, no forwarding. What reaches it is the source and the inputs of the jobs of the projects it was joined for:
//! placement refuses every other project's job there ([`refusal`]), and the runner refuses it once more before it ships. It gets no
//! key, token or settings of fabd, and it is in no inventory file, so no pass that renders one writes there.
//!
//! Its end: a machine that is leaving takes no new job; those running have [`LEAVE_WAIT_S`] to finish, then the rest are moved as
//! off a lost node. Then `lent_leave.sh` takes fab's folder, its processes and its line in authorized_keys away and looks what is left.
//! One that has not answered for [`SILENT_S`] is dropped, and its last word says what could not be removed there.

use crate::fit;
use crate::requirements::{evidence, Evidence};
use crate::store::{JobState, NodeRecord, StoreSnapshot};
use crate::{now_ms, ErrorCode, FabConfig, FabError, FabService};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The executor a lent machine's node record names; no fabd.json row states it.
pub const EXECUTOR: &str = "lent";
/// How long the jobs running at its end may still take there.
pub const LEAVE_WAIT_S: u64 = 1800;
/// How long a machine may give no answer before it is dropped.
pub const SILENT_S: u64 = 3600;
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// Removing a folder with a big build in it, over a slow disk.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(900);
const REPLY_CAP: usize = 256 << 10;
/// Under this, and under crate::fit::LEAST_KB of memory, a machine starts no ordinary job, so it is refused at the door and not left idle.
const LEAST_DISK_FREE_KB: u64 = 10 << 20;

/// What is asked of a machine before anything is changed there: what fab needs, then what its plan is made of. Between them,
/// the one overlay ask (`$A`): whether this machine may lay a layer over a shared folder, asked by the very text the node's
/// probe asks (crate::requirements::JOB_ASKS_SH), and said as `layer` so `fab node add` can name it before the machine joins.
/// It refuses nothing: a machine that cannot still joins, and builds in warm folders as it does today.
pub(crate) const LOOK_SH: &str = concat!(include_str!("lent_check.sh"), include_str!("ask_overlay.sh"), r#"say layer "$A"
"#, include_str!("drive_wear_smart.sh"), include_str!("drive_wear.sh"), include_str!("lent_look.sh"), "say checked yes\n");
const SETUP_SH: &str = include_str!("lent_setup.sh");
const LEAVE_SH: &str = include_str!("lent_leave.sh");
/// What root runs once so SATA drives' wear can be read (lent_setup.sh), whole: the reading inside it is the one above.
fn wear_timer() -> String { include_str!("drive_wear_timer.sh").replace("__SMART__\n", include_str!("drive_wear_smart.sh")) }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Leaving { pub why: String, pub since_ms: u64, #[serde(default)] pub now: bool }

/// One lent machine, as its row file holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Lent {
    pub name: String, pub user: String, pub address: String, pub port: u16,
    /// Its folder there, and the mark that folder and its key line carry.
    pub root: String, pub tag: String,
    pub projects: Vec<String>,
    pub cores: u32, pub ram_gb: u64, pub disk_free_gb: u64,
    /// It says it is on a tailnet, where the console must know which device it is (server::enrol_refusal).
    pub tailnet: bool,
    pub by: String, pub joined_ms: u64,
    #[serde(default)] pub until_ms: Option<u64>,
    #[serde(default)] pub idle_ms: Option<u64>,
    /// When a job was last seen there.
    pub busy_ms: u64,
    #[serde(default)] pub silent_since_ms: Option<u64>,
    #[serde(default)] pub leaving: Option<Leaving>,
    /// What went, once its folder is gone: the record waits only for the jobs' own ends.
    #[serde(default)] pub took: Option<Vec<String>>,
    /// The probe has seen a job's sandbox made there. Why it cannot be made there now, if so: a restart takes back what
    /// its administrator had allowed.
    #[serde(default)] pub boxes: bool,
    #[serde(default)] pub no_box: Option<String>,
    /// The settings its plan gave it; None on a row an earlier fab wrote.
    #[serde(default)] pub fit: Option<fit::Settings>,
}

fn home(cfg: &FabConfig) -> PathBuf { cfg.data_dir.join("lent") }
fn dir(cfg: &FabConfig, name: &str) -> PathBuf { home(cfg).join(name) }
fn folder(name: &str) -> String { format!("fab-lent-{name}") }
fn bad(why: impl Into<String>) -> FabError { FabError::bad_request(why.into()) }

/// A name that is a plain folder, an ssh host word and no option.
fn valid_name(name: &str) -> Result<&str, FabError> {
    let plain = name.len() <= 40 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') && !name.starts_with('-');
    if plain && !name.is_empty() && name != "local" { Ok(name) } else { Err(bad(format!("'{name}' is no name for a machine: small letters, digits and hyphens, at most 40"))) }
}

// writes: fleet's own
fn write_file(path: &Path, text: &[u8]) -> Result<(), FabError> {
    replace_atomic(path, text, ReplaceOptions { mode: 0o600 }).map_err(|e| FabError::internal(format!("{}: {e}", path.display())))
}

/// One writer of the rows at a time: a request to leave and the round's own marks never undo each other.
static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Change one machine's row as its file has it now, and tell what dials; its row after, or None once it is gone.
fn change(cfg: &FabConfig, name: &str, what: impl FnOnce(&mut Lent)) -> Result<Option<Lent>, FabError> {
    let _one = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut row) = rows(cfg).remove(name) else { return Ok(None) };
    let before = row.clone();
    what(&mut row);
    if row != before { row.save(cfg)?; learn(cfg); }
    Ok(Some(row))
}

impl Lent {
    fn save(&self, cfg: &FabConfig) -> Result<(), FabError> {
        write_file(&dir(cfg, &self.name).join("row.json"), &serde_json::to_vec_pretty(self)?)
    }

    /// The words that name this machine to ssh and shut everything else out, put before the host. ssh keeps the first value it
    /// reads, and here it reads no config file.
    pub(crate) fn options(&self, cfg: &FabConfig) -> Vec<String> {
        // ssh reads a value from -o as a config line: a % starts a token there, and quotes hold a space.
        let path = |name: &str| format!("\"{}\"", dir(cfg, &self.name).join(name).display().to_string().replace('%', "%%"));
        [format!("HostName={}", self.address), format!("User={}", self.user), format!("Port={}", self.port),
            format!("IdentityFile={}", path("key")), "IdentitiesOnly=yes".into(), "IdentityAgent=none".into(),
            "PreferredAuthentications=publickey".into(), format!("UserKnownHostsFile={}", path("known_hosts")), "GlobalKnownHostsFile=/dev/null".into(),
            format!("HostKeyAlias={}", self.name), "StrictHostKeyChecking=yes".into(), "UpdateHostKeys=no".into(),
            "ForwardAgent=no".into(), "ClearAllForwardings=yes".into(), "PermitLocalCommand=no".into(),
        ].into_iter().flat_map(|o| ["-o".to_owned(), o]).collect()
    }

    /// Run `script` there with these variables, by this machine's own key.
    fn run(&self, cfg: &FabConfig, script: &str, timeout: Duration) -> Result<String, String> {
        let mut cmd = Command::new("ssh");
        cmd.args(BASE).args(["-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=15"]).args(self.options(cfg)).args(["--", &self.name, "bash -s"]);
        let out = fleetd_infra::child::capped(&mut cmd, Some(script.as_bytes()), timeout, REPLY_CAP).map_err(|e| format!("ssh did not start: {e}"))?;
        if !out.finished() { return Err(format!("no answer in {} s", timeout.as_secs())); }
        // 255 is ssh's own word: the script did not run to its end.
        if out.code() == Some(255) || out.code().is_none() { return Err(out.err_text().lines().last().unwrap_or("the connection was lost").trim().to_owned()); }
        Ok(out.out_text())
    }

    fn leave_script(&self, cfg: &FabConfig) -> String {
        let slice = cfg.extra.get("node.compute_slice").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(crate::node_runner::DEFAULT_COMPUTE_SLICE);
        with_vars(LEAVE_SH, &[("FOLDER", &folder(&self.name)), ("TAG", &self.tag), ("SLICE", slice), SWAP_FILE, SWAP_NOW])
    }

    /// The fields its node is registered with: what the machine measured itself.
    pub(crate) fn node_fields(&self) -> Value {
        let mut fields = json!({ "host": self.name, "executor": EXECUTOR, "total_cores": self.cores, "ram_gb": self.ram_gb, "node_root": self.root });
        let reserve = self.reserve();
        if let Some(n) = reserve.threads { fields["reserve_threads"] = json!(n); }
        if let Some(n) = reserve.ram_gb { fields["reserve_ram_gb"] = json!(n); }
        if let Some(caps) = self.capabilities() { fields["capabilities"] = caps; }
        fields
    }

    /// What it keeps back, and its light profile, as its plan says: read again at each pass over the inventory.
    pub(crate) fn reserve(&self) -> crate::store::NodeReserve {
        self.fit.as_ref().map_or_else(Default::default, |f| crate::store::NodeReserve { threads: Some(f.reserve_threads), ram_gb: Some(f.reserve_ram_gb as f64), situational: None })
    }
    pub(crate) fn capabilities(&self) -> Option<Value> {
        self.fit.as_ref()?.light.as_ref().map(|light| json!({ crate::light_node::PROFILE_KEY: light }))
    }

    fn end_words(&self) -> String {
        let end = match (self.until_ms, self.idle_ms) {
            (None, None) => "no end of its own: it stays until fab node remove".to_owned(),
            (until, idle) => [until.map(|u| format!("leaves in {}", span(u.saturating_sub(now_ms())))), idle.map(|i| format!("leaves once no job has run there for {}", span(i)))]
                .into_iter().flatten().collect::<Vec<_>>().join(", or "),
        };
        let end = self.no_box.as_ref().map_or_else(|| end.clone(), |why| format!("{end}. TAKES NO JOB NOW: {why}"));
        self.leaving.as_ref().map_or(end, |l| format!("leaving since {} ago: {}", span(now_ms().saturating_sub(l.since_ms)), l.why))
    }

    /// The lent machine as `node.list` and `node.join` answer it.
    pub(crate) fn doc(&self) -> Value {
        json!({ "node": self.name, "root": self.root, "projects": self.projects,
            "cores": self.cores, "ram_gb": self.ram_gb, "disk_free_gb": self.disk_free_gb, "joined_s": self.joined_ms / 1000,
            "until": self.until_ms.map(|u| u / 1000), "idle_min": self.idle_ms.map(|i| i / 60_000), "leaving": self.leaving.as_ref().map(|l| &l.why), "end": self.end_words(), "fit": self.fit })
    }
}

const BASE: [&str; 4] = ["-F", "/dev/null", "-o", "BatchMode=yes"];
/// The ssh argv every connection to a lent machine begins with, before the timeouts and the machine's own words.
pub(crate) fn base_argv() -> Vec<String> { std::iter::once("ssh").chain(BASE).map(str::to_owned).collect() }

fn span(ms: u64) -> String {
    let min = ms.div_ceil(60_000);
    if min >= 120 { format!("{} h {} min", min / 60, min % 60) } else { format!("{min} min") }
}

fn with_vars(script: &str, vars: &[(&str, &str)]) -> String {
    let set: String = vars.iter().map(|(k, v)| format!("{k}={}\n", crate::node_runner::shell_quote(v))).collect();
    format!("{set}{script}")
}

/// Every lent machine of this state root. A row that does not read is said and left out: its machine is then not dialed.
pub(crate) fn rows(cfg: &FabConfig) -> BTreeMap<String, Lent> {
    let Ok(entries) = std::fs::read_dir(home(cfg)) else { return BTreeMap::new() }; // fail-open-allow: no machine was ever lent
    entries.flatten().filter_map(|e| {
        let name = e.file_name().into_string().ok()?;
        let raw = read_regular(&e.path().join("row.json")).ok()?; // fail-open-allow: a join that has not finished has no row yet
        match serde_json::from_slice::<Lent>(&raw) {
            Ok(row) if row.name == name => Some((name, row)),
            Ok(_) => None,
            Err(e) => { eprintln!("fabd: lent machine {name}: its row does not read ({e}); it is not dialed"); None }
        }
    }).collect()
}

/// Tell the one place every connection asks (NodeContact) which machines are lent now.
pub(crate) fn learn(cfg: &FabConfig) {
    cfg.node_contact.learn_lent(rows(cfg).into_iter().map(|(name, row)| { let words = row.options(cfg); (name, (row, words)) }).collect());
}

/// Why a job of `project` does not go to this machine, or None.
pub(crate) fn refusal(row: &Lent, project: Option<&str>, rust_missing: impl FnOnce() -> bool) -> Option<String> {
    let name = &row.name;
    if let Some(l) = &row.leaving { return Some(format!("lent_machine: {name} is leaving ({}) and takes no new job", l.why)); }
    if !project.is_some_and(|p| row.projects.iter().any(|own| own == p)) {
        return Some(format!("lent_machine: {name} was joined for {} only, and gets no other project's source", row.projects.join(", ")));
    }
    if let Some(why) = &row.no_box { return Some(format!("lent_machine: {name} takes no job now: {why}")); }
    rust_missing().then(|| format!("lent_machine: {name} has no Rust toolchain, and this job builds Rust: install rustup there as the login fab uses"))
}

const ALLOW_BOX: &str = "sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0";
/// What stands between this machine and its next job once the sandbox can no longer be made there.
fn no_box_words() -> String {
    format!("the sandbox jobs run in can no longer be made there, as after a restart. Fab looks once a minute and goes on by itself once its administrator has run there again: {ALLOW_BOX}")
}

/// Nothing probed on this node reads as a Rust toolchain.
pub(crate) fn no_rust(node: &NodeRecord) -> bool {
    !node.extra.get("capabilities").and_then(|c| c.get(crate::requirements::RUST_TOOLCHAIN_TARGET)).and_then(Value::as_array).is_some_and(|a| !a.is_empty())
}

/// What a lent machine keeps free of memory: a tenth, never more than the bar the house's own machines have.
pub(crate) fn memory_floor(cfg: &FabConfig, node: &NodeRecord) -> Option<u64> {
    (node.executor.as_deref() == Some(EXECUTOR)).then(|| (node.memory_total_bytes / 10).min((cfg.memory_policy.mem_floor_gb * crate::BYTES_PER_GIB as f64) as u64))
}

/// node.min_free_gb and the room an unmeasured kind is given, as this node keeps them: a lent machine's disk is often smaller
/// than the two together, so there they are at most a tenth and a fifth of it.
pub(crate) fn disk_bars(node: &NodeRecord, min_free_gb: u64, expected_gb: u64) -> (u64, u64) {
    if node.executor.as_deref() != Some(EXECUTOR) { return (min_free_gb, expected_gb); }
    let gb = node.disk_total_bytes / crate::BYTES_PER_GIB;
    (min_free_gb.min(gb / 10), expected_gb.min(gb / 5))
}

// --- the join -----------------------------------------------------------------------------------------------------------

/// What LOOK_SH said.
#[derive(Default)]
pub(crate) struct Facts(BTreeMap<String, Vec<String>>);
impl Facts {
    pub(crate) fn read(text: &str) -> Self {
        let mut all = BTreeMap::<String, Vec<String>>::new();
        for (k, v) in text.lines().filter_map(|l| l.split_once('=')) { all.entry(k.to_owned()).or_default().push(v.trim().to_owned()); }
        Self(all)
    }
    pub(crate) fn all(&self, key: &str) -> &[String] { self.0.get(key).map_or(&[], Vec::as_slice) }
    pub(crate) fn one(&self, key: &str) -> &str { self.all(key).first().map_or("", String::as_str) }
    pub(crate) fn num(&self, key: &str, at: usize) -> u64 { self.one(key).split_whitespace().nth(at).and_then(|w| w.parse().ok()).unwrap_or(0) }
    /// Its host keys that read as one, for known_hosts.
    fn host_keys(&self) -> Vec<&str> {
        self.0.get("host_key").into_iter().flatten().map(String::as_str).filter(|k| {
            let mut w = k.split(' ');
            matches!((w.next(), w.next(), w.next()), (Some(kind), Some(key), None) if (kind.starts_with("ssh-") || kind.starts_with("ecdsa-")) && key.len() > 40
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b" +/=-".contains(&b)))
        }).collect()
    }

    /// Why this machine cannot be taken as it is, each with what to do there. `boxed`: jobs run in the bubblewrap sandbox.
    fn wrong(&self, boxed: bool) -> Vec<String> {
        let mut wrong = Vec::new();
        if self.one("checked") != "yes" { return vec!["the check did not run to its end there".to_owned()]; }
        if self.one("os") != "Linux" { return vec![format!("it runs {}; fab takes Linux machines this way", self.one("os"))]; }
        if !self.one("home").starts_with('/') { wrong.push("its login has no home folder".to_owned()); }
        // Nothing else is asked for on a machine that can never be taken.
        if self.num("memory_kb", 0) < fit::LEAST_KB { return vec![format!("it has {} MB of memory; the least is 8 GB", self.num("memory_kb", 0) / 1024)]; }
        if self.num("disk_kb", 1) < LEAST_DISK_FREE_KB { wrong.push(format!("its home folder's disk has {} GB free; the least is 10 GB", self.num("disk_kb", 1) >> 20)); }
        if self.host_keys().is_empty() { wrong.push("it shows no ssh host key under /etc/ssh, so fab could not tell it from another machine later".to_owned()); }
        if !self.one("folder").is_empty() { wrong.push("a folder fab-lent-NAME is there already, from a join that was cut off or a machine fab dropped. Pick another name, or remove that folder and the line of the same name in ~/.ssh/authorized_keys".to_owned()); }
        let packages: std::collections::BTreeSet<&str> = self.one("lacks").split_whitespace().chain((boxed && self.one("bwrap").is_empty() && !self.fetches(boxed)).then_some("bubblewrap")).collect();
        if !packages.is_empty() {
            let list = packages.into_iter().collect::<Vec<_>>().join(" ");
            let how = match self.one("packages") {
                "apt-get" => format!("sudo apt-get install -y {list}"), "pacman" => format!("sudo pacman -S --noconfirm {list}"), "apk" => format!("sudo apk add {list}"),
                "" => format!("install {list}"), other => format!("sudo {other} install -y {list}"),
            };
            wrong.push(format!("programs are missing, and putting them there needs root. On that machine: {how}"));
        }
        if boxed {
            // Judged only with bubblewrap there: its package often brings the leave to make the sandbox, for itself alone.
            let said = self.one("sandbox");
            if !matches!(said, "yes" | "") {
                wrong.push(if self.one("userns_apparmor") == "1" {
                    format!("its kernel lets no plain login make the sandbox jobs run in ({said}), and changing that needs root. The command lets every program there make user namespaces, until the machine's next restart. On that machine: {ALLOW_BOX}")
                } else { format!("the sandbox jobs run in cannot be made there: {said}") });
            }
        }
        wrong
    }
    /// bubblewrap is not there, and can be had without root: the machine's own package, unpacked in fab's folder.
    fn fetches(&self, boxed: bool) -> bool { boxed && self.one("bwrap").is_empty() && self.one("packages") == "apt-get" && self.one("spaces") == "yes" }
}

/// The plan for the machine these facts are of. The person may say whether somebody works at it, which a look at night misses.
fn plan_of(facts: &Facts, params: &Value) -> fit::Plan {
    let mut computer = fit::Computer::read(facts);
    if let Some(p) = params.get("person").and_then(Value::as_bool) { computer.person = p; }
    fit::plan(&computer, false)
}

/// Whether the client says the plan before it asks for the yes. One from before the plans does not, so its machine is set up
/// as it was then: nothing is done there that nobody was told of.
fn planned(params: &Value) -> bool { params.get("plan").and_then(Value::as_bool) == Some(true) }

/// What makes the folder in memory, as its administrator types it; lent_setup.sh runs the same where the login may.
fn ram_command(at: &str, gb: u64, uid: &str) -> String {
    format!("sudo mount -t tmpfs -o size={gb}G,mode=0700,uid={uid} fab-builds {}", crate::node_runner::shell_quote(at))
}
/// Where it lies in fab's folder: the whole work folder, or the place in it for warm builds.
fn ram_at(plan: &fit::Settings) -> &'static str { if plan.whole_in_ram { "hot" } else { "hot/target-ram" } }

/// Where a build machine is told to drop cached files before it writes memory out: for its next start, and now.
const SWAP_FILE: (&str, &str) = ("SWAP_FILE", "/etc/sysctl.d/90-fab-build-swap.conf");
const SWAP_NOW: (&str, &str) = ("SWAP_NOW", "/proc/sys/vm/swappiness");
/// What that file holds: whose it is and what stood before, which lent_leave.sh puts back.
fn swap_text(folder: &str) -> String {
    format!("# {folder}\n# before: {}. By Fab, gone again with fab node remove\nvm.swappiness = {}", fit::SWAPPINESS_SHIPPED, fit::SWAPPINESS_BUILDS)
}
/// The same as its administrator types it; lent_setup.sh does it where the login may.
fn swap_command(text: &str) -> String {
    let lines: Vec<String> = text.lines().map(crate::node_runner::shell_quote).collect();
    format!("printf '%s\\n' {} | sudo tee {file} && sudo sysctl -p {file}", lines.join(" "), file = SWAP_FILE.1)
}

fn word<'a>(params: &'a Value, key: &str) -> Result<&'a str, FabError> {
    params.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("node.join needs {key}")))
}

/// Refuse what may not be asked at all, before anyone logs in anywhere.
fn may_join(cfg: &FabConfig, snap: &StoreSnapshot, params: &Value) -> Result<Vec<String>, FabError> {
    use crate::server::RpcDispatcher;
    let name = valid_name(word(params, "node")?)?;
    if snap.nodes.contains_key(name) || cfg.node_contact.has_row(name) || cfg.node_contact.lent(name).is_some() {
        return Err(FabError::new(ErrorCode::Conflict, format!("fab has a machine called {name} already (fab node status {name})")));
    }
    let projects: Vec<String> = params.get("projects").and_then(Value::as_array).into_iter().flatten().filter_map(|p| p.as_str().map(str::to_owned)).collect();
    if projects.is_empty() { return Err(bad("name the project this machine is for: --project P")); }
    // Named by id or by name, as every door that takes `project` does; the machine's row keeps the id, which jobs carry.
    let mut ids: Vec<String> = Vec::new();
    for p in &projects {
        match RpcDispatcher::find_project(snap, p) {
            Ok(Some(id)) if !ids.iter().any(|own| own == id) => ids.push(id.to_owned()),
            Ok(Some(_)) => {}
            Ok(None) => return Err(bad(format!("fab has no project called {p} (it has {})", names_near(snap, p)))),
            Err(both) => return Err(bad(format!("{} projects are called {p}, so give --project one of their ids, {}", both.len(), both.join(" or ")))),
        }
    }
    Ok(ids)
}

/// The names a refused `--project` could have meant, those that share its spelling first. A long-lived fab holds hundreds.
fn names_near(snap: &StoreSnapshot, asked: &str) -> String {
    const SAID: usize = 40;
    let mut names: Vec<&str> = snap.projects.iter().map(|(id, p)| p.extra.get("display_name").and_then(Value::as_str).unwrap_or(id)).collect();
    let asked = asked.to_lowercase();
    let near = |n: &str| { let n = n.to_lowercase(); n.contains(&asked) || asked.contains(&n) };
    names.sort_by_cached_key(|n| (!near(n), (*n).to_owned()));
    names.dedup();
    let more = names.len().saturating_sub(SAID);
    names.truncate(SAID);
    match (names.is_empty(), more) {
        (true, _) => "none yet".to_owned(),
        (false, 0) => names.join(", "),
        (false, more) => format!("{} and {more} more", names.join(", ")),
    }
}

/// `node.join`: the three steps of `fab node add`, asked in order by the client, which runs what it is handed over the person's own ssh.
/// `ask`: may this be; answers the check to run there. `key`: judges what the check said, makes the key pair, answers the setup.
/// `join`: fabd signs in there by itself, and only then is it a node. `drop` forgets a join that did not end. `status`: how it stands,
/// or how it left.
// writes: fleet's own
pub(crate) fn op_join(cfg: &FabConfig, store: &Arc<std::sync::Mutex<Box<dyn crate::store::FabStore>>>, actor: &str, params: &Value, register: impl FnOnce(Value) -> Result<(), FabError>) -> Result<Value, FabError> {
    let lock = || store.lock().map_err(|_| FabError::internal("store lock poisoned"));
    let name = valid_name(word(params, "node")?)?;
    let at = dir(cfg, name);
    match word(params, "action")? {
        "ask" => {
            may_join(cfg, lock()?.snapshot(), params)?;
            ends(params)?;
            Ok(json!({ "ok": true, "check_sh": with_vars(LOOK_SH, &[("FOLDER", &folder(name))]) }))
        }
        "key" => {
            let boxed = {
                let guard = lock()?;
                may_join(cfg, guard.snapshot(), params)?;
                guard.snapshot().settings.get("job.sandbox").and_then(Value::as_str).unwrap_or(&cfg.job_sandbox) == "bwrap"
            };
            let facts = Facts::read(word(params, "facts")?);
            let mut wrong = facts.wrong(boxed);
            // On a tailnet the console must know the machine, or it could not tell it from its owner's own laptop.
            if facts.one("tailnet") == "yes" { wrong.extend(crate::server::enrol_refusal(cfg, name, Some("node-runner"))); }
            let plan = plan_of(&facts, params);
            if !wrong.is_empty() {
                // What it would be good for is worth knowing before its administrator is asked for anything.
                let worth = if facts.one("checked") == "yes" && facts.one("os") == "Linux" { plan.lines.join("\n  ") } else { String::new() };
                return Err(FabError::new(ErrorCode::Conflict, format!("{name} cannot be taken as it is:\n  - {}{}{worth}", wrong.join("\n  - "), if worth.is_empty() { "" } else { "\nWhat it is:\n  " })));
            }
            let mut fit_doc = plan.doc();
            let mut settings = Some(plan.settings).filter(|_| planned(params));
            let swap_text = if settings.as_ref().is_some_and(|s| s.swap_last) { swap_text(&folder(name)) } else { String::new() };
            let mut commands = Vec::new();
            if let Some(plan) = settings.as_ref().filter(|s| s.ram_folder_gb > 0) {
                commands.push(ram_command(&format!("{}/{}/{}", facts.one("home"), folder(name), ram_at(plan)), plan.ram_folder_gb, facts.one("uid")));
            }
            if !swap_text.is_empty() { commands.push(swap_command(&swap_text)); }
            // Root's part for SATA drives, which tell their wear to nobody else; only where this login may be root.
            let wear = if settings.is_some() && facts.one("sata") == "yes" && !facts.one("root").is_empty() { wear_timer() } else { String::new() };
            if !wear.is_empty() { commands.push("an hourly root timer (fab-drive-wear) that writes what its SATA drives say of their wear to /run/fab-drive-wear".to_owned()); }
            // Said in full before the yes, whoever runs them.
            if !commands.is_empty() { fit_doc[if facts.one("root").is_empty() { "for_its_administrator" } else { "runs_as_root" }] = json!(commands); }
            if params.get("preview").and_then(Value::as_bool) == Some(true) {
                return Ok(json!({ "ok": true, "fit": fit_doc }));
            }
            let _ = std::fs::remove_dir_all(&at); // a join that did not end
            fleetd_infra::fs::create_private_dirs(&at)?;
            let tag = format!("{}-{}", folder(name), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>()?));
            let mut keygen = Command::new("ssh-keygen");
            keygen.args(["-q", "-t", "ed25519", "-N", "", "-C", &tag, "-f"]).arg(at.join("key"));
            let made = fleetd_infra::child::capped(&mut keygen, None, Duration::from_secs(30), 4096)?;
            if !made.ok() { return Err(FabError::internal(format!("ssh-keygen: {}", made.err_text().trim()))); }
            let public = String::from_utf8_lossy(&read_regular(&at.join("key.pub"))?).split_whitespace().take(2).collect::<Vec<_>>().join(" ");
            write_file(&at.join("known_hosts"), facts.host_keys().iter().map(|k| format!("{name} {k}\n")).collect::<String>().as_bytes())?;
            let fetch = if facts.fetches(boxed) { "1" } else { "0" };
            Ok(json!({ "ok": true, "tag": tag,
                "setup_sh": with_vars(SETUP_SH, &[("FOLDER", &folder(name)), ("TAG", &tag), ("KEY", &public), ("FETCH_BWRAP", fetch),
                    ("RAM_GB", &settings.as_ref().map_or(0, |s| s.ram_folder_gb).to_string()), ("RAM_AT", settings.as_ref().map_or("", ram_at)), ("ROOT_BY", facts.one("root")), ("SWAP_TEXT", &swap_text), SWAP_FILE, SWAP_NOW, ("WEAR_TIMER", &wear), ("WORK_AT", &settings.as_mut().and_then(|s| s.work_at.take()).unwrap_or_default())]),
                "fit": fit_doc,
                "leave_sh": with_vars(LEAVE_SH, &[("FOLDER", &folder(name)), ("TAG", &tag), ("SLICE", ""), SWAP_FILE, SWAP_NOW]) }))
        }
        "join" => {
            let projects = may_join(cfg, lock()?.snapshot(), params)?;
            let facts = Facts::read(word(params, "facts")?);
            let (tag, user, address, root) = (word(params, "tag")?, word(params, "user")?, word(params, "address")?, word(params, "root")?);
            let plain = |w: &str, more: &[u8]| !w.starts_with('-') && w.bytes().all(|b| b.is_ascii_alphanumeric() || more.contains(&b));
            if !plain(user, b"._-") || !plain(address, b".:-") { return Err(bad(format!("{user}@{address} is no plain login and address"))); }
            if root != format!("{}/{}", facts.one("home"), folder(name)) || !root.starts_with('/') || root.bytes().any(|b| b < 0x20 || b == b'\'') { return Err(bad(format!("{root} is not the folder fab asked for"))); }
            if !tag.starts_with(&folder(name)) || !plain(tag, b"-") { return Err(bad("the mark is not the one the key step gave")); }
            let port = params.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or_else(|| bad("node.join needs port"))?;
            let (hours, idle) = ends(params)?;
            let now = now_ms();
            let row = Lent {
                name: name.to_owned(), user: user.to_owned(), address: address.to_owned(), port, root: root.to_owned(), tag: tag.to_owned(), projects,
                cores: u32::try_from(facts.num("cores", 0)).unwrap_or(1).max(1), ram_gb: facts.num("memory_kb", 0).div_ceil(1 << 20), disk_free_gb: facts.num("disk_kb", 1) >> 20,
                tailnet: facts.one("tailnet") == "yes", by: actor.to_owned(), joined_ms: now, until_ms: hours.map(|h| now + h * 3_600_000), idle_ms: idle.map(|m| m * 60_000),
                busy_ms: now, silent_since_ms: None, leaving: None, took: None, boxes: false, no_box: None, fit: planned(params).then(|| plan_of(&facts, params).settings),
            };
            let said = row.run(cfg, "[ \"$(head -n 1 -- \"$HOME/$FOLDER/.fab-lent\")\" = \"$TAG\" ] && echo here".replace("$FOLDER", &folder(name)).replace("$TAG", tag).as_str(), Duration::from_secs(45));
            if said.as_deref().map(str::trim) != Ok("here") {
                return Err(FabError::new(ErrorCode::Unavailable, format!("fab itself cannot sign in at {user}@{address} port {port}: {}. Your own ssh may go through another machine or an address only you have; fab goes straight there. The way on is one Tailscale network for both (docs/other-computers.md)", said.err().unwrap_or_else(|| "its folder is not there".to_owned()))));
            }
            row.save(cfg)?;
            learn(cfg);
            if let Err(e) = register(row.node_fields()) {
                let _ = std::fs::remove_file(at.join("row.json"));
                learn(cfg);
                return Err(e);
            }
            let _ = std::fs::remove_file(gone_file(cfg, name)); // an earlier machine of this name
            eprintln!("fabd: node {name}: lent by {actor} for {}: {user}@{address}:{port}, {} cores, {} GB, {}", row.projects.join(", "), row.cores, row.ram_gb, row.end_words());
            Ok(json!({ "ok": true, "lent": row.doc() }))
        }
        "drop" => {
            if at.join("row.json").exists() { return Err(FabError::new(ErrorCode::Conflict, format!("{name} is joined: fab node remove {name}"))); }
            let _ = std::fs::remove_dir_all(&at);
            Ok(json!({ "ok": true }))
        }
        "status" => {
            if let Some(row) = cfg.node_contact.lent(name) {
                let guard = lock()?;
                return Ok(json!({ "ok": true, "state": if row.leaving.is_some() { "leaving" } else { "joined" }, "lent": row.doc(), "running": crate::node_drain::running_on(guard.snapshot(), cfg, name) }));
            }
            let raw = read_regular(&gone_file(cfg, name)).map_err(|_| FabError::not_found(format!("{name} is no lent machine")))?;
            Ok(json!({ "ok": true, "state": "gone", "gone": serde_json::from_slice::<Value>(&raw)? }))
        }
        other => Err(bad(format!("node.join has no action {other}"))),
    }
}

/// Its hours and its idle minutes, each a whole number of at least one when given.
fn ends(params: &Value) -> Result<(Option<u64>, Option<u64>), FabError> {
    let whole = |key: &str, most: u64| match params.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v.as_u64().filter(|n| (1..=most).contains(n)).map(Some).ok_or_else(|| bad(format!("{key} is a whole number from 1 to {most}"))),
    };
    Ok((whole("hours", 24 * 366)?, whole("idle_min", 60 * 24 * 366)?))
}

// --- its end --------------------------------------------------------------------------------------------------------------

/// The last word of a machine that left.
fn gone_file(cfg: &FabConfig, name: &str) -> PathBuf { home(cfg).join(format!("{name}.gone.json")) }

/// Begin a machine's end. `now`: do not wait for the jobs running there.
pub(crate) fn leave(cfg: &FabConfig, name: &str, why: &str, now: bool) -> Result<Lent, FabError> {
    change(cfg, name, |row| match &mut row.leaving {
        Some(l) => l.now |= now,
        None => row.leaving = Some(Leaving { why: why.to_owned(), since_ms: now_ms(), now }),
    })?.ok_or_else(|| FabError::not_found(format!("{name} is no lent machine")))
}

/// Its row, its key and its node record go; `took` and `kept` are its last word.
// writes: fleet's own
fn drop_row(svc: &FabService, row: &Lent, took: &[String], kept: &[String]) -> Result<(), FabError> {
    let cfg = svc.config();
    let why = row.leaving.as_ref().map_or("it does not answer", |l| l.why.as_str());
    write_file(&gone_file(cfg, &row.name), &serde_json::to_vec_pretty(&json!({ "node": row.name, "why": why, "at": now_ms() / 1000, "removed": took, "kept": kept }))?)?;
    {
        let store = svc.store();
        let mut guard = store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
        crate::server::forget_node(guard.snapshot_mut(), &row.name);
        guard.commit()?;
    }
    std::fs::remove_dir_all(dir(cfg, &row.name))?;
    learn(cfg);
    eprintln!("fabd: node {}: gone ({why}); removed there: {}{}", row.name, took.join("; "), if kept.is_empty() { String::new() } else { format!("; NOT removed: {}", kept.join("; ")) });
    Ok(())
}

/// One look at every lent machine: is its time over, and how far is its end.
pub(crate) fn round(svc: &FabService) -> Result<(), FabError> {
    let cfg = svc.config();
    for name in rows(cfg).into_keys() {
        let now = now_ms();
        let (running, silent, boxes) = {
            let store = svc.store();
            let mut guard = store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            let snap = guard.snapshot_mut();
            let boxed = snap.settings.get("job.sandbox").and_then(Value::as_str).unwrap_or(&cfg.job_sandbox) == "bwrap";
            let (silent, boxes) = snap.nodes.get(&name).map_or((false, Evidence::Unknown), |n| (crate::probe::unreachable(n), if boxed { evidence(n, "sandbox=bwrap") } else { Evidence::Unknown }));
            // Its programs are read again only now and then; a machine that waits for its administrator is asked every minute.
            if boxes == Evidence::Unsupported && !silent {
                if let Some(n) = snap.nodes.get_mut(&name) { crate::probe::ask_tools_again_after(n, 60_000); }
            }
            (crate::node_drain::running_jobs(snap, &name).count(), silent, boxes)
        };
        let Some(mut row) = change(cfg, &name, |row| {
            // Written once a minute, not at every look: close enough for a machine that leaves after minutes of rest.
            if running > 0 && now.saturating_sub(row.busy_ms) >= 60_000 { row.busy_ms = now; }
            if row.leaving.is_some() { return; }
            match boxes {
                Evidence::Supported => (row.boxes, row.no_box) = (true, None),
                // Only where it was seen to work: an older bubblewrap makes the jobs' sandbox and not all the probe tries.
                Evidence::Unsupported if row.boxes && row.no_box.is_none() => {
                    row.no_box = Some(no_box_words());
                    eprintln!("fabd: node {name}: takes no job now: {}", no_box_words());
                }
                _ => {}
            }
            row.silent_since_ms = if silent { row.silent_since_ms.or(Some(now)) } else { None };
            let idle = row.idle_ms.filter(|i| running == 0 && now.saturating_sub(row.busy_ms) >= *i);
            let why = if row.until_ms.is_some_and(|u| u <= now) { "its hours are over".to_owned() } else if let Some(i) = idle { format!("no job ran there for {}", span(i)) } else { return };
            row.leaving = Some(Leaving { why, since_ms: now, now: false });
        })? else { continue };
        if row.silent_since_ms.is_some_and(|s| now.saturating_sub(s) >= SILENT_S * 1000) {
            svc.engine().end_pins_on(&row.name, &format!("{} was dropped: it gave no answer for {}", row.name, span(SILENT_S * 1000)));
            let swap = if row.fit.as_ref().is_some_and(|f| f.swap_last) { format!(", and {}, if Fab or its administrator made that", SWAP_FILE.1) } else { String::new() };
            let left = [format!("it gave no answer for {}, so nothing could be taken off it. If it still runs, it holds the folder {} and one line in ~/.ssh/authorized_keys that ends with {}; the key to that line is gone here, so it opens nothing{swap}", span(SILENT_S * 1000), row.root, row.tag)];
            drop_row(svc, &row, &[], &left)?;
            continue;
        }
        let Some(leaving) = row.leaving.clone() else { continue };
        svc.engine().end_pins_on(&row.name, &format!("{} is leaving ({}), and this job may run nowhere else", row.name, leaving.why));
        if row.took.is_none() {
            if running > 0 && !leaving.now && now.saturating_sub(leaving.since_ms) < LEAVE_WAIT_S * 1000 { continue; }
            // From here on no other connection opens there: a job that still ran is lost with its session, and is moved.
            cfg.node_contact.close_lent(&row.name);
            let said = match row.run(cfg, &row.leave_script(cfg), LEAVE_TIMEOUT) {
                Ok(said) => said,
                Err(why) => {
                    if row.silent_since_ms.is_none() {
                        eprintln!("fabd: node {}: leaving, but {why}; asked again until it has been silent for {}", row.name, span(SILENT_S * 1000));
                        change(cfg, &name, |row| row.silent_since_ms = Some(now))?;
                    }
                    continue;
                }
            };
            let of = |word: &str| said.lines().filter_map(|l| l.strip_prefix(word)).map(str::to_owned).collect::<Vec<_>>();
            let (took, mut kept) = (of("removed="), of("kept="));
            if !said.lines().any(|l| l == "clean=yes") && kept.is_empty() { kept.push("the removal did not run to its end".to_owned()); }
            if !kept.is_empty() { drop_row(svc, &row, &took, &kept)?; continue; }
            change(cfg, &name, |row| row.took = Some(took.clone()))?;
            row = Lent { took: Some(took), ..row };
        }
        // The jobs that were lost with it end by themselves within seconds; their records name the node until then.
        let until = Instant::now() + Duration::from_secs(60);
        while Instant::now() < until && !svc.is_draining() && svc.store().lock().is_ok_and(|g| crate::node_drain::running_jobs(g.snapshot(), &row.name).any(|j| j.state != JobState::Unknown)) {
            std::thread::sleep(Duration::from_millis(500));
        }
        drop_row(svc, &row, row.took.as_deref().unwrap_or_default(), &[])?;
    }
    Ok(())
}

/// Looks after the lent machines while fabd serves.
pub(crate) fn spawn(svc: &Arc<FabService>) -> std::io::Result<std::thread::JoinHandle<()>> {
    let weak = Arc::downgrade(svc);
    std::thread::Builder::new().name("fabd-lent".into()).spawn(move || loop {
        let until = Instant::now() + LOOK_EVERY;
        while Instant::now() < until {
            if weak.upgrade().is_none_or(|s| s.is_draining()) { return; }
            std::thread::sleep(Duration::from_millis(250));
        }
        let Some(svc) = weak.upgrade() else { return };
        if let Err(e) = round(&svc) { eprintln!("fabd: lent machines: {}", e.message); }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fab-lent-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sh(home: &Path, script: &str) -> String {
        let out = fleetd_infra::child::capped(Command::new("bash").arg("-s").env("HOME", home), Some(script.as_bytes()), Duration::from_secs(60), REPLY_CAP).unwrap();
        out.out_text()
    }

    fn row(name: &str, projects: &[&str]) -> Lent {
        Lent { name: name.into(), user: "me".into(), address: "192.0.2.7".into(), port: 2222, root: format!("/home/op/fab-lent-{name}"), tag: format!("fab-lent-{name}-00aa"),
            projects: projects.iter().map(|p| (*p).to_owned()).collect(), cores: 2, ram_gb: 4, disk_free_gb: 20, tailnet: false, by: "root".into(), joined_ms: 1, until_ms: None, idle_ms: None,
            busy_ms: 1, silent_since_ms: None, leaving: None, took: None, boxes: true, no_box: None, fit: None }
    }

    /// danger: login: a key line of ours stays on a machine that is not ours, or a folder of its owner goes.
    /// The login of somebody else's machine is as it was once fab is gone from it, and a folder fab did not make is not touched.
    #[test]
    fn the_leave_script_takes_only_what_the_setup_made() {
        let home = &fresh("leave");
        std::fs::create_dir(home.join(".ssh")).unwrap();
        let other = &home.join("other drive"); // the drive its plan put the work folder on
        std::fs::create_dir(other).unwrap();
        std::fs::write(other.join("theirs"), "x").unwrap();
        // The kernel's own value and the folder its start reads, as plain files.
        let (swap_file, swap_now) = (&home.join("90-fab.conf"), &home.join("swappiness"));
        std::fs::write(swap_now, "60\n").unwrap();
        let keys = home.join(".ssh/authorized_keys");
        let theirs = "ssh-ed25519 AAAAtheirs me@laptop\nssh-ed25519 AAAAx fab-lent-rented-00aab\n";
        std::fs::write(&keys, theirs).unwrap();
        let vars = [("FOLDER", "fab-lent-rented"), ("TAG", "fab-lent-rented-00aa"), ("KEY", "ssh-ed25519 AAAAours"), ("FETCH_BWRAP", "0"), ("RAM_GB", "0"), ("ROOT_BY", "self"), ("WORK_AT", other.to_str().unwrap()), ("SLICE", ""),
            ("SWAP_TEXT", &swap_text("fab-lent-rented")), ("WEAR_TIMER", ""), ("SWAP_FILE", swap_file.to_str().unwrap()), ("SWAP_NOW", swap_now.to_str().unwrap())];
        let said = sh(home, &with_vars(SETUP_SH, &vars));
        assert!(said.contains("ready=yes") && said.contains("said=vm.swappiness 10"), "{said}");
        assert_eq!(std::fs::read_to_string(swap_now).unwrap(), "10\n");
        assert_eq!(std::fs::read_to_string(&keys).unwrap(), format!("{theirs}restrict ssh-ed25519 AAAAours fab-lent-rented-00aa\n"));
        std::fs::create_dir_all(home.join("fab-lent-rented/hot/jobs")).unwrap();
        let said = sh(home, &with_vars(LEAVE_SH, &vars));
        assert!(said.ends_with("clean=yes\n"), "{said}");
        assert!(!home.join("fab-lent-rented").exists());
        assert_eq!(std::fs::read_dir(other).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>(), ["theirs"]);
        assert_eq!(std::fs::read_to_string(&keys).unwrap(), theirs);
        assert_eq!((swap_file.exists(), std::fs::read_to_string(swap_now).unwrap().as_str()), (false, "60\n"), "the value before is back");

        // Another machine's file stays, and so does a value somebody has set since.
        std::fs::write(swap_file, swap_text("fab-lent-other")).unwrap();
        sh(home, &with_vars(LEAVE_SH, &vars));
        assert!(swap_file.exists());
        std::fs::write(swap_file, swap_text("fab-lent-rented")).unwrap();
        std::fs::write(swap_now, "30\n").unwrap();
        sh(home, &with_vars(LEAVE_SH, &vars));
        assert_eq!((swap_file.exists(), std::fs::read_to_string(swap_now).unwrap().as_str()), (false, "30\n"));

        std::fs::create_dir(home.join("fab-lent-rented")).unwrap();
        std::fs::write(home.join("fab-lent-rented/theirs"), "x").unwrap();
        let said = sh(home, &with_vars(LEAVE_SH, &vars));
        assert!(said.contains("kept=") && !said.contains("clean=yes"), "{said}");
        assert!(home.join("fab-lent-rented/theirs").exists());
        let _ = std::fs::remove_dir_all(home);
    }

    /// danger: secret: a private project's source is shipped to a rented machine.
    /// Another project's source never goes to a lent machine, and one whose project is not known is refused too.
    #[test]
    fn a_lent_machine_takes_the_projects_it_was_joined_for_only() {
        let mut lent = row("rented", &["mine"]);
        assert_eq!(refusal(&lent, Some("mine"), || false), None);
        for other in [Some("private"), Some(""), None] { assert!(refusal(&lent, other, || false).unwrap().contains("joined for mine only")); }
        lent.leaving = Some(Leaving { why: "its hours are over".into(), since_ms: 1, now: false });
        assert!(refusal(&lent, Some("mine"), || false).unwrap().contains("leaving"));
    }

    /// danger: login: the machine is offered this login's own keys, or another machine answers in its place.
    /// ssh itself says what it would offer a lent machine: its own key, its own host list, nothing of this login's config or agent.
    #[test]
    fn ssh_offers_a_lent_machine_its_own_key_and_nothing_else() {
        let cfg = FabConfig { data_dir: fresh("dial").join("with space"), ..FabConfig::default() };
        let argv = base_argv();
        let out = Command::new(&argv[0]).arg("-G").args(&argv[1..]).args(row("rented", &["mine"]).options(&cfg)).args(["--", "rented"]).output().unwrap();
        let said = String::from_utf8(out.stdout).unwrap();
        let at = cfg.data_dir.join("lent/rented");
        assert_eq!(said.lines().filter(|l| l.starts_with("identityfile ")).collect::<Vec<_>>(), [format!("identityfile {}", at.join("key").display())]);
        for line in ["hostname 192.0.2.7", "port 2222", "identitiesonly yes", "identityagent none", "stricthostkeychecking true", "forwardagent no", "globalknownhostsfile /dev/null",
            &format!("userknownhostsfile {}", at.join("known_hosts").display())] {
            assert!(said.lines().any(|l| l == line), "{line} not in\n{said}");
        }
    }

    /// danger: lost-data: a preview run of `fab node add` wrote keys and cleared an existing unfinished join directory before consent.
    #[test]
    fn preview_key_returns_fit_without_writing_or_clearing_local_state() {
        struct Mem(StoreSnapshot);
        impl crate::store::FabStore for Mem {
            fn writer_epoch(&self) -> u64 { self.0.writer_epoch }
            fn writer_instance(&self) -> &str { &self.0.writer_instance }
            fn snapshot(&self) -> &StoreSnapshot { &self.0 }
            fn snapshot_mut(&mut self) -> &mut StoreSnapshot { &mut self.0 }
            fn commit(&mut self) -> Result<(), FabError> { Ok(()) }
            fn append_audit(&mut self, _: &str, _: &str, _: &str) -> Result<crate::store::AuditEntry, FabError> { unreachable!() }
            fn verify_audit_chain(&self) -> Result<u64, FabError> { Ok(0) }
        }
        let mut snap = StoreSnapshot::new("test", 1, "test".into());
        snap.projects.insert("app".into(), serde_json::from_value(json!({"name": "app", "description": "", "created_ms": 0})).unwrap());
        let store: Arc<std::sync::Mutex<Box<dyn crate::store::FabStore>>> = Arc::new(std::sync::Mutex::new(Box::new(Mem(snap))));
        let cfg = FabConfig { data_dir: fresh("preview"), job_sandbox: "none".into(), ..FabConfig::default() };
        let facts = "checked=yes\nos=Linux\nhome=/home/op\nuid=1000\ncores=4\nmemory_kb=16777216\nmemory_free_kb=12582912\ndisk_kb=50000000 40000000\n\
            swappiness=60\nswap=nvme0n1 0 nvme\nroot=sudo\nhost_key=ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockHostKeyForPreviewTestOnly0123456789\n";
        let params = json!({ "action": "key", "node": "old-pc", "projects": ["app"], "facts": facts, "plan": true, "preview": true });
        let at = dir(&cfg, "old-pc");

        // Fresh state: preview returns the plan (with root commands) and creates no directory or keys.
        let reply = op_join(&cfg, &store, "tester", &params, |_| Ok(())).unwrap();
        assert!(reply.get("fit").is_some() && reply["fit"].get("runs_as_root").is_some(), "{reply}");
        assert!(reply.get("tag").is_none() && reply.get("setup_sh").is_none(), "preview must not mint key or setup: {reply}");
        assert!(!at.exists(), "preview created {}", at.display());

        // Existing unfinished join directory: preview must leave it intact.
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("marker"), "keep").unwrap();
        let reply = op_join(&cfg, &store, "tester", &params, |_| Ok(())).unwrap();
        assert!(reply.get("fit").is_some(), "{reply}");
        assert_eq!(std::fs::read_to_string(at.join("marker")).unwrap(), "keep");
        assert!(!at.join("key").exists() && !at.join("known_hosts").exists());
        let _ = std::fs::remove_dir_all(&cfg.data_dir);
    }

    #[test]
    fn a_join_takes_a_project_by_name_or_id_and_keeps_the_id() {
        let mut snap = StoreSnapshot::new("test", 1, "test".into());
        for (id, shown) in [("prj_1", "shop"), ("prj_2", "atlas"), ("prj_3", "twice"), ("prj_4", "twice")] {
            snap.projects.insert(id.into(), serde_json::from_value(json!({"name": id, "description": "", "created_ms": 0, "display_name": shown})).unwrap());
        }
        let cfg = FabConfig { data_dir: fresh("by-name"), ..FabConfig::default() };
        let ask = |projects: &[&str]| may_join(&cfg, &snap, &json!({ "node": "old-pc", "projects": projects }));
        assert_eq!(ask(&["shop", "prj_2", "prj_1"]).map_err(|e| e.message), Ok(vec!["prj_1".to_owned(), "prj_2".to_owned()]));
        let two = ask(&["twice"]).unwrap_err().message;
        assert!(two.contains("prj_3") && two.contains("prj_4"), "{two}");
        let none = ask(&["shoq"]).unwrap_err().message;
        assert!(none.contains("no project called shoq") && none.contains("atlas, shop, twice"), "{none}");
        let _ = std::fs::remove_dir_all(&cfg.data_dir);
    }

    #[test]
    fn the_look_asks_the_one_overlay_question_the_probe_asks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh("overlay");
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // The look over ssh, in a shell of its own: the programs of this box but its bubblewrap (some have a real one), and the
        // one this test gives it.
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        for tool in std::fs::read_dir("/usr/bin").unwrap().map(|e| e.unwrap()).filter(|e| e.file_name() != "bwrap") {
            std::os::unix::fs::symlink(tool.path(), tools.join(tool.file_name())).unwrap();
        }
        let look = |bwrap: &str| {
            let bin = dir.join("bin");
            let _ = std::fs::remove_dir_all(&bin);
            std::fs::create_dir_all(&bin).unwrap();
            if !bwrap.is_empty() {
                std::fs::write(bin.join("bwrap"), format!("#!/bin/sh\n{bwrap}\n")).unwrap();
                std::fs::set_permissions(bin.join("bwrap"), std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let script = with_vars(LOOK_SH, &[("FOLDER", "fab-lent-rented")]);
            let out = fleetd_infra::child::bounded(Command::new("bash").arg("-s").env("HOME", &home).env("PATH", format!("{}:{}", bin.display(), tools.display())), Some(script.as_bytes()), Duration::from_secs(120)).unwrap();
            assert!(out.ok(), "the look did not end clean ({}): {}\n{}", out.code().map_or(-1, i32::from), out.err_text(), out.out_text());
            out.out_text()
        };
        // ONE SOURCE: the look's ask and the probe's ask are the same text, so a machine asked at one place is asked the same at the other.
        assert!(crate::requirements::JOB_ASKS_SH.contains(include_str!("ask_overlay.sh")), "the probe asks another text");
        // A bubblewrap under 0.10, or a kernel with no overlay module: the ask fails there, and the machine says so.
        let bare = look(r#"echo 'bwrap: Unknown option --overlay-src' >&2; exit 1"#);
        let facts = Facts::read(&bare);
        assert_eq!(facts.one("layer"), "-", "a machine that knows no overlay says so: {bare}");
        assert_eq!(facts.one("checked"), "yes", "the look ran to its end: {bare}");
        // The ask adds no word of its own: a box that cannot lay a layer is taken or refused by what the look already said.
        // The same box with the sandbox jobs run in (job.sandbox bwrap), and then with none asked of it, says the same: the
        // overlay is judged nowhere in the look, so it refuses the machine no more than it did before (it still builds in
        // warm folders as today).
        let boxed = facts.wrong(true);
        let unboxed = facts.wrong(false);
        assert_eq!(boxed.len(), unboxed.len() + 1, "the sandbox ask, and no more, is what this box is judged on: {boxed:?}");
        assert!(unboxed.iter().all(|w| boxed.contains(w)), "the overlay adds no word of its own: {unboxed:?}");
        // One that can: it says so, and no note follows it.
        let able = Facts::read(&look("exit 0"));
        assert_eq!(able.one("layer"), "bwrap", "a machine that can lay a layer says so");
        assert_eq!(able.one("checked"), "yes");
        // No bubblewrap at all: asked, and it answers `-`, never a yes.
        assert_eq!(Facts::read(&look("")).one("layer"), "-", "a machine with no bubblewrap is asked, and says so");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
