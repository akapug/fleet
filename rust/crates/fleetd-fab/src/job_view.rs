//! What a job sees of its node's file system (`job.view`): the paths its kinds of work need, and no other.
//!
//! Report sees a path that was opened, run, read or looked at by name, and that exists. It does not see what a container or a
//! second sandbox started by the job uses, nor a name that was not there.
//! The table has one row a kind of work. A job takes the row `always` and every row its programs, its requirements or its
//! grants match; `job.view_paths` adds to a row (`rust=/opt/sdk`), so a path report names needs no release.

use crate::store::JobRecord;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const MODE_KEY: &str = "job.view";
pub const PATHS_KEY: &str = "job.view_paths";
/// The env pair that hands SANDBOX_SH the mode, the kinds and the list: the engine's alone (node_runner::FAB_WORDS).
pub const VIEW_ENV: &str = "FAB_JOB_VIEW";
/// Where a finished job's record keeps what report saw.
pub const USE_KEY: &str = "outside_view";
/// The whole list a job is sent stays under this many bytes, far below what one env pair may hold.
const LIST_MAX: usize = 16_384;

/// One kind: the programs (a name, or its file name with one `*`), requirements (a key, or a whole `KEY=VALUE`) and grants that say a job is of it, and what
/// it needs beside the row `always`. A path may hold `*`; one a node lacks is passed over. Toolchains kept in the login's home
/// (job.sandbox_home_keep) are bound for every job already, and so is the docker socket and the user bus for a job granted them.
struct Kind { name: &'static str, programs: &'static [&'static str], requires: &'static [&'static str], grants: &'static [&'static str], paths: &'static str }

const KINDS: [Kind; 11] = [
    Kind { name: "always", programs: &["*"], requires: &[], grants: &[], paths: "/usr /etc /bin /sbin /lib /lib32 /lib64 /libx32 /proc /sys /var/run /var/lock \
        /var/lib/dpkg /var/lib/apt /var/cache/apt /dev/null /dev/zero /dev/full /dev/random /dev/urandom /dev/tty /dev/ptmx /dev/pts /dev/fd \
        /dev/stdin /dev/stdout /dev/stderr /dev/core /dev/mqueue /opt/fab /opt/fab-step /opt/fab-node-client /opt/coreutils-*" },
    Kind { name: "rust", programs: &["cargo*", "rustc", "rustup", "*cargo-test-par"], requires: &["rust_toolchain"], grants: &[], paths: "/opt/rust* /opt/mold*" },
    Kind { name: "go", programs: &["go", "gofmt"], requires: &["go"], grants: &[], paths: "/opt/go /opt/go-*" },
    Kind { name: "python", programs: &["python*", "pytest", "uv", "pip*", "*.py"], requires: &["python"], grants: &[], paths: "/opt/python*" },
    Kind { name: "node", programs: &["node", "npm", "npx", "pnpm", "yarn", "vitest", "tsc", "*.mjs", "*.js"], requires: &["node"], grants: &[], paths: "/opt/node*" },
    Kind { name: "ruby", programs: &["ruby", "bundle", "rake", "gem", "*.rb"], requires: &["ruby"], grants: &[], paths: "/opt/ruby-*" },
    Kind { name: "docker", programs: &["docker*", "podman"], requires: &[], grants: &["docker"], paths: "/opt/containerd /dev/fuse /dev/net" },
    Kind { name: "browser", programs: &["playwright", "chromium*", "google-chrome*", "firefox*"], requires: &["browser"], grants: &[], paths: "/opt/google /var/cache/fontconfig /dev/dri" },
    Kind { name: "card", programs: &["nvidia-smi", "rocm*", "clinfo", "xpu-smi", "vulkaninfo", "llama-*", "vllm"], requires: &["card", "cards", "gpu", "cuda", "rocm", "vram"], grants: &["card"],
        paths: "/dev/dri /dev/kfd /dev/nvidia* /dev/accel /dev/infiniband /opt/rocm* /opt/intel* /opt/nvidia* /opt/amdgpu*" },
    Kind { name: "vm", programs: &["qemu-*", "kvm", "virsh", "own-kernel"], requires: &["kvm", "probe=kvm-qemu", "probe=own-kernel"], grants: &[], paths: "/dev/kvm /dev/vhost-net /dev/vhost-vsock /dev/vsock /dev/net /dev/fuse" },
    Kind { name: "release", programs: &["package-release", "public-release*", "own_build.py", "cargo-zigbuild", "zig"], requires: &[], grants: &[], paths: "/opt/zig* /opt/android-ndk* /opt/osxcross*" },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode { Off, Report, Enforce }

impl Mode {
    fn read(v: Option<&Value>) -> Result<Self, String> {
        match v.map(|v| v.as_str()) {
            None | Some(Some("report")) => Ok(Self::Report),
            Some(Some("off")) => Ok(Self::Off),
            Some(Some("enforce")) => Ok(Self::Enforce),
            _ => Err(format!("policy.{MODE_KEY} must be off, report or enforce")),
        }
    }
}

/// `job.view_paths`: words `kind=/path`, each path as this module's rows write theirs.
fn added(v: Option<&Value>) -> Result<Vec<(&str, &str)>, String> {
    let Some(v) = v else { return Ok(Vec::new()) };
    let bad = |w: &str| format!("policy.{PATHS_KEY}: {w} is not KIND=/PATH, the kind one of {}, the path absolute and of letters, digits and . _ - + : @ *", KINDS.map(|k| k.name).join(" "));
    let words = v.as_array().ok_or_else(|| bad("a value that is no list"))?;
    if words.iter().filter_map(Value::as_str).map(str::len).sum::<usize>() > LIST_MAX / 2 { return Err(format!("policy.{PATHS_KEY}: over {} bytes of words", LIST_MAX / 2)); }
    words.iter().map(|w| {
        let w = w.as_str().ok_or_else(|| bad(&w.to_string()))?;
        w.split_once('=').filter(|(k, p)| KINDS.iter().any(|row| row.name == *k) && p.len() > 1 && p.starts_with('/') && !p.ends_with('/')
            && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+:@*".contains(&b)) && !p.split('/').any(|s| s == ".." || s == "." ) && !p.contains("//") && !p.starts_with("/*"))
            .ok_or_else(|| bad(w))
    }).collect()
}

/// Judge either setting: None when `key` is neither.
pub fn validate(key: &str, v: &Value) -> Option<Result<(), String>> {
    match key { MODE_KEY => Some(Mode::read(Some(v)).map(|_| ())), PATHS_KEY => Some(added(Some(v)).map(|_| ())), _ => None }
}

fn is_named(program: &str, sign: &str) -> bool {
    let first = fleetd_infra::shell::basename(program.split(' ').next().unwrap_or(program));
    match sign.split_once('*') {
        Some((head, tail)) => first.len() >= head.len() + tail.len() && first.starts_with(head) && first.ends_with(tail),
        None => first == sign,
    }
}

/// VIEW_ENV's value for a job: `<mode> <kinds, comma joined> <paths ...>`; None when the view is off. A setting this fabd cannot
/// read (both doors judge it, so an older store's) is the shipped one.
pub fn word(mode: Option<&Value>, paths: Option<&Value>, job: &JobRecord, docker: bool) -> Option<String> {
    let mode = match Mode::read(mode).unwrap_or(Mode::Report) { Mode::Off => return None, Mode::Report => "report", Mode::Enforce => "enforce" };
    let programs = crate::programs::Programs::of(&job.command).names;
    let requires: Vec<&str> = job.extra.get("requires").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).flat_map(|r| [r, r.split('=').next().unwrap_or(r)]).collect();
    let mine: Vec<&Kind> = KINDS.iter().filter(|k| k.programs == ["*"] || programs.iter().any(|p| k.programs.iter().any(|s| is_named(p, s)))
        || k.requires.iter().any(|r| requires.contains(r)) || (docker && k.grants.contains(&"docker")) || k.grants.contains(&crate::job_kinds::kind_of(job))).collect();
    let more = added(paths).unwrap_or_default();
    let list: Vec<&str> = mine.iter().flat_map(|k| k.paths.split(' ').chain(more.iter().filter(|(n, _)| *n == k.name).map(|(_, p)| *p))).filter(|p| !p.is_empty()).collect();
    Some(format!("{mode} {} {}", mine.iter().map(|k| k.name).collect::<Vec<_>>().join(","), list.join(" ")))
}

pub fn receipt(mode: Option<&Value>, paths: Option<&Value>, job: &JobRecord, docker: bool) -> Option<Value> {
    let w = word(mode, paths, job, docker)?;
    let mut it = w.split(' ');
    let mode = it.next().unwrap_or("report");
    let kinds: Vec<&str> = it.next().unwrap_or("").split(',').filter(|k| !k.is_empty()).collect();
    Some(json!({ "view": mode, "root": if mode == "enforce" { "read-only" } else { "box" }, "kinds": kinds, "paths": it.collect::<Vec<_>>() }))
}

/// What report saw one job use outside its list, as its node wrote it (LOOKUP_SH `view-v1`): how many paths it used, how many
/// were watched, how many could not be, and the first of those used, in `paths`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Outside { pub used: u64, pub watched: u64, pub blind: u64, pub paths: Vec<String> }

impl Outside {
    pub fn parse(words: &[&str]) -> Option<Self> {
        let [used, watched, blind, paths] = words else { return None };
        let n = |s: &str| s.parse::<u64>().ok();
        Some(Self { used: n(used)?, watched: n(watched)?, blind: n(blind)?, paths: paths.split(',').filter(|p| p.starts_with('/')).map(str::to_owned).collect() })
    }
}

/// The counter: for the jobs `readable` lets the caller read that ended in [since_ms, until_ms), how many were watched and, for each
/// path used outside a job's list, how many jobs used it and the last of them.
pub fn by_path<'a>(jobs: impl Iterator<Item = &'a JobRecord>, since_ms: u64, until_ms: u64) -> Value {
    let (mut watched, mut paths) = (0_u64, BTreeMap::<&str, (u64, u64, &str)>::new());
    for j in jobs {
        let Some(end) = j.finished_ms.filter(|f| *f >= since_ms && *f < until_ms) else { continue };
        let Some(seen) = j.extra.get(USE_KEY) else { continue };
        watched += 1;
        for p in seen["paths"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let row = paths.entry(p).or_default();
            row.0 += 1;
            if end >= row.1 { (row.1, row.2) = (end, &j.job_id); }
        }
    }
    json!({ "jobs": watched, "paths": paths.into_iter().map(|(p, (n, _, last))| (p.to_owned(), json!({ "jobs": n, "last_job": last }))).collect::<serde_json::Map<_, _>>() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(command: &[&str], extra: Value) -> JobRecord {
        serde_json::from_value(json!({ "job_id": "job_a", "project": "p", "repo": "r", "submitted_by": "s", "command": command, "env": {}, "state": "ACCEPTED",
            "min_cores": 1, "max_cores": 1, "allocated_cores": 0, "strict": false, "exclude_hosts": [], "land_priority": false, "attempt_count": 0, "artifacts": [], "created_ms": 0, "updated_ms": 0 })).map(|mut j: JobRecord| {
            if let Value::Object(m) = extra { j.extra.extend(m); }
            j
        }).expect("a job record")
    }
    fn kinds(command: &[&str], extra: Value, docker: bool) -> String { word(None, None, &job(command, extra), docker).expect("report").split(' ').nth(1).unwrap().to_owned() }

    #[test]
    fn a_job_takes_the_row_of_every_kind_its_programs_requirements_and_grants_name() {
        for (command, extra, docker, want) in [
            (&["cargo", "test"][..], json!({}), false, "always,rust"),
            (&["bash", "-c", "go test ./... && python3 -m pytest"], json!({}), false, "always,go,python"),
            (&["npx", "vitest"], json!({ "requires": ["browser=chromium"] }), false, "always,node,browser"),
            (&["run.sh"], json!({}), true, "always,docker"),
            (&["run.sh"], json!({ "requires": ["kvm"] }), false, "always,vm"),
            (&["run.sh"], json!({ "requires": ["probe=own-kernel"] }), false, "always,vm"),
            (&["run.sh"], json!({ "requires": ["probe=pxe-host"] }), false, "always"),
            (&["scripts/package-release"], json!({}), false, "always,release"),
            (&["run.sh"], json!({ "requires": ["card=0"] }), false, "always,card"),
            (&["run.sh"], json!({}), false, "always"),
        ] { assert_eq!(kinds(command, extra, docker), want, "{command:?}"); }
    }

    #[test]
    fn a_kinds_paths_reach_its_own_jobs_only_and_the_setting_adds_to_one_row() {
        let (add, rust, go) = (json!(["rust=/opt/sdk-*"]), job(&["cargo", "build"], json!({})), job(&["go", "build"], json!({})));
        let list = |j: &JobRecord| word(Some(&json!("enforce")), Some(&add), j, false).unwrap();
        assert!(list(&rust).starts_with("enforce always,rust /usr "), "{}", list(&rust));
        assert!(list(&rust).ends_with(" /opt/sdk-*") && !list(&go).contains("/opt/sdk"), "{}", list(&go));
        assert!(!list(&rust).contains("/dev/kvm") && !list(&rust).contains("/dev/dri"), "{}", list(&rust));
        assert_eq!(word(Some(&json!("off")), Some(&add), &rust, false), None);
        assert!(KINDS.iter().map(|k| k.paths.len() + 1).sum::<usize>() < LIST_MAX / 2, "the shipped rows leave the setting its half");
    }

    #[test]
    fn a_value_neither_setting_takes_is_refused_by_name() {
        for bad in [json!("on"), json!(true), json!(null)] { assert!(validate(MODE_KEY, &bad).unwrap().unwrap_err().contains(MODE_KEY), "{bad}"); }
        for bad in [json!("rust=/x"), json!(["/x"]), json!(["cobol=/x"]), json!(["rust=x"]), json!(["rust=/"]), json!(["rust=/a/../b"]), json!(["rust=/a b"]), json!(["rust=/*"]), json!([7])] {
            assert!(validate(PATHS_KEY, &bad).unwrap().unwrap_err().contains(PATHS_KEY), "{bad}");
        }
        for (k, ok) in [(MODE_KEY, json!("enforce")), (PATHS_KEY, json!([])), (PATHS_KEY, json!(["card=/opt/driver-1.2"]))] { assert_eq!(validate(k, &ok), Some(Ok(())), "{ok}"); }
        assert_eq!(validate("job.kinds", &json!([])), None);
    }
}
